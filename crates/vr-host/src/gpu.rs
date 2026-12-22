//! The Direct3D 11 side: the textures SteamVR renders into, and turning them into the NV12 or
//! P010 pictures the encoder takes, without leaving the GPU.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use glidedesk_proto::vr::VideoFormat;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HANDLE, HMODULE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIKeyedMutex, IDXGIResource,
};
use windows::core::{Interface, PCSTR, s};

use crate::hub::Layer;

const NVIDIA: u32 = 0x10de;
/// Pictures between the compositor and the encoder: one being encoded, one waiting, one
/// being drawn.
pub const SLOTS: usize = 3;

/// The textures an application renders one eye into, in turns.
struct Set {
    pid: u32,
    handles: [u64; 3],
    views: [ID3D11ShaderResourceView; 3],
    linear: bool,
    next: u32,
}

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub luid: u64,
    sets: Mutex<Vec<Set>>,
    /// Opened sync textures, by handle.
    sync: Mutex<HashMap<u64, IDXGIKeyedMutex>>,
    vertex: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
    over: ID3D11BlendState,
}

/// One picture for the encoder.
pub struct Slot {
    pub texture: ID3D11Texture2D,
    luma: ID3D11RenderTargetView,
    chroma: ID3D11RenderTargetView,
}

/// The encoder's pictures for one video format.
pub struct Slots {
    pub format: VideoFormat,
    pub slots: [Slot; SLOTS],
}

/// As `Params` in compose.hlsl.
#[repr(C)]
struct Params {
    x: [f32; 8],
    y: [f32; 8],
    bounds: [f32; 4],
    chroma_zero: f32,
    scale: f32,
    linear: f32,
    unused: f32,
}

pub fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: the source is valid for its length; the blobs are owned by the Options.
    let r = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = r {
        let text = errors.map(|b| String::from_utf8_lossy(blob(&b)).into_owned());
        bail!("shader: {e}: {}", text.unwrap_or_default());
    }
    code.context("no shader code")
}

pub fn blob(b: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns that many bytes for as long as it lives.
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize()) }
}

fn adapters() -> Result<Vec<IDXGIAdapter1>> {
    // SAFETY: enumerating adapters has no preconditions.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        Ok((0..).map_while(|i| factory.EnumAdapters1(i).ok()).collect())
    }
}

/// The NVIDIA GPU with the most memory whose name contains `wanted` (any, if empty).
fn choose(wanted: &str) -> Result<IDXGIAdapter1> {
    let wanted = wanted.to_lowercase();
    let mut best: Option<(usize, IDXGIAdapter1)> = None;
    let mut names = Vec::new();
    for a in adapters()? {
        // SAFETY: a valid adapter.
        let d = unsafe { a.GetDesc1()? };
        let name = String::from_utf16_lossy(&d.Description);
        let name = name.trim_end_matches('\0').to_owned();
        let fits = d.VendorId == NVIDIA && name.to_lowercase().contains(&wanted);
        names.push(name);
        if fits
            && best
                .as_ref()
                .is_none_or(|(m, _)| d.DedicatedVideoMemory > *m)
        {
            best = Some((d.DedicatedVideoMemory, a));
        }
    }
    best.map(|(_, a)| a).with_context(|| {
        format!(
            "no NVIDIA GPU matches {wanted:?} (this side encodes with NVENC); GPUs here: {}",
            names.join(", ")
        )
    })
}

/// Formats as created (typeless, so that they can be read without any conversion), as read,
/// and whether they hold linear light.
fn formats(f: DXGI_FORMAT) -> (DXGI_FORMAT, DXGI_FORMAT, bool) {
    match f {
        DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        | DXGI_FORMAT_R8G8B8A8_TYPELESS => (
            DXGI_FORMAT_R8G8B8A8_TYPELESS,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            false,
        ),
        DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        | DXGI_FORMAT_B8G8R8A8_TYPELESS => (
            DXGI_FORMAT_B8G8R8A8_TYPELESS,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            false,
        ),
        DXGI_FORMAT_B8G8R8X8_UNORM
        | DXGI_FORMAT_B8G8R8X8_UNORM_SRGB
        | DXGI_FORMAT_B8G8R8X8_TYPELESS => (
            DXGI_FORMAT_B8G8R8X8_TYPELESS,
            DXGI_FORMAT_B8G8R8X8_UNORM,
            false,
        ),
        DXGI_FORMAT_R10G10B10A2_UNORM | DXGI_FORMAT_R10G10B10A2_TYPELESS => (
            DXGI_FORMAT_R10G10B10A2_TYPELESS,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            false,
        ),
        DXGI_FORMAT_R16G16B16A16_TYPELESS => (f, DXGI_FORMAT_R16G16B16A16_FLOAT, true),
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R11G11B10_FLOAT => (f, f, true),
        other => (other, other, false),
    }
}

fn release(taken: Option<IDXGIKeyedMutex>) {
    if let Some(m) = taken {
        // SAFETY: acquired by this thread.
        let _ = unsafe { m.ReleaseSync(0) };
    }
}

impl Gpu {
    pub fn new(wanted: &str) -> Result<Arc<Self>> {
        let adapter = choose(wanted)?;
        // SAFETY: Direct3D calls with valid arguments; every object is reference counted.
        unsafe {
            let desc = adapter.GetDesc1()?;
            let name = String::from_utf16_lossy(&desc.Description);
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("creating the Direct3D 11 device")?;
            let (device, context) = (device.context("no device")?, context.context("no context")?);
            // SteamVR's threads draw while the encoder's thread encodes.
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            if let Err(e) = device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7) {
                debug!(%e, "GPU thread priority not raised");
            }
            let source = include_str!("compose.hlsl");
            let vs = compile(source, s!("vertex"), s!("vs_5_0"))?;
            let ys = compile(source, s!("y_plane"), s!("ps_5_0"))?;
            let uvs = compile(source, s!("uv_plane"), s!("ps_5_0"))?;
            let (mut vertex, mut luma, mut chroma) = (None, None, None);
            device.CreateVertexShader(blob(&vs), None, Some(&mut vertex))?;
            device.CreatePixelShader(blob(&ys), None, Some(&mut luma))?;
            device.CreatePixelShader(blob(&uvs), None, Some(&mut chroma))?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let mut constants = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<Params>() as u32,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
            let mut blend = D3D11_BLEND_DESC::default();
            blend.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut over = None;
            device.CreateBlendState(&blend, Some(&mut over))?;
            info!(
                gpu = name.trim_end_matches('\0'),
                "Rendering and encoding GPU"
            );
            Ok(Arc::new(Self {
                luid: u64::from(desc.AdapterLuid.LowPart)
                    | (desc.AdapterLuid.HighPart as u64) << 32,
                device,
                context,
                sets: Mutex::default(),
                sync: Mutex::default(),
                vertex: vertex.context("no shader")?,
                luma: luma.context("no shader")?,
                chroma: chroma.context("no shader")?,
                sampler: sampler.context("no sampler")?,
                constants: constants.context("no buffer")?,
                over: over.context("no blend state")?,
            }))
        }
    }

    /// Three shared textures for an application to render into.
    pub fn create_set(
        &self,
        pid: u32,
        w: u32,
        h: u32,
        format: u32,
        samples: u32,
    ) -> Result<[u64; 3]> {
        let (create, read, linear) = formats(DXGI_FORMAT(format as i32));
        let depth = matches!(
            create,
            DXGI_FORMAT_R32_TYPELESS
                | DXGI_FORMAT_D32_FLOAT
                | DXGI_FORMAT_R24G8_TYPELESS
                | DXGI_FORMAT_D24_UNORM_S8_UINT
                | DXGI_FORMAT_R16_TYPELESS
                | DXGI_FORMAT_D16_UNORM
                | DXGI_FORMAT_R32G8X24_TYPELESS
                | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
        );
        if depth {
            bail!("depth is not used");
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: create,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: samples.max(1),
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let view = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: read,
            ViewDimension: windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut handles = [0; 3];
        let mut views = Vec::new();
        for h in &mut handles {
            // SAFETY: valid descriptions; the texture is kept alive by its view.
            unsafe {
                let mut t = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                let t = t.context("no texture")?;
                *h = t.cast::<IDXGIResource>()?.GetSharedHandle()?.0 as u64;
                let mut v = None;
                self.device
                    .CreateShaderResourceView(&t, Some(&view), Some(&mut v))?;
                views.push(v.context("no view")?);
            }
        }
        debug!(pid, w, h, format, samples, "Shared textures");
        self.sets.lock().unwrap().push(Set {
            pid,
            handles,
            views: views.try_into().ok().context("three views")?,
            linear,
            next: 0,
        });
        Ok(handles)
    }

    pub fn destroy_set(&self, handle: u64) {
        self.sets
            .lock()
            .unwrap()
            .retain(|s| !s.handles.contains(&handle));
    }

    pub fn destroy_process(&self, pid: u32) {
        self.sets.lock().unwrap().retain(|s| s.pid != pid);
    }

    /// Which texture of the set with `handle` to render into next.
    pub fn next_index(&self, handle: u64) -> u32 {
        let mut sets = self.sets.lock().unwrap();
        sets.iter_mut()
            .find(|s| s.handles.contains(&handle))
            .map_or(0, |s| {
                s.next = (s.next + 1) % 3;
                s.next
            })
    }

    /// The Direct3D texture behind a handle of [`Gpu::create_set`] (for the test pattern).
    pub fn texture(&self, handle: u64) -> Option<ID3D11Resource> {
        let sets = self.sets.lock().unwrap();
        sets.iter().find_map(|s| {
            let i = s.handles.iter().position(|h| *h == handle)?;
            // SAFETY: a live view.
            unsafe { s.views[i].GetResource().ok() }
        })
    }

    pub fn slots(&self, format: &VideoFormat) -> Result<Slots> {
        let (w, h) = format.size();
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
        let make = || -> Result<Slot> {
            // SAFETY: valid descriptions; the views name the two planes of the format.
            unsafe {
                let mut t = None;
                self.device
                    .CreateTexture2D(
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
                            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                            ..Default::default()
                        },
                        None,
                        Some(&mut t),
                    )
                    .context("creating the encoder's pictures")?;
                let texture = t.context("no texture")?;
                let target = |f| -> Result<ID3D11RenderTargetView> {
                    let mut v = None;
                    self.device.CreateRenderTargetView(
                        &texture,
                        Some(&D3D11_RENDER_TARGET_VIEW_DESC {
                            Format: f,
                            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                            ..Default::default()
                        }),
                        Some(&mut v),
                    )?;
                    v.context("no view")
                };
                Ok(Slot {
                    luma: target(y)?,
                    chroma: target(uv)?,
                    texture,
                })
            }
        };
        Ok(Slots {
            format: *format,
            slots: [make()?, make()?, make()?],
        })
    }

    /// Waits for the application's drawing to be done (SteamVR hands it over with this
    /// texture's keyed mutex) and draws `layers` into a slot.
    pub fn compose(&self, sync: u64, layers: &[Layer], slots: &Slots, slot: usize) -> Result<()> {
        let guard = self.acquire(sync);
        let r = self.draw(layers, slots, slot);
        release(guard);
        r
    }

    /// Takes a frame from SteamVR without using it.
    pub fn take(&self, sync: u64) {
        release(self.acquire(sync));
    }

    fn acquire(&self, handle: u64) -> Option<IDXGIKeyedMutex> {
        if handle == 0 {
            return None;
        }
        let mut open = self.sync.lock().unwrap();
        let m = match open.get(&handle) {
            Some(m) => m.clone(),
            None => {
                let mut t: Option<ID3D11Texture2D> = None;
                // SAFETY: a shared handle from SteamVR.
                let r = unsafe {
                    self.device
                        .OpenSharedResource(HANDLE(handle as *mut _), &mut t)
                };
                let m = r.ok().and(t)?.cast::<IDXGIKeyedMutex>().ok()?;
                if open.len() > 16 {
                    open.clear();
                }
                open.insert(handle, m.clone());
                m
            }
        };
        drop(open);
        // SAFETY: a live mutex. The raw call: a timeout is a success code, which the safe
        // wrapper would take for having it.
        let r = unsafe { (Interface::vtable(&m).AcquireSync)(Interface::as_raw(&m), 0, 50) };
        if r.0 as u32 == WAIT_OBJECT_0.0 || r.0 as u32 == WAIT_ABANDONED.0 {
            Some(m)
        } else {
            warn!(result = r.0, "SteamVR did not hand over the frame in time");
            None
        }
    }

    fn draw(&self, layers: &[Layer], slots: &Slots, slot: usize) -> Result<()> {
        let f = &slots.format;
        let target = &slots.slots[slot];
        let sets = self.sets.lock().unwrap();
        let find = |handle: u64| {
            sets.iter().find_map(|s| {
                let i = s.handles.iter().position(|h| *h == handle)?;
                Some((&s.views[i], s.linear))
            })
        };
        let c = &self.context;
        let (chroma_zero, scale) = if f.ten_bit {
            (512.0 / 1023.0, 1023.0 * 64.0 / 65535.0)
        } else {
            (128.0 / 255.0, 1.0)
        };
        // SAFETY: state and draws on the protected immediate context, with live objects.
        unsafe {
            let lock = c.cast::<ID3D11Multithread>()?;
            lock.Enter();
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vertex, None);
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            if layers.is_empty() {
                c.ClearRenderTargetView(&target.luma, &[0.0; 4]);
                c.ClearRenderTargetView(&target.chroma, &[chroma_zero * scale; 4]);
            }
            for (n, layer) in layers.iter().enumerate() {
                c.OMSetBlendState((n > 0).then_some(&self.over), None, u32::MAX);
                for eye in 0..2 {
                    let Some((view, linear)) = find(layer.texture[eye]) else {
                        continue;
                    };
                    let p = Params {
                        x: f.x[eye].constants(),
                        y: f.y.constants(),
                        bounds: layer.bounds[eye],
                        chroma_zero,
                        scale,
                        linear: f32::from(linear),
                        unused: 0.0,
                    };
                    c.UpdateSubresource(&self.constants, 0, None, (&raw const p).cast(), 0, 0);
                    c.PSSetShaderResources(0, Some(&[Some(view.clone())]));
                    for (rtv, shader, div) in [
                        (&target.luma, &self.luma, 1.0),
                        (&target.chroma, &self.chroma, 2.0),
                    ] {
                        c.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                        c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                            TopLeftX: eye as f32 * f.coded[0] as f32 / div,
                            TopLeftY: 0.0,
                            Width: f.coded[0] as f32 / div,
                            Height: f.coded[1] as f32 / div,
                            MinDepth: 0.0,
                            MaxDepth: 1.0,
                        }]));
                        c.PSSetShader(shader, None);
                        c.Draw(3, 0);
                    }
                }
            }
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[None]));
            c.Flush();
            lock.Leave();
        }
        Ok(())
    }
}
