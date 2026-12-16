use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use zerocast_protocol::VideoCodec;
use tracing::{debug, info, warn};
use windows::Win32::{
    Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, IMFActivate,
        IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
        METransformHaveOutput, METransformNeedInput, MF_E_NOTACCEPTING,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
        MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGISurfaceBuffer,
        MFCreateMemoryBuffer, MFCreateMediaType, MFCreateSample, MFMediaType_Video, MFTEnumEx,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
        MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFSampleExtension_CleanPoint,
        MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
        eAVEncCommonRateControlMode_CBR,
    },
    Graphics::Direct3D11::ID3D11Texture2D,
    System::Com::CoTaskMemFree,
};
use windows_core::{GUID, Interface, VARIANT};

use crate::{D3D11Context, EncodedVideoFrame, GpuNv12Frame, MediaError, VideoEncoder, ensure_mf_started};

/// Configuration for [`MfVideoEncoder`].
#[derive(Debug, Clone)]
pub struct MfEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: VideoCodec,
}

/// Low-latency Windows Media Foundation H.264/HEVC encoder (HW MFT preferred, sync/async safe).
pub struct MfVideoEncoder {
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    need_input_count: usize,
    provides_output_samples: bool,
    output_buf_size: u32,
    config: MfEncoderConfig,
    frame_seq: u32,
    idr_pending: AtomicBool,
}

unsafe impl Send for MfVideoEncoder {}

impl MfVideoEncoder {
    pub fn new(ctx: &D3D11Context, config: MfEncoderConfig) -> Result<Self, MediaError> {
        ensure_mf_started();
        let width = (config.width & !1).max(2);
        let height = (config.height & !1).max(2);
        let cfg = MfEncoderConfig {
            width,
            height,
            ..config
        };

        let out_subtype = match cfg.codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };

        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: out_subtype,
        };

        // Try hardware encoders first, then sync/async software fallbacks if needed.
        let attempts = [
            MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        ];

        let mut last_err = MediaError::EncoderInit("no matching encoder MFT found".into());
        for flags in attempts {
            match Self::try_init_with_flags(ctx, &cfg, &in_info, &out_info, flags as u32) {
                Ok(enc) => return Ok(enc),
                Err(err) => {
                    warn!(?err, flags, "encoder MFT attempt failed");
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    fn try_init_with_flags(
        ctx: &D3D11Context,
        cfg: &MfEncoderConfig,
        in_info: &MFT_REGISTER_TYPE_INFO,
        out_info: &MFT_REGISTER_TYPE_INFO,
        flags: u32,
    ) -> Result<Self, MediaError> {
        unsafe {
            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;

            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG(flags as i32),
                Some(in_info),
                Some(out_info),
                &mut activates_ptr,
                &mut count,
            )?;

            if count == 0 || activates_ptr.is_null() {
                return Err(MediaError::EncoderInit("MFTEnumEx returned 0 encoders".into()));
            }

            let activates = std::slice::from_raw_parts(activates_ptr, count as usize);
            for act in activates.iter().flatten() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>()
                    && let Ok(enc) = Self::configure_mft(ctx, cfg, mft, out_info.guidSubtype)
                {
                    CoTaskMemFree(Some(activates_ptr.cast()));
                    return Ok(enc);
                }
                let _ = act.ShutdownObject();
            }

            CoTaskMemFree(Some(activates_ptr.cast()));
            Err(MediaError::EncoderInit(
                "all enumerated encoder MFTs failed configuration".into(),
            ))
        }
    }

    fn configure_mft(
        ctx: &D3D11Context,
        cfg: &MfEncoderConfig,
        transform: IMFTransform,
        out_subtype: GUID,
    ) -> Result<Self, MediaError> {
        unsafe {
            let mut is_async = false;
            let mut event_gen = None;
            if let Ok(attrs) = transform.GetAttributes()
                && attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
            {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                is_async = true;
                event_gen = Some(transform.cast::<IMFMediaEventGenerator>()?);
            }

            // Bind D3D11 device manager for zero-copy GPU texture encoding (best effort on SW fallback).
            let raw_mgr = Interface::as_raw(&ctx.dxgi_manager) as usize;
            if let Err(err) = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr) {
                debug!(?err, "MFT_MESSAGE_SET_D3D_MANAGER rejected by encoder MFT");
            }

            // Configure mandatory Pitfall 2 low-latency ICodecAPI settings (best-effort per property).
            if let Ok(codec_api) = transform.cast::<windows::Win32::Media::MediaFoundation::ICodecAPI>() {
                let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncMPVDefaultBPictureCount,
                    &VARIANT::from(0u32),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(cfg.bitrate_bps),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonQualityVsSpeed,
                    &VARIANT::from(0u32),
                );
            }

            // Output media type MUST be set before input media type on MF video encoders.
            let out_type: IMFMediaType = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &out_subtype)?;
            out_type.SetUINT64(
                &MF_MT_FRAME_SIZE,
                pack_u32_pair(cfg.width, cfg.height),
            )?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps, 1))?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            transform.SetOutputType(0, &out_type, 0)?;

            // Input media type (NV12).
            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(cfg.width, cfg.height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(cfg.fps, 1))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            transform.SetInputType(0, &in_type, 0)?;

            let out_stream_info = transform.GetOutputStreamInfo(0).unwrap_or_default();
            let provides_output_samples =
                (out_stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            let output_buf_size = out_stream_info.cbSize.max(1024 * 1024);

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            info!(
                width = cfg.width,
                height = cfg.height,
                fps = cfg.fps,
                codec = ?cfg.codec,
                is_async,
                "Media Foundation video encoder initialized"
            );

            Ok(Self {
                transform,
                event_gen,
                is_async,
                need_input_count: 0,
                provides_output_samples,
                output_buf_size,
                config: cfg.clone(),
                frame_seq: 0,
                idr_pending: AtomicBool::new(true),
            })
        }
    }

    pub fn config(&self) -> &MfEncoderConfig {
        &self.config
    }

    pub fn request_idr(&self) {
        self.idr_pending.store(true, Ordering::Release);
    }

    /// Encodes one GPU-resident NV12 texture with zero CPU pixel copy.
    pub fn encode_nv12(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        pts_us: u64,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError> {
        unsafe {
            let want_idr = force_idr || self.idr_pending.swap(false, Ordering::AcqRel);
            if want_idr
                && let Ok(codec_api) =
                    self.transform
                        .cast::<windows::Win32::Media::MediaFoundation::ICodecAPI>()
            {
                let _ = codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }

            let buffer: IMFMediaBuffer =
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                    .map_err(|e| MediaError::CodecError(format!("MFCreateDXGISurfaceBuffer: {e}")))?;
            let mut tex_desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
            nv12_tex.GetDesc(&mut tex_desc);
            let _ = buffer.SetCurrentLength((tex_desc.Width * tex_desc.Height * 3) / 2);

            let sample: IMFSample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime((pts_us * 10) as i64)?;
            let dur_100ns = 10_000_000i64 / self.config.fps.max(1) as i64;
            sample.SetSampleDuration(dur_100ns)?;

            if self.is_async {
                let ev_gen = self
                    .event_gen
                    .as_ref()
                    .ok_or_else(|| MediaError::CodecError("missing IMFMediaEventGenerator".into()))?
                    .clone();

                // Wait until encoder signals it wants input if our budget is 0.
                while self.need_input_count == 0 {
                    let ev = ev_gen
                        .GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| MediaError::CodecError(format!("GetEvent(need_input): {e}")))?;
                    let ev_type = ev.GetType()?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_count += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        // Drain stray output first.
                        let _ = self.pull_output_sample()?;
                    }
                }

                self.need_input_count -= 1;
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| MediaError::CodecError(format!("async ProcessInput: {e}")))?;

                // Drain until METransformHaveOutput arrives for low-latency 1-in/1-out operation.
                loop {
                    let ev = ev_gen
                        .GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| MediaError::CodecError(format!("GetEvent(have_output): {e}")))?;
                    let ev_type = ev.GetType()?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_count += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        return self.pull_output_sample();
                    }
                }
            } else {
                match self.transform.ProcessInput(0, &sample, 0) {
                    Ok(()) => {}
                    Err(err) if err.code() == MF_E_NOTACCEPTING => {
                        let out = self.pull_output_sample()?;
                        self.transform
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e| MediaError::CodecError(format!("sync ProcessInput retry: {e}")))?;
                        return Ok(out);
                    }
                    Err(err) => {
                        return Err(MediaError::CodecError(format!("sync ProcessInput: {err}")));
                    }
                }
                self.pull_output_sample()
            }
        }
    }

    unsafe fn pull_output_sample(&mut self) -> Result<Option<EncodedVideoFrame>, MediaError> {
        unsafe {
            let allocated_sample = if !self.provides_output_samples {
                let s: IMFSample = MFCreateSample()?;
                let buf = MFCreateMemoryBuffer(self.output_buf_size)?;
                s.AddBuffer(&buf)?;
                Some(s)
            } else {
                None
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(allocated_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];

            let mut status = 0u32;
            let res = self.transform.ProcessOutput(0, &mut out_buf, &mut status);

            let out_sample = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
            let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

            match res {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(err) => {
                    return Err(MediaError::CodecError(format!("ProcessOutput: {err}")));
                }
            }

            let Some(sample) = out_sample else {
                return Ok(None);
            };

            let is_keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let pts_us = (sample.GetSampleTime().unwrap_or(0).max(0) as u64) / 10;

            let contiguous = sample.ConvertToContiguousBuffer()?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            contiguous.Lock(&mut ptr, None, Some(&mut cur_len))?;
            let data = if cur_len > 0 && !ptr.is_null() {
                Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, cur_len as usize))
            } else {
                Bytes::new()
            };
            let _ = contiguous.Unlock();

            if data.is_empty() {
                return Ok(None);
            }

            self.frame_seq = self.frame_seq.wrapping_add(1);
            Ok(Some(EncodedVideoFrame {
                frame_id: self.frame_seq,
                pts_us,
                is_keyframe,
                codec: self.config.codec,
                data,
            }))
        }
    }
}

impl VideoEncoder for MfVideoEncoder {
    fn encode_gpu_nv12(
        &mut self,
        frame: &GpuNv12Frame,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError> {
        self.encode_nv12(&frame.texture, frame.pts_us, force_idr)
    }

    fn request_idr(&mut self) {
        MfVideoEncoder::request_idr(self);
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

#[inline]
pub(crate) fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
pub(crate) fn unpack_u32_pair(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, (val & 0xFFFF_FFFF) as u32)
}
