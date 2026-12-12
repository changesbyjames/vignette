//! Keep libavcodec's decoder, including its default format negotiation. When the decoder
//! advertises a usable device, give it one and accept both software and hardware frames.

use std::ptr;

use ffmpeg::codec::{Context, Id, Parameters};
use ffmpeg::ffi::{self, AVHWDeviceType};
use ffmpeg::frame::Video;
use ffmpeg_next as ffmpeg;

pub(super) struct Decoder {
    inner: ffmpeg::decoder::Video,
    fallback: Option<Parameters>,
    map: bool,
    reported: Option<ffmpeg::format::Pixel>,
}

impl Decoder {
    pub(super) fn open(parameters: Parameters) -> Result<Self, ffmpeg::Error> {
        let mode = std::env::var("VIGNETTE_HW_DECODE").unwrap_or_default();
        if parameters.id() == Id::H264 && use_device(&mode, &parameters) {
            let mut context = Context::from_parameters(parameters.clone())?;
            if attach_device(&mut context) {
                match context.decoder().video() {
                    Ok(mut inner) => {
                        // A live probe can leave us in the middle of a GOP. Let libavcodec
                        // parse the headers without handing unusable deltas to the device.
                        inner.skip_frame(ffmpeg::Discard::NonKey);
                        return Ok(Self {
                            inner,
                            fallback: Some(parameters.clone()),
                            map: mode != "transfer",
                            reported: None,
                        });
                    }
                    Err(error) => tracing::debug!("cannot open accelerated decoder: {error}"),
                }
            }
        }
        Self::software(parameters)
    }

    fn software(parameters: Parameters) -> Result<Self, ffmpeg::Error> {
        let inner = Context::from_parameters(parameters)?.decoder().video()?;
        Ok(Self { inner, fallback: None, map: false, reported: None })
    }

    pub(super) fn flush(&mut self) {
        self.inner.flush();
    }

    pub(super) fn send_eof(&mut self) -> Result<(), ffmpeg::Error> {
        self.inner.send_eof()
    }

    pub(super) fn send_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        if self.fallback.is_some() && self.reported.is_none() && packet.is_key() {
            self.inner.skip_frame(ffmpeg::Discard::Default);
        }
        match self.inner.send_packet(packet) {
            Err(ffmpeg::Error::External) if self.fallback.is_some() => {
                self.retry_software(ffmpeg::Error::External)?;
                self.inner.send_packet(packet)
            }
            result => result,
        }
    }

    fn retry_software(&mut self, error: ffmpeg::Error) -> Result<(), ffmpeg::Error> {
        let parameters = self.fallback.take().ok_or(error)?;
        tracing::warn!("hardware decoding failed: {error}, resuming in software at the next keyframe");
        *self = Self::software(parameters)?;
        Ok(())
    }

    pub(super) fn receive_frame(&mut self, frame: &mut Video) -> Result<(), ffmpeg::Error> {
        if let Err(error) = self.inner.receive_frame(frame) {
            if error == ffmpeg::Error::External && self.fallback.is_some() {
                self.retry_software(error)?;
            }
            return Err(error);
        }
        let format = frame.format();
        if self.fallback.is_some() && device_frame(frame) {
            match readable(frame, &mut self.map) {
                Ok(owned) => *frame = owned,
                Err(error) => {
                    self.retry_software(error)?;
                    return Err(error);
                }
            }
        }
        if self.reported != Some(format) {
            // Some demuxers cannot flag a key packet, but the decoder found one.
            self.inner.skip_frame(ffmpeg::Discard::Default);
            self.reported = Some(format);
            tracing::info!(
                "decoded {format:?} as {:?}, direct map: {}",
                frame.format(),
                self.map && format != frame.format()
            );
        }
        Ok(())
    }
}

#[allow(unsafe_code)]
fn use_device(mode: &str, parameters: &Parameters) -> bool {
    match mode {
        "auto" | "transfer" => true,
        // Device startup and surface retention can outweigh the CPU saving on small
        // sources. Keep unmeasured backends and unknown dimensions opt-in.
        "" if cfg!(target_os = "macos") => {
            // SAFETY: stream parameters are live and immutable for this borrow.
            let p = unsafe { &*parameters.as_ptr() };
            p.width > 0 && p.height > 0 && i64::from(p.width) * i64::from(p.height) >= 1920 * 1080
        }
        _ => false,
    }
}

/// Only supply a device for a configuration the decoder can set up itself. Its default
/// get_format selects the matching pixel format and can retry with a software format.
#[allow(unsafe_code)]
fn attach_device(context: &mut Context) -> bool {
    let device = if cfg!(target_os = "macos") {
        AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX
    } else if cfg!(target_os = "windows") {
        AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA
    } else if cfg!(target_os = "linux") {
        AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
    } else {
        return false;
    };
    let Some(codec) = ffmpeg::decoder::find(context.id()) else { return false };
    // SAFETY: FFmpeg owns the static configuration table. The fresh, unopened context has
    // no device yet. On success the codec context owns the returned AVBufferRef, including
    // when opening fails. FFmpeg frees it with the context.
    unsafe {
        for i in 0.. {
            let Some(config) = ffi::avcodec_get_hw_config(codec.as_ptr(), i).as_ref() else { break };
            if config.device_type != device || config.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 == 0
            {
                continue;
            }
            let status = ffi::av_hwdevice_ctx_create(
                &raw mut (*context.as_mut_ptr()).hw_device_ctx,
                device,
                ptr::null(),
                ptr::null_mut(),
                0,
            );
            if status < 0 {
                tracing::debug!("cannot open {device:?}: {}", ffmpeg::Error::from(status));
            }
            return status >= 0;
        }
    }
    false
}

#[allow(unsafe_code)]
fn device_frame(frame: &Video) -> bool {
    // SAFETY: the received frame is live for this borrow.
    unsafe { !(*frame.as_ptr()).hw_frames_ctx.is_null() }
}

/// A mapped AVFrame keeps its source alive and unmaps on drop, including when queued
/// work is superseded. Other devices may only offer a transfer. Download those frames
/// before queueing so a fixed-size decoder pool cannot be exhausted by read-ahead.
#[allow(unsafe_code)]
fn readable(frame: &Video, map: &mut bool) -> Result<Video, ffmpeg::Error> {
    // SAFETY: the source is a hardware frame and each destination is a fresh, empty
    // AVFrame. Both frames remain live across each call and own their respective buffers.
    unsafe {
        if *map {
            let mut mapped = Video::empty();
            let flags = ffi::AV_HWFRAME_MAP_READ as i32 | ffi::AV_HWFRAME_MAP_DIRECT as i32;
            if ffi::av_hwframe_map(mapped.as_mut_ptr(), frame.as_ptr(), flags) >= 0 {
                return Ok(mapped);
            }
            *map = false;
        }
        let mut copy = Video::empty();
        let status = ffi::av_hwframe_transfer_data(copy.as_mut_ptr(), frame.as_ptr(), 0);
        if status < 0 {
            return Err(ffmpeg::Error::from(status));
        }
        let status = ffi::av_frame_copy_props(copy.as_mut_ptr(), frame.as_ptr());
        if status < 0 {
            return Err(ffmpeg::Error::from(status));
        }
        Ok(copy)
    }
}
