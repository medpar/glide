// The Mac renderer's shader (mac/Glide/Session/Renderer.swift) in HLSL:
// Catmull-Rom (9 bilinear taps) for luma when enlarging, a 4-tap box when
// shrinking, joint-bilateral luma-guided upsampling of MPEG-2 left-sited
// 4:2:0 chroma (no colour bleeding on coloured text and window edges), and
// 8/10-bit BT.709, full or studio range, to RGB.

cbuffer Params : register(b0) {
    float4 rect;   // the picture in normalised device coordinates: x0, y0, x1, y1
    float2 texel;  // 1 / the picture's size in pixels
    float scale;   // drawn pixels per picture pixel
    float yMin;
    float yScale;
    float cMid;
    float cScale;
    float pad;
};

Texture2D<float> yTex : register(t0);
Texture2D<float2> cTex : register(t1);
SamplerState s : register(s0);

struct VOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VOut vs_main(uint vid : SV_VertexID) {
    float2 uv = float2(vid & 1, vid >> 1);
    VOut o;
    o.pos = float4(lerp(rect.x, rect.z, uv.x), lerp(rect.y, rect.w, uv.y), 0, 1);
    o.uv = uv;
    return o;
}

float luma(float2 uv) {
    return yTex.SampleLevel(s, uv, 0);
}

float2 chroma(float2 uv) {
    return cTex.SampleLevel(s, uv, 0);
}

float lumaCatmullRom(float2 uv) {
    float2 size = 1.0 / texel;
    float2 samplePos = uv * size;
    float2 texPos1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - texPos1;
    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);
    float2 w12 = w1 + w2;
    float2 offset12 = w2 / w12;
    float2 texPos0 = (texPos1 - 1.0) * texel;
    float2 texPos3 = (texPos1 + 2.0) * texel;
    float2 texPos12 = (texPos1 + offset12) * texel;
    float r = 0.0;
    r += luma(float2(texPos0.x, texPos0.y)) * w0.x * w0.y;
    r += luma(float2(texPos12.x, texPos0.y)) * w12.x * w0.y;
    r += luma(float2(texPos3.x, texPos0.y)) * w3.x * w0.y;
    r += luma(float2(texPos0.x, texPos12.y)) * w0.x * w12.y;
    r += luma(float2(texPos12.x, texPos12.y)) * w12.x * w12.y;
    r += luma(float2(texPos3.x, texPos12.y)) * w3.x * w12.y;
    r += luma(float2(texPos0.x, texPos3.y)) * w0.x * w3.y;
    r += luma(float2(texPos12.x, texPos3.y)) * w12.x * w3.y;
    r += luma(float2(texPos3.x, texPos3.y)) * w3.x * w3.y;
    return r;
}

// Each of the 4 chroma samples around the pixel is weighted by distance and
// by how close its co-located luma is to this pixel's, so chroma snaps to
// sharp text stems and window borders without ringing.
float2 chromaBilateral(float2 uv, float y) {
    float2 lumaSize = 1.0 / texel;
    float2 chromaSize = lumaSize * 0.5;
    float2 lumaCoord = uv * lumaSize;
    float2 cPos = float2(lumaCoord.x * 0.5 + 0.25, lumaCoord.y * 0.5);
    float2 baseIdx = floor(cPos - 0.5);
    float2 f = cPos - (baseIdx + 0.5);

    float2 c00 = (baseIdx + float2(0.5, 0.5)) / chromaSize;
    float2 c10 = (baseIdx + float2(1.5, 0.5)) / chromaSize;
    float2 c01 = (baseIdx + float2(0.5, 1.5)) / chromaSize;
    float2 c11 = (baseIdx + float2(1.5, 1.5)) / chromaSize;

    float2 y00 = (baseIdx * 2.0 + float2(0.5, 1.0)) * texel;
    float2 y10 = (baseIdx * 2.0 + float2(2.5, 1.0)) * texel;
    float2 y01 = (baseIdx * 2.0 + float2(0.5, 3.0)) * texel;
    float2 y11 = (baseIdx * 2.0 + float2(2.5, 3.0)) * texel;

    float d00 = y - luma(y00);
    float d10 = y - luma(y10);
    float d01 = y - luma(y01);
    float d11 = y - luma(y11);

    const float k = 1600.0;
    float w00 = (1.0 - f.x) * (1.0 - f.y) / (1.0 + d00 * d00 * k) + 1e-5;
    float w10 = f.x * (1.0 - f.y) / (1.0 + d10 * d10 * k) + 1e-5;
    float w01 = (1.0 - f.x) * f.y / (1.0 + d01 * d01 * k) + 1e-5;
    float w11 = f.x * f.y / (1.0 + d11 * d11 * k) + 1e-5;

    return (chroma(c00) * w00 + chroma(c10) * w10 + chroma(c01) * w01 + chroma(c11) * w11) / (w00 + w10 + w01 + w11);
}

float4 ps_main(VOut i) : SV_Target {
    float y;
    float2 c;
    if (scale > 1.01) {
        y = lumaCatmullRom(i.uv);
        c = chromaBilateral(i.uv, y);
    } else if (scale < 0.99) {
        float2 cUV = float2(i.uv.x + 0.5 * texel.x, i.uv.y);
        float2 d = texel * (0.25 / scale);
        y = 0.25 * (luma(i.uv + float2(-d.x, -d.y)) + luma(i.uv + float2(d.x, -d.y)) +
                    luma(i.uv + float2(-d.x, d.y)) + luma(i.uv + float2(d.x, d.y)));
        c = 0.25 * (chroma(cUV + float2(-d.x, -d.y)) + chroma(cUV + float2(d.x, -d.y)) +
                    chroma(cUV + float2(-d.x, d.y)) + chroma(cUV + float2(d.x, d.y)));
    } else {
        y = luma(i.uv);
        c = chromaBilateral(i.uv, y);
    }
    float Y = (y - yMin) * yScale;
    float Cb = (c.x - cMid) * cScale;
    float Cr = (c.y - cMid) * cScale;
    float3 rgb = float3(
        Y + 1.57480 * Cr,
        Y - 0.187324 * Cb - 0.468124 * Cr,
        Y + 1.85560 * Cb);
    return float4(saturate(rgb), 1.0);
}
