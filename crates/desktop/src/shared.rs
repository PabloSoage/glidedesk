//! Windows: decoded pictures go from the decoder (Direct3D 11) to the window (wgpu on
//! Direct3D 12) as textures both devices open, without passing through system memory.
//! Only when both are on the same GPU; otherwise pictures are copied ([`crate::decode`]).

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use ffmpeg_sys_next as ff;
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, IDXGIResource1,
};
use windows::core::Interface;

/// Pictures in turns: the one shown, the one shown before (the GPU may still read it), the
/// one the window has just taken, the one waiting for it, and the one being written.
const PICTURES: usize = 5;

/// The GPU the window is drawn on (its LUID); 0: it does not take shared pictures.
static WINDOW_GPU: AtomicU64 = AtomicU64::new(0);
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// FFmpeg's `AVD3D11VADeviceContext` (libavutil/hwcontext_d3d11va.h), its first fields.
#[repr(C)]
struct AvD3d11vaDeviceContext {
    device: *mut c_void,
    device_context: *mut c_void,
}

/// A decoded NV12 picture on the GPU.
pub struct Shared {
    /// Different for every texture, so that the window opens each one once.
    pub id: u32,
    /// Size of the texture (even; the picture may be a column or a row smaller).
    pub width: u32,
    pub height: u32,
    handle: HANDLE,
    texture: ID3D11Texture2D,
}

// SAFETY: a kernel handle and a free-threaded Direct3D object.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: owned, closed once.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

fn luid(l: windows::Win32::Foundation::LUID) -> u64 {
    u64::from(l.LowPart) | (l.HighPart as u32 as u64) << 32
}

/// The textures one decoder writes its pictures to.
pub struct Pool {
    /// The decoder's device, as FFmpeg knows it, to notice another one.
    raw_device: *mut c_void,
    context: ID3D11DeviceContext,
    done: ID3D11Query,
    size: (u32, u32),
    /// Used for the longest time first.
    textures: Vec<Arc<Shared>>,
}

impl Pool {
    /// `None` when the decoder is not on the window's GPU.
    fn new(d3d: &AvD3d11vaDeviceContext, size: (u32, u32)) -> Result<Option<Self>> {
        // SAFETY: FFmpeg's live device and context (borrowed, then counted by the clones);
        // valid descriptions.
        unsafe {
            let device = ID3D11Device::from_raw_borrowed(&d3d.device).context("no device")?;
            let context = ID3D11DeviceContext::from_raw_borrowed(&d3d.device_context)
                .context("no context")?;
            let gpu = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
            if luid(gpu.AdapterLuid) != WINDOW_GPU.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let make = || -> Result<Arc<Shared>> {
                let mut t = None;
                device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: size.0,
                        Height: size.1,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: (D3D11_RESOURCE_MISC_SHARED
                            | D3D11_RESOURCE_MISC_SHARED_NTHANDLE)
                            .0 as u32,
                    },
                    None,
                    Some(&mut t),
                )?;
                let texture: ID3D11Texture2D = t.context("no texture")?;
                let handle = texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                    None,
                    GENERIC_ALL.0,
                    None,
                )?;
                Ok(Arc::new(Shared {
                    id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                    width: size.0,
                    height: size.1,
                    handle,
                    texture,
                }))
            };
            let mut done = None;
            device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                },
                Some(&mut done),
            )?;
            Ok(Some(Self {
                raw_device: d3d.device,
                context: context.clone(),
                done: done.context("no query")?,
                size,
                textures: (0..PICTURES).map(|_| make()).collect::<Result<_>>()?,
            }))
        }
    }

    /// Copies a decoded frame into a free texture (on the GPU), and waits until it is there.
    fn copy(&mut self, f: &ff::AVFrame) -> Result<Arc<Shared>> {
        let free = self
            .textures
            .iter()
            .position(|t| Arc::strong_count(t) == 1)
            .context("every picture is in use")?;
        let t = self.textures.remove(free);
        self.textures.push(Arc::clone(&t));
        let source = f.data[0].cast::<c_void>();
        // SAFETY: the frame's texture lives until the frame is released; same device and
        // format, and the region is inside both.
        unsafe {
            let source = ID3D11Texture2D::from_raw_borrowed(&source).context("no texture")?;
            let region = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.size.0,
                bottom: self.size.1,
                back: 1,
            };
            self.context.CopySubresourceRegion(
                &t.texture,
                0,
                0,
                0,
                0,
                source,
                f.data[1] as usize as u32,
                Some(&region),
            );
            self.context.End(&self.done);
            self.context.Flush();
            let start = Instant::now();
            let mut finished = 0i32;
            while finished == 0 {
                self.context
                    .GetData(&self.done, Some((&raw mut finished).cast()), 4, 0)?;
                ensure!(start.elapsed() < Duration::from_secs(1), "the GPU does not answer");
                if finished == 0 {
                    std::thread::sleep(Duration::from_micros(100));
                }
            }
        }
        Ok(t)
    }
}

/// `f`, a frame of the GPU's decoder, as a texture the window can draw; `None` if it cannot
/// (another GPU, or not NV12).
///
/// # Safety
/// `f` is a decoded D3D11VA frame.
pub unsafe fn share(pool: &mut Option<Pool>, f: &ff::AVFrame) -> Result<Option<Arc<Shared>>> {
    if WINDOW_GPU.load(Ordering::Relaxed) == 0 || f.format != ff::AVPixelFormat::AV_PIX_FMT_D3D11 as i32 {
        return Ok(None);
    }
    // SAFETY: a hardware frame has its frames context, which has its device.
    let d3d = unsafe {
        let frames = &*(*f.hw_frames_ctx).data.cast::<ff::AVHWFramesContext>();
        if frames.sw_format != ff::AVPixelFormat::AV_PIX_FMT_NV12 {
            return Ok(None);
        }
        &*(*frames.device_ctx).hwctx.cast::<AvD3d11vaDeviceContext>()
    };
    let size = ((f.width as u32).next_multiple_of(2), (f.height as u32).next_multiple_of(2));
    if pool
        .as_ref()
        .is_none_or(|p| p.size != size || p.raw_device != d3d.device)
    {
        *pool = Pool::new(d3d, size)?;
    }
    pool.as_mut().map(|p| p.copy(f)).transpose()
}

/// Lets decoders on the GPU of `device` hand over their pictures as textures.
pub fn enable(device: &wgpu::Device) {
    // SAFETY: only reads the device's LUID.
    let gpu = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }
        .filter(|_| device.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12))
        .map_or(0, |d| luid(unsafe { d.raw_device().GetAdapterLuid() }));
    WINDOW_GPU.store(gpu, Ordering::Relaxed);
}

/// The number DXGI gives to the GPU the window is drawn on, if it takes shared pictures.
pub fn window_adapter() -> Option<u32> {
    let gpu = WINDOW_GPU.load(Ordering::Relaxed);
    if gpu == 0 {
        return None;
    }
    // SAFETY: enumerates the system's GPUs.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        (0..)
            .map_while(|i| Some((i, factory.EnumAdapters1(i).ok()?)))
            .find(|(_, a)| a.GetDesc1().is_ok_and(|d| luid(d.AdapterLuid) == gpu))
            .map(|(i, _)| i)
    }
}

/// Goes back to copying pictures through system memory.
pub fn disable() {
    WINDOW_GPU.store(0, Ordering::Relaxed);
}

/// Opens a decoder's texture on the window's device.
pub fn open(device: &wgpu::Device, shared: &Shared) -> Result<wgpu::Texture> {
    let size = wgpu::Extent3d {
        width: shared.width,
        height: shared.height,
        depth_or_array_layers: 1,
    };
    // SAFETY: the handle is of a texture of this size and format on the same GPU (`share`
    // checks it), whose contents are written before it is handed over.
    unsafe {
        let mut resource: Option<ID3D12Resource> = None;
        device
            .as_hal::<wgpu::hal::api::Dx12>()
            .context("not Direct3D 12")?
            .raw_device()
            .OpenSharedHandle(shared.handle, &mut resource)?;
        let texture = wgpu::hal::dx12::Device::texture_from_raw(
            resource.context("no resource")?,
            wgpu::TextureFormat::NV12,
            wgpu::TextureDimension::D2,
            size,
            1,
            1,
        );
        Ok(device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
            texture,
            &wgpu::TextureDescriptor {
                label: Some("decoded"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::NV12,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::TextureUses::UNINITIALIZED,
        ))
    }
}
