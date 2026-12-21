use std::{ffi::c_void, time::Instant};

use tracing::debug;
use windows::Win32::Graphics::{
    Direct3D11::{D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D},
    Dxgi::{
        Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource,
    },
    Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
        SelectObject,
    },
};
use windows_core::Interface;

use crate::{D3D11Context, MediaError, enumerate_monitors, monitor_physical_dimensions};

/// Outcome of polling DXGI Desktop Duplication for the next desktop frame.
pub enum CaptureOutcome {
    Frame {
        texture: ID3D11Texture2D,
        width: u32,
        height: u32,
        pts_us: u64,
    },
    Timeout,
    AccessLost,
}

/// Zero-copy GPU desktop capturer using `IDXGIOutputDuplication`.
pub struct DxgiCapturer {
    ctx: D3D11Context,
    dupl: IDXGIOutputDuplication,
    device_name: [u16; 32],
    width: u32,
    height: u32,
    staging_format: DXGI_FORMAT,
    staging_gpu: ID3D11Texture2D,
    has_frame: bool,
    epoch: Instant,
}

unsafe impl Send for DxgiCapturer {}

impl DxgiCapturer {
    /// Opens Desktop Duplication on `monitor_index` using the matching adapter context.
    pub fn open(monitor_index: u32) -> Result<(Self, D3D11Context), MediaError> {
        let (ctx, output, _) = D3D11Context::for_monitor(monitor_index)?;
        let capturer = Self::new_with_output(&ctx, &output)?;
        Ok((capturer, ctx))
    }

    pub fn new_with_output(ctx: &D3D11Context, output: &IDXGIOutput) -> Result<Self, MediaError> {
        unsafe {
            let output1: IDXGIOutput1 = output.cast()?;
            let device_name = output.GetDesc().map(|d| d.DeviceName).unwrap_or([0u16; 32]);
            let dupl = output1.DuplicateOutput(&ctx.device)?;
            let dupl_desc = dupl.GetDesc();
            let width = dupl_desc.ModeDesc.Width.max(2);
            let height = dupl_desc.ModeDesc.Height.max(2);
            let staging_format = DXGI_FORMAT_B8G8R8A8_UNORM;
            let staging_gpu = create_staging_gpu_tex(&ctx.device, width, height, staging_format)?;

            debug!(width, height, "DXGI Desktop Duplication opened");
            Ok(Self {
                ctx: ctx.clone(),
                dupl,
                device_name,
                width,
                height,
                staging_format,
                staging_gpu,
                has_frame: false,
                epoch: Instant::now(),
            })
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns the most recently captured GPU texture when the desktop is static.
    pub fn last_frame(&self) -> Option<(ID3D11Texture2D, u32, u32, u64)> {
        if self.has_frame {
            Some((
                self.staging_gpu.clone(),
                self.width,
                self.height,
                self.epoch.elapsed().as_micros() as u64,
            ))
        } else {
            None
        }
    }

    /// Returns `true` if the monitor's current desktop dimensions differ from this capturer's mode.
    pub fn dimensions_changed(&self, monitor_index: u32) -> bool {
        let dims = if self.device_name[0] != 0 {
            crate::d3d11::query_device_physical_dimensions(&self.device_name)
                .or_else(|| monitor_physical_dimensions(monitor_index))
        } else {
            monitor_physical_dimensions(monitor_index)
        };
        if let Some((pw, ph)) = dims {
            return (pw & !1).max(2) != (self.width & !1).max(2)
                || (ph & !1).max(2) != (self.height & !1).max(2);
        }
        false
    }

    /// Acquires the next desktop frame, copies it GPU-to-GPU, and releases the DXGI frame immediately.
    pub fn acquire_frame(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, MediaError> {
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            match self
                .dupl
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                Ok(()) => {}
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return Ok(CaptureOutcome::Timeout);
                }
                Err(err)
                    if err.code() == DXGI_ERROR_ACCESS_LOST
                        || err.code() == DXGI_ERROR_DEVICE_REMOVED
                        || err.code() == DXGI_ERROR_DEVICE_RESET =>
                {
                    return Ok(CaptureOutcome::AccessLost);
                }
                Err(err) => return Err(err.into()),
            }

            let copy_res = (|| -> Result<bool, MediaError> {
                let res = resource
                    .ok_or_else(|| MediaError::Win32("AcquireNextFrame returned null resource".into()))?;
                let src_tex: ID3D11Texture2D = res.cast()?;
                let updated =
                    !self.has_frame || frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames > 0;
                if updated {
                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    src_tex.GetDesc(&mut src_desc);
                    if src_desc.Format != self.staging_format
                        || src_desc.Width != self.width
                        || src_desc.Height != self.height
                    {
                        self.staging_gpu = create_staging_gpu_tex(
                            &self.ctx.device,
                            src_desc.Width.max(2),
                            src_desc.Height.max(2),
                            src_desc.Format,
                        )?;
                        self.staging_format = src_desc.Format;
                        self.width = src_desc.Width.max(2);
                        self.height = src_desc.Height.max(2);
                    }
                    self.ctx.context.CopyResource(&self.staging_gpu, &src_tex);
                    self.has_frame = true;
                }
                Ok(updated)
            })();

            let release_res = self.dupl.ReleaseFrame();
            let updated = copy_res?;
            if let Err(err) = release_res {
                if err.code() == DXGI_ERROR_ACCESS_LOST
                    || err.code() == DXGI_ERROR_DEVICE_REMOVED
                    || err.code() == DXGI_ERROR_DEVICE_RESET
                {
                    return Ok(CaptureOutcome::AccessLost);
                }
                return Err(err.into());
            }

            if !updated {
                return Ok(CaptureOutcome::Timeout);
            }

            Ok(CaptureOutcome::Frame {
                texture: self.staging_gpu.clone(),
                width: self.width,
                height: self.height,
                pts_us: self.epoch.elapsed().as_micros() as u64,
            })
        }
    }
}

fn create_staging_gpu_tex(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, MediaError> {
    unsafe {
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        device.CreateTexture2D(&tex_desc, None, Some(&mut tex))?;
        tex.ok_or_else(|| MediaError::Win32("null capture texture".into()))
    }
}

/// Fallback Win32 GDI BitBlt desktop capturer for static screens, Optimus conflicts, or UAC/RDP.
pub struct GdiDesktopCapturer {
    ctx: Option<D3D11Context>,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev_obj: HGDIOBJ,
    bits_ptr: *const u8,
    gpu_tex: Option<ID3D11Texture2D>,
    epoch: Instant,
}

unsafe impl Send for GdiDesktopCapturer {}

impl GdiDesktopCapturer {
    pub fn open(ctx: D3D11Context, monitor_index: u32) -> Result<Self, MediaError> {
        Self::open_internal(Some(ctx), monitor_index)
    }

    /// Opens a pure-CPU GDI BitBlt capturer without creating a D3D11 texture.
    pub fn open_cpu_only(monitor_index: u32) -> Result<Self, MediaError> {
        Self::open_internal(None, monitor_index)
    }

    fn open_internal(ctx: Option<D3D11Context>, monitor_index: u32) -> Result<Self, MediaError> {
        let monitors = enumerate_monitors()?;
        let mon = monitors
            .into_iter()
            .find(|m| m.index == monitor_index)
            .ok_or(MediaError::MonitorNotFound(monitor_index))?;
        let width = mon.width.max(2);
        let height = mon.height.max(2);

        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err(MediaError::Win32("GetDC(None) failed".into()));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(None, screen_dc);
                return Err(MediaError::Win32("CreateCompatibleDC failed".into()));
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_raw: *mut c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits_raw, None, 0) {
                Ok(bmp) => bmp,
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                    return Err(err.into());
                }
            };
            let _ = ReleaseDC(None, screen_dc);
            if bitmap.is_invalid() || bits_raw.is_null() {
                let _ = DeleteDC(mem_dc);
                return Err(MediaError::Win32("CreateDIBSection returned null".into()));
            }
            let prev_obj = SelectObject(mem_dc, bitmap);

            let gpu_tex = match &ctx {
                Some(c) => Some(create_staging_gpu_tex(
                    &c.device,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                )?),
                None => None,
            };

            debug!(monitor_index, width, height, gpu = ctx.is_some(), "GDI BitBlt desktop capturer opened");
            Ok(Self {
                ctx,
                origin_x: mon.origin_x,
                origin_y: mon.origin_y,
                width,
                height,
                mem_dc,
                bitmap,
                prev_obj,
                bits_ptr: bits_raw.cast::<u8>(),
                gpu_tex,
                epoch: Instant::now(),
            })
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Captures a desktop frame into the CPU-accessible BGRA DIB buffer.
    pub fn capture_bgra_cpu(&mut self) -> Result<(&[u8], u32, u32, u64), MediaError> {
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err(MediaError::Win32("GetDC(None) failed".into()));
            }
            let blt = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                screen_dc,
                self.origin_x,
                self.origin_y,
                SRCCOPY,
            );
            let _ = ReleaseDC(None, screen_dc);
            blt?;
            let byte_len = (self.width as usize) * (self.height as usize) * 4;
            let slice = std::slice::from_raw_parts(self.bits_ptr, byte_len);
            Ok((
                slice,
                self.width,
                self.height,
                self.epoch.elapsed().as_micros() as u64,
            ))
        }
    }

    pub fn capture_frame(&mut self) -> Result<(ID3D11Texture2D, u32, u32, u64), MediaError> {
        self.capture_bgra_cpu()?;
        let (Some(ctx), Some(gpu_tex)) = (&self.ctx, &self.gpu_tex) else {
            return Err(MediaError::Win32("GdiDesktopCapturer opened in CPU-only mode".into()));
        };
        unsafe {
            ctx.context.UpdateSubresource(
                gpu_tex,
                0,
                None,
                self.bits_ptr.cast(),
                self.width * 4,
                0,
            );
            Ok((
                gpu_tex.clone(),
                self.width,
                self.height,
                self.epoch.elapsed().as_micros() as u64,
            ))
        }
    }
}

impl Drop for GdiDesktopCapturer {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.prev_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.prev_obj);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap);
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}
