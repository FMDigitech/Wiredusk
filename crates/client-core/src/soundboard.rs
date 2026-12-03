//! Soundboard of the joined call: bounded sound lists, in-flight plays and the
//! effect that tells the desktop which clip to play. No audio ever enters this state.
use crate::{
	Command as ClientCommand, State,
	auth::{AuthState, Failure},
	emoji_frecency::{MAX_FAVORITE_SOUNDS, Ranking},
	voice::Phase,
};
use model::{
	Id,
	permissions::{SPEAK, USE_EXTERNAL_SOUNDS, USE_SOUNDBOARD, VIEW_CHANNEL},
	soundboard::{MAX_BYTES, MAX_SERVER_SOUNDS, MAX_SERVERS, Sound},
};
use std::time::{Duration, Instant};

/// Wait before the default sounds are read again after a failure.
const DEFAULTS_RETRY: Duration = Duration::from_secs(30);
/// Plays sent and not yet answered. A sound can be played again, or another one started, at any
/// moment, so this only bounds memory; the service's own rate limit still answers excess plays.
const MAX_PENDING: usize = 8;

#[derive(Clone, Copy, Debug)]
pub enum Command {
	/// Discord's default sounds (documented REST route).
	Defaults { request: u64 },
	/// Play one sound in the joined call. `source_guild` is `None` for a default sound.
	Send {
		channel: Id,
		sound: Id,
		source_guild: Option<Id>,
		request: u64,
	},
}
/// A sound somebody played in the call this device is in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Effect {
	pub channel: Id,
	pub guild: Option<Id>,
	pub user: Id,
	pub sound: Id,
	pub volume: f32,
}
pub enum Event {
	/// A server's complete list, from the reply to opcode 31 or a bulk update.
	Sounds {
		guild: Id,
		sounds: Vec<Sound>,
	},
	Changed(Sound),
	Deleted {
		guild: Id,
		sound: Id,
	},
	Defaults {
		request: u64,
		result: Result<Vec<Sound>, Failure>,
	},
	Effect(Effect),
	Sent {
		request: u64,
		sound: Id,
		result: Result<(), Failure>,
	},
}
impl Event {
	pub fn bytes(&self) -> usize {
		match self {
			Self::Sounds { sounds, .. } => {
				sounds.capacity() * size_of::<Sound>()
					+ sounds.iter().map(Sound::bytes).sum::<usize>()
			}
			Self::Changed(sound) => sound.bytes(),
			Self::Defaults { result, .. } => result.as_ref().map_or(0, |sounds| {
				sounds.capacity() * size_of::<Sound>()
					+ sounds.iter().map(Sound::bytes).sum::<usize>()
			}),
			_ => 0,
		}
	}
}

#[derive(Default)]
pub struct Soundboard {
	defaults: Vec<Sound>,
	/// `Some(request)` while the default list is being read.
	loading: Option<u64>,
	loaded: bool,
	/// A failed read is not repeated before this.
	retry: Option<Instant>,
	/// Most recently updated server last; at most [`MAX_SERVERS`].
	guilds: Vec<(Id, Vec<Sound>)>,
	pending: Vec<(u64, Id)>,
	status: Option<&'static str>,
	sequence: u64,
	/// The one favorite change being saved, and the list to restore if it fails.
	favorite_saving: Option<u64>,
	favorite_undo: Option<Vec<Id>>,
}
impl Soundboard {
	pub(crate) fn reset(&mut self) {
		*self = Self {
			sequence: self.sequence,
			..Self::default()
		};
	}
	fn bytes(&self) -> usize {
		self.defaults
			.iter()
			.chain(self.guilds.iter().flat_map(|(_, sounds)| sounds))
			.map(Sound::bytes)
			.sum()
	}
	fn replace(&mut self, guild: Id, mut sounds: Vec<Sound>) {
		sounds.truncate(MAX_SERVER_SOUNDS);
		self.guilds.retain(|(id, _)| *id != guild);
		self.guilds.push((guild, sounds));
		while self.guilds.len() > MAX_SERVERS || self.bytes() > MAX_BYTES {
			if self.guilds.len() <= 1 {
				self.guilds.clear();
				break;
			}
			self.guilds.remove(0);
		}
	}
}
impl State {
	/// Discord's default sounds, once read.
	pub fn default_sounds(&self) -> &[Sound] {
		&self.soundboard.defaults
	}
	/// The account's favorite sounds that are loaded here, in the account's saved order. The
	/// list itself is read with the GIF favorites from the unofficial frecency settings.
	pub fn favorite_sounds(&self) -> Vec<&Sound> {
		let board = &self.soundboard;
		self.emoji_frecency
			.ranking
			.favorite_sounds
			.iter()
			.filter_map(|id| {
				board
					.defaults
					.iter()
					.chain(board.guilds.iter().flat_map(|(_, sounds)| sounds))
					.find(|sound| sound.id == *id)
			})
			.collect()
	}
	/// The sounds of `guild`, empty until its list arrives.
	pub fn guild_sounds(&self, guild: Id) -> &[Sound] {
		self.soundboard
			.guilds
			.iter()
			.find(|(id, _)| *id == guild)
			.map_or(&[], |(_, sounds)| sounds)
	}
	pub fn soundboard_loading(&self) -> bool {
		self.soundboard.loading.is_some()
			|| self
				.voice
				.active
				.as_ref()
				.and_then(|call| call.guild)
				.is_some_and(|guild| !self.soundboard.guilds.iter().any(|(id, _)| *id == guild))
	}
	pub fn soundboard_status(&self) -> Option<&'static str> {
		self.soundboard.status
	}
	/// Why the soundboard cannot play right now, or `None` when it can.
	pub fn soundboard_unavailable(&self, channel: Id) -> Option<&'static str> {
		let call = self
			.voice
			.active
			.as_ref()
			.filter(|call| call.channel == channel)?;
		let guild_call = call.guild.is_some();
		if self.demo || self.auth != AuthState::Authenticated || !self.gateway_connected {
			return Some("Soundboard unavailable while disconnected");
		}
		if !matches!(call.phase, Phase::Connected | Phase::Waiting) {
			return Some("Join the call before using the soundboard");
		}
		if call.server_muted || call.server_deafened {
			return Some("You are muted or deafened by the server");
		}
		if call.deafened {
			return Some("Undeafen to use the soundboard");
		}
		// A private call has no permission overwrites; Discord itself decides there.
		if guild_call
			&& self.permission(channel, VIEW_CHANNEL | SPEAK | USE_SOUNDBOARD) != Some(true)
		{
			return Some("You need permission to speak and use the soundboard here");
		}
		None
	}
	/// Nitro (premium type 2) plays any joined server's sounds in any call; the mapping of
	/// this perk to the premium type is unverified.
	pub fn soundboard_nitro(&self) -> bool {
		self.premium_type == 2
	}
	/// Why this one sound cannot play in `channel` although the board itself is usable:
	/// another server's sound needs Nitro and, in a server call, the documented
	/// external-sounds permission. A private call has no permission overwrites.
	pub fn sound_blocked(&self, channel: Id, sound: &Sound) -> Option<&'static str> {
		if !sound.available {
			return Some("This sound needs a higher server boost level");
		}
		let call_guild = self.voice.active.as_ref().and_then(|call| call.guild);
		if sound.guild.is_none() || sound.guild == call_guild {
			return None;
		}
		if !self.soundboard_nitro() {
			return Some("Sounds from other servers need Nitro");
		}
		if call_guild.is_some() && self.permission(channel, USE_EXTERNAL_SOUNDS) != Some(true) {
			return Some("This server does not allow sounds from other servers");
		}
		None
	}
	/// Reads the default sounds once; the popup calls this each time it opens.
	pub fn request_default_sounds(&mut self) -> Option<ClientCommand> {
		if self.soundboard.loaded
			|| self.soundboard.loading.is_some()
			|| self.soundboard.retry.is_some_and(|at| Instant::now() < at)
			|| self.demo
			|| self.auth != AuthState::Authenticated
			|| !self.gateway_connected
		{
			return None;
		}
		self.soundboard.sequence = self.soundboard.sequence.wrapping_add(1);
		let request = self.soundboard.sequence;
		self.soundboard.loading = Some(request);
		Some(ClientCommand::Soundboard(Command::Defaults { request }))
	}
	/// Plays `sound` in `channel`. A sound of another server is refused without the documented
	/// external-sounds permission.
	pub fn send_soundboard_sound(&mut self, channel: Id, sound: &Sound) -> Option<ClientCommand> {
		if let Some(reason) = self.soundboard_unavailable(channel) {
			self.soundboard.status = Some(reason);
			return None;
		}
		self.voice
			.active
			.as_ref()
			.filter(|call| call.channel == channel)?;
		if self.soundboard.pending.len() >= MAX_PENDING
			|| self.sound_blocked(channel, sound).is_some()
		{
			return None;
		}
		self.soundboard.sequence = self.soundboard.sequence.wrapping_add(1);
		let request = self.soundboard.sequence;
		self.soundboard.pending.push((request, sound.id));
		self.soundboard.status = None;
		Some(ClientCommand::Soundboard(Command::Send {
			channel,
			sound: sound.id,
			source_guild: sound.guild,
			request,
		}))
	}
	pub fn is_favorite_sound(&self, sound: Id) -> bool {
		self.emoji_frecency.ranking.favorite_sounds.contains(&sound)
	}
	pub fn sound_favorite_saving(&self) -> bool {
		self.soundboard.favorite_saving.is_some()
	}
	/// Stars or unstars `sound` at once and saves it to the account's frecency settings. One
	/// change at a time, never beside a GIF favorites or emoji save, which write the same
	/// versioned settings; a failed save restores the previous list and is not retried.
	pub fn toggle_sound_favorite(&mut self, sound: &Sound) -> Option<ClientCommand> {
		let online = self.auth == AuthState::Authenticated && self.gateway_connected;
		if !self.demo && !online {
			self.soundboard.status = Some("Favorites can be changed once connected");
			return None;
		}
		if self.sound_favorite_saving()
			|| self.gifs.sync_pending.is_some()
			|| self.emoji_frecency_saving()
		{
			self.soundboard.status = Some("Another setting is saving; try again in a moment");
			return None;
		}
		let favorites = &mut self.emoji_frecency.ranking.favorite_sounds;
		let favorite = !favorites.contains(&sound.id);
		if favorite && favorites.len() >= MAX_FAVORITE_SOUNDS {
			self.soundboard.status = Some("The favorites list is full");
			return None;
		}
		self.soundboard.favorite_undo = Some(favorites.clone());
		if favorite {
			favorites.push(sound.id);
		} else {
			favorites.retain(|id| *id != sound.id);
		}
		self.soundboard.sequence = self.soundboard.sequence.wrapping_add(1);
		let request = self.soundboard.sequence;
		self.soundboard.favorite_saving = Some(request);
		self.soundboard.status = None;
		Some(ClientCommand::SoundFavorite {
			request,
			sound: sound.id,
			favorite,
		})
	}
	/// Call before the host replaces or shuts down its account connection.
	pub fn interrupt_sound_favorite(&mut self) {
		if self.soundboard.favorite_saving.take().is_some()
			&& let Some(undo) = self.soundboard.favorite_undo.take()
		{
			self.emoji_frecency.ranking.favorite_sounds = undo;
		}
	}
	pub(crate) fn apply_sound_favorite(&mut self, request: u64, result: Result<Ranking, Failure>) {
		if self.soundboard.favorite_saving != Some(request) {
			return;
		}
		self.soundboard.favorite_saving = None;
		let undo = self.soundboard.favorite_undo.take();
		match result {
			Ok(ranking) => self.apply_emoji_ranking(ranking),
			Err(failure) => {
				if let Some(undo) = undo {
					self.emoji_frecency.ranking.favorite_sounds = undo;
				}
				self.soundboard.status = Some("The favorite could not be saved");
				if failure.ends_session() && failure != Failure::Capacity {
					self.fail(failure);
				}
			}
		}
	}
	/// Synthetic sound lists for offline fixtures; never read from or sent to Discord.
	pub fn load_demo_soundboard(&mut self, defaults: Vec<Sound>, guild: Id, sounds: Vec<Sound>) {
		self.soundboard.defaults = defaults;
		self.soundboard.loaded = true;
		self.soundboard.replace(guild, sounds);
	}
	pub(crate) fn soundboard_rejected(&mut self, command: Command) {
		match command {
			Command::Defaults { request } => {
				self.apply_soundboard(Event::Defaults {
					request,
					result: Err(Failure::Capacity),
				});
			}
			Command::Send { request, sound, .. } => {
				self.apply_soundboard(Event::Sent {
					request,
					sound,
					result: Err(Failure::Capacity),
				});
			}
		}
	}
	pub(crate) fn apply_soundboard(&mut self, event: Event) {
		if let Err(failure) = self.reconcile_soundboard(event) {
			self.fail(failure);
		}
	}
	/// A `Failure` that ends the session is returned for the caller to apply.
	fn reconcile_soundboard(&mut self, event: Event) -> Result<(), Failure> {
		let active_guild = self.voice.active.as_ref().and_then(|call| call.guild);
		// With Nitro the gateway also asks for every other joined server's list.
		let joined = |guild: Id| self.soundboard_nitro() && self.guild(guild).is_some();
		let admit = match &event {
			Event::Sounds { guild, .. } => joined(*guild),
			_ => false,
		};
		let board = &mut self.soundboard;
		match event {
			Event::Sounds { guild, sounds } => {
				if Some(guild) == active_guild
					|| admit
					|| board.guilds.iter().any(|(id, _)| *id == guild)
				{
					board.replace(guild, sounds);
				}
			}
			Event::Changed(sound) => {
				if let Some(guild) = sound.guild
					&& let Some(index) = board.guilds.iter().position(|(id, _)| *id == guild)
				{
					let mut sounds = std::mem::take(&mut board.guilds[index].1);
					match sounds.iter().position(|old| old.id == sound.id) {
						Some(position) => sounds[position] = sound,
						None => sounds.push(sound),
					}
					board.replace(guild, sounds);
				}
			}
			Event::Deleted { guild, sound } => {
				if let Some((_, sounds)) = board.guilds.iter_mut().find(|(id, _)| *id == guild) {
					sounds.retain(|old| old.id != sound);
				}
			}
			Event::Defaults { request, result } => {
				if board.loading != Some(request) {
					return Ok(());
				}
				board.loading = None;
				match result {
					Ok(sounds) => {
						board.defaults = sounds;
						board.loaded = true;
						board.status = None;
					}
					Err(failure) if failure.ends_session() && failure != Failure::Capacity => {
						return Err(failure);
					}
					Err(_) => {
						board.retry = Some(Instant::now() + DEFAULTS_RETRY);
						board.status = Some("Default sounds could not be loaded");
					}
				}
			}
			Event::Effect(_) => {}
			Event::Sent {
				request, result, ..
			} => {
				let Some(index) = board
					.pending
					.iter()
					.position(|(pending, _)| *pending == request)
				else {
					return Ok(());
				};
				board.pending.remove(index);
				if let Err(failure) = result {
					if failure.ends_session() && failure != Failure::Capacity {
						return Err(failure);
					}
					board.status = Some(match failure {
						Failure::Forbidden => {
							"Discord refused the sound; check the call permissions"
						}
						Failure::RateLimited => "Soundboard is cooling down; try again shortly",
						_ => "The sound was not played",
					});
				}
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::voice::{Call, Phase};

	fn sound(id: u64, guild: Option<u64>) -> Sound {
		Sound::new(
			Id(id),
			format!("sound {id}"),
			None,
			(None, None),
			guild.map(Id),
			None,
		)
		.unwrap()
	}
	fn call(state: &mut State, guild: u64) {
		state.voice.active = Some(Call {
			channel: Id(30),
			guild: Some(Id(guild)),
			connected_at: None,
			channel_started_at: None,
			server_muted: false,
			server_deafened: false,
			request: 1,
			phase: Phase::Connected,
			muted: false,
			deafened: false,
			participants: Vec::new(),
			camera: false,
			watching: Default::default(),
			error: None,
			reconnecting: None,
		});
	}

	#[test]
	fn lists_are_bounded_by_servers_and_bytes_and_reconciled_in_place() {
		let mut state = State::default();
		call(&mut state, 1);
		// Unrequested servers are ignored; the call's server is admitted.
		state.apply_soundboard(Event::Sounds {
			guild: Id(9),
			sounds: vec![sound(1, Some(9))],
		});
		assert!(state.guild_sounds(Id(9)).is_empty());
		let many: Vec<_> = (1..=200).map(|id| sound(id, Some(1))).collect();
		state.apply_soundboard(Event::Sounds {
			guild: Id(1),
			sounds: many,
		});
		assert_eq!(state.guild_sounds(Id(1)).len(), MAX_SERVER_SOUNDS);
		state.apply_soundboard(Event::Changed(sound(500, Some(1))));
		let mut renamed = sound(2, Some(1));
		renamed.name = "renamed".into();
		state.apply_soundboard(Event::Changed(renamed));
		state.apply_soundboard(Event::Deleted {
			guild: Id(1),
			sound: Id(3),
		});
		let sounds = state.guild_sounds(Id(1));
		assert_eq!(
			sounds.iter().find(|s| s.id == Id(2)).unwrap().name,
			"renamed"
		);
		assert!(sounds.iter().all(|s| s.id != Id(3)));
		assert!(sounds.len() <= MAX_SERVER_SOUNDS + 1);
		// Loaded servers are evicted oldest first.
		for guild in 2..=MAX_SERVERS as u64 + 2 {
			call(&mut state, guild);
			state.apply_soundboard(Event::Sounds {
				guild: Id(guild),
				sounds: vec![sound(1, Some(guild))],
			});
		}
		assert!(state.soundboard.guilds.len() <= MAX_SERVERS);
		assert!(state.guild_sounds(Id(1)).is_empty());
		assert!(state.soundboard.bytes() <= MAX_BYTES);
	}

	#[test]
	fn favorites_follow_the_saved_order_and_skip_sounds_not_loaded() {
		let mut state = State::default();
		state.load_demo_soundboard(vec![sound(1, None)], Id(10), vec![sound(2, Some(10))]);
		state.emoji_frecency.ranking.favorite_sounds = vec![Id(2), Id(99), Id(1)];
		let ids: Vec<_> = state.favorite_sounds().iter().map(|s| s.id).collect();
		assert_eq!(ids, [Id(2), Id(1)]);
	}

	#[test]
	fn a_star_shows_at_once_waits_for_other_saves_and_a_failure_restores_it() {
		let mut state = State {
			auth: AuthState::Authenticated,
			gateway_connected: true,
			..State::default()
		};
		state.emoji_frecency.ranking.favorite_sounds = vec![Id(1)];
		// The GIF favorites write the same versioned settings, so the star waits for them.
		state.gifs.sync_pending = Some(1);
		assert!(state.toggle_sound_favorite(&sound(2, None)).is_none());
		assert!(state.soundboard_status().is_some());
		state.gifs.sync_pending = None;
		let Some(ClientCommand::SoundFavorite {
			request,
			sound: Id(2),
			favorite: true,
		}) = state.toggle_sound_favorite(&sound(2, None))
		else {
			panic!("star saved");
		};
		assert!(state.is_favorite_sound(Id(2)));
		assert!(state.toggle_sound_favorite(&sound(1, None)).is_none());
		assert!(state.request_gif_favorites().is_none());
		state.apply_sound_favorite(request, Err(Failure::RateLimited));
		assert_eq!(state.emoji_frecency.ranking.favorite_sounds, [Id(1)]);
		assert!(state.soundboard_status().is_some());
		// A confirmed save takes the account's list as saved.
		let Some(ClientCommand::SoundFavorite { request, .. }) =
			state.toggle_sound_favorite(&sound(1, None))
		else {
			panic!("unstar saved");
		};
		assert!(!state.is_favorite_sound(Id(1)));
		state.apply_sound_favorite(
			request,
			Ok(Ranking {
				favorite_sounds: vec![Id(5)],
				..Ranking::default()
			}),
		);
		assert_eq!(state.emoji_frecency.ranking.favorite_sounds, [Id(5)]);
		assert!(!state.sound_favorite_saving());
	}

	fn joined(bits: u128) -> State {
		use model::permissions as p;
		let mut state = State {
			auth: AuthState::Authenticated,
			gateway_connected: true,
			user: Some(model::User {
				primary_guild: None,
				cosmetics: None,
				id: Id(1),
				name: "Owner".into(),
				username: None,
				avatar: None,
				webhook: false,
				kind: Default::default(),
				discriminator: 0,
			}),
			guilds: vec![model::Guild {
				banner: None,
				default_message_notifications: None,
				stickers: None,
				id: Id(10),
				name: "Synthetic".into(),
				icon: None,
				emojis: None,
			}],
			channels: vec![model::Channel {
				bitrate: None,
				user_limit: None,
				slowmode: 0,
				id: Id(21),
				guild: Some(Id(10)),
				kind: 2,
				name: "Room".into(),
				last_message: None,
				parent_id: None,
				position: 0,
				recipients: vec![],
				icon: None,
				member_list_id: None,
				tags: None,
				message_count: None,
			}],
			..State::default()
		};
		state
			.permissions
			.replace(p::Snapshot {
				guilds: vec![p::Guild {
					id: Id(10),
					owner: Some(Id(99)),
					roles: Some(vec![p::Role {
						id: Id(10),
						bits,
						name: String::new(),
						color: 0,
						secondary_color: None,
						tertiary_color: None,
						position: 0,
						hoist: false,
						managed: false,
					}]),
					member: Some(p::Member {
						roles: vec![],
						timeout_until: None,
					}),
				}],
				channels: vec![p::Channel {
					id: Id(21),
					guild: Id(10),
					overwrites: Some(vec![]),
				}],
			})
			.unwrap();
		assert!(state.start_call(Id(21), false).is_some());
		state.voice.active.as_mut().unwrap().phase = Phase::Connected;
		state
	}

	#[test]
	fn a_play_needs_permission_and_a_clear_voice_state_and_sounds_can_overlap() {
		use model::permissions as p;
		let base = p::VIEW_CHANNEL | p::CONNECT | p::SPEAK;
		let quack = sound(10, Some(10));
		let mut state = joined(base);
		assert!(state.send_soundboard_sound(Id(21), &quack).is_none());
		assert!(state.soundboard_status().is_some());

		let mut state = joined(base | p::USE_SOUNDBOARD);
		let Some(crate::Command::Soundboard(Command::Send {
			request,
			source_guild,
			..
		})) = state.send_soundboard_sound(Id(21), &quack)
		else {
			panic!("an allowed sound is sent");
		};
		assert_eq!(source_guild, Some(Id(10)));
		// Another sound, and the same one again, start while the first is still in flight.
		assert!(
			state
				.send_soundboard_sound(Id(21), &sound(11, Some(10)))
				.is_some()
		);
		assert!(state.send_soundboard_sound(Id(21), &quack).is_some());
		state.apply_soundboard(Event::Sent {
			request,
			sound: Id(10),
			result: Ok(()),
		});
		assert!(state.send_soundboard_sound(Id(21), &quack).is_some());

		// Plays waiting on the service stay bounded; an answer frees a slot.
		let mut state = joined(base | p::USE_SOUNDBOARD);
		let mut requests = Vec::new();
		while let Some(crate::Command::Soundboard(Command::Send { request, .. })) =
			state.send_soundboard_sound(Id(21), &quack)
		{
			requests.push(request);
			assert!(
				requests.len() <= MAX_PENDING,
				"the in-flight list is bounded"
			);
		}
		assert_eq!(requests.len(), MAX_PENDING);
		state.apply_soundboard(Event::Sent {
			request: requests[3],
			sound: Id(10),
			result: Err(Failure::Forbidden),
		});
		assert!(state.soundboard_status().is_some());
		assert!(state.send_soundboard_sound(Id(21), &quack).is_some());

		// Another server's sound needs its own permission bit.
		let mut state = joined(base | p::USE_SOUNDBOARD);
		assert!(
			state
				.send_soundboard_sound(Id(21), &sound(12, Some(77)))
				.is_none()
		);
		assert!(
			state
				.send_soundboard_sound(Id(21), &sound(1, None))
				.is_some()
		);

		// Server mute and deafen disable the board without touching permissions.
		let mut state = joined(base | p::USE_SOUNDBOARD);
		state.voice.active.as_mut().unwrap().server_muted = true;
		assert!(state.soundboard_unavailable(Id(21)).is_some());
		assert!(state.send_soundboard_sound(Id(21), &quack).is_none());

		// A private call skips server permissions: default sounds play, server ones do not.
		let mut state = joined(base);
		let call = state.voice.active.as_mut().unwrap();
		call.channel = Id(40);
		call.guild = None;
		assert_eq!(state.soundboard_unavailable(Id(40)), None);
		assert!(
			state
				.send_soundboard_sound(Id(40), &sound(1, None))
				.is_some()
		);
		assert!(state.send_soundboard_sound(Id(40), &quack).is_none());
		state.voice.active.as_mut().unwrap().deafened = true;
		assert!(
			state
				.send_soundboard_sound(Id(40), &sound(1, None))
				.is_none()
		);

		// Nitro plays another joined server's sound in a private call and admits its list;
		// a server call still needs the external-sounds bit.
		let mut state = joined(base);
		let call = state.voice.active.as_mut().unwrap();
		call.channel = Id(40);
		call.guild = None;
		state.apply_soundboard(Event::Sounds {
			guild: Id(10),
			sounds: vec![quack.clone()],
		});
		assert!(state.guild_sounds(Id(10)).is_empty());
		assert!(state.sound_blocked(Id(40), &quack).is_some());
		state.premium_type = 2;
		assert_eq!(state.sound_blocked(Id(40), &quack), None);
		assert!(state.send_soundboard_sound(Id(40), &quack).is_some());
		state.apply_soundboard(Event::Sounds {
			guild: Id(10),
			sounds: vec![quack.clone()],
		});
		state.apply_soundboard(Event::Sounds {
			guild: Id(77),
			sounds: vec![sound(13, Some(77))],
		});
		assert_eq!(state.guild_sounds(Id(10)).len(), 1);
		assert!(state.guild_sounds(Id(77)).is_empty(), "only joined servers");
		let mut state = joined(base | p::USE_SOUNDBOARD);
		state.premium_type = 2;
		assert!(state.sound_blocked(Id(21), &sound(12, Some(77))).is_some());
		let mut state = joined(base | p::USE_SOUNDBOARD | p::USE_EXTERNAL_SOUNDS);
		state.premium_type = 2;
		assert!(
			state
				.send_soundboard_sound(Id(21), &sound(12, Some(77)))
				.is_some()
		);
	}
}
