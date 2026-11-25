//! Soundboard wire shapes. Every claim is labelled in docs/discord-compatibility.md; the
//! dispatch names and fields below are documented for bots and unverified for user sessions.
use model::{
	Id,
	soundboard::{MAX_DEFAULT_SOUNDS, MAX_SERVER_SOUNDS, Sound},
};
use serde::{
	Deserialize, Deserializer,
	de::{self, SeqAccess, Visitor},
};
use std::fmt;

/// A snowflake that Discord sends as a string, and a default sound as a bare integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoundId(pub Id);
impl<'de> Deserialize<'de> for SoundId {
	fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		struct Ids;
		impl Visitor<'_> for Ids {
			type Value = SoundId;
			fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				f.write_str("a sound ID string or integer")
			}
			fn visit_str<E: de::Error>(self, value: &str) -> Result<SoundId, E> {
				value.parse().map(SoundId).map_err(E::custom)
			}
			fn visit_u64<E: de::Error>(self, value: u64) -> Result<SoundId, E> {
				Ok(SoundId(Id(value)))
			}
		}
		d.deserialize_any(Ids)
	}
}

/// One sound as the service describes it; `user` and other fields are not retained.
#[derive(Deserialize)]
pub struct SoundDto {
	pub sound_id: SoundId,
	pub name: String,
	#[serde(default)]
	pub volume: Option<f64>,
	#[serde(default)]
	pub emoji_id: Option<Id>,
	#[serde(default)]
	pub emoji_name: Option<String>,
	#[serde(default)]
	pub guild_id: Option<Id>,
	#[serde(default)]
	pub available: Option<bool>,
}
impl SoundDto {
	/// `None` when a field is out of bounds. `guild` fills a list whose items omit their server.
	pub fn into_sound(self, guild: Option<Id>) -> Option<Sound> {
		Sound::new(
			self.sound_id.0,
			self.name,
			self.volume,
			(self.emoji_id, self.emoji_name),
			self.guild_id.or(guild),
			self.available,
		)
	}
}

/// A bounded list that drops one invalid sound and rejects an oversized or non-list payload.
pub struct SoundList<const MAX: usize>(Vec<SoundDto>);
impl<'de, const MAX: usize> Deserialize<'de> for SoundList<MAX> {
	fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		struct List<const MAX: usize>;
		impl<'de, const MAX: usize> Visitor<'de> for List<MAX> {
			type Value = SoundList<MAX>;
			fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				f.write_str("a bounded sound list")
			}
			fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
				let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX));
				while let Some(item) = seq.next_element::<SoundDto>()? {
					if items.len() == MAX {
						return Err(de::Error::custom("Soundboard list exceeds capacity"));
					}
					items.push(item);
				}
				Ok(SoundList(items))
			}
		}
		d.deserialize_seq(List::<MAX>)
	}
}
impl<const MAX: usize> SoundList<MAX> {
	pub fn into_sounds(self, guild: Option<Id>) -> Vec<Sound> {
		let mut seen = std::collections::BTreeSet::new();
		self.0
			.into_iter()
			.filter_map(|sound| sound.into_sound(guild))
			.filter(|sound| seen.insert(sound.id))
			.collect()
	}
}

/// `SOUNDBOARD_SOUNDS` (reply to opcode 31) and `GUILD_SOUNDBOARD_SOUNDS_UPDATE`.
#[derive(Deserialize)]
pub struct GuildSounds {
	pub guild_id: Id,
	pub soundboard_sounds: SoundList<{ MAX_SERVER_SOUNDS }>,
}
/// `GUILD_SOUNDBOARD_SOUND_DELETE`.
#[derive(Deserialize)]
pub struct SoundDeleted {
	pub sound_id: SoundId,
	pub guild_id: Id,
}
/// The REST list of Discord's default sounds.
pub fn default_sounds(bytes: &[u8]) -> Option<Vec<Sound>> {
	crate::decode::<SoundList<{ MAX_DEFAULT_SOUNDS }>>(bytes)
		.ok()
		.map(|list| list.into_sounds(None))
}

/// `VOICE_CHANNEL_EFFECT_SEND`: an emoji reaction or a soundboard sound in a voice channel.
#[derive(Deserialize)]
pub struct VoiceChannelEffect {
	pub channel_id: Id,
	#[serde(default)]
	pub guild_id: Option<Id>,
	pub user_id: Id,
	#[serde(default)]
	pub sound_id: Option<SoundId>,
	#[serde(default)]
	pub sound_volume: Option<f64>,
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::decode;
	use serde_json::json;

	fn bytes(value: serde_json::Value) -> Vec<u8> {
		serde_json::to_vec(&value).unwrap()
	}

	#[test]
	fn guild_sounds_keep_valid_entries_and_clamp_the_documented_fields() {
		let update: GuildSounds = decode(&bytes(json!({
			"guild_id": "2",
			"soundboard_sounds": [
				{"sound_id":"10","name":"quack","volume":1.5,"emoji_name":"🦆","emoji_id":null,"guild_id":"2","available":true,"user":{"id":"9"}},
				{"sound_id":"11","name":"boom","volume":null,"emoji_id":"7","available":false},
				{"sound_id":"10","name":"duplicate"},
				{"sound_id":"12","name":""},
				{"sound_id":"13","name":"x".repeat(33)},
				{"sound_id":"14","name":"bell\u{7}"}
			]
		})))
		.unwrap();
		let sounds = update.soundboard_sounds.into_sounds(Some(Id(2)));
		assert_eq!(sounds.iter().map(|s| s.id.0).collect::<Vec<_>>(), [10, 11]);
		assert_eq!(sounds[0].volume, 1.0);
		assert_eq!(sounds[0].guild, Some(Id(2)));
		assert!(!sounds[1].available);
		assert_eq!(sounds[1].volume, 1.0);
	}

	#[test]
	fn oversized_or_malformed_soundboard_payloads_are_rejected() {
		let many: Vec<_> = (1..=MAX_SERVER_SOUNDS as u64 + 1)
			.map(|id| json!({"sound_id": id.to_string(), "name": "ok"}))
			.collect();
		for payload in [
			json!({"guild_id":"2","soundboard_sounds":many}),
			json!({"guild_id":"2","soundboard_sounds":{"sound_id":"1"}}),
			json!({"guild_id":"2","soundboard_sounds":[{"sound_id":[],"name":"bad"}]}),
			json!({"guild_id":"2","soundboard_sounds":[7]}),
			json!({"soundboard_sounds":[]}),
		] {
			assert!(decode::<GuildSounds>(&bytes(payload)).is_err());
		}
		assert!(decode::<SoundDeleted>(&bytes(json!({"guild_id":"2"}))).is_err());
		assert!(default_sounds(b"{}").is_none());
	}

	#[test]
	fn default_sounds_accept_integer_ids_and_bound_the_catalogue() {
		let sounds = default_sounds(&bytes(json!([
			{"sound_id":1,"name":"quack","volume":0.5,"emoji_name":"🦆"},
			{"sound_id":"2","name":"airhorn"}
		])))
		.unwrap();
		assert_eq!(sounds.len(), 2);
		assert!(sounds.iter().all(|s| s.guild.is_none()));
		let many: Vec<_> = (1..=MAX_DEFAULT_SOUNDS as u64 + 1)
			.map(|id| json!({"sound_id": id, "name": "ok"}))
			.collect();
		assert!(default_sounds(&bytes(json!(many))).is_none());
	}

	#[test]
	fn voice_effects_name_a_sound_only_when_one_was_played() {
		let effect: VoiceChannelEffect = decode(&bytes(json!({
			"channel_id":"3","guild_id":"2","user_id":"4","sound_id":"1","sound_volume":0.25
		})))
		.unwrap();
		assert_eq!(effect.sound_id, Some(SoundId(Id(1))));
		let emoji: VoiceChannelEffect = decode(&bytes(json!({
			"channel_id":"3","guild_id":"2","user_id":"4","emoji":{"name":"🔥"},"animation_type":0
		})))
		.unwrap();
		assert!(emoji.sound_id.is_none());
		assert!(
			decode::<VoiceChannelEffect>(&bytes(json!({"channel_id":"3","sound_id":-1}))).is_err()
		);
	}
}
