// Opt-in fixed-size aggregates. No strings or media enter the reporter queue.
use std::{
	io::Write,
	sync::{
		OnceLock,
		atomic::{AtomicU64, Ordering},
		mpsc,
	},
	time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Scope {
	Audio,
	Transport,
	StreamSend,
	StreamReceive,
	#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
	ScreenAudio,
	/// Linux screen capture: `receive` counts pictures taken from the pipeline, `encode`
	/// times the software encoder, `drops` counts pictures left in the pipeline while the
	/// transport was behind, and `stalls` counts passes where the pipeline had none.
	#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
	ScreenVideo,
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
	EchoRender,
	EchoCapture,
	Noise,
	Encode,
	Mix,
	Receive,
	VideoSend,
	VideoReceive,
	#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
	CaptureRead,
	#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
	CaptureQueue,
	#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
	CaptureRestart,
}

/// Per-cause remote video counters. Every silent drop in the receive path has a slot, so a
/// frozen viewer can be diagnosed from one report line without any media leaving the process.
#[derive(Clone, Copy)]
pub(crate) enum Video {
	/// Video RTP packets (payload 101) accepted by the transport cipher.
	Packets,
	/// Retransmission packets (payload 102) received before SSRC/sequence restoration.
	Rtx,
	/// Packets that failed the transport AEAD.
	OpenFailed,
	/// Video packets received while the DAVE session was not ready.
	NotReady,
	/// Packets on an SSRC no sender announced.
	UnknownSsrc,
	/// Pictures discarded by the depacketizer: sequence gaps or a missing marker.
	Incomplete,
	/// Intact encrypted access units.
	Complete,
	/// Access units that failed DAVE decryption.
	DecryptFailed,
	/// Predictions rejected while waiting for a keyframe.
	Gated,
	/// Frames dropped because the decoder queue was full.
	QueueFull,
	/// Keyframes handed to the decoder.
	Keyframes,
	/// Keyframes without inline SPS and PPS; a rebuilt decoder cannot use them.
	KeyframesWithoutParams,
	/// Picture Loss Indications sent.
	PliSent,
	/// Ticks spent waiting for at least one sender's keyframe.
	AwaitingTicks,
	/// Decoder failures reported by the decoder thread.
	DecoderErrors,
	/// Decoded pictures delivered to the sink.
	Pictures,
	/// Longest gap in milliseconds between delivered pictures (maximum, not a sum).
	PictureGapMs,
	/// Ticks where video stalled: sources announced but no recent picture.
	StallTicks,
	/// Longest wait in the decoder queue, in milliseconds.
	DecodeQueueMs,
	/// Queued frames discarded after exceeding the latency budget.
	StaleFrames,
	/// Compressed video bytes in complete, decrypted pictures, before decoder admission.
	EncodedBytes,
	/// Authenticated reception reports sent by this watched-stream transport.
	ReceiverReportsSent,
	/// Generic NACK datagrams sent to request missing video packets.
	NacksSent,
	/// Observed sequence holes filled before their repair deadline.
	RepairedPackets,
	/// Watched pictures enqueued after their RTP-clock playback deadline.
	PlayoutLate,
	/// Playback clock anchors cleared after discontinuity/security/pressure.
	PlayoutResets,
	/// Pictures discarded from the bounded watched-playback queue.
	PlayoutDrops,
	/// Maximum watched-playback queue depth during this report.
	PlayoutDepth,
	/// Authenticated empty video RTP payloads handled as padding/keepalives.
	PaddingPackets,
	/// Accepted watched-audio sender clock reports.
	AvAudioReports,
	/// Accepted watched-video sender clock reports.
	AvVideoReports,
	/// Video deadlines related to an audio sender clock.
	AvVideoSynced,
	/// Maximum pre-correction video scheduling offset, not physical output latency.
	AvOffsetMs,
	/// Maximum device/bridge delay estimate, separately from sender-clock correction.
	AvDeviceOffsetMs,
	PlayoutRewinds,
	PlayoutSourceChanges,
	PlayoutExpired,
	PlayoutPressure,
	PlayoutAhead,
	AvTimelineRebases,
	/// Decrypted access units by negotiated codec, not decoder output counts.
	H264Frames,
	H265Frames,
	H264Packets,
	H265Packets,
	PayloadRejected,
	CodecSwitches,
	SessionH264,
	SessionH265,
	/// Sequence holes abandoned after the adaptive repair deadline.
	RepairExpired,
	/// Known expired holes filled later; each hole is counted at most once.
	RepairLate,
	/// Maximum first-NACK-to-hole-fill interval; not a proven network RTT.
	RepairResponseMs,
	/// Maximum current per-source repair allowance, in milliseconds.
	RepairBudgetMs,
	Av1Frames,
	Av1Packets,
	SessionAv1,
	RtpBytes,
	ProbePackets,
	ProbeBytes,
	TwccReceived,
	TwccSent,
	TwccReported,
	TwccMissing,
	TwccDiscarded,
	/// Outgoing camera datagrams the socket refused; each restarts the camera from a keyframe.
	CameraSendDrops,
}
const VIDEO_SLOTS: usize = Video::CameraSendDrops as usize + 1;

/// Opt-in only; media callbacks do no additional atomic work when diagnostics are off.
pub(crate) fn enabled() -> bool {
	static ENABLED: OnceLock<bool> = OnceLock::new();
	*ENABLED.get_or_init(|| std::env::var_os("SEREIN_VOICE_DIAGNOSTICS").is_some_and(|v| v == "1"))
}

/// Dimensions of delivered pictures only. The packed key sorts by pixel count and retains
/// both dimensions; live pictures have already passed the shared UHD bound.
#[derive(Clone, Copy, Default)]
struct VideoSizes {
	last: u64,
	min: u64,
	max: u64,
	changes: u64,
}

impl VideoSizes {
	fn dimensions(key: u64) -> (u64, u64) {
		((key >> 12) & 4095, key & 4095)
	}
	fn merge(&mut self, next: Self) {
		if next.last != 0 {
			self.last = next.last;
		}
		if next.min != 0 {
			self.min = if self.min == 0 {
				next.min
			} else {
				self.min.min(next.min)
			};
		}
		self.max = self.max.max(next.max);
		self.changes = self.changes.saturating_add(next.changes);
	}
}

/// Fixed-size decoder-callback counters, drained by its transport without a blocking lock.
pub(crate) struct VideoSizeCounters {
	enabled: bool,
	last: AtomicU64,
	min: AtomicU64,
	max: AtomicU64,
	changes: AtomicU64,
}

impl Default for VideoSizeCounters {
	fn default() -> Self {
		Self {
			enabled: enabled(),
			last: AtomicU64::new(0),
			min: AtomicU64::new(0),
			max: AtomicU64::new(0),
			changes: AtomicU64::new(0),
		}
	}
}

impl VideoSizeCounters {
	pub fn record(&self, width: u32, height: u32) {
		if !self.enabled {
			return;
		}
		debug_assert!(width > 0 && height > 0 && width <= 3840 && height <= 3840);
		let key = ((u64::from(width) * u64::from(height)) << 24)
			| (u64::from(width) << 12)
			| u64::from(height);
		let previous = self.last.swap(key, Ordering::Relaxed);
		if previous != 0 && previous != key {
			self.changes.fetch_add(1, Ordering::Relaxed);
		}
		let _ = self
			.min
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |min| {
				Some(if min == 0 { key } else { min.min(key) })
			});
		self.max.fetch_max(key, Ordering::Relaxed);
	}

	fn take(&self) -> VideoSizes {
		VideoSizes {
			last: self.last.load(Ordering::Relaxed),
			min: self.min.swap(0, Ordering::Relaxed),
			max: self.max.swap(0, Ordering::Relaxed),
			changes: self.changes.swap(0, Ordering::Relaxed),
		}
	}
}

/// Voice signaling messages, so a handshake that never completes names its own missing step.
/// Opcodes only; no signaling contents are recorded.
#[derive(Clone, Copy)]
pub(crate) enum Signal {
	/// Text events received.
	Text,
	/// Binary DAVE events received.
	Binary,
	/// Text opcodes with no dedicated slot.
	Other,
	/// Ready (2): our SSRCs and the UDP endpoint.
	Ready,
	/// Session description (4): the transport key.
	Session,
	/// Clients connect (11): the DAVE participant list.
	Clients,
	/// Video (12): a sender announced its SSRCs.
	Sender,
	/// Prepare transition (21).
	PrepareTransition,
	/// Execute transition (22): the only message that makes DAVE ready.
	ExecuteTransition,
	/// Prepare epoch (24).
	PrepareEpoch,
	/// External sender (binary 25).
	ExternalSender,
	/// Proposals (binary 27).
	Proposals,
	/// Commit or welcome (binary 29 and 30).
	Commit,
	/// MLS key packages sent.
	KeyPackageSent,
	/// Transition ready (23) sent.
	TransitionReadySent,
	/// Our SSRC announcement (12) sent.
	SubscribeSent,
	/// Video sink wants (15) sent.
	SinkWantsSent,
}
const SIGNAL_SLOTS: usize = 17;

/// Screen-share sender counters, written by the encoder worker and its stream transport and
/// drained into each `StreamSend` report. One share runs at a time, so they are process-wide.
/// Counts and sizes only; no pixels, payloads or identifiers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Share {
	/// Pictures delivered by screen capture.
	Captured,
	/// Pictures captured before the stream was secure, kept only for the local preview.
	NotReady,
	/// Pictures skipped to hold the selected frame rate. Windows paces at the capture callback.
	#[cfg_attr(target_os = "windows", allow(dead_code))]
	Paced,
	/// Pictures skipped because the transport still held three encoded frames.
	TransportBusy,
	/// Pictures handed to the encoder.
	Encoded,
	/// Encoder calls that returned no picture: none finished yet (the encoder is pipelined),
	/// or one dropped to hold its rate.
	EncoderDropped,
	/// Pictures the encoder finished, however they were collected.
	Delivered,
	/// Keyframes produced, and keyframes requested from the encoder.
	Keyframes,
	KeyframeRequests,
	/// Encoded bytes produced.
	EncodedBytes,
	/// Encoded frames the full transport queue refused.
	ChannelFull,
	/// Largest encoded picture in bytes, slowest encode in microseconds, and the longest gap
	/// between captured pictures in milliseconds.
	FrameBytesMax,
	EncodeUsMax,
	CaptureGapMsMax,
	/// Slowest capture callback in microseconds: locking and copying one captured picture.
	/// Only the macOS capture reports it.
	#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
	CaptureCopyUsMax,
	/// Encoded frames packetized and queued for sending.
	Queued,
	/// Frames dropped while waiting for a keyframe, or while the stream was not secure.
	AwaitingKeyframe,
	Insecure,
	/// Video datagrams and bytes sent on the wire, retransmissions included in neither.
	RtpPackets,
	RtpBytes,
	/// Retransmitted datagrams.
	RtxPackets,
	/// Authenticated feedback reports, packets they asked to resend, and keyframe requests.
	Feedback,
	Nacked,
	PliReceived,
	/// Send queues abandoned after 500 ms without progress.
	Stale,
	/// Worst reported loss fraction (/256) and slowest frame drain in milliseconds.
	LossMax,
	DrainMsMax,
	/// Lowest server bandwidth estimate (REMB) in kbit/s; 0 when none arrived.
	RembMinKbps,
	/// Current values, kept between reports: the encoder's target, the transport's rate,
	/// and the encoded picture size and frame rate.
	TargetKbps,
	RateKbps,
	Width,
	Height,
	Fps,
}
const SHARE_SLOTS: usize = Share::Fps as usize + 1;
static SHARE: [AtomicU64; SHARE_SLOTS] = [const { AtomicU64::new(0) }; SHARE_SLOTS];

impl Share {
	/// Current values, listed last, are kept between reports instead of drained.
	fn kept(index: usize) -> bool {
		index >= Self::TargetKbps as usize
	}
}

/// Records a screen-share sender value; ignored while diagnostics are off. Sizes and
/// latencies keep their maximum, the REMB slot its minimum, current values replace.
pub(crate) fn share(event: Share, value: u64) {
	if !enabled() {
		return;
	}
	let slot = &SHARE[event as usize];
	match event {
		Share::FrameBytesMax
		| Share::EncodeUsMax
		| Share::CaptureGapMsMax
		| Share::CaptureCopyUsMax
		| Share::LossMax
		| Share::DrainMsMax => {
			slot.fetch_max(value, Ordering::Relaxed);
		}
		Share::RembMinKbps => {
			let _ = slot.try_update(Ordering::Relaxed, Ordering::Relaxed, |min| {
				Some(if min == 0 { value } else { min.min(value) })
			});
		}
		event if Share::kept(event as usize) => slot.store(value, Ordering::Relaxed),
		_ => {
			slot.fetch_add(value, Ordering::Relaxed);
		}
	}
}

fn take_share() -> [u64; SHARE_SLOTS] {
	std::array::from_fn(|index| {
		if Share::kept(index) {
			SHARE[index].load(Ordering::Relaxed)
		} else {
			SHARE[index].swap(0, Ordering::Relaxed)
		}
	})
}
static SCREEN_ENCODERS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static CAMERA_ENCODERS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Counts only currently live encoders, separately for screen sharing and camera video.
pub(crate) struct EncoderRegistration {
	counts: &'static [AtomicU64; 2],
	screen: bool,
	hardware: Option<bool>,
}

impl EncoderRegistration {
	pub(crate) fn new(screen: bool, hardware: bool) -> Self {
		let mut registration = Self {
			counts: if screen {
				&SCREEN_ENCODERS
			} else {
				&CAMERA_ENCODERS
			},
			screen,
			hardware: None,
		};
		registration.set(Some(hardware));
		registration
	}

	pub(crate) fn set(&mut self, hardware: Option<bool>) {
		if let Some(previous) = self.hardware {
			self.counts[usize::from(!previous)].fetch_sub(1, Ordering::Relaxed);
		}
		if let Some(current) = hardware {
			self.counts[usize::from(!current)].fetch_add(1, Ordering::Relaxed);
		}
		self.hardware = hardware;
		if self.screen {
			let live = |index: usize| self.counts[index].load(Ordering::Relaxed) > 0;
			crate::video_path::set_sending(if live(0) {
				Some(true)
			} else if live(1) {
				Some(false)
			} else {
				None
			});
		}
	}
}

impl Drop for EncoderRegistration {
	fn drop(&mut self) {
		self.set(None);
	}
}

fn codec_label([hardware, software]: [u64; 2]) -> &'static str {
	match (hardware > 0, software > 0) {
		(true, false) => "hardware",
		(false, true) => "software",
		(true, true) => "mixed",
		(false, false) => "unknown",
	}
}

/// Linux application-audio capture counters, reported under `Scope::ScreenAudio`.
#[derive(Clone, Copy)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum Capture {
	/// Applications the enumeration allowed (after excluding this client).
	Inputs,
	/// Monitor captures started.
	Started,
	/// Applications excluded after their capture failed.
	Excluded,
	/// Mixed 20 ms chunks handed to the stream.
	Chunks,
	/// Attachments confirmed by a later listing and mixed from.
	Ready,
	/// Attachments dropped because they failed or never connected.
	Dropped,
}

#[derive(Clone, Copy)]
struct Report {
	scope: Scope,
	encoder_counts: [u64; 2],
	decoder_counts: [u64; 2],
	at_ms: u64,
	window_ms: u64,
	video: [u64; VIDEO_SLOTS],
	video_sizes: VideoSizes,
	stream_audio: [u64; 10],
	device_playback: [u64; 2],
	signal: [u64; SIGNAL_SLOTS],
	/// Application-audio capture (Linux): inputs allowed, captures started, applications
	/// excluded after a failure, and mixed 20 ms chunks handed to the stream.
	capture: [u64; 6],
	// Each stage: calls, total elapsed microseconds, maximum elapsed microseconds.
	stages: [[u64; 3]; 11],
	wakes: u64,
	resets: u64,
	drops: u64,
	stalls: u64,
	noise_frames: u64,
	stream_ticks: [u64; 8],
	queued_audio: u64,
	share: [u64; SHARE_SLOTS],
}

pub(crate) struct Metrics {
	send: Option<&'static mpsc::SyncSender<Report>>,
	since: Instant,
	report: Report,
}

/// Reports and bytes the reporter thread accepts before going quiet. Debug-only opt-in, but
/// still bounded so a forgotten environment variable cannot fill a disk.
const MAX_REPORTS: usize = 8192;
const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;

fn started() -> Instant {
	static START: OnceLock<Instant> = OnceLock::new();
	*START.get_or_init(Instant::now)
}

impl Metrics {
	pub fn new(scope: Scope) -> Self {
		static REPORTER: OnceLock<Option<mpsc::SyncSender<Report>>> = OnceLock::new();
		let send = REPORTER.get_or_init(|| {
			if !enabled() {
				return None;
			}
			let (send, receive) = mpsc::sync_channel::<Report>(8);
			std::thread::Builder::new()
				.name("voice-diagnostics".into())
				.spawn(move || {
					let mut bytes = MAX_REPORT_BYTES;
					for report in receive.iter().take(MAX_REPORTS) {
						if !write_report(report, &mut bytes, &mut std::io::stderr()) {
							break;
						}
					}
				})
				.ok()?;
			Some(send)
		});
		Self {
			send: send.as_ref(),
			since: Instant::now(),
			report: Report {
				scope,
				encoder_counts: [0; 2],
				decoder_counts: [0; 2],
				at_ms: 0,
				window_ms: 0,
				video: [0; VIDEO_SLOTS],
				video_sizes: VideoSizes::default(),
				stream_audio: [0; 10],
				device_playback: [0; 2],
				signal: [0; SIGNAL_SLOTS],
				capture: [0; 6],
				stages: [[0; 3]; 11],
				wakes: 0,
				resets: 0,
				drops: 0,
				stalls: 0,
				noise_frames: 0,
				stream_ticks: [0; 8],
				queued_audio: 0,
				share: [0; SHARE_SLOTS],
			},
		}
	}

	pub fn device_playback(&mut self, values: [u64; 2]) {
		if self.send.is_none() {
			return;
		}
		for (slot, value) in self.report.device_playback.iter_mut().zip(values) {
			*slot = slot.saturating_add(value);
		}
	}

	/// Fixed aggregates only: no PCM, source identities or raw RTP timestamps.
	pub fn stream_audio(&mut self, values: [u64; 10]) {
		if self.send.is_none() {
			return;
		}
		for (index, value) in values.into_iter().enumerate() {
			let slot = &mut self.report.stream_audio[index];
			*slot = if (6..8).contains(&index) {
				(*slot).max(value)
			} else {
				slot.saturating_add(value)
			};
		}
	}

	pub fn start(&self) -> Option<Instant> {
		self.send.map(|_| Instant::now())
	}

	/// Snapshot live decoder counts owned by this transport, never process-wide history.
	pub fn decoder_counts(&mut self, hardware: u64, software: u64) {
		self.report.decoder_counts = [hardware, software];
	}

	/// Aggregate dimensions independently of the decoder's short polling interval.
	pub fn video_sizes(&mut self, counters: &VideoSizeCounters) {
		if self.send.is_some() {
			self.report.video_sizes.merge(counters.take());
		}
	}

	pub fn finish(&mut self, stage: Stage, start: Option<Instant>) {
		if let Some(start) = start {
			self.add(stage, start.elapsed());
		}
	}

	/// Records one call measured elsewhere; ignored while diagnostics are off.
	pub fn add(&mut self, stage: Stage, elapsed: Duration) {
		if self.send.is_none() {
			return;
		}
		let micros = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
		let [calls, total, max] = &mut self.report.stages[stage as usize];
		*calls = calls.saturating_add(1);
		*total = total.saturating_add(micros);
		*max = (*max).max(micros);
	}

	/// Adds to one remote video counter; ignored while diagnostics are off.
	pub fn video(&mut self, event: Video, count: u64) {
		if self.send.is_none() {
			return;
		}
		let slot = &mut self.report.video[event as usize];
		*slot = slot.saturating_add(count);
	}

	/// Keeps the largest observed value for a maximum-style video counter.
	pub fn video_max(&mut self, event: Video, value: u64) {
		if self.send.is_none() {
			return;
		}
		let slot = &mut self.report.video[event as usize];
		*slot = (*slot).max(value);
	}

	/// Adds to one application-audio capture counter; ignored while diagnostics are off.
	#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
	pub fn capture(&mut self, event: Capture, count: u64) {
		if self.send.is_none() {
			return;
		}
		let slot = &mut self.report.capture[event as usize];
		*slot = slot.saturating_add(count);
	}

	/// Adds to one signaling counter; ignored while diagnostics are off.
	pub fn signal(&mut self, event: Signal, count: u64) {
		if self.send.is_none() {
			return;
		}
		let slot = &mut self.report.signal[event as usize];
		*slot = slot.saturating_add(count);
	}

	pub fn poll(&mut self, reset: bool, drops: u64, stalled: bool, noise_frames: u64) {
		if self.send.is_none() {
			return;
		}
		self.report.wakes = self.report.wakes.saturating_add(1);
		self.report.resets = self.report.resets.saturating_add(u64::from(reset));
		self.report.drops = self.report.drops.saturating_add(drops);
		self.report.stalls = self.report.stalls.saturating_add(u64::from(stalled));
		self.report.noise_frames = self.report.noise_frames.saturating_add(noise_frames);
		if self.since.elapsed() >= Duration::from_secs(5) {
			self.flush();
		}
	}

	/// Counts true state flags per stream tick and observed queued audio chunks.
	/// Flags: transport key, DAVE ready, group ready, pending, waiting, announced,
	/// capture ready, audio enabled.
	pub fn stream_state(&mut self, flags: [bool; 8], queued_audio: usize) {
		if self.send.is_none() {
			return;
		}
		for (ticks, flag) in self.report.stream_ticks.iter_mut().zip(flags) {
			*ticks = ticks.saturating_add(u64::from(flag));
		}
		self.report.queued_audio = self
			.report
			.queued_audio
			.saturating_add(u64::try_from(queued_audio).unwrap_or(u64::MAX));
	}

	/// Queue the current aggregates before a potentially blocking native operation.
	#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
	pub fn checkpoint(&mut self) {
		self.flush();
	}

	fn flush(&mut self) {
		let Some(send) = self.send else { return };
		self.report.encoder_counts = match self.report.scope {
			Scope::StreamSend | Scope::ScreenVideo => Some(&SCREEN_ENCODERS),
			Scope::Transport => Some(&CAMERA_ENCODERS),
			_ => None,
		}
		.map_or([0; 2], |counts| {
			counts.each_ref().map(|count| count.load(Ordering::Relaxed))
		});
		if matches!(self.report.scope, Scope::StreamSend) {
			self.report.share = take_share();
		}
		self.report.at_ms = started().elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
		self.report.window_ms = self.since.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
		if let Err(mpsc::TrySendError::Disconnected(_)) = send.try_send(self.report) {
			self.send = None;
		}
		self.since = Instant::now();
		self.report.stages = [[0; 3]; 11];
		self.report.wakes = 0;
		self.report.resets = 0;
		self.report.drops = 0;
		self.report.stalls = 0;
		self.report.noise_frames = 0;
		self.report.stream_ticks = [0; 8];
		self.report.queued_audio = 0;
		self.report.video = [0; VIDEO_SLOTS];
		self.report.video_sizes = VideoSizes::default();
		self.report.stream_audio = [0; 10];
		self.report.device_playback = [0; 2];
		self.report.signal = [0; SIGNAL_SLOTS];
		self.report.capture = [0; 6];
	}
}

impl Drop for Metrics {
	fn drop(&mut self) {
		self.flush();
	}
}

/// Sender counters with per-second rates over the report window, so a viewer's stutter can
/// be told apart: capture (`capture_fps`), pacing, encoder drops, a busy transport, or the
/// wire (`wire_kbps`, `drain_ms_max`, loss and REMB feedback).
fn share_line(share: &[u64; SHARE_SLOTS], window_ms: u64) -> String {
	let [
		captured,
		not_ready,
		paced,
		transport_busy,
		encoded,
		encoder_dropped,
		delivered,
		keyframes,
		keyframe_requests,
		encoded_bytes,
		channel_full,
		frame_bytes_max,
		encode_us_max,
		capture_gap_ms_max,
		capture_copy_us_max,
		queued,
		awaiting_keyframe,
		insecure,
		rtp_packets,
		rtp_bytes,
		rtx_packets,
		feedback,
		nacked,
		pli_received,
		stale,
		loss_max,
		drain_ms_max,
		remb_min_kbps,
		target_kbps,
		rate_kbps,
		width,
		height,
		fps,
	] = *share;
	let window = window_ms.max(1);
	let per_second = |count: u64| count.saturating_mul(10_000) / window;
	let tenths = |value: u64| format!("{}.{}", value / 10, value % 10);
	let kbps = |bytes: u64| bytes.saturating_mul(8) / window;
	format!(
		" share: size={width}x{height}@{fps} target_kbps={target_kbps} rate_kbps={rate_kbps} capture_fps={} encoded_fps={} sent_fps={} encoded_kbps={} wire_kbps={} captured={captured} not_ready={not_ready} paced={paced} transport_busy={transport_busy} encoded={encoded} encoder_dropped={encoder_dropped} keyframes={keyframes} keyframe_requests={keyframe_requests} channel_full={channel_full} frame_bytes_max={frame_bytes_max} encode_us_max={encode_us_max} capture_gap_ms_max={capture_gap_ms_max} capture_copy_us_max={capture_copy_us_max} queued={queued} awaiting_keyframe={awaiting_keyframe} insecure={insecure} rtp_packets={rtp_packets} rtx_packets={rtx_packets} feedback={feedback} nacked={nacked} pli_received={pli_received} stale={stale} loss_max_pct={} drain_ms_max={drain_ms_max} remb_min_kbps={remb_min_kbps}",
		tenths(per_second(captured)),
		tenths(per_second(delivered)),
		tenths(per_second(queued)),
		kbps(encoded_bytes),
		kbps(rtp_bytes),
		tenths(loss_max * 1000 / 256),
	)
}

fn write_report(report: Report, bytes: &mut usize, writer: &mut impl Write) -> bool {
	let mut line = format!(
		"[Wiredusk voice {:?}] debug={} at_ms={} window_ms={} wakes={} resets={} drops={} stalls={} noise_frames={} stages(calls,total_us,max_us): echo_render={:?} echo_capture={:?} noise={:?} encode={:?} mix={:?} receive={:?}",
		report.scope,
		cfg!(debug_assertions),
		report.at_ms,
		report.window_ms,
		report.wakes,
		report.resets,
		report.drops,
		report.stalls,
		report.noise_frames,
		report.stages[0],
		report.stages[1],
		report.stages[2],
		report.stages[3],
		report.stages[4],
		report.stages[5],
	);
	if matches!(
		report.scope,
		Scope::Transport | Scope::StreamSend | Scope::ScreenVideo
	) {
		line.push_str(&format!(" encoder={}", codec_label(report.encoder_counts)));
	}
	if matches!(report.scope, Scope::Transport | Scope::StreamReceive) {
		line.push_str(&format!(" decoder={}", codec_label(report.decoder_counts)));
	}
	if matches!(report.scope, Scope::StreamSend | Scope::StreamReceive) {
		let [
			transport_key,
			dave_ready,
			group_ready,
			pending,
			waiting,
			announced,
			capture_ready,
			audio_enabled,
		] = report.stream_ticks;
		line.push_str(&format!(
			" video_send={:?} video_receive={:?} stream_ticks: transport_key={transport_key} dave_ready={dave_ready} group_ready={group_ready} pending={pending} waiting={waiting} announced={announced} capture_ready={capture_ready} audio_enabled={audio_enabled} queued_audio={}",
			report.stages[6], report.stages[7], report.queued_audio,
		));
	}
	if report.video.iter().any(|count| *count != 0) {
		let [
			packets,
			rtx,
			open_failed,
			not_ready,
			unknown_ssrc,
			incomplete,
			complete,
			decrypt_failed,
			gated,
			queue_full,
			keyframes,
			keyframes_without_params,
			pli_sent,
			awaiting_ticks,
			decoder_errors,
			pictures,
			picture_gap_ms,
			stall_ticks,
			decode_queue_ms,
			stale_frames,
			encoded_bytes,
			receiver_reports_sent,
			nacks_sent,
			repaired_packets,
			playout_late,
			playout_resets,
			playout_drops,
			playout_depth,
			padding_packets,
			av_audio_reports,
			av_video_reports,
			av_video_synced,
			av_offset_ms,
			av_device_offset_ms,
			playout_rewinds,
			playout_source_changes,
			playout_expired,
			playout_pressure,
			playout_ahead,
			av_timeline_rebases,
			h264_frames,
			h265_frames,
			h264_packets,
			h265_packets,
			payload_rejected,
			codec_switches,
			session_h264,
			session_h265,
			repair_expired,
			repair_late,
			repair_response_ms,
			repair_budget_ms,
			av1_frames,
			av1_packets,
			session_av1,
			video_rtp_bytes,
			probe_packets,
			probe_bytes,
			twcc_received,
			twcc_sent,
			twcc_reported,
			twcc_missing,
			twcc_discarded,
			camera_send_drops,
		] = report.video;
		let encoded_bps = encoded_bytes
			.saturating_mul(8000)
			.checked_div(report.window_ms)
			.unwrap_or(0);
		let video_rtp_bps = video_rtp_bytes
			.saturating_mul(8000)
			.checked_div(report.window_ms)
			.unwrap_or(0);
		line.push_str(&format!(" receive_transport: video_rtp_bytes={video_rtp_bytes} video_rtp_bps={video_rtp_bps} probe_packets={probe_packets} probe_bytes={probe_bytes} twcc_received={twcc_received} twcc_sent={twcc_sent} twcc_reported={twcc_reported} twcc_missing={twcc_missing} twcc_discarded={twcc_discarded} camera_send_drops={camera_send_drops}"));
		line.push_str(&format!(
			" av1_frames={av1_frames} av1_packets={av1_packets} session_av1={session_av1} repair: repair_expired={repair_expired} repair_late={repair_late} repair_response_ms={repair_response_ms} repair_budget_ms={repair_budget_ms}"
		));
		line.push_str(&format!(
			" video: packets={packets} rtx={rtx} open_failed={open_failed} not_ready={not_ready} unknown_ssrc={unknown_ssrc} incomplete={incomplete} complete={complete} decrypt_failed={decrypt_failed} gated={gated} queue_full={queue_full} keyframes={keyframes} keyframes_without_params={keyframes_without_params} pli_sent={pli_sent} awaiting_ticks={awaiting_ticks} decoder_errors={decoder_errors} pictures={pictures} picture_gap_ms={picture_gap_ms} stall_ticks={stall_ticks} decode_queue_ms={decode_queue_ms} stale_frames={stale_frames} encoded_bytes={encoded_bytes} encoded_bps={encoded_bps} receiver_reports_sent={receiver_reports_sent} nacks_sent={nacks_sent} repaired_packets={repaired_packets} playout_late={playout_late} playout_resets={playout_resets} playout_drops={playout_drops} playout_depth={playout_depth} padding_packets={padding_packets} av_audio_reports={av_audio_reports} av_video_reports={av_video_reports} av_video_synced={av_video_synced} av_offset_ms={av_offset_ms} av_device_offset_ms={av_device_offset_ms} playout_rewinds={playout_rewinds} playout_source_changes={playout_source_changes} playout_expired={playout_expired} playout_pressure={playout_pressure} playout_ahead={playout_ahead} av_timeline_rebases={av_timeline_rebases} h264_frames={h264_frames} h265_frames={h265_frames} h264_packets={h264_packets} h265_packets={h265_packets} payload_rejected={payload_rejected} codec_switches={codec_switches} session_h264={session_h264} session_h265={session_h265}"
		));
	}
	if report.device_playback.iter().any(|value| *value != 0) {
		let [empty_frames, stale_frames] = report.device_playback;
		line.push_str(&format!(
			" device_playback: device_empty_frames={empty_frames} device_stale_frames={stale_frames}"
		));
	}
	if report.stream_audio.iter().any(|value| *value != 0) {
		let [
			decoded_samples,
			concealed_samples,
			decode_errors,
			rebufferings,
			rate_up_samples,
			rate_down_samples,
			buffer_ms,
			target_ms,
			bridge_drops,
			bridge_underruns,
		] = report.stream_audio;
		line.push_str(&format!(" stream_audio: decoded_samples={decoded_samples} concealed_samples={concealed_samples} audio_decode_errors={decode_errors} audio_rebufferings={rebufferings} rate_up_samples={rate_up_samples} rate_down_samples={rate_down_samples} audio_buffer_ms={buffer_ms} audio_target_ms={target_ms} bridge_drops={bridge_drops} bridge_underruns={bridge_underruns}"));
	}
	if report.video_sizes.last != 0 {
		let (width, height) = VideoSizes::dimensions(report.video_sizes.last);
		let (min_width, min_height) = VideoSizes::dimensions(report.video_sizes.min);
		let (max_width, max_height) = VideoSizes::dimensions(report.video_sizes.max);
		line.push_str(&format!(
			" video_size: last={width}x{height} min={min_width}x{min_height} max={max_width}x{max_height} changes={}", report.video_sizes.changes
		));
	}
	if report.signal.iter().any(|count| *count != 0) {
		let [
			text,
			binary,
			other,
			ready,
			session,
			clients,
			sender,
			prepare_transition,
			execute_transition,
			prepare_epoch,
			external_sender,
			proposals,
			commit,
			key_package_sent,
			transition_ready_sent,
			subscribe_sent,
			sink_wants_sent,
		] = report.signal;
		line.push_str(&format!(
			" signal: text={text} binary={binary} other={other} ready={ready} session={session} clients={clients} sender={sender} prepare_transition={prepare_transition} execute_transition={execute_transition} prepare_epoch={prepare_epoch} external_sender={external_sender} proposals={proposals} commit={commit} key_package_sent={key_package_sent} transition_ready_sent={transition_ready_sent} subscribe_sent={subscribe_sent} sink_wants_sent={sink_wants_sent}"
		));
	}
	if matches!(report.scope, Scope::StreamSend) {
		line.push_str(&share_line(&report.share, report.window_ms));
	}
	if matches!(report.scope, Scope::ScreenAudio) {
		let [inputs, started, excluded, chunks, ready, dropped] = report.capture;
		line.push_str(&format!(
			" capture_read={:?} capture_queue={:?} capture_restart={:?} app_inputs={inputs} app_captures={started} app_excluded={excluded} app_chunks={chunks} app_ready={ready} app_dropped={dropped}",
			report.stages[8], report.stages[9], report.stages[10],
		));
	}
	line.push('\n');
	if line.len() > *bytes {
		return false;
	}
	// Charge attempted bytes even on a partial write. Failure never affects the call.
	*bytes -= line.len();
	writer.write_all(line.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn share_line_reports_per_second_rates_over_the_window() {
		let mut share = [0; SHARE_SLOTS];
		share[Share::Captured as usize] = 300;
		share[Share::Encoded as usize] = 250;
		share[Share::EncoderDropped as usize] = 125;
		share[Share::Delivered as usize] = 125;
		share[Share::Queued as usize] = 120;
		share[Share::EncodedBytes as usize] = 6_250_000;
		share[Share::RtpBytes as usize] = 6_500_000;
		share[Share::LossMax as usize] = 13;
		let line = share_line(&share, 5000);
		for field in [
			"capture_fps=60.0",
			"encoded_fps=25.0",
			"sent_fps=24.0",
			"encoded_kbps=10000",
			"wire_kbps=10400",
			"loss_max_pct=5.0",
		] {
			assert!(line.contains(field), "{field} in {line}");
		}
		// A zero-length window cannot divide by zero.
		assert!(share_line(&share, 0).contains("capture_fps=3000"));
	}
	#[test]
	fn uhd_dimensions_survive_packing_and_pixel_count_range_selection() {
		let sizes = VideoSizeCounters {
			enabled: true,
			..VideoSizeCounters::default()
		};
		for (width, height) in [(2560, 1440), (3840, 2160), (1920, 1080), (2160, 3840)] {
			sizes.record(width, height);
			assert_eq!(
				VideoSizes::dimensions(sizes.last.load(Ordering::Relaxed)),
				(u64::from(width), u64::from(height))
			);
		}
		let range = sizes.take();
		assert_eq!(VideoSizes::dimensions(range.min), (1920, 1080));
		assert_eq!(VideoSizes::dimensions(range.max), (3840, 2160));
		assert_eq!(VideoSizes::dimensions(range.last), (2160, 3840));
	}
}
