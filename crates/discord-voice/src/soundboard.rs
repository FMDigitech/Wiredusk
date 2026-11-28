//! Soundboard clips this account played, mixed into its outgoing voice so every participant
//! hears them whatever client they use. Discord's clients were observed not to play a sound
//! from the effect event alone; that the official client mixes its own sounds the same way
//! is **unverified**. Bounded to four clips of at most six seconds each.
use crate::Frame;
use std::sync::mpsc::Receiver;

/// Mono 48 kHz samples in `-1.0..=1.0`, already scaled by the sound's volume.
pub type Clip = Box<[f32]>;
pub const MAX_CLIP_SAMPLES: usize = 48_000 * 6;
pub const MAX_CLIPS: usize = 4;

#[derive(Default)]
pub(crate) struct Clips {
	playing: Vec<(Clip, usize)>,
}
impl Clips {
	/// Starts the clips that arrived; the oldest gives way when four already sound.
	pub(crate) fn receive(&mut self, incoming: &Receiver<Clip>) {
		for _ in 0..MAX_CLIPS {
			let Ok(clip) = incoming.try_recv() else {
				return;
			};
			if clip.is_empty() {
				continue;
			}
			let clip = if clip.len() > MAX_CLIP_SAMPLES {
				let mut samples = clip.into_vec();
				samples.truncate(MAX_CLIP_SAMPLES);
				samples.into_boxed_slice()
			} else {
				clip
			};
			if self.playing.len() >= MAX_CLIPS {
				self.playing.remove(0);
			}
			self.playing.push((clip, 0));
		}
	}
	/// Drops what is sounding and what is still queued, for a muted gate or a deafened call.
	pub(crate) fn clear(&mut self, incoming: &Receiver<Clip>) {
		self.playing.clear();
		while incoming.try_recv().is_ok() {}
	}
	pub(crate) fn sounding(&self) -> bool {
		!self.playing.is_empty()
	}
	/// Adds the next 20 ms of every sounding clip to the microphone frame, or sends them alone
	/// when the microphone has nothing this tick.
	pub(crate) fn mix(&mut self, frame: Option<Frame>) -> Option<Frame> {
		if self.playing.is_empty() {
			return frame;
		}
		let mut out = frame.unwrap_or([0.0; 960]);
		for (clip, at) in &mut self.playing {
			let end = (*at + out.len()).min(clip.len());
			for (sample, extra) in out.iter_mut().zip(&clip[*at..end]) {
				*sample += if extra.is_finite() { *extra } else { 0.0 };
			}
			*at = end;
		}
		self.playing.retain(|(clip, at)| *at < clip.len());
		Some(out)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn clips_mix_over_speech_end_on_their_own_and_stay_bounded() {
		let (send, receive) = std::sync::mpsc::sync_channel(8);
		let mut clips = Clips::default();
		send.try_send(vec![0.5; 960 + 480].into_boxed_slice())
			.unwrap();
		clips.receive(&receive);
		// Over speech the clip adds; with no microphone frame it is sent alone.
		assert_eq!(clips.mix(Some([0.25; 960])).unwrap()[0], 0.75);
		let tail = clips.mix(None).unwrap();
		assert_eq!((tail[479], tail[480]), (0.5, 0.0));
		assert!(!clips.sounding());
		assert!(clips.mix(None).is_none());
		// Five overlapping clips keep the newest four, each cut to six seconds.
		for _ in 0..5 {
			send.try_send(vec![0.1; MAX_CLIP_SAMPLES + 960].into_boxed_slice())
				.unwrap();
		}
		clips.receive(&receive);
		clips.receive(&receive);
		assert_eq!(clips.playing.len(), MAX_CLIPS);
		assert!(
			clips
				.playing
				.iter()
				.all(|(clip, _)| clip.len() == MAX_CLIP_SAMPLES)
		);
		clips.clear(&receive);
		assert!(!clips.sounding() && receive.try_recv().is_err());
	}
}
