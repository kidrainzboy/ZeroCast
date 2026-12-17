use std::{collections::VecDeque, sync::atomic::{AtomicBool, Ordering}};

use bytes::Bytes;
use zerocast_protocol::VideoCodec;
use tracing::{debug, info, warn};
use windows::Win32::{
    Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, IMFActivate,
        IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, MEError,
        METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
        MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE,
        MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
        MFCreateDXGISurfaceBuffer, MFCreateMemoryBuffer, MFCreateMediaType, MFCreateSample,
        MFMediaType_Video, MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID,
        MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFSampleExtension_CleanPoint,
        MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
        eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Main,
    },
    Graphics::Direct3D11::ID3D11Texture2D,
    System::Com::CoTaskMemFree,
};
use windows_core::{GUID, Interface, VARIANT};

use crate::{
    CpuNv12Frame, D3D11Context, EncodedVideoFrame, GpuNv12Frame, MediaError, Nv12StagingReader,
    VideoEncoder, ensure_com_mta, ensure_mf_started,
};

/// Encoder initialization strategy used by [`MfVideoEncoder::new_with_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderMode {
    /// Try D3D-aware HW -> CPU-staged HW -> Software MFT.
    Auto,
    /// D3D11 zero-copy hardware MFT bound to the capture adapter.
    HardwareZeroCopy,
    /// Hardware MFT fed via CPU-staged NV12 memory buffers (avoids hybrid GPU D3D conflicts).
    HardwareCpuStaged,
    /// Software Media Foundation MFT (`CMSH264EncoderMFT`).
    Software,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AnnexBInfo {
    pub has_param_sets: bool,
    pub has_idr: bool,
    pub param_sets_bytes: Vec<u8>,
}

/// Scans an Annex-B H.264/HEVC elementary stream for parameter sets (VPS/SPS/PPS) and IDR/IRAP NALs.
pub(crate) fn inspect_annex_b(codec: VideoCodec, data: &[u8]) -> AnnexBInfo {
    let mut nals: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let mut cur_sc_start: Option<usize> = None;
    let mut cur_nal_start: Option<usize> = None;

    while i + 2 < data.len() {
        let sc_len = if i + 3 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let (Some(sc_start), Some(nal_start)) = (cur_sc_start, cur_nal_start)
                && nal_start < i
            {
                nals.push((sc_start, i));
            }
            cur_sc_start = Some(i);
            cur_nal_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }
    if let (Some(sc_start), Some(nal_start)) = (cur_sc_start, cur_nal_start)
        && nal_start < data.len()
    {
        nals.push((sc_start, data.len()));
    }

    let mut seen_vps = false;
    let mut seen_sps = false;
    let mut seen_pps = false;
    let mut has_idr = false;
    let mut param_sets_bytes = Vec::new();

    for (sc_start, nal_end) in nals {
        let sc_len = if data.get(sc_start..sc_start + 4) == Some(&[0, 0, 0, 1]) {
            4
        } else {
            3
        };
        let nal_start = sc_start + sc_len;
        if nal_start >= nal_end {
            continue;
        }
        let header = data[nal_start];
        match codec {
            VideoCodec::H264 => {
                let nal_type = header & 0x1F;
                match nal_type {
                    7 => {
                        seen_sps = true;
                        param_sets_bytes.extend_from_slice(&data[sc_start..nal_end]);
                    }
                    8 => {
                        seen_pps = true;
                        param_sets_bytes.extend_from_slice(&data[sc_start..nal_end]);
                    }
                    5 => has_idr = true,
                    _ => {}
                }
            }
            VideoCodec::Hevc => {
                let nal_type = (header >> 1) & 0x3F;
                match nal_type {
                    32 => {
                        seen_vps = true;
                        param_sets_bytes.extend_from_slice(&data[sc_start..nal_end]);
                    }
                    33 => {
                        seen_sps = true;
                        param_sets_bytes.extend_from_slice(&data[sc_start..nal_end]);
                    }
                    34 => {
                        seen_pps = true;
                        param_sets_bytes.extend_from_slice(&data[sc_start..nal_end]);
                    }
                    19..=21 => has_idr = true,
                    _ => {}
                }
            }
        }
    }

    let has_param_sets = match codec {
        VideoCodec::H264 => seen_sps && seen_pps,
        VideoCodec::Hevc => seen_vps && seen_sps && seen_pps,
    };

    AnnexBInfo {
        has_param_sets,
        has_idr,
        param_sets_bytes,
    }
}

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
    d3d_aware: bool,
    staging_reader: Option<Nv12StagingReader>,
    need_input_count: usize,
    provides_output_samples: bool,
    output_buf_size: u32,
    config: MfEncoderConfig,
    frame_seq: u32,
    idr_pending: AtomicBool,
    cached_param_sets: Vec<u8>,
    stall_timeouts: u32,
    logged_first_frame: bool,
    pending_outputs: VecDeque<EncodedVideoFrame>,
}

unsafe impl Send for MfVideoEncoder {}

impl MfVideoEncoder {
    pub fn new(ctx: &D3D11Context, config: MfEncoderConfig) -> Result<Self, MediaError> {
        Self::new_with_mode(ctx, config, EncoderMode::Auto)
    }

    pub fn new_with_mode(
        ctx: &D3D11Context,
        config: MfEncoderConfig,
        mode: EncoderMode,
    ) -> Result<Self, MediaError> {
        Self::init_internal(Some(ctx), config, mode)
    }

    /// Initializes a software Media Foundation encoder without requiring a D3D11 hardware device.
    pub fn new_software_cpu_only(config: MfEncoderConfig) -> Result<Self, MediaError> {
        Self::init_internal(None, config, EncoderMode::Software)
    }

    fn init_internal(
        ctx: Option<&D3D11Context>,
        config: MfEncoderConfig,
        mode: EncoderMode,
    ) -> Result<Self, MediaError> {
        ensure_com_mta();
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

        let hw_flags = (MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
        let sw_flags = (MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_ASYNCMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
        let sw_sync_only_flags = (MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;

        // Try D3D-aware HW encoder on the capture adapter first, then CPU-backed HW, then SW fallback.
        let attempts: Vec<(u32, bool, bool)> = match mode {
            EncoderMode::Auto if ctx.is_some() => vec![
                (hw_flags, true, true),
                (hw_flags, false, false),
                (sw_flags, false, false),
            ],
            EncoderMode::HardwareZeroCopy if ctx.is_some() => vec![(hw_flags, true, true)],
            EncoderMode::HardwareCpuStaged | EncoderMode::Auto | EncoderMode::HardwareZeroCopy
                if ctx.is_some() =>
            {
                vec![(hw_flags, false, false)]
            }
            EncoderMode::Software
            | EncoderMode::Auto
            | EncoderMode::HardwareZeroCopy
            | EncoderMode::HardwareCpuStaged => {
                vec![(sw_sync_only_flags, false, false), (sw_flags, false, false)]
            }
        };

        let mut last_err = MediaError::EncoderInit("no matching encoder MFT found".into());
        for (flags, allow_d3d, require_d3d) in attempts {
            match Self::try_init_with_flags(
                ctx,
                &cfg,
                &in_info,
                &out_info,
                flags,
                allow_d3d,
                require_d3d,
            ) {
                Ok(enc) => return Ok(enc),
                Err(err) => {
                    warn!(?err, flags, allow_d3d, require_d3d, "encoder MFT attempt failed");
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    fn try_init_with_flags(
        ctx: Option<&D3D11Context>,
        cfg: &MfEncoderConfig,
        in_info: &MFT_REGISTER_TYPE_INFO,
        out_info: &MFT_REGISTER_TYPE_INFO,
        flags: u32,
        allow_d3d: bool,
        require_d3d: bool,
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
            let target_luid = if allow_d3d {
                ctx.and_then(D3D11Context::adapter_luid_u64)
            } else {
                None
            };
            let mut ordered: Vec<&IMFActivate> = activates.iter().flatten().collect();
            if let Some(luid) = target_luid {
                ordered.sort_by_key(|act| {
                    if act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok() == Some(luid) {
                        0u8
                    } else {
                        1u8
                    }
                });
            }

            for act in ordered {
                if require_d3d
                    && let Some(luid) = target_luid
                    && let Ok(act_luid) = act.GetUINT64(&MFT_ENUM_ADAPTER_LUID)
                    && act_luid != luid
                {
                    debug!(
                        expected_luid = luid,
                        actual_luid = act_luid,
                        "skipping zero-copy HW encoder MFT on different GPU adapter"
                    );
                    continue;
                }
                if let Ok(mft) = act.ActivateObject::<IMFTransform>()
                    && let Ok(enc) = Self::configure_mft(
                        ctx,
                        cfg,
                        mft,
                        out_info.guidSubtype,
                        allow_d3d,
                        require_d3d,
                    )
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
        ctx: Option<&D3D11Context>,
        cfg: &MfEncoderConfig,
        transform: IMFTransform,
        out_subtype: GUID,
        allow_d3d: bool,
        require_d3d: bool,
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

            // Bind D3D11 device manager for zero-copy GPU texture encoding (skip when CPU-staged).
            let d3d_aware = if allow_d3d
                && let Some(d3d_ctx) = ctx
            {
                let raw_mgr = Interface::as_raw(&d3d_ctx.dxgi_manager) as usize;
                let ok = transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
                    .is_ok();
                if !ok {
                    debug!("MFT_MESSAGE_SET_D3D_MANAGER rejected by encoder MFT");
                    if require_d3d {
                        return Err(MediaError::EncoderInit(
                            "HW encoder MFT rejected capture D3D11 manager".into(),
                        ));
                    }
                }
                ok
            } else {
                if require_d3d {
                    return Err(MediaError::EncoderInit(
                        "D3D11 context required for zero-copy HW encoder".into(),
                    ));
                }
                false
            };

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
            let build_out_type = |with_profile: bool| -> Result<IMFMediaType, MediaError> {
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
                if with_profile && cfg.codec == VideoCodec::H264 {
                    out_type.SetUINT32(
                        &MF_MT_MPEG2_PROFILE,
                        eAVEncH264VProfile_Main.0 as u32,
                    )?;
                }
                Ok(out_type)
            };

            let out_with_profile = build_out_type(cfg.codec == VideoCodec::H264)?;
            if transform.SetOutputType(0, &out_with_profile, 0).is_err() {
                let out_plain = build_out_type(false)?;
                transform.SetOutputType(0, &out_plain, 0)?;
            }

            let mut cached_param_sets = Vec::new();
            if let Ok(cur_out) = transform.GetOutputCurrentType(0)
                && let Ok(blob_len) = cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
                && blob_len > 0
            {
                let mut hdr_bytes = vec![0u8; blob_len as usize];
                if cur_out
                    .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut hdr_bytes, None)
                    .is_ok()
                {
                    let info = inspect_annex_b(cfg.codec, &hdr_bytes);
                    if !info.param_sets_bytes.is_empty() {
                        cached_param_sets = info.param_sets_bytes;
                    }
                }
            }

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
                d3d_aware,
                "Media Foundation video encoder initialized"
            );

            let staging_reader = if d3d_aware {
                None
            } else {
                ctx.map(Nv12StagingReader::new)
            };
            Ok(Self {
                transform,
                event_gen,
                is_async,
                d3d_aware,
                staging_reader,
                need_input_count: 0,
                provides_output_samples,
                output_buf_size,
                config: cfg.clone(),
                frame_seq: 0,
                idr_pending: AtomicBool::new(true),
                cached_param_sets,
                stall_timeouts: 0,
                logged_first_frame: false,
                pending_outputs: VecDeque::new(),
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
            let buffer: IMFMediaBuffer = if self.d3d_aware {
                let buf: IMFMediaBuffer =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                        .map_err(|e| MediaError::CodecError(format!("MFCreateDXGISurfaceBuffer: {e}")))?;
                let mut tex_desc =
                    windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
                nv12_tex.GetDesc(&mut tex_desc);
                let _ = buf.SetCurrentLength((tex_desc.Width * tex_desc.Height * 3) / 2);
                buf
            } else {
                let reader = self
                    .staging_reader
                    .as_mut()
                    .ok_or_else(|| MediaError::CodecError("missing Nv12StagingReader".into()))?;
                let cpu = reader.read_nv12(nv12_tex, 0, pts_us)?;
                self.build_cpu_nv12_buffer(&cpu)?
            };
            self.encode_buffer(buffer, pts_us, force_idr)
        }
    }

    /// Encodes a CPU-resident NV12 frame directly (used by pure-CPU GDI fallback).
    pub fn encode_cpu_nv12(
        &mut self,
        cpu: &CpuNv12Frame,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError> {
        let buffer = unsafe { self.build_cpu_nv12_buffer(cpu)? };
        self.encode_buffer(buffer, cpu.pts_us, force_idr)
    }

    unsafe fn build_cpu_nv12_buffer(
        &self,
        cpu: &CpuNv12Frame,
    ) -> Result<IMFMediaBuffer, MediaError> {
        unsafe {
            let w = self.config.width.min(cpu.width) as usize;
            let h = self.config.height.min(cpu.height) as usize;
            if w < 2 || h < 2 {
                return Err(MediaError::CodecError("invalid CPU NV12 frame dimensions".into()));
            }
            let total_len = (w * h * 3) / 2;
            let buf = MFCreateMemoryBuffer(total_len as u32)?;
            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut dst_ptr, None, None)?;
            for row in 0..h {
                let src_off = row * cpu.y_stride;
                std::ptr::copy_nonoverlapping(
                    cpu.y_plane.as_ptr().add(src_off),
                    dst_ptr.add(row * w),
                    w,
                );
            }
            let uv_dst = dst_ptr.add(w * h);
            for row in 0..(h / 2) {
                let src_off = row * cpu.uv_stride;
                std::ptr::copy_nonoverlapping(
                    cpu.uv_plane.as_ptr().add(src_off),
                    uv_dst.add(row * w),
                    w,
                );
            }
            buf.Unlock()?;
            buf.SetCurrentLength(total_len as u32)?;
            Ok(buf)
        }
    }

    fn encode_buffer(
        &mut self,
        buffer: IMFMediaBuffer,
        pts_us: u64,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError> {
        unsafe {
            if let Some(buffered) = self.pending_outputs.pop_front() {
                // Keep caller drained without starving if MFT emitted multiple outputs on one tick.
                if self.is_async && let Some(ev_gen) = self.event_gen.clone() {
                    let no_wait = windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(1);
                    let _ = self.drain_async_events(&ev_gen, no_wait);
                }
                return Ok(Some(buffered));
            }

            let want_idr = force_idr || self.idr_pending.swap(false, Ordering::AcqRel);
            if want_idr
                && let Ok(codec_api) =
                    self.transform
                        .cast::<windows::Win32::Media::MediaFoundation::ICodecAPI>()
            {
                let _ = codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }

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
                let no_wait =
                    windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(1);

                self.drain_async_events(&ev_gen, no_wait)?;

                // Poll non-blocking until encoder signals it wants input (bounded to prevent deadlock).
                if self.need_input_count == 0 {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(250);
                    while self.need_input_count == 0 && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        self.drain_async_events(&ev_gen, no_wait)?;
                    }
                }
                if self.need_input_count == 0 {
                    return Err(MediaError::CodecError(
                        "async encoder timed out waiting for METransformNeedInput".into(),
                    ));
                }

                self.need_input_count -= 1;
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| MediaError::CodecError(format!("async ProcessInput: {e}")))?;

                // If MFT already gave multiple NeedInput tokens, return immediately so priming frames feed fast.
                if self.need_input_count > 0 {
                    self.drain_async_events(&ev_gen, no_wait)?;
                    let out = self.pending_outputs.pop_front();
                    if out.is_some() {
                        self.stall_timeouts = 0;
                    }
                    return Ok(out);
                }

                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(120);
                while std::time::Instant::now() < deadline {
                    self.drain_async_events(&ev_gen, no_wait)?;
                    if let Some(out) = self.pending_outputs.pop_front() {
                        self.stall_timeouts = 0;
                        return Ok(Some(out));
                    }
                    if self.need_input_count > 0 {
                        return Ok(None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }

                self.stall_timeouts = self.stall_timeouts.saturating_add(1);
                if self.stall_timeouts >= 4 {
                    return Err(MediaError::CodecError(
                        "async encoder stalled waiting for output".into(),
                    ));
                }
                Ok(self.pending_outputs.pop_front())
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

    unsafe fn drain_async_events(
        &mut self,
        ev_gen: &IMFMediaEventGenerator,
        no_wait: windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    ) -> Result<(), MediaError> {
        unsafe {
            loop {
                let ev = match ev_gen.GetEvent(no_wait) {
                    Ok(ev) => ev,
                    Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(err) => {
                        return Err(MediaError::CodecError(format!("GetEvent(no_wait): {err}")));
                    }
                };
                let ev_type = ev.GetType()?;
                if ev_type == MEError.0 as u32 {
                    let st = ev.GetStatus().unwrap_or_default();
                    return Err(MediaError::CodecError(format!("async encoder MEError: {st:?}")));
                }
                if let Ok(st) = ev.GetStatus()
                    && st.is_err()
                {
                    return Err(MediaError::CodecError(format!(
                        "async encoder event error: {st:?}"
                    )));
                }
                if ev_type == METransformNeedInput.0 as u32 {
                    self.need_input_count += 1;
                } else if ev_type == METransformHaveOutput.0 as u32
                    && let Some(out) = self.pull_output_sample()?
                {
                    self.pending_outputs.push_back(out);
                }
            }
            Ok(())
        }
    }

    unsafe fn pull_output_sample(&mut self) -> Result<Option<EncodedVideoFrame>, MediaError> {
        unsafe {
            let mut out_sample: Option<IMFSample> = None;
            for _attempt in 0..2 {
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

                let taken = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

                match res {
                    Ok(()) => {
                        out_sample = taken;
                        break;
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Ok(cur_out) = self.transform.GetOutputCurrentType(0)
                            && let Ok(blob_len) = cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
                            && blob_len > 0
                        {
                            let mut hdr_bytes = vec![0u8; blob_len as usize];
                            if cur_out
                                .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut hdr_bytes, None)
                                .is_ok()
                            {
                                let info = inspect_annex_b(self.config.codec, &hdr_bytes);
                                if !info.param_sets_bytes.is_empty() {
                                    self.cached_param_sets = info.param_sets_bytes;
                                }
                            }
                        }
                        continue;
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(err) => {
                        return Err(MediaError::CodecError(format!("ProcessOutput: {err}")));
                    }
                }
            }

            let Some(sample) = out_sample else {
                return Ok(None);
            };

            let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let pts_us = (sample.GetSampleTime().unwrap_or(0).max(0) as u64) / 10;

            let contiguous = sample.ConvertToContiguousBuffer()?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            contiguous.Lock(&mut ptr, None, Some(&mut cur_len))?;
            let raw_bytes = if cur_len > 0 && !ptr.is_null() {
                std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = contiguous.Unlock();

            if raw_bytes.is_empty() {
                return Ok(None);
            }

            let info = inspect_annex_b(self.config.codec, &raw_bytes);
            if info.has_param_sets && !info.param_sets_bytes.is_empty() {
                self.cached_param_sets = info.param_sets_bytes;
            }
            let is_keyframe = clean_point || info.has_idr;
            let data = if is_keyframe && !info.has_param_sets && !self.cached_param_sets.is_empty()
            {
                let mut combined =
                    Vec::with_capacity(self.cached_param_sets.len() + raw_bytes.len());
                combined.extend_from_slice(&self.cached_param_sets);
                combined.extend_from_slice(&raw_bytes);
                Bytes::from(combined)
            } else {
                Bytes::from(raw_bytes)
            };

            self.frame_seq = self.frame_seq.wrapping_add(1);
            if !self.logged_first_frame {
                self.logged_first_frame = true;
                info!(
                    frame_id = self.frame_seq,
                    bytes = data.len(),
                    is_keyframe,
                    has_param_sets = info.has_param_sets,
                    is_async = self.is_async,
                    d3d_aware = self.d3d_aware,
                    "encoded first video frame"
                );
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_detects_h264_and_hevc_param_sets_and_idr() {
        let h264_idr = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR
        ];
        let info = inspect_annex_b(VideoCodec::H264, &h264_idr);
        assert!(info.has_param_sets);
        assert!(info.has_idr);
        assert_eq!(
            info.param_sets_bytes,
            vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]
        );

        let h264_idr_no_sps = [0, 0, 1, 0x65, 0x88, 0x84];
        let info_no_sps = inspect_annex_b(VideoCodec::H264, &h264_idr_no_sps);
        assert!(!info_no_sps.has_param_sets);
        assert!(info_no_sps.has_idr);

        let hevc_irap = [
            0, 0, 0, 1, 0x40, 0x01, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, // PPS (34)
            0, 0, 0, 1, 0x26, 0x01, // IDR_W_RADL (19)
        ];
        let hevc_info = inspect_annex_b(VideoCodec::Hevc, &hevc_irap);
        assert!(hevc_info.has_param_sets);
        assert!(hevc_info.has_idr);
    }
}
