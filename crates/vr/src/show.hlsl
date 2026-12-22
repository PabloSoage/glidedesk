// The decoded video to the picture of both eyes: undoes the foveation (the exact inverse of
// crates/vr-host/src/compose.hlsl) and converts full-range BT.709 YUV to RGB.

cbuffer Params : register(b0)
{
    float4 x_range[2]; // per eye: start, end, low, total
    float4 x_bend[2];
    float4 y_range;
    float4 y_bend;
    float2 coded;      // size of one eye in the video
    float scale;       // of the stored values (P010 keeps them in the high bits)
    float chroma_zero;
};

Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState smooth_clamp : register(s0);

struct Vertex
{
    float4 position : SV_Position;
    float2 at : TEXCOORD0;
};

Vertex vertex(uint id : SV_VertexID)
{
    Vertex o;
    o.at = float2((id << 1) & 2, id & 2);
    o.position = float4(o.at * float2(2, -2) + float2(-1, 1), 0, 1);
    return o;
}

float side(float len, float bend) { return 2 * len / (1 + sqrt(1 + 4 * bend * len)); }

float squeeze(float x, float4 range, float2 bend)
{
    float middle = range.y - range.x;
    float e = x < range.x ? range.z - side(range.x - x, bend.x)
            : x > range.y ? range.z + middle + side(x - range.y, bend.y)
            : range.z + x - range.x;
    return e / range.w;
}

float4 pixel(Vertex v) : SV_Target
{
    float across = v.at.x * 2;
    uint eye = across >= 1 ? 1 : 0;
    float2 u = float2(squeeze(across - eye, x_range[eye], x_bend[eye].xy), squeeze(v.at.y, y_range, y_bend.xy));
    // Filtering must not reach into the other eye.
    float2 half_luma = 0.5 / coded, half_chroma = 1 / coded;
    float2 place = float2(0.5, 1), corner = float2(eye * 0.5, 0);
    float y = luma.SampleLevel(smooth_clamp, clamp(u, half_luma, 1 - half_luma) * place + corner, 0) / scale;
    float2 c = chroma.SampleLevel(smooth_clamp, clamp(u, half_chroma, 1 - half_chroma) * place + corner, 0) / scale - chroma_zero;
    return float4(y + 1.5748 * c.y, y - 0.187324 * c.x - 0.468124 * c.y, y + 1.8556 * c.x, 1);
}
