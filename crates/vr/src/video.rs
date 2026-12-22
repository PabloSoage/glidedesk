//! Decoding (FFmpeg over D3D11VA) and drawing, all on the headset's GPU: the picture never
//! goes through system memory.

use std::ffi::{CStr, c_void};
use std::path::Path;
use std::ptr;
use std::slice;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use driver_glidedesk::gpu::{blob, compile};
use ffmpeg_sys_next as ff;
use glidedesk_proto::vr::{FrameHeader, VideoFormat};
use tracing::info;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
};
use windows::core::{Interface, s};

/// Pictures in turns: shown, ready, being drawn, and the next one.
const PICTURES: usize = 4;

/// The grid each eye is drawn with, as in show.hlsl.
const SIDE: u32 = 64;
const CELLS: u32 = 2 * SIDE + 1;

/// FFmpeg's `AVD3D11VADeviceContext` (libavutil/hwcontext_d3d11va.h).
#[repr(C)]
struct AvD3d11vaDeviceContext {
    device: *mut c_void,
    device_context: *mut c_void,
    video_device: *mut c_void,
    video_context: *mut c_void,
    lock: Option<unsafe extern "C" fn(*mut c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    lock_ctx: *mut c_void,
}

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    /// `adapter`: the DXGI number of the headset's GPU; else the first whose name contains
    /// `name` (the system's default one, if empty).
    pub fn new(adapter: Option<u32>, name: &str) -> Result<Self> {
        // SAFETY: Direct3D calls with valid arguments.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let describe = |a: &IDXGIAdapter1| {
                a.GetDesc1()
                    .map(|d| {
                        String::from_utf16_lossy(&d.Description)
                            .trim_end_matches('\0')
                            .to_owned()
                    })
                    .unwrap_or_default()
            };
            let chosen = match adapter {
                Some(n) => Some(factory.EnumAdapters1(n).context("the headset's GPU")?),
                None if name.is_empty() => None,
                None => Some(
                    (0..)
                        .map_while(|i| factory.EnumAdapters1(i).ok())
                        .find(|a| describe(a).to_lowercase().contains(&name.to_lowercase()))
                        .with_context(|| format!("no GPU matches {name:?}"))?,
                ),
            };
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                chosen.as_ref().map(|a| a.cast()).transpose()?.as_ref(),
                if chosen.is_some() {
                    D3D_DRIVER_TYPE_UNKNOWN
                } else {
                    D3D_DRIVER_TYPE_HARDWARE
                },
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("creating the Direct3D 11 device")?;
            let (device, context): (ID3D11Device, ID3D11DeviceContext) =
                (device.context("no device")?, context.context("no context")?);
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let dxgi: IDXGIDevice = device.cast()?;
            let _ = dxgi.SetGPUThreadPriority(7);
            let used: IDXGIAdapter1 = dxgi.GetAdapter()?.cast()?;
            info!(gpu = describe(&used), "Decoding GPU");
            Ok(Self { device, context })
        }
    }
}

/// A picture the GPU has decoded and drawn.
pub struct Picture {
    pub index: usize,
    pub frame_id: u32,
    pub header: FrameHeader,
    /// When the GPU finished it.
    pub ready: Instant,
}

struct Target {
    texture: ID3D11Texture2D,
    view: Option<ID3D11RenderTargetView>,
    /// Tells when the GPU has drawn it.
    done: ID3D11Query,
}

/// Finished pictures: both eyes side by side, as the headset takes them.
pub struct Pictures {
    targets: Vec<Target>,
}

impl Pictures {
    pub fn new(gpu: &Gpu, format: &VideoFormat) -> Result<Self> {
        let make = || -> Result<Target> {
            // SAFETY: valid descriptions.
            unsafe {
                let mut texture = None;
                gpu.device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: format.eye[0] * 2,
                        Height: format.eye[1],
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut texture),
                )?;
                let texture: ID3D11Texture2D = texture.context("no texture")?;
                let mut view = None;
                gpu.device
                    .CreateRenderTargetView(&texture, None, Some(&mut view))?;
                let mut done = None;
                let query = D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                };
                gpu.device.CreateQuery(&query, Some(&mut done))?;
                Ok(Target {
                    texture,
                    view,
                    done: done.context("no query")?,
                })
            }
        };
        Ok(Self {
            targets: (0..PICTURES).map(|_| make()).collect::<Result<_>>()?,
        })
    }

    pub fn texture(&self, index: usize) -> &ID3D11Texture2D {
        &self.targets[index].texture
    }

    /// One that is not `busy`.
    pub fn free(&self, busy: impl Fn(usize) -> bool) -> usize {
        (0..PICTURES).find(|i| !busy(*i)).unwrap_or(0)
    }

    /// Until the GPU has drawn picture `index`.
    pub fn wait(&self, gpu: &Gpu, index: usize) -> Result<()> {
        let start = Instant::now();
        let mut finished = 0i32;
        // (GetData succeeds with S_FALSE, and no data, until then.)
        // SAFETY: the query is on this device, and its result is a BOOL.
        while unsafe {
            gpu.context.GetData(
                &self.targets[index].done,
                Some((&raw mut finished).cast()),
                4,
                0,
            )
        }
        .is_err()
            || finished == 0
        {
            ensure!(start.elapsed().as_millis() < 500, "the GPU does not answer");
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        Ok(())
    }
}

pub struct Decoder {
    gpu: Gpu,
    ctx: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    renderer: Renderer,
    size: (u32, u32),
}

// SAFETY: the FFmpeg objects are only used from the thread that owns the decoder.
unsafe impl Send for Decoder {}

fn averror(e: i32) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: the buffer is large enough and NUL-terminated by av_strerror.
    unsafe {
        ff::av_strerror(e, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

/// Only the GPU will do: software decoding cannot keep up with a headset.
unsafe extern "C" fn get_format(
    _: *mut ff::AVCodecContext,
    formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    let mut p = formats;
    // SAFETY: FFmpeg passes a list ended by AV_PIX_FMT_NONE.
    unsafe {
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == ff::AVPixelFormat::AV_PIX_FMT_D3D11 {
                return *p;
            }
            p = p.add(1);
        }
    }
    ff::AVPixelFormat::AV_PIX_FMT_NONE
}

impl Decoder {
    pub fn new(gpu: &Gpu, format: &VideoFormat) -> Result<Self> {
        // SAFETY: valid arguments; the FFmpeg objects are owned by `this`.
        unsafe {
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_HEVC);
            ensure!(!codec.is_null(), "FFmpeg has no HEVC decoder");
            let this = Self {
                gpu: gpu.clone(),
                ctx: ff::avcodec_alloc_context3(codec),
                pkt: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                renderer: Renderer::new(gpu, format)?,
                size: format.size(),
            };
            let mut hw = ff::av_hwdevice_ctx_alloc(ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
            ensure!(!hw.is_null(), "out of memory");
            let d3d = (*(*hw).data.cast::<ff::AVHWDeviceContext>())
                .hwctx
                .cast::<AvD3d11vaDeviceContext>();
            // A reference of FFmpeg's own, released with the context.
            (*d3d).device = gpu.device.clone().into_raw();
            let e = ff::av_hwdevice_ctx_init(hw);
            if e < 0 {
                ff::av_buffer_unref(&mut hw);
                bail!("this GPU has no Direct3D 11 video decoding: {}", averror(e));
            }
            let c = &mut *this.ctx;
            c.hw_device_ctx = hw;
            c.get_format = Some(get_format);
            c.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            c.thread_count = 1;
            let e = ff::avcodec_open2(this.ctx, codec, ptr::null_mut());
            ensure!(e >= 0, "opening the decoder: {}", averror(e));
            Ok(this)
        }
    }

    /// Decodes a frame, draws it into picture `index`: tells the GPU to, `Pictures::wait` is
    /// for the end of it. False if the decoder has no picture to give yet. (Drawn
    /// when it is shown instead, it would get in the way of decoding the next one, which on an
    /// integrated GPU takes long enough to miss a refresh.)
    pub fn decode(&mut self, data: &[u8], pictures: &Pictures, index: usize) -> Result<bool> {
        // SAFETY: FFmpeg copies unreferenced packets; the frame's texture is alive until
        // av_frame_unref; both textures are on the same device and format.
        unsafe {
            let pkt = &mut *self.pkt;
            pkt.data = data.as_ptr().cast_mut();
            pkt.size = data.len() as i32;
            let e = ff::avcodec_send_packet(self.ctx, self.pkt);
            pkt.data = ptr::null_mut();
            pkt.size = 0;
            ensure!(e >= 0, "decoding: {}", averror(e));
            let mut got = false;
            loop {
                let e = ff::avcodec_receive_frame(self.ctx, self.frame);
                if e == ff::AVERROR(libc::EAGAIN) {
                    break;
                }
                ensure!(e >= 0, "decoding: {}", averror(e));
                let f = &*self.frame;
                if f.format != ff::AVPixelFormat::AV_PIX_FMT_D3D11 as i32 {
                    bail!("the GPU did not decode the video");
                }
                let raw = f.data[0].cast::<c_void>();
                let source = ID3D11Texture2D::from_raw_borrowed(&raw).context("no texture")?;
                let region = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: self.size.0,
                    bottom: self.size.1,
                    back: 1,
                };
                self.gpu.context.CopySubresourceRegion(
                    &self.renderer.video,
                    0,
                    0,
                    0,
                    0,
                    source,
                    f.data[1] as usize as u32,
                    Some(&region),
                );
                ff::av_frame_unref(self.frame);
                got = true;
            }
            if !got {
                return Ok(false);
            }
            self.renderer.draw(&pictures.targets[index]);
            let c = &self.gpu.context;
            c.End(&pictures.targets[index].done);
            c.Flush();
        }
        Ok(true)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: owned by `self`, freed once.
        unsafe {
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.frame);
        }
    }
}

/// As `Params` in show.hlsl.
#[repr(C)]
struct Params {
    x_range: [[f32; 4]; 2],
    x_bend: [[f32; 4]; 2],
    y: [f32; 8],
    coded: [f32; 2],
    scale: f32,
    chroma_zero: f32,
}

/// Draws the video as the headset takes it: RGB, with the edges at their full size.
struct Renderer {
    gpu: Gpu,
    /// The decoded frame, where shaders can read it, and views of its two planes.
    video: ID3D11Texture2D,
    planes: [Option<ID3D11ShaderResourceView>; 2],
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
    size: (u32, u32),
}

impl Renderer {
    fn new(gpu: &Gpu, format: &VideoFormat) -> Result<Self> {
        let size = (format.eye[0] * 2, format.eye[1]);
        let source = include_str!("show.hlsl");
        let (vs, ps) = (
            compile(source, s!("vertex"), s!("vs_5_0"))?,
            compile(source, s!("pixel"), s!("ps_5_0"))?,
        );
        let split = |c: [f32; 8]| ([c[0], c[1], c[2], c[3]], [c[4], c[5], c[6], c[7]]);
        let (l, r) = (
            split(format.x[0].constants()),
            split(format.x[1].constants()),
        );
        let (scale, chroma_zero) = if format.ten_bit {
            (1023.0 * 64.0 / 65535.0, 512.0 / 1023.0)
        } else {
            (1.0, 128.0 / 255.0)
        };
        let params = Params {
            x_range: [l.0, r.0],
            x_bend: [l.1, r.1],
            y: format.y.constants(),
            coded: format.coded.map(|v| v as f32),
            scale,
            chroma_zero,
        };
        // SAFETY: Direct3D calls with valid descriptions and data.
        unsafe {
            let d = &gpu.device;
            let (whole, y, uv) = if format.ten_bit {
                (
                    DXGI_FORMAT_P010,
                    DXGI_FORMAT_R16_UNORM,
                    DXGI_FORMAT_R16G16_UNORM,
                )
            } else {
                (
                    DXGI_FORMAT_NV12,
                    DXGI_FORMAT_R8_UNORM,
                    DXGI_FORMAT_R8G8_UNORM,
                )
            };
            let (w, h) = format.size();
            let mut video = None;
            d.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: whole,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut video),
            )?;
            let video: ID3D11Texture2D = video.context("no texture")?;
            let view = |f| -> Result<Option<ID3D11ShaderResourceView>> {
                let mut v = None;
                d.CreateShaderResourceView(
                    &video,
                    Some(&D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: f,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                            },
                        },
                    }),
                    Some(&mut v),
                )?;
                Ok(v)
            };
            let planes = [view(y)?, view(uv)?];
            let (mut vertex, mut pixel, mut sampler, mut constants) = (None, None, None, None);
            d.CreateVertexShader(blob(&vs), None, Some(&mut vertex))?;
            d.CreatePixelShader(blob(&ps), None, Some(&mut pixel))?;
            d.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            d.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<Params>() as u32,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                Some(&D3D11_SUBRESOURCE_DATA {
                    pSysMem: (&raw const params).cast(),
                    ..Default::default()
                }),
                Some(&mut constants),
            )?;
            Ok(Self {
                gpu: gpu.clone(),
                video,
                planes,
                vertex: vertex.context("no shader")?,
                pixel: pixel.context("no shader")?,
                sampler: sampler.context("no sampler")?,
                constants: constants.context("no buffer")?,
                size,
            })
        }
    }

    /// # Safety
    /// `target` must be on the same device.
    unsafe fn draw(&self, target: &Target) {
        let c = &self.gpu.context;
        // SAFETY: state and a draw on the protected immediate context, with live objects.
        unsafe {
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vertex, None);
            c.PSSetShader(&self.pixel, None);
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetShaderResources(0, Some(&self.planes));
            c.OMSetRenderTargets(Some(slice::from_ref(&target.view)), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.Draw(2 * CELLS * CELLS * 6, 0);
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[None, None]));
        }
    }
}

impl Pictures {
    /// Saves what the headset is shown.
    pub fn save(&self, gpu: &Gpu, index: usize, path: &Path) -> Result<()> {
        let texture = self.texture(index);
        let (w, h);
        let mut out;
        // SAFETY: a staging copy, mapped and read within its rows.
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            (w, h) = (desc.Width as usize, desc.Height as usize);
            out = Vec::with_capacity(w * h * 3);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.context("no texture")?;
            gpu.context.CopyResource(&staging, texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            for y in 0..h {
                let row = slice::from_raw_parts(
                    map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                    w * 4,
                );
                out.extend(
                    row.as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|p| [p[0], p[1], p[2]]),
                );
            }
            gpu.context.Unmap(&staging, 0);
        }
        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut enc = png::Encoder::new(file, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&out)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glidedesk_proto::vr::{Headset, StreamSettings};

    /// How far from the exact place, in pixels of the video, the grid of show.hlsl gets.
    fn worst(edge: f32) -> f32 {
        let format = VideoFormat::new(
            &Headset::default(),
            &StreamSettings {
                eye: [2016, 2240],
                edge,
                center: 0.45,
                max_bitrate: 200_000_000,
                ten_bit: true,
            },
        );
        let mut worst = 0f32;
        for (axis, coded) in [
            (&format.x[0], format.coded[0]),
            (&format.x[1], format.coded[0]),
            (&format.y, format.coded[1]),
        ] {
            let [start, end, ..] = axis.constants();
            let corner = |i: u32| {
                if i <= SIDE {
                    start * i as f32 / SIDE as f32
                } else {
                    end + (1.0 - end) * (i - SIDE - 1) as f32 / SIDE as f32
                }
            };
            assert_eq!((corner(0), corner(CELLS)), (0.0, 1.0));
            for cell in 0..CELLS {
                for part in [0.25, 0.5, 0.75] {
                    let between = |a: f32, b: f32| a + (b - a) * part;
                    let (a, b) = (corner(cell), corner(cell + 1));
                    let line = between(axis.to_video(a), axis.to_video(b));
                    let curve = axis.to_video(between(a, b));
                    worst = worst.max((line - curve).abs() * coded as f32);
                }
            }
        }
        worst
    }

    #[test]
    fn the_grid_is_fine_enough() {
        let (usual, least) = (worst(0.45), worst(0.2));
        assert!(usual < 0.1 && least < 0.5, "{usual} and {least} pixels off");
    }
}
