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

float side(float len, float bend) { return 2 * len / (1 + sqrt(1 + 4 * bend * len)); }

float squeeze(float x, float4 range, float2 bend)
{
    float middle = range.y - range.x;
    float e = x < range.x ? range.z - side(range.x - x, bend.x)
            : x > range.y ? range.z + middle + side(x - range.y, bend.y)
            : range.z + x - range.x;
    return e / range.w;
}

struct Vertex
{
    float4 position : SV_Position;
    float2 at : TEXCOORD0; // in the video of one eye
    nointerpolation float eye : EYE;
};

// The place in the video is worked out at the corners of a grid, and is close enough to a
// straight line between them (a tenth of a pixel); at every pixel, an integrated GPU would
// spend more on this than on decoding. The middle needs one cell, being a straight line, and
// each side has SIDE of them. Also in video.rs.
static const uint SIDE = 64, CELLS = 2 * SIDE + 1;

float corner_at(uint i, float4 range)
{
    return i <= SIDE ? range.x * i / SIDE : range.y + (1 - range.y) * (i - SIDE - 1) / SIDE;
}

Vertex vertex(uint id : SV_VertexID)
{
    static const uint2 corners[6] = { uint2(0, 0), uint2(1, 0), uint2(0, 1), uint2(0, 1), uint2(1, 0), uint2(1, 1) };
    uint cell = id / 6, eye = cell / (CELLS * CELLS);
    uint2 at = uint2(cell % CELLS, cell / CELLS % CELLS) + corners[id % 6];
    float2 p = float2(corner_at(at.x, x_range[eye]), corner_at(at.y, y_range));
    Vertex o;
    o.at = float2(squeeze(p.x, x_range[eye], x_bend[eye].xy), squeeze(p.y, y_range, y_bend.xy));
    o.position = float4(p.x + eye - 1, 1 - 2 * p.y, 0, 1);
    o.eye = eye;
    return o;
}

float4 pixel(Vertex v) : SV_Target
{
    // Filtering must not reach into the other eye.
    float2 half_luma = 0.5 / coded, half_chroma = 1 / coded;
    float2 place = float2(0.5, 1), corner = float2(v.eye * 0.5, 0);
    float y = luma.SampleLevel(smooth_clamp, clamp(v.at, half_luma, 1 - half_luma) * place + corner, 0) / scale;
    float2 c = chroma.SampleLevel(smooth_clamp, clamp(v.at, half_chroma, 1 - half_chroma) * place + corner, 0) / scale - chroma_zero;
    return float4(y + 1.5748 * c.y, y - 0.187324 * c.x - 0.468124 * c.y, y + 1.8556 * c.x, 1);
}
