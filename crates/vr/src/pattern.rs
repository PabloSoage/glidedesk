//! A moving test picture sent as if SteamVR had rendered it: a grid fixed in the world, drawn
//! for the head pose it is given, so that lag and wrong poses show as the grid swimming.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use driver_glidedesk::gpu::{Gpu, blob, compile};
use driver_glidedesk::hub::{Hub, Layer};
use tracing::info;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
use windows::core::{Interface, s};

const SHADER: &str = r"
cbuffer Params : register(b0) { row_major float3x4 eye_to_world; float4 tangents; float4 time; };
struct Vertex { float4 position : SV_Position; float2 at : TEXCOORD0; };
Vertex vertex(uint id : SV_VertexID)
{
    Vertex o;
    o.at = float2((id << 1) & 2, id & 2);
    o.position = float4(o.at * float2(2, -2) + float2(-1, 1), 0, 1);
    return o;
}
float4 pixel(Vertex v) : SV_Target
{
    float3 ray = float3(lerp(tangents.x, tangents.y, v.at.x), -lerp(tangents.z, tangents.w, v.at.y), -1);
    float3 d = normalize(mul((float3x3)eye_to_world, ray));
    float2 a = float2(atan2(d.x, -d.z), asin(d.y)) * 57.29578;
    float2 cell = abs(frac(a / 10) - 0.5) * 10;
    float line_width = 0.15;
    float grid = max(smoothstep(5 - line_width * 2, 5 - line_width, cell.x), smoothstep(5 - line_width * 2, 5 - line_width, cell.y));
    float3 sky = lerp(float3(0.10, 0.12, 0.22), float3(0.35, 0.55, 0.80), saturate(d.y * 0.5 + 0.5));
    float3 c = lerp(sky, float3(1, 1, 1), grid);
    float2 ball = a - float2(20 * sin(time.x), 10 * cos(time.x * 1.3));
    c = lerp(c, float3(1, 0.3, 0.1), smoothstep(3.1, 3.0, length(ball)));
    return float4(c, 1);
}";

#[repr(C)]
struct Params {
    eye_to_world: [f32; 12],
    tangents: [f32; 4],
    time: [f32; 4],
}

/// `a` after `b`, as 3×4 matrices.
fn compose(a: &[f32; 12], b: &[f32; 12]) -> [f32; 12] {
    std::array::from_fn(|i| {
        let (r, c) = (i / 4 * 4, i % 4);
        a[r] * b[c]
            + a[r + 1] * b[c + 4]
            + a[r + 2] * b[c + 8]
            + if c == 3 { a[r + 3] } else { 0.0 }
    })
}

struct Painter {
    gpu: Arc<Gpu>,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
}

impl Painter {
    fn new(gpu: &Arc<Gpu>) -> Result<Self> {
        let (mut vertex, mut pixel, mut constants) = (None, None, None);
        // SAFETY: valid shader code and descriptions.
        unsafe {
            let d = &gpu.device;
            d.CreateVertexShader(
                blob(&compile(SHADER, s!("vertex"), s!("vs_5_0"))?),
                None,
                Some(&mut vertex),
            )?;
            d.CreatePixelShader(
                blob(&compile(SHADER, s!("pixel"), s!("ps_5_0"))?),
                None,
                Some(&mut pixel),
            )?;
            d.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<Params>() as u32,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
        }
        Ok(Self {
            gpu: Arc::clone(gpu),
            vertex: vertex.context("no shader")?,
            pixel: pixel.context("no shader")?,
            constants: constants.context("no buffer")?,
        })
    }

    fn paint(&self, handle: u64, size: [u32; 2], p: &Params) -> Result<()> {
        let texture = self.gpu.texture(handle).context("no texture")?;
        let c = &self.gpu.context;
        // SAFETY: state and a draw on the protected immediate context, with live objects.
        unsafe {
            let mut target = None;
            let desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            self.gpu
                .device
                .CreateRenderTargetView(&texture, Some(&desc), Some(&mut target))?;
            let lock = c.cast::<ID3D11Multithread>()?;
            lock.Enter();
            c.UpdateSubresource(&self.constants, 0, None, (&raw const *p).cast(), 0, 0);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.OMSetBlendState(None, None, u32::MAX);
            c.VSSetShader(&self.vertex, None);
            c.PSSetShader(&self.pixel, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.OMSetRenderTargets(Some(&[target]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: size[0] as f32,
                Height: size[1] as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.Draw(3, 0);
            c.OMSetRenderTargets(None, None);
            lock.Leave();
        }
        Ok(())
    }
}

fn textures(hub: &Hub, size: [u32; 2]) -> Result<[[u64; 3]; 2]> {
    let make = || {
        hub.gpu
            .create_set(0, size[0], size[1], DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32, 1)
    };
    Ok([make()?, make()?])
}

pub fn serve() -> Result<()> {
    let hub = driver_glidedesk::start()?;
    let painter = Painter::new(&hub.gpu)?;
    let mut size = hub.headset().render;
    let mut sets = textures(&hub, size)?;
    info!("Test picture; Ctrl+C stops it");
    let start = std::time::Instant::now();
    loop {
        hub.vsync.wait();
        let headset = hub.headset();
        if headset.render != size {
            hub.gpu.destroy_process(0);
            size = headset.render;
            sets = textures(&hub, size)?;
        }
        let Some(head) = hub.newest_pose() else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let mut texture = [0; 2];
        for eye in 0..2 {
            texture[eye] = sets[eye][hub.gpu.next_index(sets[eye][0]) as usize];
            let e = &headset.eyes[eye];
            let p = Params {
                eye_to_world: compose(&head, &e.to_head),
                tangents: e.projection,
                time: [start.elapsed().as_secs_f32(), 0.0, 0.0, 0.0],
            };
            painter.paint(texture[eye], size, &p)?;
        }
        hub.submit(Layer {
            texture,
            bounds: [[0.0, 0.0, 1.0, 1.0]; 2],
            pose: head,
            prediction: 0.0,
        });
        hub.present(0);
    }
}
