use zerocast_protocol::VideoCodec;
use tracing::{debug, info, warn};
use windows::Win32::{
    Graphics::{
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
    },
    Media::MediaFoundation::{
        CODECAPI_AVLowLatencyMode, IMF2DBuffer, IMFActivate, IMFDXGIBuffer,
        IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
        METransformNeedInput, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
        MFMediaType_Video, MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoArea,
        MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive,
    },
    System::Com::CoTaskMemFree,
};
use windows_core::{GUID, Interface, VARIANT};

use crate::{
    D3D11Context, EncodedVideoFrame, GpuNv12Frame, MediaError, VideoDecoder, ensure_mf_started,
    mf_encoder::{pack_u32_pair, unpack_u32_pair},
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
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    d3d_aware: bool,
    need_input_count: usize,
    provides_output_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    srv_nv12_tex: Option<(u32, u32, ID3D11Texture2D)>,
    scratch_nv12: Vec<u8>,
}

unsafe impl Send for MfVideoDecoder {}

impl MfVideoDecoder {
    pub fn new(ctx: &D3D11Context, codec: VideoCodec) -> Result<Self, MediaError> {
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

        let attempts = [
            (MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0, true),
            (
                MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
                false,
            ),
        ];

        let mut last_err = MediaError::DecoderInit("no matching decoder MFT found".into());
        for (flags, require_d3d) in attempts {
            match Self::try_init_with_flags(ctx, &in_info, &out_info, flags as u32, require_d3d) {
                Ok(dec) => return Ok(dec),
                Err(err) => {
                    warn!(?err, flags, require_d3d, "decoder MFT attempt failed");
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    fn try_init_with_flags(
        ctx: &D3D11Context,
        in_info: &MFT_REGISTER_TYPE_INFO,
        out_info: &MFT_REGISTER_TYPE_INFO,
        flags: u32,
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

            if count == 0 || activates_ptr.is_null() {
                return Err(MediaError::DecoderInit("MFTEnumEx returned 0 decoders".into()));
            }

            let activates = std::slice::from_raw_parts(activates_ptr, count as usize);
            for act in activates.iter().flatten() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>()
                    && let Ok(dec) = Self::configure_mft(ctx, mft, in_info.guidSubtype, require_d3d)
                {
                    CoTaskMemFree(Some(activates_ptr.cast()));
                    return Ok(dec);
                }
                let _ = act.ShutdownObject();
            }

            CoTaskMemFree(Some(activates_ptr.cast()));
            Err(MediaError::DecoderInit(
                "all enumerated decoder MFTs failed configuration".into(),
            ))
        }
    }

    fn configure_mft(
        ctx: &D3D11Context,
        transform: IMFTransform,
        in_subtype: GUID,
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

            let raw_mgr = Interface::as_raw(&ctx.dxgi_manager) as usize;
            let d3d_aware = transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
                .is_ok();
            if !d3d_aware {
                debug!("MFT_MESSAGE_SET_D3D_MANAGER rejected by decoder MFT");
                if require_d3d {
                    return Err(MediaError::DecoderInit(
                        "HW decoder MFT rejected client D3D11 manager".into(),
                    ));
                }
            }

            // Input type first for video decoders.
            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &in_subtype)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(1920, 1080))?;
            transform.SetInputType(0, &in_type, 0)?;

            let (width, height) = select_nv12_output_type(&transform)?;
            let out_info = transform.GetOutputStreamInfo(0).unwrap_or_default();

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            info!(
                width,
                height,
                is_async,
                d3d_aware,
                "Media Foundation video decoder initialized"
            );
            Ok(Self {
                device: ctx.device.clone(),
                context: ctx.context.clone(),
                transform,
                event_gen,
                is_async,
                d3d_aware,
                need_input_count: 0,
                provides_output_samples: (out_info.dwFlags
                    & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
                    != 0,
                output_buf_size: out_info.cbSize.max(1920 * 1080 * 3 / 2),
                width,
                height,
                srv_nv12_tex: None,
                scratch_nv12: Vec::new(),
            })
        }
    }

    /// Feeds one encoded frame and immediately drains all available NV12 GPU frames.
    pub fn decode_to_gpu(
        &mut self,
        frame: &EncodedVideoFrame,
    ) -> Result<Vec<GpuNv12Frame>, MediaError> {
        unsafe {
            let buf = MFCreateMemoryBuffer(frame.data.len() as u32)?;
            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut dst_ptr, None, None)?;
            std::ptr::copy_nonoverlapping(frame.data.as_ptr(), dst_ptr, frame.data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(frame.data.len() as u32)?;

            let sample: IMFSample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime((frame.pts_us * 10) as i64)?;

            if self.is_async {
                let ev_gen = self
                    .event_gen
                    .as_ref()
                    .ok_or_else(|| MediaError::CodecError("missing IMFMediaEventGenerator".into()))?
                    .clone();
                let no_wait =
                    windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(1);
                let wait_ev =
                    windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0);
                let mut frames = Vec::new();

                while let Ok(ev) = ev_gen.GetEvent(no_wait) {
                    let t = ev.GetType()?;
                    if t == METransformNeedInput.0 as u32 {
                        self.need_input_count += 1;
                    } else if t == METransformHaveOutput.0 as u32 {
                        let _ = self.pull_one_output(&mut frames, frame.pts_us)?;
                    }
                }

                while self.need_input_count == 0 {
                    let ev = ev_gen.GetEvent(wait_ev)?;
                    let t = ev.GetType()?;
                    if t == METransformNeedInput.0 as u32 {
                        self.need_input_count += 1;
                    } else if t == METransformHaveOutput.0 as u32 {
                        let _ = self.pull_one_output(&mut frames, frame.pts_us)?;
                    }
                }

                self.need_input_count -= 1;
                self.transform.ProcessInput(0, &sample, 0)?;

                for _ in 0..16 {
                    let ev = ev_gen.GetEvent(wait_ev)?;
                    let t = ev.GetType()?;
                    if t == METransformHaveOutput.0 as u32 {
                        if self.pull_one_output(&mut frames, frame.pts_us)? == PullOutcome::Frame {
                            break;
                        }
                    } else if t == METransformNeedInput.0 as u32 {
                        self.need_input_count += 1;
                        break;
                    }
                }

                while let Ok(ev) = ev_gen.GetEvent(no_wait) {
                    let t = ev.GetType()?;
                    if t == METransformNeedInput.0 as u32 {
                        self.need_input_count += 1;
                    } else if t == METransformHaveOutput.0 as u32 {
                        let _ = self.pull_one_output(&mut frames, frame.pts_us)?;
                    }
                }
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
                let s: IMFSample = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.output_buf_size)?;
                s.AddBuffer(&b)?;
                Some(s)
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
                    let (w, h) = select_nv12_output_type(&self.transform)?;
                    self.width = w;
                    self.height = h;
                    let info = self.transform.GetOutputStreamInfo(0).unwrap_or_default();
                    self.provides_output_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    self.output_buf_size = info.cbSize.max(w * h * 3 / 2);
                    debug!(w, h, "MF decoder stream change -> renegotiated NV12");
                    Ok(PullOutcome::StreamChanged)
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    Ok(PullOutcome::NeedMoreInput)
                }
                Err(err) => Err(err.into()),
            }
        }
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
                    && Interface::as_raw(&src_dev) == Interface::as_raw(&self.device)
                {
                    let subresource = dxgi_buf.GetSubresourceIndex()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    src_tex.GetDesc(&mut desc);
                    let w = self.width.min(desc.Width).max(2);
                    let h = self.height.min(desc.Height).max(2);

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

            // CPU buffer fallback (software decoder or cross-device): upload NV12 bytes with stride handling.
            let w = self.width.max(2);
            let h = self.height.max(2);
            let dst_tex = self.ensure_srv_nv12_texture(w, h)?;

            if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                let mut scan0: *mut u8 = std::ptr::null_mut();
                let mut pitch_i32: i32 = 0;
                if buf2d.Lock2D(&mut scan0, &mut pitch_i32).is_ok() {
                    if !scan0.is_null() && pitch_i32 > 0 {
                        let pitch = pitch_i32 as usize;
                        let wu = w as usize;
                        let hu = h as usize;
                        let tight_len = (wu * hu * 3) / 2;
                        if pitch == wu {
                            self.context
                                .UpdateSubresource(&dst_tex, 0, None, scan0.cast(), w, 0);
                        } else {
                            self.scratch_nv12.resize(tight_len, 0);
                            for row in 0..hu {
                                std::ptr::copy_nonoverlapping(
                                    scan0.add(row * pitch),
                                    self.scratch_nv12.as_mut_ptr().add(row * wu),
                                    wu,
                                );
                            }
                            let uv_src = scan0.add(hu * pitch);
                            let uv_dst = self.scratch_nv12.as_mut_ptr().add(wu * hu);
                            for row in 0..(hu / 2) {
                                std::ptr::copy_nonoverlapping(
                                    uv_src.add(row * pitch),
                                    uv_dst.add(row * wu),
                                    wu,
                                );
                            }
                            self.context.UpdateSubresource(
                                &dst_tex,
                                0,
                                None,
                                self.scratch_nv12.as_ptr().cast(),
                                w,
                                0,
                            );
                        }
                    }
                    let _ = buf2d.Unlock2D();
                    return Ok(Some(GpuNv12Frame {
                        texture: dst_tex,
                        width: w,
                        height: h,
                        pts_us,
                    }));
                }
            }

            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let wu = w as usize;
            let hu = h as usize;
            let expected = (wu * hu * 3) / 2;
            if !ptr.is_null() && (len as usize) >= expected {
                if (len as usize) == expected {
                    self.context
                        .UpdateSubresource(&dst_tex, 0, None, ptr.cast(), w, 0);
                } else {
                    // Derive padded height/stride if decoder produced macroblock-aligned buffer.
                    let aligned_h = ((len as usize) * 2 / (wu * 3)).max(hu);
                    self.scratch_nv12.resize(expected, 0);
                    std::ptr::copy_nonoverlapping(ptr, self.scratch_nv12.as_mut_ptr(), wu * hu);
                    std::ptr::copy_nonoverlapping(
                        ptr.add(wu * aligned_h),
                        self.scratch_nv12.as_mut_ptr().add(wu * hu),
                        (wu * hu) / 2,
                    );
                    self.context.UpdateSubresource(
                        &dst_tex,
                        0,
                        None,
                        self.scratch_nv12.as_ptr().cast(),
                        w,
                        0,
                    );
                }
            }
            let _ = buffer.Unlock();

            Ok(Some(GpuNv12Frame {
                texture: dst_tex,
                width: w,
                height: h,
                pts_us,
            }))
        }
    }

    fn ensure_srv_nv12_texture(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D, MediaError> {
        let recreate = match &self.srv_nv12_tex {
            Some((cw, ch, _)) => *cw != w || *ch != h,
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
                let mut tex = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.ok_or_else(|| MediaError::Win32("null SRV NV12 tex".into()))?;
                self.srv_nv12_tex = Some((w, h, tex));
            }
        }
        Ok(self.srv_nv12_tex.as_ref().expect("created").2.clone())
    }
}

impl VideoDecoder for MfVideoDecoder {
    fn decode_frame(&mut self, frame: &EncodedVideoFrame) -> Result<Vec<GpuNv12Frame>, MediaError> {
        self.decode_to_gpu(frame)
    }
}

impl Drop for MfVideoDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

unsafe fn select_nv12_output_type(transform: &IMFTransform) -> Result<(u32, u32), MediaError> {
    unsafe {
        let mut idx = 0u32;
        while let Ok(media_type) = transform.GetOutputAvailableType(0, idx) {
            if let Ok(subtype) = media_type.GetGUID(&MF_MT_SUBTYPE)
                && subtype == MFVideoFormat_NV12
            {
                let (mut w, mut h) = media_type
                    .GetUINT64(&MF_MT_FRAME_SIZE)
                    .map(unpack_u32_pair)
                    .unwrap_or((1920, 1080));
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
                return Ok((w.max(2), h.max(2)));
            }
            idx += 1;
        }
        Err(MediaError::DecoderInit(
            "decoder MFT offered no NV12 output media type".into(),
        ))
    }
}
