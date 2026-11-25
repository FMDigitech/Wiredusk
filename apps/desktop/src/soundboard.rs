//! Plays the clip behind a soundboard effect. Whether every client plays the clip itself,
//! rather than the voice server mixing it, is unverified; this device downloads it from the
//! Discord CDN and plays it locally. All of it runs on one worker thread, never in a render or
//! an audio callback, and stays bounded in bytes, clips, duration and concurrent playback.
use client_core::{
	State,
	soundboard::{Effect, Event as SoundEvent},
	voice::Phase,
};
use model::Id;
use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
		mpsc::{self, RecvTimeoutError, SyncSender},
	},
	time::{Duration, Instant},
};

/// Discord documents 512 KiB and 5.2 seconds as the largest clip a server can upload.
const MAX_CLIP_BYTES: usize = 512 * 1024;
const MAX_SECONDS: usize = 6;
/// Clips kept in memory between plays, so a repeated sound needs no second download.
const MAX_CLIPS: usize = 16;
const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Effects waiting for the worker, and clips sounding at once.
const QUEUE: usize = 4;
const MAX_ACTIVE: usize = 4;

/// Encoded clips, least recently used first, bounded by count and bytes.
#[derive(Default)]
struct Clips {
	items: Vec<(Id, Vec<u8>)>,
	bytes: usize,
}
impl Clips {
	fn get(&mut self, sound: Id) -> Option<&[u8]> {
		let index = self.items.iter().position(|(id, _)| *id == sound)?;
		let item = self.items.remove(index);
		self.items.push(item);
		self.items.last().map(|(_, bytes)| bytes.as_slice())
	}
	fn insert(&mut self, sound: Id, bytes: Vec<u8>) {
		if bytes.len() > MAX_CLIP_BYTES {
			return;
		}
		if let Some(index) = self.items.iter().position(|(id, _)| *id == sound) {
			self.bytes -= self.items.remove(index).1.len();
		}
		self.bytes += bytes.len();
		self.items.push((sound, bytes));
		while self.items.len() > MAX_CLIPS || self.bytes > MAX_CACHE_BYTES {
			self.bytes -= self.items.remove(0).1.len();
		}
	}
}

struct Job {
	epoch: u64,
	sound: Id,
	volume: u8,
}
#[derive(Default)]
pub struct Soundboard {
	send: Option<SyncSender<Job>>,
	/// Bumped when the call ends; queued and sounding clips of an older epoch are dropped.
	epoch: Arc<AtomicU64>,
	sounding: bool,
}
impl Soundboard {
	/// Starts a clip for an effect of the call this device is in. Effects of any other call,
	/// stale session events and a deafened or still-connecting call are ignored.
	pub fn observe(
		&mut self,
		state: &State,
		generation: u64,
		event: &client_core::Event,
		ctx: &eframe::egui::Context,
	) {
		let client_core::Event::Soundboard(SoundEvent::Effect(effect)) = event else {
			return;
		};
		if generation != state.generation || state.demo {
			return;
		}
		let Some(call) = state.voice.active.as_ref() else {
			return;
		};
		if call.channel != effect.channel
			|| call.guild != effect.guild
			|| call.deafened
			|| call.server_deafened
			|| !matches!(call.phase, Phase::Connected | Phase::Waiting)
		{
			return;
		}
		self.play(effect, ctx);
	}
	fn play(&mut self, effect: &Effect, ctx: &eframe::egui::Context) {
		if self.send.is_none() {
			let (send, receive) = mpsc::sync_channel::<Job>(QUEUE);
			let epoch = self.epoch.clone();
			let ctx = ctx.clone();
			if std::thread::Builder::new()
				.name("serein-soundboard".into())
				.spawn(move || {
					run(&receive, &epoch);
					ctx.request_repaint();
				})
				.is_err()
			{
				return;
			}
			self.send = Some(send);
		}
		let job = Job {
			epoch: self.epoch.load(Ordering::Acquire),
			sound: effect.sound,
			volume: (effect.volume.clamp(0.0, 1.0) * 100.0).round() as u8,
		};
		// A full queue drops this play: sounds are momentary and never worth stalling the UI.
		if self
			.send
			.as_ref()
			.is_some_and(|send| send.try_send(job).is_ok())
		{
			self.sounding = true;
		}
	}
	/// Silences everything once the call is gone or the account is deafened.
	pub fn poll(&mut self, state: &State) {
		if self.sounding
			&& state
				.voice
				.active
				.as_ref()
				.is_none_or(|call| call.deafened || call.server_deafened)
		{
			self.stop();
		}
	}
	pub fn stop(&mut self) {
		self.epoch.fetch_add(1, Ordering::AcqRel);
		self.sounding = false;
	}
}
impl Drop for Soundboard {
	fn drop(&mut self) {
		self.stop();
	}
}

struct Sounding {
	epoch: u64,
	finished: Arc<AtomicBool>,
	until: Instant,
	_stream: cpal::Stream,
}

fn run(receive: &mpsc::Receiver<Job>, epoch: &Arc<AtomicU64>) {
	let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
	else {
		return;
	};
	let client = wreq::Client::builder()
		.https_only(true)
		.no_proxy()
		.redirect(wreq::redirect::Policy::none())
		.timeout(Duration::from_secs(15))
		.connect_timeout(Duration::from_secs(5))
		.build()
		.ok();
	let mut clips = Clips::default();
	let mut active: Vec<Sounding> = Vec::new();
	let mut cooldown = Instant::now();
	loop {
		let now = Instant::now();
		let current = epoch.load(Ordering::Acquire);
		active.retain(|clip| {
			clip.epoch == current && now < clip.until && !clip.finished.load(Ordering::Acquire)
		});
		let job = match receive.recv_timeout(Duration::from_millis(25)) {
			Ok(job) => job,
			Err(RecvTimeoutError::Timeout) => continue,
			Err(RecvTimeoutError::Disconnected) => return,
		};
		if job.epoch != current {
			continue;
		}
		if clips.get(job.sound).is_none() {
			let Some(client) = &client else {
				continue;
			};
			let Some(bytes) = runtime.block_on(download(client, job.sound, &mut cooldown)) else {
				continue;
			};
			clips.insert(job.sound, bytes);
		}
		let Some(bytes) = clips.get(job.sound) else {
			continue;
		};
		if epoch.load(Ordering::Acquire) != job.epoch {
			continue;
		}
		let finished = Arc::new(AtomicBool::new(false));
		let cancel = epoch.clone();
		let job_epoch = job.epoch;
		let opened = crate::notification_sounds::open_with(
			|rate| {
				crate::notification_sounds::clip_samples(
					bytes,
					rate,
					&|| cancel.load(Ordering::Acquire) == job_epoch,
					MAX_SECONDS,
				)
			},
			job.volume,
			// Each clip has its own cancellation word, so clips never silence one another.
			Arc::new(AtomicU64::new(1)),
			1,
			Arc::new(AtomicU8::new(0)),
			finished.clone(),
		);
		if let Ok((stream, duration)) = opened {
			if active.len() >= MAX_ACTIVE {
				active.remove(0);
			}
			active.push(Sounding {
				epoch: job.epoch,
				finished,
				until: Instant::now() + duration + Duration::from_secs(2),
				_stream: stream,
			});
		}
	}
}

/// One clip from the CDN (documented route; its use by a normal account is unverified).
async fn download(client: &wreq::Client, sound: Id, cooldown: &mut Instant) -> Option<Vec<u8>> {
	if sound.0 == 0 || Instant::now() < *cooldown {
		return None;
	}
	let url = format!("https://cdn.discordapp.com/soundboard-sounds/{sound}");
	let response = client_core::fingerprint::discord_request(client.get(&url), &url)
		.send()
		.await
		.ok()?;
	if response.status() == wreq::StatusCode::TOO_MANY_REQUESTS {
		let seconds = response
			.headers()
			.get(wreq::header::RETRY_AFTER)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.parse::<f64>().ok())
			.filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
			.unwrap_or(60.0);
		*cooldown = Instant::now() + Duration::from_secs_f64(seconds.clamp(1.0, 3600.0));
		return None;
	}
	if !response.status().is_success()
		|| response
			.content_length()
			.is_some_and(|length| length > MAX_CLIP_BYTES as u64)
	{
		return None;
	}
	let mut bytes = Vec::with_capacity(
		response
			.content_length()
			.unwrap_or(32 * 1024)
			.min(MAX_CLIP_BYTES as u64) as usize,
	);
	let mut body = std::pin::pin!(response.bytes_stream());
	while let Some(chunk) = futures_util::StreamExt::next(&mut body)
		.await
		.transpose()
		.ok()?
	{
		if bytes.len().checked_add(chunk.len())? > MAX_CLIP_BYTES {
			return None;
		}
		bytes.extend_from_slice(&chunk);
	}
	Some(bytes)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_clip_cache_is_bounded_by_count_and_bytes_and_evicts_the_oldest_use() {
		let mut clips = Clips::default();
		for id in 1..=MAX_CLIPS as u64 + 4 {
			clips.insert(Id(id), vec![0; 1024]);
			assert!(clips.get(Id(1)).is_some() || id > 1);
		}
		assert_eq!(clips.items.len(), MAX_CLIPS);
		assert!(clips.get(Id(1)).is_some(), "a clip in use stays");
		assert!(
			clips.get(Id(2)).is_none(),
			"the least recently used goes first"
		);
		clips.insert(Id(100), vec![0; MAX_CLIP_BYTES + 1]);
		assert!(
			clips.get(Id(100)).is_none(),
			"an oversized clip is never kept"
		);
		for id in 200..220 {
			clips.insert(Id(id), vec![0; MAX_CLIP_BYTES]);
		}
		assert!(clips.bytes <= MAX_CACHE_BYTES);
		assert_eq!(
			clips.bytes,
			clips.items.iter().map(|(_, b)| b.len()).sum::<usize>()
		);
	}
}
