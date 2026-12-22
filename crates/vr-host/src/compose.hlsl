// SteamVR's pictures to the video: squeezes the sides of each eye (fixed foveated encoding,
// glidedesk_proto::vr::Foveation) and converts RGB to full-range BT.709 YUV, one draw per
// eye and plane.

cbuffer Params : register(b0)
{
    float4 x_range;   // start, end, low, total
    float4 x_bend;    // low side, high side
    float4 y_range;
    float4 y_bend;
    float4 bounds;    // of the eye in its texture: u min, v min, u max, v max
    float chroma_zero;
    float scale;      // of the values as stored (P010 keeps them in the high bits)
    float is_linear;  // the texture has linear light
    float unused;
};

Texture2D<float4> picture : register(t0);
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

float unsqueeze(float u, float4 range, float2 bend)
{
    float e = u * range.w;
    float middle_end = range.z + range.y - range.x;
    if (e < range.z)
    {
        float d = range.z - e;
        return range.x - (d + bend.x * d * d);
    }
    if (e > middle_end)
    {
        float d = e - middle_end;
        return range.y + d + bend.y * d * d;
    }
    return range.x + e - range.z;
}

float4 fetch(float2 at)
{
    float2 p = float2(unsqueeze(at.x, x_range, x_bend.xy), unsqueeze(at.y, y_range, y_bend.xy));
    p = lerp(bounds.xy, bounds.zw, p);
    // Four taps over the pixel's footprint: at the edges it covers several of the picture's.
    float2 dx = ddx(p) * 0.25, dy = ddy(p) * 0.25;
    float4 c = picture.SampleLevel(smooth_clamp, p - dx - dy, 0)
             + picture.SampleLevel(smooth_clamp, p + dx - dy, 0)
             + picture.SampleLevel(smooth_clamp, p - dx + dy, 0)
             + picture.SampleLevel(smooth_clamp, p + dx + dy, 0);
    c = saturate(c * 0.25);
    if (is_linear > 0.5)
        c.rgb = c.rgb <= 0.0031308 ? c.rgb * 12.92 : 1.055 * pow(c.rgb, 1 / 2.4) - 0.055;
    return c;
}

float luma(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

float4 y_plane(Vertex v) : SV_Target
{
    float4 c = fetch(v.at);
    return float4(luma(c.rgb) * scale, 0, 0, c.a);
}

float4 uv_plane(Vertex v) : SV_Target
{
    float4 c = fetch(v.at);
    float y = luma(c.rgb);
    float2 uv = float2((c.b - y) / 1.8556, (c.r - y) / 1.5748) + chroma_zero;
    return float4(uv * scale, 0, c.a);
}
