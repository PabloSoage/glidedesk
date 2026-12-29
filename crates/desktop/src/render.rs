//! Presents decoded pictures: plane textures converted to RGB in the fragment shader
//! (full-range BT.709, as the server encodes) and drawn over the window. 4:2:0 comes as two
//! planes (Y, interleaved UV at half size), 4:4:4 as three full-size ones (Y, U, V), each
//! with its own pipeline. The swap chain does not wait for vblank when the platform allows
//! it (lowest latency).

use std::sync::Arc;

use anyhow::{Context, Result};
use winit::window::Window;

use crate::video::{Chroma, Picture};

/// The vertex stage both pipelines share, and the colour conversion.
const VERTEX: &str = r#"
struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One triangle that covers the viewport.
@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Out;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}

// Full-range BT.709.
fn rgb(y: f32, u: f32, v: f32) -> vec4<f32> {
    let r = y + 1.5748 * v;
    let g = y - 0.1873 * u - 0.4681 * v;
    let b = y + 1.8556 * u;
    return vec4<f32>(clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

const NV12: &str = r#"
@group(0) @binding(0) var ty: texture_2d<f32>;
@group(0) @binding(1) var tuv: texture_2d<f32>;
@group(0) @binding(2) var s: sampler;
// Picture size over the texture size (the planes are as wide as their stride).
@group(0) @binding(3) var<uniform> scale: vec4<f32>;

@fragment
fn fs(i: Out) -> @location(0) vec4<f32> {
    let y = textureSample(ty, s, i.uv * scale.xy).r;
    let c = textureSample(tuv, s, i.uv * scale.zw).rg - vec2<f32>(0.5);
    return rgb(y, c.x, c.y);
}
"#;

const YUV444: &str = r#"
@group(0) @binding(0) var ty: texture_2d<f32>;
@group(0) @binding(1) var tu: texture_2d<f32>;
@group(0) @binding(2) var tv: texture_2d<f32>;
@group(0) @binding(3) var s: sampler;
// Picture size over the texture size (the planes are as wide as their stride).
@group(0) @binding(4) var<uniform> scale: vec4<f32>;

@fragment
fn fs(i: Out) -> @location(0) vec4<f32> {
    let y = textureSample(ty, s, i.uv * scale.xy).r;
    let u = textureSample(tu, s, i.uv * scale.zw).r - 0.5;
    let v = textureSample(tv, s, i.uv * scale.zw).r - 0.5;
    return rgb(y, u, v);
}
"#;

/// The picture's textures: Y and UV (4:2:0), or Y, U and V (4:4:4).
struct Planes {
    textures: Vec<wgpu::Texture>,
    bind: wgpu::BindGroup,
    /// Drawn with the 4:4:4 pipeline.
    yuv444: bool,
    /// (4:4:4, Y stride, chroma stride, width, height) these were made for.
    key: (bool, u32, u32, u32, u32),
}

/// A pipeline for one layout of planes.
struct Stage {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

/// A picture shared by the decoder, opened on the window's device.
#[cfg(windows)]
struct Opened {
    id: u32,
    /// Weak: the decoder writes again to those nobody else holds.
    picture: std::sync::Weak<crate::shared::Shared>,
    texture: wgpu::Texture,
    bind: wgpu::BindGroup,
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    painter: Painter,
}

/// Draws pictures into any texture.
struct Painter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    nv12: Stage,
    yuv444: Stage,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    planes: Option<Planes>,
    /// The scale in `uniform`.
    scale: [f32; 4],
    /// The shared pictures shown last, the newest at the end; while there is any, they are
    /// drawn instead of `planes`. The one before stays taken: the GPU may still read it.
    #[cfg(windows)]
    shown: Vec<Arc<crate::shared::Shared>>,
    #[cfg(windows)]
    opened: Vec<Opened>,
}

impl Renderer {
    /// `vendor`: draw on the first GPU of this PCI vendor (`--gpu`) that can show the window.
    pub fn new(
        instance: &wgpu::Instance,
        window: Arc<Window>,
        vendor: Option<u32>,
    ) -> Result<Self> {
        let size = window.inner_size();
        let surface = instance.create_surface(window)?;
        let chosen = vendor.and_then(|v| {
            pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
                .into_iter()
                .find(|a| a.get_info().vendor == v && a.is_surface_supported(&surface))
        });
        let adapter = match chosen {
            Some(a) => a,
            None => pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .context("no graphics adapter")?,
        };
        tracing::info!(adapter = ?adapter.get_info().name, backend = ?adapter.get_info().backend, "Graphics");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_features: adapter.features() & wgpu::Features::TEXTURE_FORMAT_NV12,
                ..Default::default()
            }))?;
        #[cfg(windows)]
        crate::shared::enable(&device);
        let caps = surface.get_capabilities(&adapter);
        // The YUV values are already gamma-encoded: a non-sRGB target keeps them as they are.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let present_mode = [wgpu::PresentMode::Immediate, wgpu::PresentMode::Mailbox]
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
        tracing::info!(?format, ?present_mode, "Swap chain");
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);

        Ok(Self {
            painter: Painter::new(device, queue, format),
            surface,
            config,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.painter.device, &self.config);
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.painter.device
    }

    #[allow(dead_code)]
    pub fn queue(&self) -> &wgpu::Queue {
        &self.painter.queue
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    /// Renders a frame using a custom drawing closure onto the swapchain.
    pub fn render_frame<F>(&mut self, draw_fn: F) -> bool
    where
        F: FnOnce(&wgpu::Device, &wgpu::Queue, &wgpu::TextureView),
    {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.painter.device, &self.config);
                return false;
            }
            _ => return false,
        };
        let view = frame.texture.create_view(&Default::default());
        draw_fn(&self.painter.device, &self.painter.queue, &view);
        self.painter.queue.present(frame);
        true
    }

    /// Draws `picture` (or the last one again); false if the surface was not available.
    pub fn draw(&mut self, picture: Option<&Picture>) -> bool {
        if let Some(p) = picture {
            self.painter.upload(p);
        }
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.painter.device, &self.config);
                return false;
            }
            _ => return false,
        };
        let view = frame.texture.create_view(&Default::default());
        self.painter.paint(&view);
        self.painter.queue.present(frame);
        true
    }
}

impl Painter {
    fn new(device: wgpu::Device, queue: wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let nv12 = stage(&device, format, "nv12", NV12, 2);
        let yuv444 = stage(&device, format, "yuv444", YUV444, 3);
        // Linear filtering: while the window and the desktop differ in size (during a
        // resize) the picture is scaled; at 1:1 it samples texel centres exactly.
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("scale"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device,
            queue,
            nv12,
            yuv444,
            sampler,
            uniform,
            planes: None,
            scale: [0.0; 4],
            #[cfg(windows)]
            shown: Vec::new(),
            #[cfg(windows)]
            opened: Vec::new(),
        }
    }

    /// Texture columns and rows the picture takes, of the first plane (x, y) and of the
    /// others (z, w).
    fn set_scale(&mut self, scale: [f32; 4]) {
        if self.scale != scale {
            let bytes: Vec<u8> = scale.iter().flat_map(|f| f.to_le_bytes()).collect();
            self.queue.write_buffer(&self.uniform, 0, &bytes);
            self.scale = scale;
        }
    }

    fn bind(&self, views: &[wgpu::TextureView], stage: &Stage) -> wgpu::BindGroup {
        let mut entries: Vec<wgpu::BindGroupEntry> = views
            .iter()
            .enumerate()
            .map(|(i, view)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: wgpu::BindingResource::TextureView(view),
            })
            .collect();
        let n = views.len() as u32;
        entries.push(wgpu::BindGroupEntry {
            binding: n,
            resource: wgpu::BindingResource::Sampler(&self.sampler),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: n + 1,
            resource: self.uniform.as_entire_binding(),
        });
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("planes"),
            layout: &stage.layout,
            entries: &entries,
        })
    }

    /// Makes a picture of the decoder's the one to draw.
    #[cfg(windows)]
    fn show(&mut self, p: &Picture, shared: &Arc<crate::shared::Shared>) -> Result<()> {
        if !self.opened.iter().any(|o| o.id == shared.id) {
            // Those of a decoder that is gone, or of another size.
            self.opened.retain(|o| o.picture.strong_count() > 0);
            let texture = crate::shared::open(&self.device, shared)?;
            let view = |aspect| {
                texture.create_view(&wgpu::TextureViewDescriptor {
                    aspect,
                    ..Default::default()
                })
            };
            let views = [
                view(wgpu::TextureAspect::Plane0),
                view(wgpu::TextureAspect::Plane1),
            ];
            self.opened.push(Opened {
                bind: self.bind(&views, &self.nv12),
                id: shared.id,
                picture: Arc::downgrade(shared),
                texture,
            });
        }
        let (x, y) = (
            p.width as f32 / shared.width as f32,
            p.height as f32 / shared.height as f32,
        );
        self.set_scale([x, y, x, y]);
        self.shown.push(Arc::clone(shared));
        if self.shown.len() > 2 {
            self.shown.remove(0);
        }
        Ok(())
    }

    fn plane(&self, w: u32, h: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    /// Makes `p` the picture to draw.
    fn upload(&mut self, p: &Picture) {
        #[cfg(windows)]
        if let Chroma::Shared(shared) = &p.chroma {
            if let Err(e) = self.show(p, shared) {
                tracing::warn!(error = format!("{e:#}"), "Copying pictures through memory");
                crate::shared::disable();
            }
            return;
        }
        let ch = p.height.div_ceil(2);
        // (data, bytes per row, texels per row, rows, format) of each plane.
        let planes: Vec<(&[u8], u32, u32, u32, wgpu::TextureFormat)> = match &p.chroma {
            Chroma::Nv12 { uv, stride } => vec![
                (p.y.as_slice(), p.y_stride, p.y_stride, p.height, wgpu::TextureFormat::R8Unorm),
                (uv.as_slice(), *stride, stride / 2, ch, wgpu::TextureFormat::Rg8Unorm),
            ],
            Chroma::Planar { u, v, stride } => vec![
                (p.y.as_slice(), p.y_stride, p.y_stride, p.height, wgpu::TextureFormat::R8Unorm),
                (u.as_slice(), *stride, *stride, p.height, wgpu::TextureFormat::R8Unorm),
                (v.as_slice(), *stride, *stride, p.height, wgpu::TextureFormat::R8Unorm),
            ],
            #[cfg(windows)]
            Chroma::Shared(_) => return,
        };
        let yuv444 = matches!(p.chroma, Chroma::Planar { .. });
        let chroma_stride = planes[1].1;
        let key = (yuv444, p.y_stride, chroma_stride, p.width, p.height);
        if self.planes.as_ref().is_none_or(|pl| pl.key != key) {
            let textures: Vec<wgpu::Texture> = planes
                .iter()
                .map(|&(_, _, texels, rows, format)| self.plane(texels, rows, format))
                .collect();
            let views: Vec<wgpu::TextureView> = textures
                .iter()
                .map(|t| t.create_view(&Default::default()))
                .collect();
            let stage = if yuv444 { &self.yuv444 } else { &self.nv12 };
            let bind = self.bind(&views, stage);
            self.planes = Some(Planes {
                textures,
                bind,
                yuv444,
                key,
            });
        }
        // The chroma texture holds `width / 2` (4:2:0, two bytes a texel) or `width`
        // (4:4:4) picture columns: either way width over its bytes per row.
        self.set_scale([
            p.width as f32 / p.y_stride as f32,
            1.0,
            p.width as f32 / chroma_stride as f32,
            1.0,
        ]);
        let pl = self.planes.as_ref().expect("created above");
        for (tex, &(data, stride, texels, rows, _)) in pl.textures.iter().zip(&planes) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(rows),
                },
                wgpu::Extent3d {
                    width: texels,
                    height: rows,
                    depth_or_array_layers: 1,
                },
            );
        }
        #[cfg(windows)]
        {
            self.shown.clear();
            self.opened.clear();
        }
    }

    /// Draws the current picture over all of `view`.
    fn paint(&self, view: &wgpu::TextureView) {
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            #[cfg(windows)]
            let shared = self
                .shown
                .last()
                .and_then(|s| self.opened.iter().find(|o| o.id == s.id));
            #[cfg(windows)]
            if let Some(o) = shared {
                pass.set_pipeline(&self.nv12.pipeline);
                pass.set_bind_group(0, &o.bind, &[]);
                pass.draw(0..3, 0..1);
            }
            #[cfg(windows)]
            let planes = self.planes.as_ref().filter(|_| shared.is_none());
            #[cfg(not(windows))]
            let planes = self.planes.as_ref();
            if let Some(pl) = planes {
                let stage = if pl.yuv444 { &self.yuv444 } else { &self.nv12 };
                pass.set_pipeline(&stage.pipeline);
                pass.set_bind_group(0, &pl.bind, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        // Direct3D 11 writes to it again: it wants it back in the common state.
        #[cfg(windows)]
        if let Some(o) = self
            .shown
            .last()
            .and_then(|s| self.opened.iter().find(|o| o.id == s.id))
        {
            enc.transition_resources(
                std::iter::empty(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &o.texture,
                    selector: None,
                    state: wgpu::TextureUses::PRESENT,
                }),
            );
        }
        self.queue.submit([enc.finish()]);
    }
}

/// The bind group layout (`textures` planes, a sampler, the scale uniform) and the pipeline
/// of the fragment shader `fragment`.
fn stage(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    label: &str,
    fragment: &str,
    textures: u32,
) -> Stage {
    let source = format!("{VERTEX}{fragment}");
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let mut entries: Vec<wgpu::BindGroupLayoutEntry> = (0..textures)
        .map(|binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        })
        .collect();
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: textures,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    });
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: textures + 1,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &entries,
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&layout)],
        ..Default::default()
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        multiview_mask: None,
        cache: None,
    });
    Stage { pipeline, layout }
}

#[cfg(all(test, windows))]
mod tests {
    use std::time::Instant;

    use glidedesk_client::gfx::VideoCodec;

    use super::*;
    use crate::decode::Decoder;

    /// What the painter draws of `p`, `w`×`h` RGBA.
    fn drawn(painter: &mut Painter, p: &Picture, w: u32, h: u32) -> Vec<u8> {
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let target = painter.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        painter.upload(p);
        painter.paint(&target.create_view(&Default::default()));
        let row = (w * 4).next_multiple_of(256);
        let buffer = painter.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row * h),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = painter.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: None,
                },
            },
            target.size(),
        );
        painter.queue.submit([enc.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
        painter.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let data = buffer.slice(..).get_mapped_range().unwrap().to_vec();
        data.chunks(row as usize).flat_map(|r| &r[..w as usize * 4]).copied().collect()
    }

    /// Where the access units of an Annex B stream start, and its end: each one starts at a
    /// parameter set (or SEI, delimiter) or a first slice after a slice.
    fn access_units(data: &[u8], codec: VideoCodec) -> Vec<usize> {
        let (mut starts, mut slice_before) = (vec![], true);
        for i in 0..data.len() - 6 {
            if data[i..i + 3] == [0, 0, 1] {
                let (slice, first) = match codec {
                    VideoCodec::Hevc => (data[i + 3] >> 1 & 0x3f < 32, data[i + 5] & 0x80 != 0),
                    VideoCodec::H264 => (matches!(data[i + 3] & 0x1f, 1..=5), data[i + 4] & 0x80 != 0),
                };
                if slice_before && (!slice || first) {
                    starts.push(i.saturating_sub(1));
                    slice_before = false;
                }
                slice_before |= slice;
            }
        }
        starts.push(data.len());
        starts
    }

    /// Every GPU of this computer that takes NV12 textures.
    fn gpus() -> Vec<(String, wgpu::Device, wgpu::Queue)> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::DX12;
        let instance = wgpu::Instance::new(desc);
        pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12))
            .into_iter()
            .filter(|a| a.get_info().device_type != wgpu::DeviceType::Cpu)
            .filter_map(|a| {
                let (device, queue) = pollster::block_on(a.request_device(&wgpu::DeviceDescriptor {
                    required_features: wgpu::Features::TEXTURE_FORMAT_NV12,
                    ..Default::default()
                }))
                .inspect_err(|e| println!("{}: {e}", a.get_info().name))
                .ok()?;
                Some((a.get_info().name, device, queue))
            })
            .collect()
    }

    /// A decoder on the GPU of `device`, handing over textures or going through memory.
    fn decoder_on(device: &wgpu::Device, codec: VideoCodec, shared: bool) -> Decoder {
        crate::shared::enable(device);
        let decoder = Decoder::new(codec, true).unwrap();
        if !shared {
            crate::shared::disable();
        }
        decoder
    }

    /// The same frames through shared textures and through system memory look the same.
    /// Needs a GPU that decodes HEVC, and a stream (Annex B) in GLIDEDESK_TEST_HEVC:
    /// `cargo test --release -p glidedesk-desktop shared -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a GPU"]
    fn shared_pictures_look_the_same() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let data = std::fs::read(std::env::var("GLIDEDESK_TEST_HEVC").unwrap()).unwrap();
        let starts = access_units(&data, VideoCodec::Hevc);
        for (name, device, queue) in gpus() {
            println!("{name}");
            let mut all = vec![];
            for shared in [false, true] {
                let mut painter = Painter::new(device.clone(), queue.clone(), wgpu::TextureFormat::Rgba8Unorm);
                let mut decoder = decoder_on(&device, VideoCodec::Hevc, shared);
                let mut pictures = vec![];
                for au in starts.windows(2).take(60) {
                    let Some((p, _)) = decoder.decode(&data[au[0]..au[1]], Instant::now()).unwrap() else { continue };
                    assert_eq!(matches!(p.chroma, Chroma::Shared(_)), shared);
                    let (w, h) = (p.width, p.height);
                    pictures.push(drawn(&mut painter, &p, w, h));
                }
                all.push(pictures);
            }
            assert!(all[0].len() > 10 && all[0].len() == all[1].len());
            assert_ne!(all[0][0], *all[0].last().unwrap(), "the test video must move");
            for (n, (a, b)) in all[0].iter().zip(&all[1]).enumerate() {
                let worst = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                assert!(worst <= 1, "picture {n} differs by {worst}");
            }
        }
    }

    /// How long a picture takes from its data to drawn, on every GPU and in software. Streams
    /// (Annex B; `.h264`, else HEVC) in GLIDEDESK_TEST_VIDEO, separated by `;`:
    /// `cargo test --release -p glidedesk-desktop decoding_times -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, needs a GPU"]
    fn decoding_times() {
        let gpus = gpus();
        for file in std::env::var("GLIDEDESK_TEST_VIDEO").unwrap().split(';') {
            let codec = if file.ends_with(".h264") { VideoCodec::H264 } else { VideoCodec::Hevc };
            let data = std::fs::read(file).unwrap();
            let starts = access_units(&data, codec);
            println!("{file}");
            for (name, device, queue) in &gpus {
                let mut last_drawn = vec![];
                for way in ["texture", "memory", "software"] {
                    let mut decoder = match way {
                        "software" => Decoder::new(codec, false).unwrap(),
                        _ => decoder_on(device, codec, way == "texture"),
                    };
                    let mut painter = Painter::new(device.clone(), queue.clone(), wgpu::TextureFormat::Rgba8Unorm);
                    let (mut decode, mut total, mut on_gpu, mut handed) = (vec![], vec![], 0, 0);
                    let mut last = None;
                    for au in starts.windows(2) {
                        let t = Instant::now();
                        let (p, hw) = match decoder.decode(&data[au[0]..au[1]], t) {
                            Ok(Some(d)) => d,
                            Ok(None) => continue,
                            Err(e) => {
                                println!("  {name}, {way}: {e:#}");
                                break;
                            }
                        };
                        decode.push(t.elapsed());
                        painter.upload(&p);
                        painter.queue.submit([]);
                        painter.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                        total.push(t.elapsed());
                        on_gpu += usize::from(hw);
                        handed += usize::from(matches!(p.chroma, Chroma::Shared(_)));
                        last = Some(p);
                    }
                    let Some(p) = last else { continue };
                    last_drawn.push(drawn(&mut painter, &p, p.width, p.height));
                    let ms = |v: &mut Vec<std::time::Duration>, q: usize| {
                        v.sort();
                        v[(v.len() - 1) * q / 100].as_secs_f64() * 1000.0
                    };
                    println!(
                        "  {name}, {way}: {} pictures ({on_gpu} by the GPU, {handed} as textures), decode {:.2} ms (p99 {:.2}), with upload {:.2} ms (p99 {:.2})",
                        total.len(), ms(&mut decode, 50), ms(&mut decode, 99), ms(&mut total, 50), ms(&mut total, 99),
                    );
                }
                // Whoever decodes it, the last picture is the same.
                for other in last_drawn.iter().skip(1) {
                    let worst = last_drawn[0].iter().zip(other).map(|(a, b)| a.abs_diff(*b)).max();
                    assert!(worst <= Some(1), "{name}: the last picture differs by {worst:?}");
                }
            }
        }
    }
}
