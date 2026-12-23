use std::collections::HashMap;

use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};
use windows::Win32::{
    Foundation::RECT,
    Graphics::{
        Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
        Direct3D11::{
            D3D11_APPEND_ALIGNED_ELEMENT, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER,
            D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC,
            D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC,
            D3D11_COMPARISON_ALWAYS, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE,
            D3D11_DEPTH_STENCIL_DESC, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_WRITE_DISCARD,
            D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
            D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SUBRESOURCE_DATA,
            D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_DYNAMIC, ID3D11BlendState, ID3D11Buffer, ID3D11DepthStencilState,
            ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader,
            ID3D11RasterizerState, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
            ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT,
            DXGI_SAMPLE_DESC,
        },
    },
};
use windows_core::PCSTR;

use crate::renderer::{blob_slice, compile_hlsl_pair};

const EGUI_HLSL: &str = r#"
cbuffer ScreenSize : register(b0) {
    float2 screen_size_points;
    float2 _pad;
};

struct VSIn {
    float2 pos   : POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

struct VSOut {
    float4 pos   : SV_Position;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

VSOut vs_main(VSIn input) {
    VSOut o;
    float2 ndc = float2(
        2.0 * input.pos.x / screen_size_points.x - 1.0,
        1.0 - 2.0 * input.pos.y / screen_size_points.y
    );
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = input.uv;
    o.color = input.color;
    return o;
}

Texture2D    tex0  : register(t0);
SamplerState samp0 : register(s0);

float4 ps_main(VSOut input) : SV_Target {
    float4 tex_col = tex0.Sample(samp0, input.uv);
    return tex_col * input.color;
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct EguiVertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
}

struct GpuTexture {
    _tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
}

struct CpuTexture {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct DrawBatch {
    index_start: u32,
    index_count: u32,
    base_vertex: i32,
    scissor: RECT,
    texture_id: egui::TextureId,
}

/// Native Direct3D 11 `egui` painter sharing the main SwapChain without `wgpu`.
pub struct EguiD3D11Painter {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    input_layout: ID3D11InputLayout,
    cb_screen: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend_state: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    depth_stencil: ID3D11DepthStencilState,
    vb: Option<(ID3D11Buffer, usize)>,
    ib: Option<(ID3D11Buffer, usize)>,
    textures: HashMap<egui::TextureId, GpuTexture>,
    cpu_textures: HashMap<egui::TextureId, CpuTexture>,
    scratch_vertices: Vec<EguiVertex>,
    scratch_indices: Vec<u32>,
    scratch_draws: Vec<DrawBatch>,
}

impl EguiD3D11Painter {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let (vs_blob, ps_blob) = compile_hlsl_pair(EGUI_HLSL, "vs_main", "ps_main")?;
            let mut vs = None;
            device.CreateVertexShader(blob_slice(&vs_blob), None, Some(&mut vs))?;
            let vs = vs.context("egui VS")?;

            let mut ps = None;
            device.CreatePixelShader(blob_slice(&ps_blob), None, Some(&mut ps))?;
            let ps = ps.context("egui PS")?;

            let elems = [
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"TEXCOORD".as_ptr().cast()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: D3D11_APPEND_ALIGNED_ELEMENT,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"COLOR".as_ptr().cast()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    InputSlot: 0,
                    AlignedByteOffset: D3D11_APPEND_ALIGNED_ELEMENT,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut input_layout = None;
            device.CreateInputLayout(&elems, blob_slice(&vs_blob), Some(&mut input_layout))?;
            let input_layout = input_layout.context("egui input layout")?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb_screen = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb_screen))?;
            let cb_screen = cb_screen.context("egui cb_screen")?;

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
            device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;
            let sampler = sampler.context("egui sampler")?;

            let blend_desc = D3D11_BLEND_DESC {
                RenderTarget: [
                    D3D11_RENDER_TARGET_BLEND_DESC {
                        BlendEnable: true.into(),
                        SrcBlend: D3D11_BLEND_ONE,
                        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                        BlendOp: D3D11_BLEND_OP_ADD,
                        SrcBlendAlpha: D3D11_BLEND_ONE,
                        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                        BlendOpAlpha: D3D11_BLEND_OP_ADD,
                        RenderTargetWriteMask: 0x0F,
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
            let mut blend_state = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend_state))?;
            let blend_state = blend_state.context("egui blend")?;

            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            device.CreateRasterizerState(&rast_desc, Some(&mut rasterizer))?;
            let rasterizer = rasterizer.context("egui rasterizer")?;

            let ds_desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: false.into(),
                StencilEnable: false.into(),
                ..Default::default()
            };
            let mut depth_stencil = None;
            device.CreateDepthStencilState(&ds_desc, Some(&mut depth_stencil))?;
            let depth_stencil = depth_stencil.context("egui depth stencil")?;

            Ok(Self {
                vs,
                ps,
                input_layout,
                cb_screen,
                sampler,
                blend_state,
                rasterizer,
                depth_stencil,
                vb: None,
                ib: None,
                textures: HashMap::new(),
                cpu_textures: HashMap::new(),
                scratch_vertices: Vec::new(),
                scratch_indices: Vec::new(),
                scratch_draws: Vec::new(),
            })
        }
    }

    pub fn upload_textures(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        delta: &egui::TexturesDelta,
    ) -> Result<()> {
        for (id, deltas) in &delta.set {
            for image_delta in deltas {
                self.set_texture(device, context, *id, image_delta)?;
            }
        }
        Ok(())
    }

    pub fn free_textures(&mut self, delta: &egui::TexturesDelta) {
        for id in &delta.free {
            self.textures.remove(id);
            self.cpu_textures.remove(id);
        }
    }

    /// Rebuilds all GPU resources on a new D3D11 device after device-lost and re-uploads cached textures.
    pub fn recreate_for_device(
        &mut self,
        device: &ID3D11Device,
        _context: &ID3D11DeviceContext,
    ) -> Result<()> {
        let mut fresh = Self::new(device)?;
        for (&id, cpu) in &self.cpu_textures {
            fresh.create_gpu_texture_from_rgba(device, id, cpu.width, cpu.height, &cpu.rgba)?;
        }
        // Only move the CPU atlas after every GPU texture upload succeeds.
        fresh.cpu_textures = std::mem::take(&mut self.cpu_textures);
        *self = fresh;
        Ok(())
    }

    fn create_gpu_texture_from_rgba(
        &mut self,
        device: &ID3D11Device,
        id: egui::TextureId,
        w: u32,
        h: u32,
        rgba_bytes: &[u8],
    ) -> Result<()> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let sub = D3D11_SUBRESOURCE_DATA {
                pSysMem: rgba_bytes.as_ptr().cast(),
                SysMemPitch: w * 4,
                SysMemSlicePitch: w * h * 4,
            };
            let mut tex = None;
            device.CreateTexture2D(&desc, Some(&sub), Some(&mut tex))?;
            let tex = tex.context("egui CreateTexture2D")?;

            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv = None;
            device.CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))?;
            let srv = srv.context("egui SRV")?;

            self.textures.insert(
                id,
                GpuTexture {
                    _tex: tex,
                    srv,
                    width: w,
                    height: h,
                },
            );
            Ok(())
        }
    }

    fn set_texture(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        id: egui::TextureId,
        delta: &egui::epaint::ImageDelta,
    ) -> Result<()> {
        let [w, h] = delta.image.resolution();
        let rgba_bytes: &[u8] = match &delta.image {
            egui::ImageData::Color(c) => c.as_raw(),
        };

        unsafe {
            if let Some([ox, oy]) = delta.pos {
                if let Some(cpu) = self.cpu_textures.get_mut(&id)
                    && ox + w <= cpu.width as usize
                    && oy + h <= cpu.height as usize
                {
                    let dst_stride = cpu.width as usize * 4;
                    let src_stride = w * 4;
                    for row in 0..h {
                        let dst_off = (oy + row) * dst_stride + ox * 4;
                        let src_off = row * src_stride;
                        cpu.rgba[dst_off..dst_off + src_stride]
                            .copy_from_slice(&rgba_bytes[src_off..src_off + src_stride]);
                    }
                }
                if let Some(existing) = self.textures.get(&id)
                    && ox + w <= existing.width as usize
                    && oy + h <= existing.height as usize
                {
                    let box_region = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                        left: ox as u32,
                        top: oy as u32,
                        front: 0,
                        right: (ox + w) as u32,
                        bottom: (oy + h) as u32,
                        back: 1,
                    };
                    context.UpdateSubresource(
                        &existing._tex,
                        0,
                        Some(&box_region),
                        rgba_bytes.as_ptr().cast(),
                        (w * 4) as u32,
                        0,
                    );
                }
                return Ok(());
            }

            // Persist CPU backing copy before GPU upload so device-lost recovery never loses atlas data.
            self.cpu_textures.insert(
                id,
                CpuTexture {
                    width: w as u32,
                    height: h as u32,
                    rgba: rgba_bytes.to_vec(),
                },
            );
            self.create_gpu_texture_from_rgba(device, id, w as u32, h as u32, rgba_bytes)?;
            Ok(())
        }
    }

    pub fn paint(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        screen_px: (u32, u32),
        pixels_per_point: f32,
        primitives: &[egui::ClippedPrimitive],
    ) -> Result<()> {
        if primitives.is_empty() {
            return Ok(());
        }

        self.scratch_vertices.clear();
        self.scratch_indices.clear();
        self.scratch_draws.clear();

        for clipped in primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &clipped.primitive else {
                continue;
            };
            if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                continue;
            }

            let clip = clipped.clip_rect;
            let scissor = RECT {
                left: (clip.min.x * pixels_per_point).floor().max(0.0) as i32,
                top: (clip.min.y * pixels_per_point).floor().max(0.0) as i32,
                right: (clip.max.x * pixels_per_point)
                    .ceil()
                    .min(screen_px.0 as f32) as i32,
                bottom: (clip.max.y * pixels_per_point)
                    .ceil()
                    .min(screen_px.1 as f32) as i32,
            };
            if scissor.right <= scissor.left || scissor.bottom <= scissor.top {
                continue;
            }

            let base_vertex = self.scratch_vertices.len() as i32;
            let index_start = self.scratch_indices.len() as u32;
            let index_count = mesh.indices.len() as u32;

            self.scratch_vertices.extend(mesh.vertices.iter().map(|v| EguiVertex {
                pos: [v.pos.x, v.pos.y],
                uv: [v.uv.x, v.uv.y],
                color: v.color.to_array(),
            }));
            self.scratch_indices.extend_from_slice(&mesh.indices);
            self.scratch_draws.push(DrawBatch {
                index_start,
                index_count,
                base_vertex,
                scissor,
                texture_id: mesh.texture_id,
            });
        }

        if self.scratch_draws.is_empty() {
            return Ok(());
        }

        unsafe {
            let screen_pts = [
                screen_px.0 as f32 / pixels_per_point,
                screen_px.1 as f32 / pixels_per_point,
                0.0f32,
                0.0f32,
            ];
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&self.cb_screen, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(screen_pts.as_ptr(), mapped.pData.cast::<f32>(), 4);
            context.Unmap(&self.cb_screen, 0);

            context.IASetInputLayout(&self.input_layout);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.cb_screen.clone())]));
            context.PSSetShader(&self.ps, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.RSSetState(&self.rasterizer);
            context.OMSetDepthStencilState(&self.depth_stencil, 0);
            context.OMSetBlendState(&self.blend_state, None, 0xFFFF_FFFF);

            let vb_bytes = self.scratch_vertices.len() * std::mem::size_of::<EguiVertex>();
            let ib_bytes = self.scratch_indices.len() * std::mem::size_of::<u32>();
            let vb = self.ensure_dynamic_vb(device, vb_bytes)?;
            let ib = self.ensure_dynamic_ib(device, ib_bytes)?;

            let mut m_vb = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m_vb))?;
            std::ptr::copy_nonoverlapping(
                self.scratch_vertices.as_ptr().cast::<u8>(),
                m_vb.pData.cast::<u8>(),
                vb_bytes,
            );
            context.Unmap(&vb, 0);

            let mut m_ib = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m_ib))?;
            std::ptr::copy_nonoverlapping(
                self.scratch_indices.as_ptr().cast::<u8>(),
                m_ib.pData.cast::<u8>(),
                ib_bytes,
            );
            context.Unmap(&ib, 0);

            let stride = std::mem::size_of::<EguiVertex>() as u32;
            let offset = 0u32;
            context.IASetVertexBuffers(0, 1, Some(&Some(vb)), Some(&stride), Some(&offset));
            context.IASetIndexBuffer(&ib, DXGI_FORMAT_R32_UINT, 0);

            let mut last_texture: Option<egui::TextureId> = None;
            let mut last_scissor: Option<RECT> = None;

            for batch in &self.scratch_draws {
                if last_scissor != Some(batch.scissor) {
                    context.RSSetScissorRects(Some(&[batch.scissor]));
                    last_scissor = Some(batch.scissor);
                }

                if last_texture != Some(batch.texture_id) {
                    if let Some(tex) = self.textures.get(&batch.texture_id) {
                        context.PSSetShaderResources(0, Some(&[Some(tex.srv.clone())]));
                    } else {
                        context.PSSetShaderResources(0, Some(&[None]));
                    }
                    last_texture = Some(batch.texture_id);
                }

                context.DrawIndexed(batch.index_count, batch.index_start, batch.base_vertex);
            }

            context.PSSetShaderResources(0, Some(&[None]));
            Ok(())
        }
    }

    fn ensure_dynamic_vb(&mut self, device: &ID3D11Device, needed: usize) -> Result<ID3D11Buffer> {
        let alloc = needed.next_power_of_two().max(4096);
        let recreate = match &self.vb {
            Some((_, cap)) => *cap < needed,
            None => true,
        };
        if recreate {
            unsafe {
                let desc = D3D11_BUFFER_DESC {
                    ByteWidth: alloc as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                let mut buf = None;
                device.CreateBuffer(&desc, None, Some(&mut buf))?;
                self.vb = Some((buf.context("egui VB")?, alloc));
            }
        }
        Ok(self.vb.as_ref().expect("vb").0.clone())
    }

    fn ensure_dynamic_ib(&mut self, device: &ID3D11Device, needed: usize) -> Result<ID3D11Buffer> {
        let alloc = needed.next_power_of_two().max(4096);
        let recreate = match &self.ib {
            Some((_, cap)) => *cap < needed,
            None => true,
        };
        if recreate {
            unsafe {
                let desc = D3D11_BUFFER_DESC {
                    ByteWidth: alloc as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                let mut buf = None;
                device.CreateBuffer(&desc, None, Some(&mut buf))?;
                self.ib = Some((buf.context("egui IB")?, alloc));
            }
        }
        Ok(self.ib.as_ref().expect("ib").0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use windows::Win32::Graphics::{
        Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_RENDER_TARGET_VIEW_DESC,
            D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
            D3D11_BIND_RENDER_TARGET,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    };
    use zerocast_media::D3D11Context;

    #[test]
    fn d3d11_painter_renders_exact_vertex_color() {
        let Ok(d3d) = D3D11Context::default_hardware() else {
            return;
        };
        let mut painter = EguiD3D11Painter::new(&d3d.device).expect("init painter");

        let tex_id = egui::TextureId::Managed(0);
        let image_delta = egui::epaint::ImageDelta::full(
            egui::ImageData::Color(Arc::new(egui::ColorImage::filled(
                [1, 1],
                egui::Color32::WHITE,
            ))),
            egui::TextureOptions::NEAREST,
        );
        painter
            .set_texture(&d3d.device, &d3d.context, tex_id, &image_delta)
            .expect("upload 1x1 white texture");

        let w = 4u32;
        let h = 4u32;
        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0) as u32,
            ..Default::default()
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };

        let bgra = unsafe {
            let mut rt_tex = None;
            d3d.device
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
                .expect("rt tex");
            let rt_tex = rt_tex.unwrap();

            let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut rtv = None;
            d3d.device
                .CreateRenderTargetView(&rt_tex, Some(&rtv_desc), Some(&mut rtv))
                .expect("rtv");
            let rtv = rtv.unwrap();

            let clear = [0.0f32, 0.0, 0.0, 1.0];
            d3d.context.ClearRenderTargetView(&rtv, &clear);
            d3d.context.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            d3d.context.RSSetViewports(Some(&[vp]));

            let mut mesh = egui::Mesh::with_texture(tex_id);
            let col = egui::Color32::from_rgba_premultiplied(240, 120, 60, 255);
            mesh.add_rect_with_uv(
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(w as f32, h as f32)),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                col,
            );
            let prims = vec![egui::ClippedPrimitive {
                clip_rect: egui::Rect::EVERYTHING,
                primitive: egui::epaint::Primitive::Mesh(mesh),
            }];
            painter
                .paint(&d3d.device, &d3d.context, (w, h), 1.0, &prims)
                .expect("paint quad");
            d3d.context.OMSetRenderTargets(None, None);

            let mut staging = None;
            d3d.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .expect("staging tex");
            let staging = staging.unwrap();
            d3d.context.CopyResource(&staging, &rt_tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            d3d.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map staging");
            let ptr = mapped.pData.cast::<u8>();
            let px = [*ptr.add(0), *ptr.add(1), *ptr.add(2), *ptr.add(3)];
            d3d.context.Unmap(&staging, 0);
            px
        };

        assert!(
            bgra[0].abs_diff(60) <= 2
                && bgra[1].abs_diff(120) <= 2
                && bgra[2].abs_diff(240) <= 2
                && bgra[3].abs_diff(255) <= 2,
            "expected BGRA ~(60, 120, 240, 255), got {bgra:?}"
        );
    }

    #[test]
    fn recreate_for_device_reuploads_cached_textures_and_renders() {
        let d3d1 = zerocast_media::D3D11Context::default_hardware().expect("init D3D11 #1");
        let mut painter = EguiD3D11Painter::new(&d3d1.device).expect("init painter #1");

        let tex_id = egui::TextureId::Managed(42);
        let base_img = egui::ColorImage::filled([2, 2], egui::Color32::from_rgba_unmultiplied(10, 20, 30, 255));
        let patch_img = egui::ColorImage::filled([1, 1], egui::Color32::from_rgba_unmultiplied(240, 120, 60, 255));
        let mut delta = egui::TexturesDelta::default();
        delta.set.insert(
            tex_id,
            vec![
                egui::epaint::ImageDelta::full(base_img, egui::TextureOptions::NEAREST),
                egui::epaint::ImageDelta::partial([1, 1], patch_img, egui::TextureOptions::NEAREST),
            ]
            .into(),
        );
        painter
            .upload_textures(&d3d1.device, &d3d1.context, &delta)
            .expect("upload textures on device #1");
        delta.clear();

        let d3d2 = zerocast_media::D3D11Context::default_hardware().expect("init D3D11 #2");
        painter
            .recreate_for_device(&d3d2.device, &d3d2.context)
            .expect("recreate painter on device #2");

        let cpu = painter.cpu_textures.get(&tex_id).expect("cached cpu texture preserved");
        assert_eq!((cpu.width, cpu.height), (2, 2));
        // Patched pixel at (1, 1) must reflect the partial update.
        assert_eq!(&cpu.rgba[12..16], &[240, 120, 60, 255]);
        assert!(painter.textures.contains_key(&tex_id));

        let w = 8u32;
        let h = 8u32;
        let bgra = unsafe {
            let rt_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut rt_tex = None;
            d3d2.device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex)).unwrap();
            let rt_tex = rt_tex.unwrap();
            let mut rtv = None;
            d3d2.device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv)).unwrap();
            let rtv = rtv.unwrap();
            d3d2.context.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            d3d2.context.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            d3d2.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));

            let mut mesh = egui::Mesh::with_texture(tex_id);
            mesh.add_rect_with_uv(
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(w as f32, h as f32)),
                egui::Rect::from_min_max(egui::pos2(0.75, 0.75), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
            let prims = vec![egui::ClippedPrimitive {
                clip_rect: egui::Rect::EVERYTHING,
                primitive: egui::epaint::Primitive::Mesh(mesh),
            }];
            painter
                .paint(&d3d2.device, &d3d2.context, (w, h), 1.0, &prims)
                .expect("paint using recreated texture");
            d3d2.context.OMSetRenderTargets(None, None);

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..rt_desc
            };
            let mut staging = None;
            d3d2.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)).unwrap();
            let staging = staging.unwrap();
            d3d2.context.CopyResource(&staging, &rt_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            d3d2.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
            let ptr = mapped.pData.cast::<u8>();
            let px = [*ptr.add(0), *ptr.add(1), *ptr.add(2), *ptr.add(3)];
            d3d2.context.Unmap(&staging, 0);
            px
        };

        assert!(
            bgra[0].abs_diff(60) <= 2
                && bgra[1].abs_diff(120) <= 2
                && bgra[2].abs_diff(240) <= 2
                && bgra[3].abs_diff(255) <= 2,
            "expected patched BGRA ~(60, 120, 240, 255) after recreate, got {bgra:?}"
        );
    }
}
