use std::time::Instant;

use tracing::debug;
use windows::Win32::Graphics::{
    Direct3D11::{D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D},
    Dxgi::{
        Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource,
    },
};
use windows_core::Interface;

use crate::{D3D11Context, MediaError};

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
    width: u32,
    height: u32,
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
            let dupl = output1.DuplicateOutput(&ctx.device)?;
            let dupl_desc = dupl.GetDesc();
            let width = dupl_desc.ModeDesc.Width.max(2);
            let height = dupl_desc.ModeDesc.Height.max(2);

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut staging_gpu = None;
            ctx.device
                .CreateTexture2D(&tex_desc, None, Some(&mut staging_gpu))?;
            let staging_gpu =
                staging_gpu.ok_or_else(|| MediaError::Win32("null capture texture".into()))?;

            debug!(width, height, "DXGI Desktop Duplication opened");
            Ok(Self {
                ctx: ctx.clone(),
                dupl,
                width,
                height,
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
        if let Ok(monitors) = crate::enumerate_monitors()
            && let Some(mon) = monitors.into_iter().find(|m| m.index == monitor_index)
        {
            return mon.width != self.width || mon.height != self.height;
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
