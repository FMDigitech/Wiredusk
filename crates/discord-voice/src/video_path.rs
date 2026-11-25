//! Which codec and which engine carry video, so the interface can say whether a share or a
//! watched stream runs on the GPU. Facts only: the encoder and decoder owners record what they
//! actually built, nothing here chooses a codec.
use std::sync::{
	Mutex,
	atomic::{AtomicU8, Ordering},
};

/// Remote senders remembered at once: the transport's `MAX_SOURCES`.
const MAX_REMEMBERED: usize = 16;

/// Video codecs this client can name. Kept apart from the wire codec so that the offline
/// examples, which compile a few source files on their own, need nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
	H264,
	H265,
	Av1,
}

/// A codec and whether a hardware engine runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoPath {
	codec: Codec,
	hardware: bool,
}

impl VideoPath {
	pub(crate) fn new(codec: Codec, hardware: bool) -> Self {
		Self { codec, hardware }
	}

	pub fn hardware(self) -> bool {
		self.hardware
	}

	/// Short text for a badge, such as `H.264 · hardware`.
	pub fn label(self) -> &'static str {
		match (self.codec, self.hardware) {
			(Codec::H264, true) => "H.264 · hardware",
			(Codec::H264, false) => "H.264 · software",
			(Codec::H265, true) => "H.265 · hardware",
			(Codec::H265, false) => "H.265 · software",
			(Codec::Av1, true) => "AV1 · hardware",
			(Codec::Av1, false) => "AV1 · software",
		}
	}
}

/// 0 for none, otherwise `1 + codec * 2 + hardware`.
static SENDING: AtomicU8 = AtomicU8::new(0);
static RECEIVING: Mutex<Vec<(u64, VideoPath)>> = Mutex::new(Vec::new());

fn codec_index(codec: Codec) -> u8 {
	match codec {
		Codec::H264 => 0,
		Codec::H265 => 1,
		Codec::Av1 => 2,
	}
}

/// Records the engine behind this device's screen share, or clears it when none is live.
/// Screen sharing sends H.264 on every platform.
pub(crate) fn set_sending(hardware: Option<bool>) {
	let value = hardware.map_or(0, |hardware| {
		1 + codec_index(Codec::H264) * 2 + u8::from(hardware)
	});
	SENDING.store(value, Ordering::Relaxed);
}

/// The engine behind this device's live screen share.
pub fn sending() -> Option<VideoPath> {
	match SENDING.load(Ordering::Relaxed) {
		0 => None,
		value => Some(VideoPath::new(
			match (value - 1) / 2 {
				1 => Codec::H265,
				2 => Codec::Av1,
				_ => Codec::H264,
			},
			(value - 1) % 2 == 1,
		)),
	}
}

/// Records the decoder just built for `user`'s video. The oldest entry makes room when full.
pub(crate) fn set_receiving(user: u64, path: VideoPath) {
	let Ok(mut paths) = RECEIVING.lock() else {
		return;
	};
	paths.retain(|(known, _)| *known != user);
	if paths.len() >= MAX_REMEMBERED {
		paths.remove(0);
	}
	paths.push((user, path));
}

/// The engine decoding `user`'s video, once a decoder for them was built.
pub fn receiving(user: u64) -> Option<VideoPath> {
	RECEIVING
		.lock()
		.ok()?
		.iter()
		.find(|(known, _)| *known == user)
		.map(|(_, path)| *path)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn remembers_the_latest_decoder_per_sender_within_the_bound() {
		for user in 0..(MAX_REMEMBERED as u64 + 4) {
			set_receiving(user, VideoPath::new(Codec::H264, false));
		}
		set_receiving(1_000, VideoPath::new(Codec::H265, true));
		set_receiving(1_000, VideoPath::new(Codec::Av1, false));
		assert_eq!(
			receiving(1_000).map(VideoPath::label),
			Some("AV1 · software")
		);
		assert_eq!(receiving(0), None);
		assert!(RECEIVING.lock().unwrap().len() <= MAX_REMEMBERED);
	}
}
