use std::ffi::c_void;

use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0},
    Graphics::{
        Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D, Fxc::D3DCompile},
        Direct3D11::{
            D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
            D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_ALWAYS,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_DEPTH_STENCIL_DESC,
            D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_RASTERIZER_DESC,
            D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RENDER_TARGET_VIEW_DESC,
            D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
            D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_VIEWPORT, ID3D11BlendState,
            ID3D11DepthStencilState, ID3D11DeviceContext, ID3D11PixelShader,
            ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::{
            Common::{
                DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM,
                DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
            },
            DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_NONE,
            DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_SWAP_CHAIN_DESC1,
            DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
            DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice,
            IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2,
        },
    },
    System::Threading::WaitForSingleObjectEx,
};
use windows_core::{Interface, PCSTR};

use anyhow::{Context, Result};
use zerocast_media::D3D11Context;

const VIDEO_SHADER_HLSL: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

cbuffer ViewportRect : register(b0) {
    float4 uv_bounds; // xy = scale, zw = offset in NDC
};

VSOut vs_main(uint vid : SV_VertexID) {
    float2 quad[3] = {
        float2(-1.0, -1.0),
        float2(-1.0,  3.0),
        float2( 3.0, -1.0)
    };
    float2 p = quad[vid];
    VSOut o;
    o.pos = float4(p.x * uv_bounds.x + uv_bounds.z, p.y * uv_bounds.y + uv_bounds.w, 0.0, 1.0);
    o.uv = float2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return o;
}

Texture2D<float>  tex_y  : register(t0);
Texture2D<float2> tex_uv : register(t1);
SamplerState      samp   : register(s0);

// BT.709 studio-range NV12 -> RGB conversion
float4 ps_main(VSOut input) : SV_Target {
    if (input.uv.x < 0.0 || input.uv.x > 1.0 || input.uv.y < 0.0 || input.uv.y > 1.0) {
        return float4(0.05, 0.06, 0.08, 1.0);
    }
    float y  = tex_y.Sample(samp, input.uv);
    float2 uv = tex_uv.Sample(samp, input.uv);
    float y_lin = (y - 16.0 / 255.0) * (255.0 / 219.0);
    float cb = uv.x - 0.5;
    float cr = uv.y - 0.5;
    float r = y_lin + 1.5748 * cr;
    float g = y_lin - 0.187324 * cb - 0.468124 * cr;
    float b = y_lin + 1.8556 * cb;
    return float4(saturate(float3(r, g, b)), 1.0);
}
"#;

/// Direct D3D11 Flip-Model SwapChain renderer presenting zero-copy GPU NV12 textures + `egui` HUD.
pub struct D3D11ViewportRenderer {
    pub ctx: D3D11Context,
    swap_chain: IDXGISwapChain2,
    waitable_object: HANDLE,
    allow_tearing: bool,
    rtv: Option<ID3D11RenderTargetView>,
    width: u32,
    height: u32,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    rasterizer: ID3D11RasterizerState,
    depth_stencil: ID3D11DepthStencilState,
    blend_opaque: ID3D11BlendState,
    cb_rect: windows::Win32::Graphics::Direct3D11::ID3D11Buffer,
    waitable_token_acquired: bool,
    last_cb_rect: Option<[f32; 4]>,
    cached_nv12_ptr: usize,
    cached_y_srv: Option<ID3D11ShaderResourceView>,
    cached_uv_srv: Option<ID3D11ShaderResourceView>,
    pub video_rect_px: [f32; 4], // [x, y, w, h] in client pixels
}

impl D3D11ViewportRenderer {
    pub fn new(hwnd: isize, width: u32, height: u32) -> Result<Self> {
        let ctx = D3D11Context::default_hardware().context("init D3D11Context")?;
        Self::new_with_context(ctx, hwnd, width, height)
    }

    pub fn new_with_context(
        ctx: D3D11Context,
        hwnd: isize,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);

        unsafe {
            let dxgi_dev: IDXGIDevice = ctx.device.cast()?;
            let adapter = dxgi_dev.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;

            let allow_tearing = factory
                .cast::<IDXGIFactory5>()
                .ok()
                .and_then(|f5| {
                    let mut support = windows::Win32::Foundation::BOOL(0);
                    f5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&mut support as *mut windows::Win32::Foundation::BOOL).cast(),
                        std::mem::size_of::<windows::Win32::Foundation::BOOL>() as u32,
                    )
                    .ok()?;
                    Some(support.as_bool())
                })
                .unwrap_or(false);

            let mut sc_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
            if allow_tearing {
                sc_flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
            }

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: sc_flags,
            };

            let sc1: IDXGISwapChain1 =
                factory.CreateSwapChainForHwnd(&ctx.device, HWND(hwnd as *mut _), &desc, None, None)?;
            let _ = factory.MakeWindowAssociation(
                HWND(hwnd as *mut _),
                windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER,
            );
            let swap_chain: IDXGISwapChain2 = sc1.cast()?;
            swap_chain.SetMaximumFrameLatency(1)?;
            let waitable_object = swap_chain.GetFrameLatencyWaitableObject();

            let (vs_blob, ps_blob) = compile_hlsl_pair(VIDEO_SHADER_HLSL, "vs_main", "ps_main")?;
            let mut vs = None;
            ctx.device
                .CreateVertexShader(blob_slice(&vs_blob), None, Some(&mut vs))?;
            let vs = vs.context("CreateVertexShader")?;

            let mut ps = None;
            ctx.device
                .CreatePixelShader(blob_slice(&ps_blob), None, Some(&mut ps))?;
            let ps = ps.context("CreatePixelShader")?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                ..Default::default()
            };
            let mut sampler = None;
            ctx.device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;
            let sampler = sampler.context("CreateSamplerState")?;

            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            ctx.device
                .CreateRasterizerState(&rast_desc, Some(&mut rasterizer))?;
            let rasterizer = rasterizer.context("CreateRasterizerState")?;

            let ds_desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: false.into(),
                StencilEnable: false.into(),
                ..Default::default()
            };
            let mut depth_stencil = None;
            ctx.device
                .CreateDepthStencilState(&ds_desc, Some(&mut depth_stencil))?;
            let depth_stencil = depth_stencil.context("CreateDepthStencilState")?;

            let blend_desc = D3D11_BLEND_DESC {
                RenderTarget: [
                    D3D11_RENDER_TARGET_BLEND_DESC {
                        BlendEnable: false.into(),
                        SrcBlend: D3D11_BLEND_ONE,
                        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                        BlendOp: D3D11_BLEND_OP_ADD,
                        SrcBlendAlpha: D3D11_BLEND_ONE,
                        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                        BlendOpAlpha: D3D11_BLEND_OP_ADD,
                        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                    },
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                ],
                ..Default::default()
            };
            let mut blend_opaque = None;
            ctx.device
                .CreateBlendState(&blend_desc, Some(&mut blend_opaque))?;
            let blend_opaque = blend_opaque.context("CreateBlendState")?;

            let cb_desc = windows::Win32::Graphics::Direct3D11::D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DYNAMIC,
                BindFlags: windows::Win32::Graphics::Direct3D11::D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb_rect = None;
            ctx.device.CreateBuffer(&cb_desc, None, Some(&mut cb_rect))?;
            let cb_rect = cb_rect.context("CreateBuffer cb_rect")?;

            let mut renderer = Self {
                ctx,
                swap_chain,
                waitable_object,
                allow_tearing,
                rtv: None,
                width,
                height,
                vs,
                ps,
                sampler,
                rasterizer,
                depth_stencil,
                blend_opaque,
                cb_rect,
                waitable_token_acquired: false,
                last_cb_rect: None,
                cached_nv12_ptr: 0,
                cached_y_srv: None,
                cached_uv_srv: None,
                video_rect_px: [0.0, 0.0, width as f32, height as f32],
            };
            renderer.create_rtv()?;
            let _ = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            Ok(renderer)
        }
    }

    fn create_rtv(&mut self) -> Result<()> {
        unsafe {
            let backbuffer: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut rtv = None;
            self.ctx
                .device
                .CreateRenderTargetView(&backbuffer, Some(&rtv_desc), Some(&mut rtv))?;
            self.rtv = rtv;
            Ok(())
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return Ok(());
        }
        unsafe {
            self.ctx.context.OMSetRenderTargets(None, None);
            self.rtv = None;
            let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
            if self.allow_tearing {
                flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
            }
            self.swap_chain.ResizeBuffers(
                2,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(flags as i32),
            )?;
            self.width = width;
            self.height = height;
            self.create_rtv()?;
            Ok(())
        }
    }

    fn ensure_nv12_srvs(&mut self, tex: &ID3D11Texture2D) -> Result<()> {
        let ptr = Interface::as_raw(tex) as usize;
        if self.cached_nv12_ptr == ptr
            && self.cached_y_srv.is_some()
            && self.cached_uv_srv.is_some()
        {
            return Ok(());
        }
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);

            let y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut y_srv = None;
            self.ctx
                .device
                .CreateShaderResourceView(tex, Some(&y_desc), Some(&mut y_srv))?;

            let uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut uv_srv = None;
            self.ctx
                .device
                .CreateShaderResourceView(tex, Some(&uv_desc), Some(&mut uv_srv))?;

            self.cached_nv12_ptr = ptr;
            self.cached_y_srv = y_srv;
            self.cached_uv_srv = uv_srv;
            Ok(())
        }
    }

    /// Polls or waits for the SwapChain frame latency waitable object once per Present.
    pub fn try_acquire_present_slot(&mut self, timeout_ms: u32) -> bool {
        if self.waitable_token_acquired || self.waitable_object.is_invalid() {
            return true;
        }
        let ready = unsafe {
            WaitForSingleObjectEx(self.waitable_object, timeout_ms, false) == WAIT_OBJECT_0
        };
        if ready {
            self.waitable_token_acquired = true;
        }
        ready
    }

    /// Presents one frame: optional zero-copy NV12 video + `egui` HUD overlay on the same SwapChain.
    pub fn render_frame<F>(
        &mut self,
        nv12_frame: Option<(&ID3D11Texture2D, u32, u32)>,
        top_inset_px: f32,
        vsync: bool,
        draw_egui: F,
    ) -> Result<()>
    where
        F: FnOnce(&windows::Win32::Graphics::Direct3D11::ID3D11Device, &ID3D11DeviceContext, (u32, u32)) -> Result<()>,
    {
        unsafe {
            if vsync {
                let _ = self.try_acquire_present_slot(4);
            }

            let Some(rtv) = self.rtv.clone() else {
                anyhow::bail!("SwapChain RTV missing (device lost or resize failed)");
            };
            let clear_color = [0.06f32, 0.07f32, 0.09f32, 1.0f32];
            self.ctx.context.ClearRenderTargetView(&rtv, &clear_color);
            self.ctx
                .context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.width as f32,
                Height: self.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.context.RSSetViewports(Some(&[vp]));

            if let Some((tex, vid_w, vid_h)) = nv12_frame {
                self.ensure_nv12_srvs(tex)?;

                // Aspect-preserving fit inside client viewport below optional docked HUD inset.
                let win_w = self.width as f32;
                let win_h = self.height.max(1) as f32;
                let top_inset = top_inset_px.clamp(0.0, (win_h - 1.0).max(0.0));
                let avail_h = (win_h - top_inset).max(1.0);
                let area_aspect = win_w / avail_h;
                let vid_aspect = vid_w as f32 / vid_h.max(1) as f32;
                let (rect_w, rect_h) = if area_aspect > vid_aspect {
                    (avail_h * vid_aspect, avail_h)
                } else {
                    (win_w, win_w / vid_aspect)
                };
                let rect_x = (win_w - rect_w) * 0.5;
                let rect_y = top_inset + (avail_h - rect_h) * 0.5;
                self.video_rect_px = [rect_x, rect_y, rect_w, rect_h];

                let sx = rect_w / win_w;
                let sy = rect_h / win_h;
                let cx = rect_x + rect_w * 0.5;
                let cy = rect_y + rect_h * 0.5;
                let ox = (cx / win_w) * 2.0 - 1.0;
                let oy = 1.0 - (cy / win_h) * 2.0;

                let vals = [sx, sy, ox, oy];
                if self.last_cb_rect != Some(vals) {
                    let mut mapped = std::mem::zeroed();
                    if self
                        .ctx
                        .context
                        .Map(
                            &self.cb_rect,
                            0,
                            windows::Win32::Graphics::Direct3D11::D3D11_MAP_WRITE_DISCARD,
                            0,
                            Some(&mut mapped),
                        )
                        .is_ok()
                    {
                        std::ptr::copy_nonoverlapping(vals.as_ptr(), mapped.pData.cast::<f32>(), 4);
                        self.ctx.context.Unmap(&self.cb_rect, 0);
                        self.last_cb_rect = Some(vals);
                    }
                }

                self.ctx.context.IASetInputLayout(None);
                self.ctx
                    .context
                    .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.ctx.context.VSSetShader(&self.vs, None);
                self.ctx
                    .context
                    .VSSetConstantBuffers(0, Some(&[Some(self.cb_rect.clone())]));
                self.ctx.context.PSSetShader(&self.ps, None);
                self.ctx
                    .context
                    .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                self.ctx.context.PSSetShaderResources(
                    0,
                    Some(&[self.cached_y_srv.clone(), self.cached_uv_srv.clone()]),
                );
                self.ctx.context.RSSetState(&self.rasterizer);
                self.ctx.context.OMSetDepthStencilState(&self.depth_stencil, 0);
                self.ctx
                    .context
                    .OMSetBlendState(&self.blend_opaque, None, 0xFFFF_FFFF);
                self.ctx.context.Draw(3, 0);

                // Unbind SRVs cleanly.
                self.ctx.context.PSSetShaderResources(0, Some(&[None, None]));
            }

            // Draw egui HUD / Dashboard on the exact same RTV.
            draw_egui(&self.ctx.device, &self.ctx.context, (self.width, self.height))?;

            let (interval, flags) = if vsync {
                (1u32, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0))
            } else if self.allow_tearing {
                (0u32, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0u32, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0))
            };
            let present_hr = self.swap_chain.Present(interval, flags);
            self.waitable_token_acquired = false;
            if present_hr == DXGI_ERROR_DEVICE_REMOVED || present_hr == DXGI_ERROR_DEVICE_RESET {
                anyhow::bail!("DXGI device lost during Present: {present_hr:?}");
            }
            Ok(())
        }
    }
}

impl Drop for D3D11ViewportRenderer {
    fn drop(&mut self) {
        unsafe {
            if !self.waitable_object.is_invalid() {
                let _ = CloseHandle(self.waitable_object);
            }
        }
    }
}

pub(crate) fn compile_hlsl_pair(
    source: &str,
    vs_entry: &str,
    ps_entry: &str,
) -> Result<(windows::Win32::Graphics::Direct3D::ID3DBlob, windows::Win32::Graphics::Direct3D::ID3DBlob)> {
    unsafe {
        let src_bytes = source.as_bytes();
        let vs_c = std::ffi::CString::new(vs_entry)?;
        let ps_c = std::ffi::CString::new(ps_entry)?;

        let mut vs_blob = None;
        let mut err_blob = None;
        if let Err(err) = D3DCompile(
            src_bytes.as_ptr().cast(),
            src_bytes.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(vs_c.as_ptr().cast()),
            PCSTR(c"vs_5_0".as_ptr().cast()),
            0,
            0,
            &mut vs_blob,
            Some(&mut err_blob),
        ) {
            let msg = err_blob
                .as_ref()
                .map(|b| String::from_utf8_lossy(blob_slice(b)).to_string())
                .unwrap_or_else(|| err.to_string());
            anyhow::bail!("VS D3DCompile failed: {msg}");
        }

        let mut ps_blob = None;
        let mut err_blob = None;
        if let Err(err) = D3DCompile(
            src_bytes.as_ptr().cast(),
            src_bytes.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(ps_c.as_ptr().cast()),
            PCSTR(c"ps_5_0".as_ptr().cast()),
            0,
            0,
            &mut ps_blob,
            Some(&mut err_blob),
        ) {
            let msg = err_blob
                .as_ref()
                .map(|b| String::from_utf8_lossy(blob_slice(b)).to_string())
                .unwrap_or_else(|| err.to_string());
            anyhow::bail!("PS D3DCompile failed: {msg}");
        }

        Ok((vs_blob.context("vs blob")?, ps_blob.context("ps blob")?))
    }
}

pub(crate) unsafe fn blob_slice(
    blob: &windows::Win32::Graphics::Direct3D::ID3DBlob,
) -> &[u8] {
    unsafe {
        let ptr: *const c_void = blob.GetBufferPointer();
        let len = blob.GetBufferSize();
        std::slice::from_raw_parts(ptr.cast(), len)
    }
}
