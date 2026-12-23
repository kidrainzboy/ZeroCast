use zerocast_protocol::VideoCodec;
use tracing::{debug, info, warn};
use windows::Win32::{
    Graphics::{
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE,
            D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
    },
    Media::MediaFoundation::{
        CODECAPI_AVLowLatencyMode, IMF2DBuffer, IMFActivate, IMFDXGIBuffer, IMFMediaBuffer,
        IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_LOW_LATENCY,
        MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
        MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateMediaType,
        MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFTEnumEx,
        MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
        MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoArea,
        MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive,
    },
};
use windows_core::{GUID, IUnknown, Interface, VARIANT};

use crate::{
    D3D11Context, EncodedVideoFrame, GpuNv12Frame, MediaError, ensure_com_mta,
    ensure_mf_started,
    mf_async::MftAsyncEvents,
    mf_encoder::{MftActivateArray, com_refcount, inspect_annex_b, pack_u32_pair, unpack_u32_pair},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullOutcome {
    Frame,
    StreamChanged,
    NeedMoreInput,
    Empty,
}

/// Low-latency Windows Media Foundation H.264/HEVC decoder producing D3D11 NV12 textures.
pub struct MfVideoDecoder {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    transform: IMFTransform,
    async_events: Option<MftAsyncEvents>,
    codec: VideoCodec,
    is_async: bool,
    d3d_aware: bool,
    need_input_count: usize,
    provides_output_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    coded_height: u32,
    seen_keyframe: bool,
    keyframe_gate_drops: u32,
    srv_nv12_ring: Option<(u32, u32, [ID3D11Texture2D; 3], usize)>,
    staging_upload_nv12: Option<(u32, u32, [ID3D11Texture2D; 2], usize)>,
    cached_input_samples: Vec<(IMFSample, IMFMediaBuffer, u32)>,
    cached_output_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
}

unsafe impl Send for MfVideoDecoder {}

impl MfVideoDecoder {
    pub fn new(ctx: &D3D11Context, codec: VideoCodec) -> Result<Self, MediaError> {
        let sw_flags = (MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_ASYNCMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
        let attempts = [
            (
                (MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32,
                true,
                true,
            ),
            (sw_flags, true, false),
            (sw_flags, false, false),
        ];
        Self::init_with_attempts(ctx, codec, &attempts)
    }

    /// Initializes a software Media Foundation decoder (skips `MFT_MESSAGE_SET_D3D_MANAGER`).
    pub fn new_software(ctx: &D3D11Context, codec: VideoCodec) -> Result<Self, MediaError> {
        let attempts = [(
            (MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0)
                as u32,
            false,
            false,
        )];
        Self::init_with_attempts(ctx, codec, &attempts)
    }

    fn init_with_attempts(
        ctx: &D3D11Context,
        codec: VideoCodec,
        attempts: &[(u32, bool, bool)],
    ) -> Result<Self, MediaError> {
        ensure_com_mta();
        ensure_mf_started();
        let in_subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };

        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: in_subtype,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        let mut last_err = MediaError::DecoderInit("no matching decoder MFT found".into());
        for &(flags, allow_d3d, require_d3d) in attempts {
            match Self::try_init_with_flags(
                ctx,
                codec,
                &in_info,
                &out_info,
                flags,
                allow_d3d,
                require_d3d,
            ) {
                Ok(dec) => return Ok(dec),
                Err(err) => {
                    warn!(?err, flags, allow_d3d, require_d3d, "decoder MFT attempt failed");
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    fn try_init_with_flags(
        ctx: &D3D11Context,
        codec: VideoCodec,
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
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG(flags as i32),
                Some(in_info),
                Some(out_info),
                &mut activates_ptr,
                &mut count,
            )?;

            let activates_guard = MftActivateArray::from_raw(activates_ptr, count);
            let activates = activates_guard.as_slice();
            if activates.is_empty() {
                return Err(MediaError::DecoderInit("MFTEnumEx returned 0 decoders".into()));
            }

            for act in activates.iter().flatten() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>()
                    && let Ok(dec) = Self::configure_mft(
                        ctx,
                        codec,
                        mft,
                        in_info.guidSubtype,
                        allow_d3d,
                        require_d3d,
                    )
                {
                    return Ok(dec);
                }
                let _ = act.ShutdownObject();
            }

            Err(MediaError::DecoderInit(
                "all enumerated decoder MFTs failed configuration".into(),
            ))
        }
    }

    fn configure_mft(
        ctx: &D3D11Context,
        codec: VideoCodec,
        transform: IMFTransform,
        in_subtype: GUID,
        allow_d3d: bool,
        require_d3d: bool,
    ) -> Result<Self, MediaError> {
        unsafe {
            let mut is_async = false;
            let mut event_gen = None;
            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    is_async = true;
                    event_gen = Some(transform.cast::<IMFMediaEventGenerator>()?);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            if let Ok(codec_api) =
                transform.cast::<windows::Win32::Media::MediaFoundation::ICodecAPI>()
            {
                let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }

            let d3d_aware = if allow_d3d {
                let raw_mgr = Interface::as_raw(&ctx.dxgi_manager) as usize;
                let ok = transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
                    .is_ok();
                if !ok {
                    debug!("MFT_MESSAGE_SET_D3D_MANAGER rejected by decoder MFT");
                    if require_d3d {
                        return Err(MediaError::DecoderInit(
                            "HW decoder MFT rejected client D3D11 manager".into(),
                        ));
                    }
                }
                ok
            } else {
                false
            };

            // Input type first for video decoders.
            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &in_subtype)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(1920, 1080))?;
            transform.SetInputType(0, &in_type, 0)?;

            let (width, height, coded_height) = select_nv12_output_type(&transform)?;
            let out_info = transform.GetOutputStreamInfo(0).unwrap_or_default();

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let async_events = if let Some(ev_gen) = event_gen {
                Some(MftAsyncEvents::new(ev_gen)?)
            } else {
                None
            };

            info!(
                width,
                height,
                coded_height,
                ?codec,
                is_async,
                d3d_aware,
                "Media Foundation video decoder initialized"
            );
            Ok(Self {
                device: ctx.device.clone(),
                context: ctx.context.clone(),
                transform,
                async_events,
                codec,
                is_async,
                d3d_aware,
                need_input_count: 0,
                provides_output_samples: (out_info.dwFlags
                    & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
                    != 0,
                output_buf_size: out_info.cbSize.max(1920 * 1088 * 3 / 2),
                width,
                height,
                coded_height,
                seen_keyframe: false,
                keyframe_gate_drops: 0,
                srv_nv12_ring: None,
                staging_upload_nv12: None,
                cached_input_samples: Vec::new(),
                cached_output_sample: None,
            })
        }
    }

    /// Feeds one encoded frame and immediately drains all available NV12 GPU frames.
    pub fn decode_to_gpu(
        &mut self,
        frame: &EncodedVideoFrame,
    ) -> Result<Vec<GpuNv12Frame>, MediaError> {
        if !self.seen_keyframe {
            let info = inspect_annex_b(self.codec, &frame.data);
            if !(frame.is_keyframe || info.has_idr || info.has_param_sets) {
                self.keyframe_gate_drops = self.keyframe_gate_drops.saturating_add(1);
                if self.keyframe_gate_drops == 1 || self.keyframe_gate_drops.is_multiple_of(30) {
                    warn!(
                        frame_id = frame.frame_id,
                        drops = self.keyframe_gate_drops,
                        "decoder waiting for IDR keyframe; dropping non-keyframe"
                    );
                }
                return Ok(Vec::new());
            }
            self.seen_keyframe = true;
            self.keyframe_gate_drops = 0;
        }

        unsafe {
            let sample = obtain_decoder_input_sample(&mut self.cached_input_samples, &frame.data)?;
            sample.SetSampleTime((frame.pts_us * 10) as i64)?;

            if self.is_async {
                let ev = self
                    .async_events
                    .take()
                    .ok_or_else(|| MediaError::CodecError("missing MftAsyncEvents".into()))?;
                let mut frames = Vec::new();

                let mut res = ev
                    .take_ready()
                    .and_then(|(need, have)| self.apply_async_counts(need, have, &mut frames, frame.pts_us));

                if res.is_ok() && self.need_input_count == 0 {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(200);
                    while self.need_input_count == 0 && std::time::Instant::now() < deadline {
                        match ev.wait_until(deadline).and_then(|(need, have)| {
                            self.apply_async_counts(need, have, &mut frames, frame.pts_us)
                        }) {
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
                        "async decoder timed out waiting for METransformNeedInput".into(),
                    ));
                }

                self.need_input_count -= 1;
                if let Err(err) = self.transform.ProcessInput(0, &sample, 0) {
                    self.async_events = Some(ev);
                    return Err(err.into());
                }

                if self.need_input_count > 0 {
                    let drain_res = ev
                        .take_ready()
                        .and_then(|(need, have)| self.apply_async_counts(need, have, &mut frames, frame.pts_us));
                    self.async_events = Some(ev);
                    drain_res?;
                    return Ok(frames);
                }

                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
                let mut wait_res = ev
                    .take_ready()
                    .and_then(|(need, have)| self.apply_async_counts(need, have, &mut frames, frame.pts_us));
                while wait_res.is_ok() {
                    if !frames.is_empty()
                        || self.need_input_count > 0
                        || std::time::Instant::now() >= deadline
                    {
                        break;
                    }
                    wait_res = ev.wait_until(deadline).and_then(|(need, have)| {
                        self.apply_async_counts(need, have, &mut frames, frame.pts_us)
                    });
                }
                self.async_events = Some(ev);
                wait_res?;
                return Ok(frames);
            }

            let mut frames = Vec::new();
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_sync_outputs(&mut frames, frame.pts_us)?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                Err(err) => return Err(err.into()),
            }
            self.drain_sync_outputs(&mut frames, frame.pts_us)?;
            Ok(frames)
        }
    }

    unsafe fn pull_one_output(
        &mut self,
        out: &mut Vec<GpuNv12Frame>,
        fallback_pts_us: u64,
    ) -> Result<PullOutcome, MediaError> {
        unsafe {
            let alloc_sample = if !self.provides_output_samples {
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
                pSample: std::mem::ManuallyDrop::new(alloc_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = self.transform.ProcessOutput(0, &mut out_buf, &mut status);
            let sample_opt = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
            let _ = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt
                        && let Some(gpu_frame) = self.extract_gpu_nv12(&sample, fallback_pts_us)?
                    {
                        out.push(gpu_frame);
                        return Ok(PullOutcome::Frame);
                    }
                    Ok(PullOutcome::Empty)
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let (w, h, coded_h) = select_nv12_output_type(&self.transform)?;
                    self.width = w;
                    self.height = h;
                    self.coded_height = coded_h;
                    let info = self.transform.GetOutputStreamInfo(0).unwrap_or_default();
                    self.provides_output_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    self.output_buf_size = info.cbSize.max(w * coded_h * 3 / 2);
                    self.cached_output_sample = None;
                    debug!(w, h, coded_h, "MF decoder stream change -> renegotiated NV12");
                    Ok(PullOutcome::StreamChanged)
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    Ok(PullOutcome::NeedMoreInput)
                }
                Err(err) => Err(err.into()),
            }
        }
    }

    unsafe fn apply_async_counts(
        &mut self,
        need: usize,
        have: usize,
        frames: &mut Vec<GpuNv12Frame>,
        fallback_pts_us: u64,
    ) -> Result<(), MediaError> {
        self.need_input_count += need;
        for _ in 0..have {
            let mut retries = 0u8;
            loop {
                match unsafe { self.pull_one_output(frames, fallback_pts_us)? } {
                    PullOutcome::StreamChanged if retries < 2 => {
                        retries += 1;
                    }
                    _ => break,
                }
            }
        }
        Ok(())
    }

    unsafe fn drain_sync_outputs(
        &mut self,
        out: &mut Vec<GpuNv12Frame>,
        fallback_pts_us: u64,
    ) -> Result<(), MediaError> {
        unsafe {
            while let PullOutcome::Frame | PullOutcome::StreamChanged =
                self.pull_one_output(out, fallback_pts_us)?
            {}
            Ok(())
        }
    }

    unsafe fn extract_gpu_nv12(
        &mut self,
        sample: &IMFSample,
        fallback_pts_us: u64,
    ) -> Result<Option<GpuNv12Frame>, MediaError> {
        unsafe {
            let pts_us = sample
                .GetSampleTime()
                .map(|t| (t.max(0) as u64) / 10)
                .unwrap_or(fallback_pts_us);

            let buffer = sample.GetBufferByIndex(0)?;
            if self.d3d_aware
                && let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>()
            {
                let mut tex_ptr: Option<ID3D11Texture2D> = None;
                dxgi_buf.GetResource(
                    &ID3D11Texture2D::IID,
                    (&mut tex_ptr as *mut Option<ID3D11Texture2D>).cast(),
                )?;
                if let Some(src_tex) = tex_ptr
                    && let Ok(src_dev) = src_tex.GetDevice()
                    && let (Ok(src_unk), Ok(self_unk)) =
                        (src_dev.cast::<IUnknown>(), self.device.cast::<IUnknown>())
                    && src_unk.as_raw() == self_unk.as_raw()
                {
                    let subresource = dxgi_buf.GetSubresourceIndex()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    src_tex.GetDesc(&mut desc);
                    let w = (self.width.min(desc.Width) & !1).max(2);
                    let h = (self.height.min(desc.Height) & !1).max(2);

                    let dst_tex = self.ensure_srv_nv12_texture(w, h)?;
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: w,
                        bottom: h,
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        &dst_tex,
                        0,
                        0,
                        0,
                        0,
                        &src_tex,
                        subresource,
                        Some(&src_box),
                    );
                    return Ok(Some(GpuNv12Frame {
                        texture: dst_tex,
                        width: w,
                        height: h,
                        pts_us,
                    }));
                }
            }

            // CPU buffer fallback (software decoder or cross-device): upload NV12 via staging texture.
            let w = (self.width & !1).max(2);
            let h = (self.height & !1).max(2);
            let dst_tex = self.ensure_srv_nv12_texture(w, h)?;

            if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                let buf_len = buf2d
                    .GetContiguousLength()
                    .ok()
                    .or_else(|| buffer.GetCurrentLength().ok())
                    .unwrap_or(0) as usize;
                let mut scan0: *mut u8 = std::ptr::null_mut();
                let mut pitch_i32: i32 = 0;
                if buf2d.Lock2D(&mut scan0, &mut pitch_i32).is_ok() {
                    if !scan0.is_null() && pitch_i32 > 0 {
                        let pitch = pitch_i32 as usize;
                        let hu = h as usize;
                        let coded_h = self.coded_height.max(h) as usize;
                        let uv_row_offset =
                            if coded_h > hu && buf_len >= (coded_h + hu / 2) * pitch {
                                coded_h
                            } else {
                                hu
                            };
                        let upload_res = self.upload_nv12_via_staging(
                            w,
                            h,
                            scan0,
                            pitch,
                            scan0.add(uv_row_offset * pitch),
                            pitch,
                            &dst_tex,
                        );
                        let _ = buf2d.Unlock2D();
                        upload_res?;
                        return Ok(Some(GpuNv12Frame {
                            texture: dst_tex,
                            width: w,
                            height: h,
                            pts_us,
                        }));
                    }
                    let _ = buf2d.Unlock2D();
                }
            }

            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let wu = w as usize;
            let hu = h as usize;
            let coded_h = self.coded_height.max(h) as usize;
            let expected = (wu * hu * 3) / 2;
            let upload_res = if !ptr.is_null() && (len as usize) >= expected {
                let aligned_h = if coded_h > hu && (len as usize) >= wu * (coded_h + hu / 2) {
                    coded_h
                } else if (len as usize) == expected {
                    hu
                } else {
                    ((len as usize) * 2 / (wu * 3)).max(hu)
                };
                self.upload_nv12_via_staging(
                    w,
                    h,
                    ptr,
                    wu,
                    ptr.add(wu * aligned_h),
                    wu,
                    &dst_tex,
                )
            } else {
                Ok(())
            };
            let _ = buffer.Unlock();
            upload_res?;

            Ok(Some(GpuNv12Frame {
                texture: dst_tex,
                width: w,
                height: h,
                pts_us,
            }))
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn upload_nv12_via_staging(
        &mut self,
        w: u32,
        h: u32,
        y_src: *const u8,
        y_pitch: usize,
        uv_src: *const u8,
        uv_pitch: usize,
        dst_tex: &ID3D11Texture2D,
    ) -> Result<(), MediaError> {
        unsafe {
            let recreate = match &self.staging_upload_nv12 {
                Some((cw, ch, _, _)) => *cw != w || *ch != h,
                None => true,
            };
            if recreate {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex0 = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex0))?;
                let tex0 = tex0.ok_or_else(|| MediaError::Win32("null staging NV12 tex".into()))?;
                let mut tex1 = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex1))?;
                let tex1 = tex1.ok_or_else(|| MediaError::Win32("null staging NV12 tex".into()))?;
                self.staging_upload_nv12 = Some((w, h, [tex0, tex1], 0));
            }

            let (_, _, ring, idx) = self.staging_upload_nv12.as_mut().expect("created");
            *idx = (*idx + 1) % 2;
            let staging_tex = &ring[*idx];
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging_tex, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;

            let dst_pitch = mapped.RowPitch as usize;
            let dst_base = mapped.pData.cast::<u8>();
            let wu = w as usize;
            let hu = h as usize;
            for row in 0..hu {
                std::ptr::copy_nonoverlapping(
                    y_src.add(row * y_pitch),
                    dst_base.add(row * dst_pitch),
                    wu,
                );
            }
            let dst_uv = dst_base.add(hu * dst_pitch);
            for row in 0..(hu / 2) {
                std::ptr::copy_nonoverlapping(
                    uv_src.add(row * uv_pitch),
                    dst_uv.add(row * dst_pitch),
                    wu,
                );
            }

            self.context.Unmap(staging_tex, 0);
            self.context.CopyResource(dst_tex, staging_tex);
            Ok(())
        }
    }

    fn ensure_srv_nv12_texture(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D, MediaError> {
        let recreate = match &self.srv_nv12_ring {
            Some((cw, ch, _, _)) => *cw != w || *ch != h,
            None => true,
        };
        if recreate {
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let make_tex = || -> Result<ID3D11Texture2D, MediaError> {
                    let mut tex = None;
                    self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                    tex.ok_or_else(|| MediaError::Win32("null SRV NV12 tex".into()))
                };
                let ring = [make_tex()?, make_tex()?, make_tex()?];
                self.srv_nv12_ring = Some((w, h, ring, 0));
            }
        }
        let (_, _, ring, idx) = self.srv_nv12_ring.as_mut().expect("created");
        let len = ring.len();
        let next = (*idx + 1) % len;
        let chosen = (0..len)
            .map(|off| (next + off) % len)
            .find(|&slot| unsafe { com_refcount(&ring[slot]) } == 1)
            .unwrap_or(next);
        *idx = chosen;
        Ok(ring[chosen].clone())
    }
}

impl Drop for MfVideoDecoder {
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

unsafe fn obtain_decoder_input_sample(
    pool: &mut Vec<(IMFSample, IMFMediaBuffer, u32)>,
    data: &[u8],
) -> Result<IMFSample, MediaError> {
    unsafe {
        let needed = data.len() as u32;
        let idx = if let Some(i) = pool
            .iter()
            .position(|(s, b, cap)| *cap >= needed && com_refcount(s) == 1 && com_refcount(b) == 2)
        {
            Some(i)
        } else {
            let alloc_cap = needed.next_power_of_two().max(64 * 1024);
            let s: IMFSample = MFCreateSample()?;
            let b = MFCreateMemoryBuffer(alloc_cap)?;
            s.AddBuffer(&b)?;
            if let Some(slot) = pool
                .iter()
                .position(|(os, ob, _)| com_refcount(os) == 1 && com_refcount(ob) == 2)
            {
                pool[slot] = (s, b, alloc_cap);
                Some(slot)
            } else if pool.len() < 6 {
                pool.push((s, b, alloc_cap));
                Some(pool.len() - 1)
            } else {
                let mut dst_ptr: *mut u8 = std::ptr::null_mut();
                b.Lock(&mut dst_ptr, None, None)?;
                std::ptr::copy_nonoverlapping(data.as_ptr(), dst_ptr, data.len());
                b.Unlock()?;
                b.SetCurrentLength(needed)?;
                return Ok(s);
            }
        };

        let (s, b, _) = &pool[idx.expect("idx")];
        let _ = s.DeleteAllItems();
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        b.Lock(&mut dst_ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst_ptr, data.len());
        b.Unlock()?;
        b.SetCurrentLength(needed)?;
        Ok(s.clone())
    }
}

unsafe fn select_nv12_output_type(transform: &IMFTransform) -> Result<(u32, u32, u32), MediaError> {
    unsafe {
        let mut idx = 0u32;
        while let Ok(media_type) = transform.GetOutputAvailableType(0, idx) {
            if let Ok(subtype) = media_type.GetGUID(&MF_MT_SUBTYPE)
                && subtype == MFVideoFormat_NV12
            {
                let (coded_w, coded_h) = media_type
                    .GetUINT64(&MF_MT_FRAME_SIZE)
                    .map(unpack_u32_pair)
                    .unwrap_or((1920, 1080));
                let mut w = coded_w;
                let mut h = coded_h;
                let mut bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
                if media_type
                    .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut bytes, None)
                    .is_ok()
                {
                    let area = std::ptr::read_unaligned(bytes.as_ptr().cast::<MFVideoArea>());
                    if area.Area.cx > 0 && area.Area.cy > 0 {
                        w = area.Area.cx as u32;
                        h = area.Area.cy as u32;
                    }
                }
                transform.SetOutputType(0, &media_type, 0)?;
                let dw = w.max(2);
                let dh = h.max(2);
                return Ok((dw, dh, coded_h.max(dh)));
            }
            idx += 1;
        }
        Err(MediaError::DecoderInit(
            "decoder MFT offered no NV12 output media type".into(),
        ))
    }
}
