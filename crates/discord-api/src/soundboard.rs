//! Soundboard REST routes. Both are documented for bots; a normal account's use is unverified.
use crate::{DiscordApi, Failure};
use client_core::soundboard::{Command, Event};
use wreq::Method;

/// The default catalogue is a handful of small objects.
const MAX_DEFAULTS: usize = 64 * 1024;

impl DiscordApi {
	pub(super) async fn soundboard(&self, command: Command) -> Event {
		match command {
			Command::Defaults { request } => Event::Defaults {
				request,
				result: self
					.request_limited(
						Method::GET,
						"/soundboard-default-sounds",
						None,
						MAX_DEFAULTS,
					)
					.await
					.and_then(|bytes| {
						discord_protocol::soundboard::default_sounds(&bytes)
							.ok_or(Failure::Protocol)
					}),
			},
			Command::Send {
				channel,
				sound,
				source_guild,
				request,
			} => {
				let mut body = serde_json::json!({ "sound_id": sound });
				if let Some(guild) = source_guild {
					body["source_guild_id"] = serde_json::json!(guild);
				}
				Event::Sent {
					request,
					sound,
					// The route answers 204; a body that exceeds this bound still means it ran.
					result: self
						.request_limited(
							Method::POST,
							&format!("/channels/{channel}/send-soundboard-sound"),
							Some(body),
							4096,
						)
						.await
						.map(|_| ())
						.map_err(|failure| {
							if failure == Failure::Capacity {
								Failure::Ambiguous
							} else {
								failure
							}
						}),
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use client_core::auth::SessionSecret;
	use model::Id;
	use std::sync::Arc;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::TcpListener,
	};

	async fn serve(listener: &TcpListener, status: u16, body: &str) -> (String, String) {
		let (mut socket, _) = listener.accept().await.unwrap();
		let mut bytes = Vec::new();
		let (head, payload) = loop {
			let mut chunk = [0; 1024];
			let n = socket.read(&mut chunk).await.unwrap();
			assert!(n > 0);
			bytes.extend_from_slice(&chunk[..n]);
			if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
				let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
				let length = head
					.lines()
					.find_map(|h| {
						h.to_ascii_lowercase()
							.strip_prefix("content-length: ")
							.and_then(|v| v.parse::<usize>().ok())
					})
					.unwrap_or(0);
				if bytes.len() >= end + 4 + length {
					break (
						head,
						String::from_utf8_lossy(&bytes[end + 4..]).into_owned(),
					);
				}
			}
		};
		socket
			.write_all(
				format!(
					"HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
					body.len()
				)
				.as_bytes(),
			)
			.await
			.unwrap();
		(head, payload)
	}

	#[tokio::test]
	async fn defaults_are_parsed_and_a_play_names_its_source_server_only_when_external() {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let mut api = DiscordApi::new(Arc::new(
			SessionSecret::from_owner_input("SYNTHETIC_SOUNDBOARD_TOKEN".into()).unwrap(),
		))
		.unwrap();
		api.base = format!("http://{}", listener.local_addr().unwrap());
		let (event, (head, _)) = tokio::join!(
			api.soundboard(Command::Defaults { request: 3 }),
			serve(
				&listener,
				200,
				r#"[{"sound_id":"1","name":"quack","volume":1.0,"emoji_name":"🦆"}]"#
			)
		);
		assert!(head.starts_with("GET /soundboard-default-sounds HTTP/1.1"));
		let Event::Defaults {
			request: 3,
			result: Ok(sounds),
		} = event
		else {
			panic!("defaults");
		};
		assert_eq!(sounds.len(), 1);
		for (source, expected) in [
			(None, serde_json::json!({"sound_id":"1"})),
			(
				Some(Id(5)),
				serde_json::json!({"sound_id":"1","source_guild_id":"5"}),
			),
		] {
			let (event, (head, body)) = tokio::join!(
				api.soundboard(Command::Send {
					channel: Id(9),
					sound: Id(1),
					source_guild: source,
					request: 4
				}),
				serve(&listener, 204, "")
			);
			assert!(head.starts_with("POST /channels/9/send-soundboard-sound HTTP/1.1"));
			assert_eq!(
				serde_json::from_str::<serde_json::Value>(&body).unwrap(),
				expected
			);
			assert!(matches!(
				event,
				Event::Sent {
					request: 4,
					result: Ok(()),
					..
				}
			));
		}
		let (event, _) = tokio::join!(
			api.soundboard(Command::Defaults { request: 5 }),
			serve(&listener, 200, r#"{"not":"a list"}"#)
		);
		assert!(matches!(
			event,
			Event::Defaults {
				result: Err(Failure::Protocol),
				..
			}
		));
	}
}
