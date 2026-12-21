use std::sync::Once;

use zerocast_protocol::MonitorInfo;
use tracing::{debug, warn};
use windows::Win32::{
    Foundation::RECT,
    Graphics::{
        Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
            ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
            ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
            ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
            ID3D11VideoProcessorOutputView,
        },
        Dxgi::{
            Common::{
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
            },
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_OUTPUT_DESC, IDXGIAdapter1,
            IDXGIFactory1, IDXGIOutput, IDXGIResource,
        },
        Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW},
    },
    Media::MediaFoundation::{
        IMFDXGIDeviceManager, MF_VERSION, MFCreateDXGIDeviceManager, MFSTARTUP_NOSOCKET, MFStartup,
    },
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};
use windows_core::{Interface, PCWSTR};

use crate::MediaError;

static MF_INIT: Once = Once::new();

thread_local! {
    static COM_MTA_INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Ensures COM is initialized in multithreaded apartment mode on the calling thread.
pub fn ensure_com_mta() {
    COM_MTA_INIT.with(|done| {
        if !done.get() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            done.set(true);
        }
    });
}

/// Starts Windows Media Foundation once per process.
pub fn ensure_mf_started() {
    ensure_com_mta();
    MF_INIT.call_once(|| unsafe {
        if let Err(err) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
            warn!(?err, "MFStartup failed");
        }
    });
}

/// Enables Per-Monitor V2 DPI awareness so DXGI/GDI coordinates match physical monitor pixels.
pub fn enable_per_monitor_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// CPU-accessible copy of an NV12 frame (used by tests and OBS staging output).
#[derive(Debug, Clone, Default)]
pub struct CpuNv12Frame {
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub y_stride: usize,
    pub uv_stride: usize,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
}

/// GPU-resident NV12 `ID3D11Texture2D` frame for zero-copy shader presentation.
#[derive(Debug, Clone)]
pub struct GpuNv12Frame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
}

// Safe because every D3D11Context enables `ID3D11Multithread::SetMultithreadProtected(true)`.
unsafe impl Send for GpuNv12Frame {}
unsafe impl Sync for GpuNv12Frame {}

struct AdapterOutputMatch {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    adapter_index: u32,
    output_index_on_adapter: u32,
}

/// Enumerates all active display outputs across all DXGI adapters.
pub fn enumerate_monitors() -> Result<Vec<MonitorInfo>, MediaError> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut monitors = Vec::new();
        let mut adapter_idx = 0u32;

        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            let desc = adapter.GetDesc1()?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                adapter_idx += 1;
                continue;
            }

            let mut out_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(out_idx) {
                let out_desc: DXGI_OUTPUT_DESC = output.GetDesc()?;
                if out_desc.AttachedToDesktop.as_bool() {
                    let rect = out_desc.DesktopCoordinates;
                    let width = (rect.right - rect.left).max(1) as u32;
                    let height = (rect.bottom - rect.top).max(1) as u32;
                    let name = utf16_z_to_string(&out_desc.DeviceName);
                    let refresh_hz = query_monitor_refresh_hz(&out_desc.DeviceName).unwrap_or(60);
                    let is_primary = rect.left == 0 && rect.top == 0;

                    monitors.push(MonitorInfo {
                        index: monitors.len() as u32,
                        name,
                        width,
                        height,
                        refresh_hz,
                        is_primary,
                        origin_x: rect.left,
                        origin_y: rect.top,
                    });
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }

        Ok(monitors)
    }
}

fn find_monitor_adapter_and_output(monitor_index: u32) -> Result<AdapterOutputMatch, MediaError> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut current = 0u32;
        let mut adapter_idx = 0u32;

        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            let desc = adapter.GetDesc1()?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                adapter_idx += 1;
                continue;
            }

            let mut out_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(out_idx) {
                let out_desc = output.GetDesc()?;
                if out_desc.AttachedToDesktop.as_bool() {
                    if current == monitor_index {
                        return Ok(AdapterOutputMatch {
                            adapter,
                            output,
                            adapter_index: adapter_idx,
                            output_index_on_adapter: out_idx,
                        });
                    }
                    current += 1;
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }

        Err(MediaError::MonitorNotFound(monitor_index))
    }
}

fn query_monitor_refresh_hz(device_name: &[u16; 32]) -> Option<u32> {
    unsafe {
        let mut devmode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut devmode,
        )
        .as_bool()
            && devmode.dmDisplayFrequency > 1
        {
            return Some(devmode.dmDisplayFrequency);
        }
        None
    }
}

pub(crate) fn query_device_physical_dimensions(device_name: &[u16; 32]) -> Option<(u32, u32)> {
    unsafe {
        let mut devmode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut devmode,
        )
        .as_bool()
            && devmode.dmPelsWidth > 0
            && devmode.dmPelsHeight > 0
        {
            return Some((devmode.dmPelsWidth, devmode.dmPelsHeight));
        }
    }
    None
}

/// Queries the physical pixel dimensions of `monitor_index` via `EnumDisplaySettingsW`.
pub fn monitor_physical_dimensions(monitor_index: u32) -> Option<(u32, u32)> {
    let matched = find_monitor_adapter_and_output(monitor_index).ok()?;
    let out_desc = unsafe { matched.output.GetDesc().ok()? };
    if let Some(dims) = query_device_physical_dimensions(&out_desc.DeviceName) {
        return Some(dims);
    }
    let rect = out_desc.DesktopCoordinates;
    let w = (rect.right - rect.left).max(2) as u32;
    let h = (rect.bottom - rect.top).max(2) as u32;
    Some((w, h))
}

fn utf16_z_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

/// Shared multithread-safe D3D11 device + Media Foundation DXGI Device Manager.
#[derive(Clone)]
pub struct D3D11Context {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dxgi_manager: IMFDXGIDeviceManager,
    pub reset_token: u32,
    pub adapter_index: u32,
}

unsafe impl Send for D3D11Context {}
unsafe impl Sync for D3D11Context {}

impl D3D11Context {
    /// Creates a hardware D3D11 context on the default adapter with Media Foundation DXGI support.
    pub fn default_hardware() -> Result<Self, MediaError> {
        ensure_mf_started();
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                let desc = adapter.GetDesc1()?;
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    adapter_idx += 1;
                    continue;
                }
                if let Ok(ctx) = Self::from_adapter(Some(&adapter), adapter_idx) {
                    return Ok(ctx);
                }
                adapter_idx += 1;
            }

            Self::from_adapter(None, 0)
        }
    }

    /// Creates a hardware D3D11 context bound to the exact adapter owning `monitor_index`.
    pub fn for_monitor(monitor_index: u32) -> Result<(Self, IDXGIOutput, u32), MediaError> {
        ensure_mf_started();
        let matched = find_monitor_adapter_and_output(monitor_index)?;
        let ctx = Self::from_adapter(Some(&matched.adapter), matched.adapter_index)?;
        Ok((ctx, matched.output, matched.output_index_on_adapter))
    }

    fn from_adapter(adapter: Option<&IDXGIAdapter1>, adapter_index: u32) -> Result<Self, MediaError> {
        unsafe {
            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;

            let driver_type = if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            };

            let adapter_base = adapter.map(|a| a.cast::<windows::Win32::Graphics::Dxgi::IDXGIAdapter>().unwrap());

            D3D11CreateDevice(
                adapter_base.as_ref(),
                driver_type,
                None,
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;

            let device = device.ok_or(MediaError::NoAdapter)?;
            let context = context.ok_or(MediaError::NoAdapter)?;

            let multithread: ID3D11Multithread = device.cast()?;
            let _ = multithread.SetMultithreadProtected(true);

            let mut reset_token = 0u32;
            let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)?;
            let dxgi_manager = dxgi_manager.ok_or_else(|| {
                MediaError::Win32("MFCreateDXGIDeviceManager returned null".into())
            })?;
            dxgi_manager.ResetDevice(&device, reset_token)?;

            debug!(adapter_index, "initialized D3D11Context with IMFDXGIDeviceManager");
            Ok(Self {
                device,
                context,
                dxgi_manager,
                reset_token,
                adapter_index,
            })
        }
    }

    /// Returns the packed 64-bit DXGI adapter LUID (`HighPart << 32 | LowPart`) if available.
    pub fn adapter_luid_u64(&self) -> Option<u64> {
        unsafe {
            let dxgi_dev: windows::Win32::Graphics::Dxgi::IDXGIDevice = self.device.cast().ok()?;
            let adapter = dxgi_dev.GetAdapter().ok()?;
            let desc = adapter.GetDesc().ok()?;
            let luid = desc.AdapterLuid;
            Some(((luid.HighPart as u32 as u64) << 32) | (luid.LowPart as u64))
        }
    }
}

/// GPU-side BGRA -> NV12 color converter using `ID3D11VideoProcessor`.
pub struct BgraToNv12Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    nv12_ring: [ID3D11Texture2D; 3],
    nv12_out_views: [ID3D11VideoProcessorOutputView; 3],
    cached_in_view: Option<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    ring_idx: usize,
}

unsafe impl Send for BgraToNv12Converter {}

impl BgraToNv12Converter {
    pub fn new(ctx: &D3D11Context, width: u32, height: u32) -> Result<Self, MediaError> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);

        unsafe {
            let video_device: ID3D11VideoDevice = ctx.device.cast()?;
            let video_context: ID3D11VideoContext = ctx.context.cast()?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            let enumerator = video_device.CreateVideoProcessorEnumerator(&content_desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;

            // Configure BT.709 color conversion (available on all Windows 10/11 WDDM 2.0+ drivers).
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            }

            let rect = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect));

            let nv12_ring = [
                create_nv12_vp_output(&ctx.device, width, height)?,
                create_nv12_vp_output(&ctx.device, width, height)?,
                create_nv12_vp_output(&ctx.device, width, height)?,
            ];
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV {
                        MipSlice: 0,
                    },
                },
            };
            let create_out_view = |tex: &ID3D11Texture2D| -> Result<ID3D11VideoProcessorOutputView, MediaError> {
                let mut ov = None;
                video_device
                    .CreateVideoProcessorOutputView(tex, &enumerator, &out_desc, Some(&mut ov))
                    .map_err(|e| MediaError::Win32(format!("CreateVideoProcessorOutputView: {e}")))?;
                ov.ok_or_else(|| MediaError::Win32("null VP output view".into()))
            };
            let nv12_out_views = [
                create_out_view(&nv12_ring[0])?,
                create_out_view(&nv12_ring[1])?,
                create_out_view(&nv12_ring[2])?,
            ];

            Ok(Self {
                video_device,
                video_context,
                enumerator,
                processor,
                device: ctx.device.clone(),
                context: ctx.context.clone(),
                width,
                height,
                nv12_ring,
                nv12_out_views,
                cached_in_view: None,
                ring_idx: 0,
            })
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Converts `bgra_tex` directly on the GPU and returns a reference to the reusable NV12 texture.
    pub fn convert(&mut self, bgra_tex: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, MediaError> {
        unsafe {
            let ptr = Interface::as_raw(bgra_tex) as usize;
            let hit = matches!(&self.cached_in_view, Some((p, _, _)) if *p == ptr);
            if !hit {
                let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut in_view = None;
                self.video_device
                    .CreateVideoProcessorInputView(
                        bgra_tex,
                        &self.enumerator,
                        &in_desc,
                        Some(&mut in_view),
                    )
                    .map_err(|e| MediaError::Win32(format!("CreateVideoProcessorInputView: {e}")))?;
                let in_view =
                    in_view.ok_or_else(|| MediaError::Win32("null VP input view".into()))?;
                self.cached_in_view = Some((ptr, bgra_tex.clone(), in_view));
            }
            let in_view = self
                .cached_in_view
                .as_ref()
                .expect("cached")
                .2
                .clone();

            self.ring_idx = (self.ring_idx + 1) % self.nv12_ring.len();
            let out_view = &self.nv12_out_views[self.ring_idx];

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };

            let res = self.video_context.VideoProcessorBlt(
                &self.processor,
                out_view,
                0,
                std::slice::from_ref(&stream),
            );
            // Note: ManuallyDrop inside D3D11_VIDEO_PROCESSOR_STREAM must be dropped cleanly.
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
            res.map_err(|e| MediaError::Win32(format!("VideoProcessorBlt: {e}")))?;
            self.context.Flush();

            Ok(&self.nv12_ring[self.ring_idx])
        }
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }
}

fn create_nv12_vp_output(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, MediaError> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut tex = None;
        if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_ok()
            && let Some(t) = tex
        {
            return Ok(t);
        }

        // Some drivers reject SHADER_RESOURCE alongside RENDER_TARGET on NV12 VP targets.
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        let mut tex = None;
        device.CreateTexture2D(&desc, None, Some(&mut tex))?;
        tex.ok_or_else(|| MediaError::Win32("CreateTexture2D returned null".into()))
    }
}

/// Helper to create a clean BGRA `ID3D11Texture2D` populated from CPU RGBA/BGRA bytes (used in tests).
pub fn create_bgra_texture_from_bytes(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<ID3D11Texture2D, MediaError> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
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
        let sub = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: width * height * 4,
        };
        let mut tex = None;
        device.CreateTexture2D(&desc, Some(&sub), Some(&mut tex))?;
        tex.ok_or_else(|| MediaError::Win32("CreateTexture2D BGRA returned null".into()))
    }
}

/// Reusable staging reader copying GPU NV12 `ID3D11Texture2D` frames into CPU memory.
pub struct Nv12StagingReader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

unsafe impl Send for Nv12StagingReader {}

impl Nv12StagingReader {
    pub fn new(ctx: &D3D11Context) -> Self {
        Self {
            device: ctx.device.clone(),
            context: ctx.context.clone(),
            staging: None,
        }
    }

    pub fn read_nv12(
        &mut self,
        src: &ID3D11Texture2D,
        src_subresource: u32,
        pts_us: u64,
    ) -> Result<CpuNv12Frame, MediaError> {
        let mut frame = CpuNv12Frame::default();
        self.read_nv12_into(src, src_subresource, pts_us, &mut frame)?;
        Ok(frame)
    }

    pub fn read_nv12_into(
        &mut self,
        src: &ID3D11Texture2D,
        src_subresource: u32,
        pts_us: u64,
        dst: &mut CpuNv12Frame,
    ) -> Result<(), MediaError> {
        unsafe {
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut src_desc);
            let w = src_desc.Width;
            let h = src_desc.Height;

            let recreate = match &self.staging {
                Some((sw, sh, _)) => *sw != w || *sh != h,
                None => true,
            };
            if recreate {
                let st_desc = D3D11_TEXTURE2D_DESC {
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
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex = None;
                self.device.CreateTexture2D(&st_desc, None, Some(&mut tex))?;
                let tex = tex.ok_or_else(|| MediaError::Win32("null staging tex".into()))?;
                self.staging = Some((w, h, tex));
            }

            let staging_tex = &self.staging.as_ref().expect("created").2;
            self.context
                .CopySubresourceRegion(staging_tex, 0, 0, 0, 0, src, src_subresource, None);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            let y_len = pitch * h as usize;
            let uv_rows = (h as usize) / 2;
            let uv_len = pitch * uv_rows;

            dst.width = w;
            dst.height = h;
            dst.pts_us = pts_us;
            dst.y_stride = pitch;
            dst.uv_stride = pitch;
            dst.y_plane.clear();
            dst.y_plane
                .extend_from_slice(std::slice::from_raw_parts(base, y_len));
            dst.uv_plane.clear();
            dst.uv_plane
                .extend_from_slice(std::slice::from_raw_parts(base.add(y_len), uv_len));

            self.context.Unmap(staging_tex, 0);
            Ok(())
        }
    }
}

/// GPU-shared BGRA texture exported via `IDXGIResource::GetSharedHandle` for OBS `gs_texture_open_shared`.
pub struct SharedGpuTexture {
    ctx: D3D11Context,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    _shared_tex: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    cached_in_view: Option<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    shared_handle: u32,
    width: u32,
    height: u32,
}

unsafe impl Send for SharedGpuTexture {}

impl SharedGpuTexture {
    pub fn new(ctx: &D3D11Context, width: u32, height: u32) -> Result<Self, MediaError> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);

        unsafe {
            let video_device: ID3D11VideoDevice = ctx.device.cast()?;
            let video_context: ID3D11VideoContext = ctx.context.cast()?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            let enumerator = video_device.CreateVideoProcessorEnumerator(&content_desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;

            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }

            let rect = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect));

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
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
            };
            let mut tex = None;
            ctx.device.CreateTexture2D(&tex_desc, None, Some(&mut tex))?;
            let shared_tex = tex.ok_or_else(|| MediaError::Win32("null shared texture".into()))?;

            let dxgi_res: IDXGIResource = shared_tex.cast()?;
            let handle = dxgi_res.GetSharedHandle()?;
            let shared_handle = handle.0 as usize as u32;
            if shared_handle == 0 {
                return Err(MediaError::Win32("GetSharedHandle returned null handle".into()));
            }

            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV {
                        MipSlice: 0,
                    },
                },
            };
            let mut out_view = None;
            video_device
                .CreateVideoProcessorOutputView(
                    &shared_tex,
                    &enumerator,
                    &out_desc,
                    Some(&mut out_view),
                )
                .map_err(|e| MediaError::Win32(format!("Shared VP OutputView: {e}")))?;
            let out_view =
                out_view.ok_or_else(|| MediaError::Win32("null shared VP output".into()))?;

            Ok(Self {
                ctx: ctx.clone(),
                video_device,
                video_context,
                enumerator,
                processor,
                _shared_tex: shared_tex,
                out_view,
                cached_in_view: None,
                shared_handle,
                width,
                height,
            })
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn shared_handle(&self) -> u32 {
        self.shared_handle
    }

    /// Converts an NV12 GPU texture directly into the shared BGRA texture on GPU (zero CPU readback).
    pub fn copy_from_nv12_to_shared_bgra(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
    ) -> Result<(), MediaError> {
        unsafe {
            let ptr = Interface::as_raw(nv12_tex) as usize;
            let hit = matches!(&self.cached_in_view, Some((p, _, _)) if *p == ptr);
            if !hit {
                let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut in_view = None;
                self.video_device
                    .CreateVideoProcessorInputView(
                        nv12_tex,
                        &self.enumerator,
                        &in_desc,
                        Some(&mut in_view),
                    )
                    .map_err(|e| MediaError::Win32(format!("Shared VP InputView: {e}")))?;
                let in_view =
                    in_view.ok_or_else(|| MediaError::Win32("null shared VP input".into()))?;
                self.cached_in_view = Some((ptr, nv12_tex.clone(), in_view));
            }
            let in_view = self
                .cached_in_view
                .as_ref()
                .expect("cached")
                .2
                .clone();

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };

            let res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.out_view,
                0,
                std::slice::from_ref(&stream),
            );
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
            res.map_err(|e| MediaError::Win32(format!("Shared VideoProcessorBlt: {e}")))?;
            self.ctx.context.Flush();
            Ok(())
        }
    }
}

/// Converts a top-down 32-bit BGRA buffer into studio-range BT.709 NV12 on CPU (pure-CPU fallback).
pub fn convert_bgra_to_nv12_cpu(
    bgra: &[u8],
    width: u32,
    height: u32,
    pts_us: u64,
) -> CpuNv12Frame {
    let w = (width & !1).max(2) as usize;
    let h = (height & !1).max(2) as usize;
    let src_stride = (width as usize) * 4;
    let mut y_plane = vec![16u8; w * h];
    let mut uv_plane = vec![128u8; w * (h / 2)];

    let avail_h = (bgra.len() / src_stride.max(1)).min(h);
    for y in 0..avail_h {
        let row = &bgra[y * src_stride..y * src_stride + w * 4];
        let y_row = &mut y_plane[y * w..(y + 1) * w];
        for (x, px) in row.chunks_exact(4).take(w).enumerate() {
            let b = px[0] as i32;
            let g = px[1] as i32;
            let r = px[2] as i32;
            let y_val = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_row[x] = y_val.clamp(16, 235) as u8;
        }
    }

    let uv_rows = (avail_h / 2).min(h / 2);
    for by in 0..uv_rows {
        let r0 = &bgra[(by * 2) * src_stride..(by * 2) * src_stride + w * 4];
        let r1 = &bgra[(by * 2 + 1) * src_stride..(by * 2 + 1) * src_stride + w * 4];
        let uv_row = &mut uv_plane[by * w..(by + 1) * w];
        for bx in 0..(w / 2) {
            let o = bx * 8;
            let b = (r0[o] as i32 + r0[o + 4] as i32 + r1[o] as i32 + r1[o + 4] as i32 + 2) >> 2;
            let g = (r0[o + 1] as i32
                + r0[o + 5] as i32
                + r1[o + 1] as i32
                + r1[o + 5] as i32
                + 2)
                >> 2;
            let r = (r0[o + 2] as i32
                + r0[o + 6] as i32
                + r1[o + 2] as i32
                + r1[o + 6] as i32
                + 2)
                >> 2;
            let cb = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
            let cr = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            uv_row[bx * 2] = cb.clamp(16, 240) as u8;
            uv_row[bx * 2 + 1] = cr.clamp(16, 240) as u8;
        }
    }

    CpuNv12Frame {
        width: w as u32,
        height: h as u32,
        pts_us,
        y_stride: w,
        uv_stride: w,
        y_plane,
        uv_plane,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_bgra_to_nv12_bt709_colors_and_odd_truncation() {
        // 5x5 odd dimensions -> truncated to 4x4 even NV12.
        let w = 5u32;
        let h = 5u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        // Fill top-left 2x2 white, top-right 2x2 black, bottom-left 2x2 red, bottom-right 2x2 blue.
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let (b, g, r) = match (x < 2, y < 2) {
                    (true, true) => (255, 255, 255),  // white
                    (false, true) => (0, 0, 0),       // black
                    (true, false) => (0, 0, 255),     // red (BGRA)
                    (false, false) => (255, 0, 0),    // blue (BGRA)
                };
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }
        let nv12 = convert_bgra_to_nv12_cpu(&bgra, w, h, 1234);
        assert_eq!(nv12.width, 4);
        assert_eq!(nv12.height, 4);
        assert_eq!(nv12.pts_us, 1234);
        assert_eq!(nv12.y_plane.len(), 16);
        assert_eq!(nv12.uv_plane.len(), 8);

        // White (0,0) -> Y ~ 235, UV ~ (128, 128)
        assert!(nv12.y_plane[0] >= 230, "white Y={}", nv12.y_plane[0]);
        assert!((nv12.uv_plane[0] as i32 - 128).abs() <= 2);
        assert!((nv12.uv_plane[1] as i32 - 128).abs() <= 2);
        // Black (2,0) -> Y ~ 16
        assert!(nv12.y_plane[2] <= 18, "black Y={}", nv12.y_plane[2]);
        // Red (0,2) -> Cr > 220, Cb < 110
        let red_cb = nv12.uv_plane[4];
        let red_cr = nv12.uv_plane[5];
        assert!(red_cr >= 220 && red_cb <= 115, "red UV=({red_cb},{red_cr})");
        // Blue (2,2) -> Cb >= 220, Cr <= 125
        let blue_cb = nv12.uv_plane[6];
        let blue_cr = nv12.uv_plane[7];
        assert!(blue_cb >= 220 && blue_cr <= 125, "blue UV=({blue_cb},{blue_cr})");
    }
}
