use std::{collections::VecDeque, sync::atomic::{AtomicBool, Ordering}};

use bytes::Bytes;
use zerocast_protocol::VideoCodec;
use tracing::{debug, info, warn};
use windows::Win32::{
    Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, IMFActivate,
        IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_MT_AVG_BITRATE,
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
use windows_core::{GUID, IUnknown, Interface, VARIANT};

use crate::{
    CpuNv12Frame, D3D11Context, EncodedVideoFrame, MediaError, Nv12StagingReader,
    ensure_com_mta, ensure_mf_started, mf_async::MftAsyncEvents,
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

#[inline]
pub(crate) unsafe fn com_refcount<T: Interface>(obj: &T) -> u32 {
    unsafe {
        if let Ok(unk) = obj.cast::<IUnknown>() {
            (unk.vtable().AddRef)(unk.as_raw());
            // cast::<IUnknown>() added +1 ref while `unk` is still alive; subtract it.
            (unk.vtable().Release)(unk.as_raw()).saturating_sub(1)
        } else {
            u32::MAX
        }
    }
}

#[inline]
fn find_start_code(data: &[u8], mut i: usize) -> Option<(usize, usize)> {
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

/// Scans an Annex-B H.264/HEVC elementary stream in-place for parameter sets (VPS/SPS/PPS) and IDR/IRAP NALs,
/// stopping at the first VCL slice NAL.
pub(crate) fn inspect_annex_b(codec: VideoCodec, data: &[u8]) -> AnnexBInfo {
    let mut seen_vps = false;
    let mut seen_sps = false;
    let mut seen_pps = false;
    let mut has_idr = false;
    let mut param_sets_bytes = Vec::new();
    let mut pending_param: Option<usize> = None;
    let mut pos = 0usize;

    while let Some((sc_start, sc_len)) = find_start_code(data, pos) {
        if let Some(ps) = pending_param.take() {
            param_sets_bytes.extend_from_slice(&data[ps..sc_start]);
        }
        let nal_start = sc_start + sc_len;
        pos = nal_start;
        if nal_start >= data.len() {
            break;
        }
        let header = data[nal_start];
        match codec {
            VideoCodec::H264 => {
                let nal_type = header & 0x1F;
                match nal_type {
                    7 => {
                        seen_sps = true;
                        pending_param = Some(sc_start);
                    }
                    8 => {
                        seen_pps = true;
                        pending_param = Some(sc_start);
                    }
                    5 => {
                        has_idr = true;
                        break;
                    }
                    1..=4 => break,
                    _ => {}
                }
            }
            VideoCodec::Hevc => {
                let nal_type = (header >> 1) & 0x3F;
                match nal_type {
                    32 => {
                        seen_vps = true;
                        pending_param = Some(sc_start);
                    }
                    33 => {
                        seen_sps = true;
                        pending_param = Some(sc_start);
                    }
                    34 => {
                        seen_pps = true;
                        pending_param = Some(sc_start);
                    }
                    19..=21 => {
                        has_idr = true;
                        break;
                    }
                    0..=18 | 22..=31 => break,
                    _ => {}
                }
            }
        }
    }

    if let Some(ps) = pending_param {
        param_sets_bytes.extend_from_slice(&data[ps..]);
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
    async_events: Option<MftAsyncEvents>,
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
    scratch_cpu_nv12: CpuNv12Frame,
    cached_d3d_samples: Vec<IMFSample>,
    cached_cpu_inputs: Vec<(IMFSample, IMFMediaBuffer, u32)>,
    cached_output_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
}

unsafe impl Send for MfVideoEncoder {}

pub(crate) struct MftActivateArray {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl MftActivateArray {
    pub(crate) unsafe fn from_raw(ptr: *mut Option<IMFActivate>, count: u32) -> Self {
        Self {
            ptr,
            count: count as usize,
        }
    }

    pub(crate) fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.count) }
        }
    }
}

impl Drop for MftActivateArray {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                for i in 0..self.count {
                    std::ptr::drop_in_place(self.ptr.add(i));
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
        }
    }
}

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

            let activates_guard = MftActivateArray::from_raw(activates_ptr, count);
            let activates = activates_guard.as_slice();
            if activates.is_empty() {
                return Err(MediaError::EncoderInit("MFTEnumEx returned 0 encoders".into()));
            }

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
                    return Ok(enc);
                }
                let _ = act.ShutdownObject();
            }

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
            let async_events = if let Some(ev_gen) = event_gen {
                Some(MftAsyncEvents::new(ev_gen)?)
            } else {
                None
            };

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
                async_events,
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
                scratch_cpu_nv12: CpuNv12Frame::default(),
                cached_d3d_samples: Vec::new(),
                cached_cpu_inputs: Vec::new(),
                cached_output_sample: None,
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
            let sample = if self.d3d_aware {
                let buf: IMFMediaBuffer =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                        .map_err(|e| MediaError::CodecError(format!("MFCreateDXGISurfaceBuffer: {e}")))?;
                let mut tex_desc =
                    windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
                nv12_tex.GetDesc(&mut tex_desc);
                let _ = buf.SetCurrentLength((tex_desc.Width * tex_desc.Height * 3) / 2);
                let sample = obtain_d3d_sample(&mut self.cached_d3d_samples)?;
                sample.AddBuffer(&buf)?;
                sample
            } else {
                let reader = self
                    .staging_reader
                    .as_mut()
                    .ok_or_else(|| MediaError::CodecError("missing Nv12StagingReader".into()))?;
                reader.read_nv12_into(nv12_tex, 0, pts_us, &mut self.scratch_cpu_nv12)?;
                fill_cpu_nv12_sample(
                    &mut self.cached_cpu_inputs,
                    self.config.width,
                    self.config.height,
                    &self.scratch_cpu_nv12,
                )?
            };
            self.encode_sample(sample, pts_us, force_idr)
        }
    }

    /// Encodes a CPU-resident NV12 frame directly (used by pure-CPU GDI fallback).
    pub fn encode_cpu_nv12(
        &mut self,
        cpu: &CpuNv12Frame,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError> {
        let sample = unsafe {
            fill_cpu_nv12_sample(
                &mut self.cached_cpu_inputs,
                self.config.width,
                self.config.height,
                cpu,
            )?
        };
        self.encode_sample(sample, cpu.pts_us, force_idr)
    }

    fn encode_sample(
        &mut self,
        sample: IMFSample,
        pts_us: u64,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError> {
        unsafe {
            if let Some(buffered) = self.pending_outputs.pop_front() {
                if force_idr {
                    // Preserve IDR request across early return when draining buffered outputs.
                    self.idr_pending.store(true, Ordering::Release);
                }
                // Keep caller drained without starving if MFT emitted multiple outputs on one tick.
                if self.is_async
                    && let Some(ev) = self.async_events.take()
                {
                    let res = ev
                        .take_ready()
                        .and_then(|(need, have)| self.apply_async_counts(need, have));
                    self.async_events = Some(ev);
                    res?;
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

            sample.SetSampleTime((pts_us * 10) as i64)?;
            let dur_100ns = 10_000_000i64 / self.config.fps.max(1) as i64;
            sample.SetSampleDuration(dur_100ns)?;

            if self.is_async {
                let ev = self
                    .async_events
                    .take()
                    .ok_or_else(|| MediaError::CodecError("missing MftAsyncEvents".into()))?;

                let init_res = ev.take_ready();
                let mut res = init_res.and_then(|(need, have)| self.apply_async_counts(need, have));

                // Wait via Condvar until encoder signals it wants input (bounded to prevent deadlock).
                if res.is_ok() && self.need_input_count == 0 {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(250);
                    while self.need_input_count == 0 && std::time::Instant::now() < deadline {
                        match ev
                            .wait_until(deadline)
                            .and_then(|(need, have)| self.apply_async_counts(need, have))
                        {
                            Ok(()) => {}
                            Err(err) => {
                                res = Err(err);
                                break;
                            }
                        }
                    }
                }
                if let Err(err) = res {
                    self.async_events = Some(ev);
                    return Err(err);
                }
                if self.need_input_count == 0 {
                    self.async_events = Some(ev);
                    return Err(MediaError::CodecError(
                        "async encoder timed out waiting for METransformNeedInput".into(),
                    ));
                }

                self.need_input_count -= 1;
                if let Err(err) = self.transform.ProcessInput(0, &sample, 0) {
                    self.async_events = Some(ev);
                    return Err(MediaError::CodecError(format!("async ProcessInput: {err}")));
                }

                // If MFT already gave multiple NeedInput tokens, return immediately so priming frames feed fast.
                if self.need_input_count > 0 {
                    let drain_res = ev
                        .take_ready()
                        .and_then(|(need, have)| self.apply_async_counts(need, have));
                    self.async_events = Some(ev);
                    drain_res?;
                    let out = self.pending_outputs.pop_front();
                    if out.is_some() {
                        self.stall_timeouts = 0;
                    }
                    return Ok(out);
                }

                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(120);
                let mut wait_res = ev
                    .take_ready()
                    .and_then(|(need, have)| self.apply_async_counts(need, have));
                while wait_res.is_ok() {
                    if let Some(out) = self.pending_outputs.pop_front() {
                        self.stall_timeouts = 0;
                        self.async_events = Some(ev);
                        return Ok(Some(out));
                    }
                    if self.need_input_count > 0 || std::time::Instant::now() >= deadline {
                        break;
                    }
                    wait_res = ev
                        .wait_until(deadline)
                        .and_then(|(need, have)| self.apply_async_counts(need, have));
                }
                self.async_events = Some(ev);
                wait_res?;

                if let Some(out) = self.pending_outputs.pop_front() {
                    self.stall_timeouts = 0;
                    return Ok(Some(out));
                }
                if self.need_input_count > 0 {
                    return Ok(None);
                }

                self.stall_timeouts = self.stall_timeouts.saturating_add(1);
                if self.stall_timeouts >= 4 {
                    return Err(MediaError::CodecError(
                        "async encoder stalled waiting for output".into(),
                    ));
                }
                Ok(None)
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

    unsafe fn apply_async_counts(
        &mut self,
        need: usize,
        have: usize,
    ) -> Result<(), MediaError> {
        self.need_input_count += need;
        for _ in 0..have {
            if let Some(out) = unsafe { self.pull_output_sample()? } {
                self.pending_outputs.push_back(out);
            }
        }
        Ok(())
    }

    unsafe fn pull_output_sample(&mut self) -> Result<Option<EncodedVideoFrame>, MediaError> {
        unsafe {
            let mut out_sample: Option<IMFSample> = None;
            for _attempt in 0..2 {
                let allocated_sample = if !self.provides_output_samples {
                    let needed = self.output_buf_size.max(1);
                    let reuse_ok = matches!(
                        &self.cached_output_sample,
                        Some((s, b, cap)) if *cap >= needed && com_refcount(s) == 1 && com_refcount(b) == 2
                    );
                    if !reuse_ok {
                        let s: IMFSample = MFCreateSample()?;
                        let b = MFCreateMemoryBuffer(needed)?;
                        s.AddBuffer(&b)?;
                        self.cached_output_sample = Some((s, b, needed));
                    }
                    let (s, b, _) = self.cached_output_sample.as_ref().expect("created");
                    let _ = s.DeleteAllItems();
                    let _ = b.SetCurrentLength(0);
                    Some(s.clone())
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
                        if let Ok(out_info) = self.transform.GetOutputStreamInfo(0)
                            && out_info.cbSize > self.output_buf_size
                        {
                            self.output_buf_size = out_info.cbSize;
                            self.cached_output_sample = None;
                        }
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

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        if let Some(ev) = &self.async_events {
            ev.close();
        }
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            if self.is_async
                && let Ok(sd) = self.transform.cast::<IMFShutdown>()
            {
                let _ = sd.Shutdown();
            }
        }
    }
}

unsafe fn obtain_d3d_sample(pool: &mut Vec<IMFSample>) -> Result<IMFSample, MediaError> {
    unsafe {
        if let Some(s) = pool.iter().find(|s| com_refcount(*s) == 1) {
            s.RemoveAllBuffers()?;
            let _ = s.DeleteAllItems();
            return Ok(s.clone());
        }
        let s: IMFSample = MFCreateSample()?;
        if pool.len() < 6 {
            pool.push(s.clone());
        }
        Ok(s)
    }
}

unsafe fn fill_cpu_nv12_sample(
    pool: &mut Vec<(IMFSample, IMFMediaBuffer, u32)>,
    cfg_w: u32,
    cfg_h: u32,
    cpu: &CpuNv12Frame,
) -> Result<IMFSample, MediaError> {
    unsafe {
        let w = cfg_w.min(cpu.width) as usize;
        let h = cfg_h.min(cpu.height) as usize;
        if w < 2 || h < 2 {
            return Err(MediaError::CodecError("invalid CPU NV12 frame dimensions".into()));
        }
        let total_len = ((w * h * 3) / 2) as u32;

        let chosen_idx = pool
            .iter()
            .position(|(s, b, cap)| *cap >= total_len && com_refcount(s) == 1 && com_refcount(b) == 2);

        let idx = if let Some(i) = chosen_idx {
            i
        } else {
            let s: IMFSample = MFCreateSample()?;
            let b = MFCreateMemoryBuffer(total_len)?;
            s.AddBuffer(&b)?;
            if let Some(slot) = pool
                .iter()
                .position(|(os, ob, _)| com_refcount(os) == 1 && com_refcount(ob) == 2)
            {
                pool[slot] = (s, b, total_len);
                slot
            } else if pool.len() < 6 {
                pool.push((s, b, total_len));
                pool.len() - 1
            } else {
                let mut dst_ptr: *mut u8 = std::ptr::null_mut();
                b.Lock(&mut dst_ptr, None, None)?;
                copy_cpu_nv12_into_ptr(w, h, cpu, dst_ptr);
                b.Unlock()?;
                b.SetCurrentLength(total_len)?;
                return Ok(s);
            }
        };

        let (s, b, _) = &pool[idx];
        let _ = s.DeleteAllItems();
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        b.Lock(&mut dst_ptr, None, None)?;
        copy_cpu_nv12_into_ptr(w, h, cpu, dst_ptr);
        b.Unlock()?;
        b.SetCurrentLength(total_len)?;
        Ok(s.clone())
    }
}

#[inline]
unsafe fn copy_cpu_nv12_into_ptr(w: usize, h: usize, cpu: &CpuNv12Frame, dst_ptr: *mut u8) {
    unsafe {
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

        let h264_p = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11, // non-IDR VCL slice (type 1)
            0, 0, 0, 1, 0x65, 0x88, // trailing fake IDR after VCL should not be reached
        ];
        let p_info = inspect_annex_b(VideoCodec::H264, &h264_p);
        assert!(p_info.has_param_sets);
        assert!(!p_info.has_idr);

        let param_only = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E,
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
        ];
        let po_info = inspect_annex_b(VideoCodec::H264, &param_only);
        assert!(po_info.has_param_sets);
        assert_eq!(po_info.param_sets_bytes, param_only);
    }

    #[test]
    fn com_refcount_matches_actual_and_sample_pool_reuses() {
        crate::ensure_com_mta();
        crate::ensure_mf_started();
        unsafe {
            let s: IMFSample = MFCreateSample().unwrap();
            let b = MFCreateMemoryBuffer(4096).unwrap();
            s.AddBuffer(&b).unwrap();
            assert_eq!(com_refcount(&s), 1);
            assert_eq!(com_refcount(&b), 2);

            let s2 = s.clone();
            assert_eq!(com_refcount(&s), 2);
            drop(s2);
            assert_eq!(com_refcount(&s), 1);

            let mut pool = Vec::new();
            let first = obtain_d3d_sample(&mut pool).unwrap();
            let first_ptr = first.as_raw();
            drop(first);
            let second = obtain_d3d_sample(&mut pool).unwrap();
            assert_eq!(second.as_raw(), first_ptr);
        }
    }
}
