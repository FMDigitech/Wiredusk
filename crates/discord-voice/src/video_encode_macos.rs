//! Bounded VideoToolbox hardware H.264 encoder for macOS screen sharing and camera video.
//!
//! Captured pixels are copied into a CVPixelBuffer and handed to a compression session that
//! requires the hardware encoder. Output arrives in AVCC form (length-prefixed NAL units plus
//! out-of-band parameter sets) and is rewritten to the Annex B byte stream the rest of the
//! pipeline packetizes, with SPS/PPS prepended to every keyframe.
#![allow(unsafe_code)]

use super::{Config, Profile, SourceFormat};
use objc2_core_foundation::{
	CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
	CMFormatDescription, CMSampleBuffer, CMTime, CMTimeFlags,
	CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
	kCMVideoCodecType_H264,
};
use objc2_core_video::{
	CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
	CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
	kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
	kCVPixelFormatType_24RGB, kCVPixelFormatType_32BGRA,
};
use objc2_video_toolbox::{
	VTCompressionSession, VTEncodeInfoFlags, VTSession, VTSessionSetProperty,
	kVTCompressionPropertyKey_AllowFrameReordering,
	kVTCompressionPropertyKey_AllowTemporalCompression, kVTCompressionPropertyKey_AverageBitRate,
	kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
	kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
	kVTCompressionPropertyKey_RealTime, kVTEncodeFrameOptionKey_ForceKeyFrame,
	kVTProfileLevel_H264_Baseline_AutoLevel, kVTProfileLevel_H264_Main_AutoLevel,
	kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use std::{
	collections::VecDeque,
	ffi::c_void,
	ptr::{NonNull, null_mut},
	sync::{Arc, Mutex},
};

const UNAVAILABLE: &str = "macOS hardware video encoding is unavailable";
const FAILED: &str = "macOS hardware video encoding failed";
const TIMESCALE: i32 = 90_000;

/// Pictures submitted but not yet returned by the output callback. A stuck encoder gets no
/// more input past this, so the output queue stays bounded too. AMD's encoder on an Intel
/// Mac answers its first picture only after about five more arrive.
const MAX_IN_FLIGHT: usize = 8;

/// Shared with the VideoToolbox output callback: encoded pictures in submission order, or a
/// failure.
struct Output {
	/// Annex B frames and whether each is a keyframe, oldest first.
	frames: VecDeque<(Vec<u8>, bool)>,
	/// Submitted pictures the callback has not answered yet (encoded or dropped).
	in_flight: usize,
	failed: bool,
	/// The caller's per-frame bound; the callback is all `annex_b` can read it from.
	max_bytes: usize,
}

/// The callback's slot. The callback runs on VideoToolbox's thread; the encoder only takes.
type Shared = Mutex<Output>;

/// CoreVideo pixel format for one source layout.
fn pixel_format_type(format: SourceFormat) -> u32 {
	match format {
		SourceFormat::Bgra => kCVPixelFormatType_32BGRA,
		SourceFormat::Rgb => kCVPixelFormatType_24RGB,
	}
}

struct Session(CFRetained<VTCompressionSession>);

impl Drop for Session {
	fn drop(&mut self) {
		// SAFETY: Invalidate stops callbacks before the shared output slot is released.
		unsafe { self.0.invalidate() };
	}
}

// Field order matters: the session must invalidate before `output` drops.
pub(crate) struct Encoder {
	session: Session,
	output: Arc<Shared>,
	config: Config,
	format: SourceFormat,
	frame: i64,
	/// A keyframe asked for while the encoder was full, forced on the next submission.
	force_next: bool,
}

impl Encoder {
	pub(crate) fn new(config: Config, format: SourceFormat) -> Result<Self, &'static str> {
		let width = i32::try_from(config.width).map_err(|_| UNAVAILABLE)?;
		let height = i32::try_from(config.height).map_err(|_| UNAVAILABLE)?;
		let output = Arc::new(Mutex::new(Output {
			frames: VecDeque::with_capacity(MAX_IN_FLIGHT),
			in_flight: 0,
			failed: false,
			max_bytes: config.max_bytes,
		}));
		// SAFETY: Static keys are valid CFStrings; both dictionaries are plain attribute maps.
		let specification = unsafe {
			CFDictionary::from_slices(
				&[kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder],
				&[CFBoolean::new(true)],
			)
		};
		let pixel_format = CFNumber::new_i32(pixel_format_type(format) as i32);
		let source_attributes = unsafe {
			CFDictionary::from_slices(&[kCVPixelBufferPixelFormatTypeKey], &[&*pixel_format])
		};
		let mut session: *mut VTCompressionSession = null_mut();
		// SAFETY: `refcon` points at the encoder's `Arc<Shared>`, which outlives the
		// session (see field order); the callback only touches that slot.
		let status = unsafe {
			VTCompressionSession::create(
				None,
				width,
				height,
				kCMVideoCodecType_H264,
				Some(specification.as_opaque()),
				Some(source_attributes.as_opaque()),
				None,
				Some(output_frame),
				Arc::as_ptr(&output).cast_mut().cast::<c_void>(),
				NonNull::from(&mut session),
			)
		};
		if status != 0 {
			return Err(UNAVAILABLE);
		}
		// SAFETY: Create returns a +1 reference on success.
		let session = NonNull::new(session)
			.map(|ptr| Session(unsafe { CFRetained::from_raw(ptr) }))
			.ok_or(UNAVAILABLE)?;
		let encoder = Self {
			session,
			output,
			config,
			format,
			frame: 0,
			force_next: false,
		};
		encoder.configure()?;
		// SAFETY: The session is valid and fully configured.
		if unsafe { encoder.session.0.prepare_to_encode_frames() } != 0 {
			return Err(UNAVAILABLE);
		}
		Ok(encoder)
	}

	fn configure(&self) -> Result<(), &'static str> {
		let config = self.config;
		let bit_rate = CFNumber::new_i32(i32::try_from(config.bit_rate).map_err(|_| UNAVAILABLE)?);
		let fps = CFNumber::new_i32(i32::try_from(config.fps).map_err(|_| UNAVAILABLE)?);
		// A keyframe every four seconds, as the camera's software encoder does. Each 1440p one
		// is 70-100 KB and takes 30-45 ms to pace out; viewers that join or lose a picture
		// still ask for one at once.
		let gop = CFNumber::new_i32(i32::try_from(config.fps * 4).map_err(|_| UNAVAILABLE)?);
		// SAFETY: Property keys and the profile level are static CFStrings exported by
		// VideoToolbox; each value has the documented type for its key.
		unsafe {
			self.set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true))?;
			self.set(
				kVTCompressionPropertyKey_AllowFrameReordering,
				CFBoolean::new(false),
			)?;
			self.set(
				kVTCompressionPropertyKey_AllowTemporalCompression,
				CFBoolean::new(true),
			)?;
			self.set(
				kVTCompressionPropertyKey_ProfileLevel,
				match config.profile {
					Profile::Baseline => kVTProfileLevel_H264_Baseline_AutoLevel,
					Profile::Main => kVTProfileLevel_H264_Main_AutoLevel,
				},
			)?;
			self.set(kVTCompressionPropertyKey_AverageBitRate, &bit_rate)?;
			self.set(kVTCompressionPropertyKey_ExpectedFrameRate, &fps)?;
			self.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &gop)?;
		}
		self.set_data_rate_limits(config.bit_rate);
		Ok(())
	}

	pub(crate) fn set_bitrate(&mut self, bitrate: u32) -> Result<(), &'static str> {
		let target = CFNumber::new_i32(i32::try_from(bitrate).map_err(|_| FAILED)?);
		// SAFETY: Exported property keys; values use the same types as initial setup.
		unsafe {
			self.set(kVTCompressionPropertyKey_AverageBitRate, &target)?;
		}
		self.set_data_rate_limits(bitrate);
		self.config.bit_rate = bitrate;
		Ok(())
	}

	/// Rate limits are advisory on some encoders; failing to set them is not fatal.
	fn set_data_rate_limits(&self, bit_rate: u32) {
		let Some(limits) = data_rate_limits(bit_rate) else {
			return;
		};
		// SAFETY: Exported property key; the value is an array of CFNumber pairs.
		let _ = unsafe { self.set(kVTCompressionPropertyKey_DataRateLimits, limits.as_opaque()) };
	}

	fn set(&self, key: &CFString, value: &CFType) -> Result<(), &'static str> {
		// SAFETY: A compression session is a VTSession; the key and value are valid CF objects
		// of the documented types for each property.
		let status = unsafe {
			VTSessionSetProperty(
				NonNull::from(&*self.session.0).cast::<VTSession>().as_ref(),
				key,
				Some(value),
			)
		};
		(status == 0).then_some(()).ok_or(UNAVAILABLE)
	}

	/// Submits one picture of the configured size and source format and returns the oldest
	/// finished one, so the encoder works while the caller captures the next picture. Returns
	/// an empty frame while nothing is finished yet or the encoder dropped a picture to hold
	/// its rate; a forced keyframe arrives with a later call. [`Self::take_ready`] collects
	/// what is left once input stops.
	pub(crate) fn encode(
		&mut self,
		pixels: &[u8],
		dimensions: (usize, usize),
		force_keyframe: bool,
	) -> Result<(Vec<u8>, bool), &'static str> {
		let (width, height) = dimensions;
		let row_bytes = width
			.checked_mul(self.format.bytes_per_pixel())
			.ok_or(FAILED)?;
		if width != self.config.width as usize
			|| height != self.config.height as usize
			|| pixels.len() != row_bytes.checked_mul(height).ok_or(FAILED)?
		{
			return Err(FAILED);
		}
		{
			let mut output = self.output.lock().map_err(|_| FAILED)?;
			if output.failed {
				return Err(FAILED);
			}
			if output.in_flight >= MAX_IN_FLIGHT {
				// Not submitted, so no prediction depends on it; the caller sees a drop, and a
				// keyframe it asked for goes with the next picture the encoder accepts.
				self.force_next |= force_keyframe;
				return Ok(output.frames.pop_front().unwrap_or_default());
			}
			output.in_flight += 1;
		}
		let force_keyframe = std::mem::take(&mut self.force_next) || force_keyframe;
		let picture = match self.picture(pixels, width, height, row_bytes) {
			Ok(picture) => picture,
			Err(error) => {
				if let Ok(mut output) = self.output.lock() {
					output.in_flight = output.in_flight.saturating_sub(1);
				}
				return Err(error);
			}
		};
		let time = |value: i64| CMTime {
			value,
			timescale: TIMESCALE,
			flags: CMTimeFlags::Valid,
			epoch: 0,
		};
		let duration = i64::from(TIMESCALE) / i64::from(self.config.fps);
		let pts = time(self.frame * duration);
		self.frame += 1;
		let force = force_keyframe.then(|| {
			// SAFETY: The static key is a valid CFString; the value is a CFBoolean.
			unsafe {
				CFDictionary::from_slices(
					&[kVTEncodeFrameOptionKey_ForceKeyFrame],
					&[CFBoolean::new(true)],
				)
			}
		});
		let mut flags = VTEncodeInfoFlags(0);
		// SAFETY: The pixel buffer and option dictionary outlive the call. No CompleteFrames
		// here: AMD's encoder on Intel Macs restarts its GOP after every flush, so each picture
		// became an IDR (about 160 KB at 1440p) and a 60 fps share sent 8 to 12 per second.
		// Nor any wait for this picture: a 1440p encode takes about 17 ms there, longer than
		// a 60 fps frame interval, so waiting held a share near 50 fps.
		let status = unsafe {
			self.session.0.encode_frame(
				&picture,
				pts,
				time(duration),
				force.as_deref().map(CFDictionary::as_opaque),
				null_mut(),
				&mut flags,
			)
		};
		let mut output = self.output.lock().map_err(|_| FAILED)?;
		if status != 0 {
			output.in_flight = output.in_flight.saturating_sub(1);
			return Err(FAILED);
		}
		if output.failed {
			return Err(FAILED);
		}
		// Oldest first, so a late picture is never skipped and the prediction chain holds.
		Ok(output.frames.pop_front().unwrap_or_default())
	}

	/// The oldest finished picture without submitting another, for when input has stopped.
	pub(crate) fn take_ready(&mut self) -> Result<Option<(Vec<u8>, bool)>, &'static str> {
		let mut output = self.output.lock().map_err(|_| FAILED)?;
		if output.failed {
			return Err(FAILED);
		}
		Ok(output.frames.pop_front())
	}

	/// Whether submitted pictures are still in the encoder or waiting to be taken.
	pub(crate) fn holding(&self) -> bool {
		self.output
			.lock()
			.is_ok_and(|output| output.in_flight > 0 || !output.frames.is_empty())
	}

	fn picture(
		&self,
		pixels: &[u8],
		width: usize,
		height: usize,
		row_bytes: usize,
	) -> Result<CFRetained<CVPixelBuffer>, &'static str> {
		// An empty IOSurface property dictionary asks for GPU-shareable backing.
		let surface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
		// SAFETY: The static key is a valid CFString; the dictionary is a plain attribute map.
		let attributes = unsafe {
			CFDictionary::from_slices(&[kCVPixelBufferIOSurfacePropertiesKey], &[&*surface])
		};
		let mut buffer: *mut CVPixelBuffer = null_mut();
		let pixel_format = pixel_format_type(self.format);
		// SAFETY: The out-pointer refers to an initialized local; Create returns +1 on success.
		let status = unsafe {
			CVPixelBufferCreate(
				None,
				width,
				height,
				pixel_format,
				Some(attributes.as_opaque()),
				NonNull::from(&mut buffer),
			)
		};
		let buffer = NonNull::new(buffer)
			.filter(|_| status == 0)
			.map(|ptr| unsafe { CFRetained::from_raw(ptr) })
			.ok_or(FAILED)?;
		// SAFETY: Lock is balanced by Unlock; the copy stays within the buffer's declared
		// stride and height, and every destination row is at least `row_bytes` wide.
		unsafe {
			if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) != 0 {
				return Err(FAILED);
			}
			let stride = CVPixelBufferGetBytesPerRow(&buffer);
			let base = CVPixelBufferGetBaseAddress(&buffer);
			let result = if base.is_null() || stride < row_bytes {
				Err(FAILED)
			} else {
				let destination =
					std::slice::from_raw_parts_mut(base.cast::<u8>(), stride * height);
				for (source, target) in pixels
					.chunks_exact(row_bytes)
					.zip(destination.chunks_exact_mut(stride))
				{
					target[..row_bytes].copy_from_slice(source);
				}
				Ok(())
			};
			CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
			result?;
		}
		Ok(buffer)
	}
}

unsafe extern "C-unwind" fn output_frame(
	refcon: *mut c_void,
	_frame_refcon: *mut c_void,
	status: i32,
	flags: VTEncodeInfoFlags,
	sample: *mut CMSampleBuffer,
) {
	// SAFETY: `refcon` is the encoder's `Arc<Shared>`, alive until the session is
	// invalidated (see `Encoder` field order). The sample buffer is borrowed for this call.
	let shared = unsafe { &*refcon.cast::<Shared>() };
	let Ok(mut output) = shared.lock() else {
		return;
	};
	output.in_flight = output.in_flight.saturating_sub(1);
	if status != 0 {
		output.failed = true;
	} else if !flags.contains(VTEncodeInfoFlags::FrameDropped) && !sample.is_null() {
		let max_bytes = output.max_bytes;
		// SAFETY: Non-null per the check above and valid for the duration of the callback.
		match unsafe { annex_b(&*sample, max_bytes) } {
			// At most `MAX_IN_FLIGHT` pictures are outstanding, so this stays bounded.
			Ok(frame) => output.frames.push_back(frame),
			Err(_) => output.failed = true,
		}
	}
}

/// Rewrites one AVCC sample as an Annex B frame, prepending parameter sets to keyframes.
unsafe fn annex_b(
	sample: &CMSampleBuffer,
	max_bytes: usize,
) -> Result<(Vec<u8>, bool), &'static str> {
	// SAFETY: Accessors on a live sample buffer; every out-pointer is an initialized local.
	unsafe {
		let keyframe = is_sync(sample);
		let format = sample.format_description().ok_or(FAILED)?;
		let (parameter_sets, header_length) = parameter_sets(&format)?;
		let block = sample.data_buffer().ok_or(FAILED)?;
		let total = block.data_length();
		if total == 0 || total > max_bytes {
			return Err(FAILED);
		}
		let mut avcc = vec![0u8; total];
		if block.copy_data_bytes(
			0,
			total,
			NonNull::from(avcc.as_mut_slice()).cast::<c_void>(),
		) != 0
		{
			return Err(FAILED);
		}
		let mut frame = Vec::with_capacity(
			total
				+ parameter_sets
					.iter()
					.map(|set| set.len() + 4)
					.sum::<usize>(),
		);
		if keyframe {
			for set in &parameter_sets {
				frame.extend_from_slice(&[0, 0, 0, 1]);
				frame.extend_from_slice(set);
			}
		}
		let mut at = 0;
		while at < avcc.len() {
			let header = avcc.get(at..at + header_length).ok_or(FAILED)?;
			let length = header
				.iter()
				.fold(0usize, |length, &byte| length << 8 | usize::from(byte));
			at += header_length;
			let nal = avcc
				.get(at..at + length)
				.filter(|nal| !nal.is_empty())
				.ok_or(FAILED)?;
			frame.extend_from_slice(&[0, 0, 0, 1]);
			frame.extend_from_slice(nal);
			at += length;
		}
		if frame.len() > max_bytes {
			return Err(FAILED);
		}
		crate::video::validate_source(&frame).map_err(|_| FAILED)?;
		let keyframe = keyframe && crate::video_receive::is_keyframe(&frame);
		Ok((frame, keyframe))
	}
}

unsafe fn is_sync(sample: &CMSampleBuffer) -> bool {
	// SAFETY: The attachments array holds one CFDictionary per sample; a missing NotSync
	// attachment means the sample is a sync sample.
	unsafe {
		let Some(attachments) = sample.sample_attachments_array(false) else {
			return true;
		};
		if attachments.count() == 0 {
			return true;
		}
		let dictionary = attachments.value_at_index(0).cast::<CFDictionary>();
		if dictionary.is_null() {
			return true;
		}
		let key: *const CFString = kCMSampleAttachmentKey_NotSync;
		let not_sync = (*dictionary)
			.value(key.cast::<c_void>())
			.cast::<CFBoolean>();
		not_sync.is_null() || !(*not_sync).value()
	}
}

unsafe fn parameter_sets(
	format: &CMFormatDescription,
) -> Result<(Vec<Vec<u8>>, usize), &'static str> {
	// SAFETY: Out-pointers are initialized locals; returned parameter set memory is owned by
	// the format description and copied before this function returns.
	unsafe {
		let mut count = 0usize;
		let mut header_length = 0i32;
		let mut pointer: *const u8 = std::ptr::null();
		let mut size = 0usize;
		if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
			format,
			0,
			&mut pointer,
			&mut size,
			&mut count,
			&mut header_length,
		) != 0
		{
			return Err(FAILED);
		}
		let header_length = usize::try_from(header_length)
			.ok()
			.filter(|length| (1..=4).contains(length))
			.ok_or(FAILED)?;
		let mut sets = Vec::with_capacity(count.min(8));
		for index in 0..count.min(8) {
			let mut pointer: *const u8 = std::ptr::null();
			let mut size = 0usize;
			if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
				format,
				index,
				&mut pointer,
				&mut size,
				null_mut(),
				null_mut(),
			) != 0
				|| pointer.is_null()
				|| size == 0
				|| size > 4096
			{
				return Err(FAILED);
			}
			sets.push(std::slice::from_raw_parts(pointer, size).to_vec());
		}
		Ok((sets, header_length))
	}
}

/// `[bytes, seconds]` for `DataRateLimits`: bursts stay within 1.5x the average over any
/// second, so a keyframe on a busy desktop cannot balloon past the transport's per-frame
/// limit. VideoToolbox meets a limit by dropping pictures, so there is no shorter window: a
/// 200 ms one halved a dragged window's frame rate on a 1440p60 share.
fn data_rate_limits(bit_rate: u32) -> Option<CFRetained<CFArray<CFNumber>>> {
	let second = CFNumber::new_i32(i32::try_from(bit_rate / 8 * 3 / 2).ok()?);
	let one_second = CFNumber::new_f64(1.0);
	Some(CFArray::from_objects(&[&*second, &*one_second]))
}

#[cfg(test)]
mod tests {
	use super::*;

	const SCREEN: Config = Config {
		width: 1280,
		height: 720,
		fps: 30,
		bit_rate: 4_000_000,
		max_bytes: 2 * 1024 * 1024,
		profile: Profile::Main,
	};
	const CAMERA: Config = Config {
		width: 640,
		height: 480,
		fps: 15,
		bit_rate: 600_000,
		max_bytes: 128 * 1024,
		profile: Profile::Baseline,
	};

	#[test]
	fn encodes_annex_b_keyframes_when_hardware_is_present() {
		// Virtualized CI runners have no hardware encoder; only verify the stream when one is.
		let Ok(mut encoder) = Encoder::new(SCREEN, SourceFormat::Bgra) else {
			return;
		};
		let mut pixels = vec![0u8; 1280 * 720 * 4];
		for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
			*pixel = [(index % 251) as u8, (index / 1280 % 253) as u8, 90, 255];
		}
		// Pictures come back in submission order, at most a few calls late; drain the rest.
		let mut outputs = Vec::new();
		for frame in 0..8 {
			let encoded = encoder
				.encode(&pixels, (1280, 720), frame == 4)
				.expect("hardware encode");
			if !encoded.0.is_empty() {
				outputs.push(encoded);
			}
		}
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
		while encoder.holding() && std::time::Instant::now() < deadline {
			match encoder.take_ready().expect("hardware encode") {
				Some(encoded) => outputs.push(encoded),
				None => std::thread::sleep(std::time::Duration::from_millis(2)),
			}
		}
		assert!(!encoder.holding(), "every submitted picture answered");
		let mut saw_keyframe = false;
		let mut saw_delta = false;
		for (frame, (data, keyframe)) in outputs.into_iter().enumerate() {
			assert!(data.starts_with(&[0, 0, 0, 1]));
			crate::video::validate_source(&data).expect("valid Annex B");
			assert_eq!(keyframe, crate::video_receive::is_keyframe(&data));
			if keyframe {
				// Parameter sets precede every IDR so a late viewer can decode it alone.
				assert_eq!(data[4] & 0x1f, 7, "SPS first");
				saw_keyframe = true;
			} else {
				saw_delta = true;
			}
			if frame == 4 {
				assert!(keyframe, "forced keyframe honored");
			}
		}
		// Flushing after every picture made AMD's encoder emit only IDRs.
		assert!(saw_keyframe && saw_delta);
		assert!(encoder.encode(&pixels[..1000], (1280, 720), false).is_err());

		{
			let Ok(mut encoder) = Encoder::new(CAMERA, SourceFormat::Rgb) else {
				return;
			};
			let mut pixels = vec![0u8; 640 * 480 * 3];
			for (index, pixel) in pixels.as_chunks_mut::<3>().0.iter_mut().enumerate() {
				*pixel = [(index % 251) as u8, (index / 640 % 253) as u8, 60];
			}
			// The camera sender drops to the latest frame, so every picture must stand alone.
			for _ in 0..4 {
				let (data, keyframe) = encoder
					.encode(&pixels, (640, 480), true)
					.expect("hardware encode");
				if data.is_empty() {
					continue;
				}
				assert!(keyframe && crate::video_receive::is_keyframe(&data));
				assert!(crate::video_receive::has_parameter_sets(&data));
				crate::video::validate_source(&data).expect("valid Annex B");
				assert!(data.len() <= CAMERA.max_bytes);
			}
			// A BGRA-sized buffer is rejected against the packed RGB stride.
			assert!(
				encoder
					.encode(&vec![0; 640 * 480 * 4], (640, 480), true)
					.is_err()
			);
		}
	}
}
