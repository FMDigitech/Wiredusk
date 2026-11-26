//! Soundboard clips of a voice call: validated, bounded display metadata only.
//! The audio itself is never part of application state.
use crate::Id;

/// Discord names a sound with 2 to 32 characters (documented).
pub const MAX_NAME: usize = 32;
/// A unicode emoji is a few scalar values; anything longer is not an emoji.
pub const MAX_EMOJI: usize = 32;
/// Sounds kept for one server. Discord's documented ceiling is 48 slots, so this leaves room
/// for a larger future limit while still bounding a hostile or broken payload.
pub const MAX_SERVER_SOUNDS: usize = 96;
/// Default sounds Discord ships; documented as 8 at the time of writing.
pub const MAX_DEFAULT_SOUNDS: usize = 32;
/// Servers whose sounds stay in memory at once. With Nitro every joined server's sounds are
/// offered in a call; Discord's own server limit is 100 (200 with Nitro), so the rest are
/// simply not listed. About 1.5 MiB in the worst case, far less for real lists.
pub const MAX_SERVERS: usize = 100;
/// Per-sound memory estimate used for the byte bound.
pub const MAX_SOUND_BYTES: usize = size_of::<Sound>() + MAX_NAME + MAX_EMOJI;
/// All retained sounds together.
pub const MAX_BYTES: usize =
	(MAX_SERVERS * MAX_SERVER_SOUNDS + MAX_DEFAULT_SOUNDS) * MAX_SOUND_BYTES;

#[derive(Clone, Debug, PartialEq)]
pub enum Emoji {
	Unicode(String),
	/// A server emoji; only its ID is documented on a sound, so it has no text form here.
	Custom(Id),
}
#[derive(Clone, Debug, PartialEq)]
pub struct Sound {
	pub id: Id,
	pub name: String,
	/// Playback gain from 0.0 to 1.0 (documented range).
	pub volume: f32,
	pub emoji: Option<Emoji>,
	/// Owning server; `None` for Discord's default sounds.
	pub guild: Option<Id>,
	/// `false` when the server lost the boost level that unlocked this slot.
	pub available: bool,
}
impl Sound {
	/// Builds a sound from wire fields, or `None` when a field is out of bounds.
	pub fn new(
		id: Id,
		name: String,
		volume: Option<f64>,
		emoji: (Option<Id>, Option<String>),
		guild: Option<Id>,
		available: Option<bool>,
	) -> Option<Self> {
		let chars = name.chars().count();
		if id.0 == 0
			|| !(1..=MAX_NAME).contains(&chars)
			|| name.chars().any(char::is_control)
			|| emoji.1.as_ref().is_some_and(|e| e.len() > MAX_EMOJI)
		{
			return None;
		}
		let volume = volume.unwrap_or(1.0);
		if !volume.is_finite() {
			return None;
		}
		let emoji = match emoji {
			(Some(id), _) if id.0 != 0 => Some(Emoji::Custom(id)),
			(_, Some(text)) if !text.is_empty() && !text.chars().any(char::is_control) => {
				Some(Emoji::Unicode(text))
			}
			_ => None,
		};
		Some(Self {
			id,
			name,
			volume: volume.clamp(0.0, 1.0) as f32,
			emoji,
			guild,
			available: available.unwrap_or(true),
		})
	}
	pub fn bytes(&self) -> usize {
		size_of::<Self>()
			+ self.name.capacity()
			+ match &self.emoji {
				Some(Emoji::Unicode(text)) => text.capacity(),
				_ => 0,
			}
	}
}
