use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSrc;
use objc2::rc::Retained;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_audio_types::{
    AudioBuffer, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat, kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFDictionary, CFRetained};
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMClock, CMSampleBuffer,
};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSError, NSNumber, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCFrameStatus, SCStream, SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput,
    SCStreamOutputType,
};
use tokio::sync::oneshot;

use super::video::Video;
use crate::platform::casting::{Error, Lifecycle};

pub(super) struct Outputs {
    video: Video,
    audio: Option<AppSrc>,
    ended: Mutex<Option<oneshot::Sender<Result<(), Error>>>>,
    lifecycle: Arc<Lifecycle>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SoftscreenStreamOutput"]
    #[ivars = Outputs]
    pub(super) struct Output;
    unsafe impl NSObjectProtocol for Output {}
    impl Output {
        #[unsafe(method(userDidStopStream:))]
        fn user_stopped(&self, _: &SCStream) {
            self.ivars().lifecycle.stopped();
            self.end(Ok(()));
        }
    }
    unsafe impl SCStreamDelegate for Output {
        // macOS can pass a null error.
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _: &SCStream, error: Option<&NSError>) {
            self.ivars().lifecycle.stopped();
            let reason = error
                .filter(|e| !super::stream_error(e, super::SCStreamErrorCode::UserStopped))
                .map_or(Ok(()), |e| Err(e.localizedDescription().to_string().into()));
            self.end(reason);
        }
    }
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let outputs = self.ivars();
            if kind == SCStreamOutputType::Screen {
                match frame_status(sample) {
                    Some(SCFrameStatus::Complete | SCFrameStatus::Started)
                        if unsafe { sample.data_is_ready() } =>
                    {
                        if let Some((width, height, bytes)) = video_frame(sample) {
                            let mut buffer = gst::Buffer::from_mut_slice(bytes);
                            timestamp(&outputs.video.source, sample, &mut buffer);
                            outputs.video.push((width, height), buffer);
                        }
                    }
                    Some(SCFrameStatus::Blank) => {
                        if let Err(error) = outputs.video.blank()
                            && error.downcast_ref::<gst::FlowError>()
                                != Some(&gst::FlowError::Flushing)
                        {
                            self.end(Err(error));
                        }
                    }
                    Some(SCFrameStatus::Suspended) => outputs.video.suspend(),
                    // The delegate supplies the reason when the stream stops.
                    Some(SCFrameStatus::Stopped) => outputs.video.suspend(),
                    _ => {}
                }
            } else if kind == SCStreamOutputType::Audio
                && unsafe { sample.data_is_ready() }
                && let Some(audio) = &outputs.audio
            {
                match audio_frame(sample) {
                    Some(mut buffer) => {
                        timestamp(audio, sample, &mut buffer);
                        let _ = audio.push_buffer(buffer);
                    }
                    None if unsafe { sample.num_samples() } > 0 => {
                        self.end(Err("Could not read captured audio.".into()))
                    }
                    None => {}
                }
            }
        }
    }
);

impl Output {
    pub(super) fn new(
        video: Video,
        audio: Option<AppSrc>,
        ended: oneshot::Sender<Result<(), Error>>,
        lifecycle: Arc<Lifecycle>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Outputs {
            video,
            audio,
            ended: Mutex::new(Some(ended)),
            lifecycle,
        });
        unsafe { msg_send![super(this), init] }
    }
    pub(super) fn end(&self, reason: Result<(), Error>) {
        if let Some(send) = self.ivars().ended.lock().unwrap().take() {
            let _ = send.send(reason);
        }
    }

    pub(super) fn repeat_if_idle(&self) {
        self.ivars().video.repeat_if_idle();
    }
}

fn timestamp(source: &AppSrc, sample: &CMSampleBuffer, buffer: &mut gst::Buffer) {
    if let Some(now) = source.current_running_time() {
        // ScreenCaptureKit timestamps both tracks on the host clock. Subtract the
        // age of this sample to preserve their offset on the pipeline clock.
        let age = unsafe {
            CMClock::host_time_clock().time().seconds() - sample.presentation_time_stamp().seconds()
        };
        if age.is_finite() {
            let age = gst::ClockTime::from_nseconds((age.max(0.0) * 1e9) as u64);
            buffer.make_mut().set_pts(now.saturating_sub(age));
        }
    }
}

fn frame_status(sample: &CMSampleBuffer) -> Option<SCFrameStatus> {
    unsafe {
        let attachments = sample.sample_attachments_array(false)?;
        if attachments.count() == 0 {
            return None;
        }
        let info = attachments
            .value_at_index(0)
            .cast::<CFDictionary>()
            .as_ref()?;
        let status = info
            .value(ptr::from_ref(SCStreamFrameInfoStatus).cast())
            .cast::<NSNumber>()
            .as_ref()?;
        Some(SCFrameStatus(status.integerValue()))
    }
}

fn video_frame(sample: &CMSampleBuffer) -> Option<(usize, usize, Vec<u8>)> {
    unsafe {
        let image = sample.image_buffer()?;
        if CVPixelBufferGetPixelFormatType(&image) != kCVPixelFormatType_32BGRA {
            return None;
        }
        let width = CVPixelBufferGetWidth(&image);
        let height = CVPixelBufferGetHeight(&image);
        let row = width.checked_mul(4)?;
        let stride = CVPixelBufferGetBytesPerRow(&image);
        if row == 0 || height == 0 || stride < row {
            return None;
        }
        let length = stride.checked_mul(height)?;
        let mut bytes = Vec::with_capacity(row.checked_mul(height)?);
        let flags = CVPixelBufferLockFlags::ReadOnly;
        if CVPixelBufferLockBaseAddress(&image, flags) != 0 {
            return None;
        }
        let base = CVPixelBufferGetBaseAddress(&image).cast::<u8>();
        if !base.is_null() {
            for pixels in std::slice::from_raw_parts(base, length).chunks_exact(stride) {
                bytes.extend_from_slice(&pixels[..row]);
            }
        }
        CVPixelBufferUnlockBaseAddress(&image, flags);
        (!bytes.is_empty()).then_some((width, height, bytes))
    }
}

// CoreAudio uses a trailing array in AudioBufferList. Stereo needs room for
// two entries when ScreenCaptureKit supplies separate left and right planes.
#[repr(C)]
struct StereoBuffers {
    count: u32,
    buffers: [AudioBuffer; 2],
}

fn audio_frame(sample: &CMSampleBuffer) -> Option<gst::Buffer> {
    unsafe {
        let description = sample.format_description()?;
        let format = CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref()?;
        if format.mFormatID != kAudioFormatLinearPCM
            || format.mFormatFlags & (kAudioFormatFlagIsFloat | kAudioFormatFlagIsBigEndian)
                != kAudioFormatFlagIsFloat
            || format.mBitsPerChannel != 32
            || format.mChannelsPerFrame != 2
            || format.mSampleRate != 48000.0
        {
            return None;
        }
        let frames = usize::try_from(sample.num_samples()).ok()?;
        let channel_bytes = frames.checked_mul(4)?;
        let mut list = MaybeUninit::<StereoBuffers>::zeroed();
        let mut backing = ptr::null_mut();
        let status = sample.audio_buffer_list_with_retained_block_buffer(
            ptr::null_mut(),
            list.as_mut_ptr().cast(),
            size_of::<StereoBuffers>(),
            None,
            None,
            0,
            &mut backing,
        );
        let _backing = CFRetained::from_raw(NonNull::new(backing)?);
        if status != 0 {
            return None;
        }
        let list = list.assume_init();
        let samples = |buffer: &AudioBuffer, channels: u32| {
            let length = channel_bytes.checked_mul(channels as usize)?;
            if buffer.mNumberChannels != channels
                || buffer.mData.is_null()
                || (buffer.mDataByteSize as usize) < length
            {
                return None;
            }
            Some(std::slice::from_raw_parts(
                buffer.mData.cast::<u8>(),
                length,
            ))
        };
        let bytes = match list.count {
            1 => samples(&list.buffers[0], 2)?.to_vec(),
            2 => {
                let left = samples(&list.buffers[0], 1)?;
                let right = samples(&list.buffers[1], 1)?;
                let mut interleaved = Vec::with_capacity(channel_bytes.checked_mul(2)?);
                for (l, r) in left.as_chunks::<4>().0.iter().zip(right.as_chunks::<4>().0) {
                    interleaved.extend_from_slice(l);
                    interleaved.extend_from_slice(r);
                }
                interleaved
            }
            _ => return None,
        };
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        buffer
            .make_mut()
            .set_duration(gst::ClockTime::from_nseconds(
                frames as u64 * 1_000_000_000 / 48_000,
            ));
        Some(buffer)
    }
}
