// Vertex shader bindings

struct VertexOutput {
    @location(0) tex_coord: vec2<f32>,
    @location(1) color: vec4<f32>, // gamma 0-1
    @builtin(position) position: vec4<f32>,
};

struct Locals {
    screen_size: vec2<f32>,
    font_texel: vec2<f32>,
    dithering: u32, // 1 if dithering is enabled, 0 otherwise
    font_mode: u32, // 0: non-font; 1: grayscale; 2: LCD RGB; 3: LCD BGR
    _padding: vec2<u32>,
};
@group(0) @binding(0) var<uniform> r_locals: Locals;


// -----------------------------------------------
// Adapted from
// https://www.shadertoy.com/view/llVGzG
// Originally presented in:
// Jimenez 2014, "Next Generation Post-Processing in Call of Duty"
//
// A good overview can be found in
// https://blog.demofox.org/2022/01/01/interleaved-gradient-noise-a-different-kind-of-low-discrepancy-sequence/
// via https://github.com/rerun-io/rerun/
fn interleaved_gradient_noise(n: vec2<f32>) -> f32 {
    let f = 0.06711056 * n.x + 0.00583715 * n.y;
    return fract(52.9829189 * fract(f));
}

fn dither_interleaved(rgb: vec3<f32>, levels: f32, frag_coord: vec4<f32>) -> vec3<f32> {
    var noise = interleaved_gradient_noise(frag_coord.xy);
    // scale down the noise slightly to ensure flat colors aren't getting dithered
    noise = (noise - 0.5) * 0.95;
    return rgb + noise / (levels - 1.0);
}

// 0-1 linear  from  0-1 sRGB gamma
fn linear_from_gamma_rgb(srgb: vec3<f32>) -> vec3<f32> {
    let cutoff = srgb < vec3<f32>(0.04045);
    let lower = srgb / vec3<f32>(12.92);
    let higher = pow((srgb + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

// 0-1 sRGB gamma  from  0-1 linear
fn gamma_from_linear_rgb(rgb: vec3<f32>) -> vec3<f32> {
    let cutoff = rgb < vec3<f32>(0.0031308);
    let lower = rgb * vec3<f32>(12.92);
    let higher = vec3<f32>(1.055) * pow(rgb, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(higher, lower, cutoff);
}

// 0-1 sRGBA gamma  from  0-1 linear
fn gamma_from_linear_rgba(linear_rgba: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(gamma_from_linear_rgb(linear_rgba.rgb), linear_rgba.a);
}

// [u8; 4] SRGB as u32 -> [r, g, b, a] in 0.-1
fn unpack_color(color: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(color & 255u),
        f32((color >> 8u) & 255u),
        f32((color >> 16u) & 255u),
        f32((color >> 24u) & 255u),
    ) / 255.0;
}

fn position_from_screen(screen_pos: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(
        2.0 * screen_pos.x / r_locals.screen_size.x - 1.0,
        1.0 - 2.0 * screen_pos.y / r_locals.screen_size.y,
        0.0,
        1.0,
    );
}

@vertex
fn vs_main(
    @location(0) a_pos: vec2<f32>,
    @location(1) a_tex_coord: vec2<f32>,
    @location(2) a_color: u32,
) -> VertexOutput {
    var out: VertexOutput;
    out.tex_coord = a_tex_coord;
    out.color = unpack_color(a_color);
    out.position = position_from_screen(a_pos);
    return out;
}

// Fragment shader bindings

@group(1) @binding(0) var r_tex_color: texture_2d<f32>;
@group(1) @binding(1) var r_tex_sampler: sampler;

struct Shaded {
    color_gamma: vec4<f32>,
    blend: vec4<f32>,
};

// RustCord: the coverage gamma of mask glyphs (see shade_fragment). Chrome fills a
// background-clip: text mask with its plain coverage: a gradient name had
// the same ink per row as Discord's (2026-12-01) at 1.0, 15 % more at 0.40.
const MASK_GAMMA: f32 = 1.0;

// RustCord: the font texture holds coverage ^ 0.45 (the weight Chrome gives
// Discord's text); this is the coverage itself.
// Uses textureSampleLevel so it is valid inside non-uniform control flow.
fn glyph_coverage(tc: vec2<f32>) -> f32 {
    let a = textureSampleLevel(r_tex_color, r_tex_sampler, tc, 0.0).a;
    return pow(max(a, 0.0), 1.0 / 0.45);
}

fn shade_fragment(in: VertexOutput) -> Shaded {
    // A negative v marks a glyph that is never drawn with LCD antialiasing.
    // RustCord: a u moved up by 2 marks a glyph that is a mask for a fill
    // (Discord's gradient names, CSS background-clip: text), which Chrome
    // draws without the extra weight it gives ordinary text.
    let mask = in.tex_coord.x >= 2.0;
    let tc = vec2<f32>(
        select(in.tex_coord.x, in.tex_coord.x - 2.0, mask),
        abs(in.tex_coord.y),
    );

    // Sample and compute derivatives in uniform control flow before branching.
    // Bias -0.5 leans half a level towards the larger mipmap on mipmapped images
    // (a no-op on single-mip textures).
    let tex_linear = textureSampleBias(r_tex_color, r_tex_sampler, tc, -0.5);
    let d = dpdx(tc) / 3.0;

    // We always have an sRGB aware texture at the moment.
    let tex_gamma = gamma_from_linear_rgba(tex_linear);
    // We multiply the colors in gamma space, because that's the only way to get text to look right.
    var frag_color_gamma = in.color * tex_gamma;
    var blend = vec3<f32>(frag_color_gamma.a);

    if r_locals.font_mode > 0u && tc.y >= r_locals.font_texel.y {
        let s1 = glyph_coverage(tc - 2.0 * d);
        let s2 = glyph_coverage(tc - d);
        let s3 = glyph_coverage(tc);
        let s4 = glyph_coverage(tc + d);
        let s5 = glyph_coverage(tc + 2.0 * d);
        var coverage: vec3<f32>;
        if r_locals.font_mode > 1u && in.tex_coord.y >= 0.0 {
            // Each channel takes its own subpixel, with an eighth of each
            // neighbour: the colour fringes this leaves are as strong as
            // ClearType's in Discord's app (measured on its channel list).
            let left = 0.125 * (s1 + s3) + 0.75 * s2;
            let mid = 0.125 * (s2 + s4) + 0.75 * s3;
            let right = 0.125 * (s3 + s5) + 0.75 * s4;
            coverage = select(
                vec3<f32>(left, mid, right),
                vec3<f32>(right, mid, left),
                r_locals.font_mode > 2u,
            );
        } else {
            coverage = vec3<f32>((s2 + s3 + s4) / 3.0);
        }
        // RustCord: the weight Chrome gives Discord's text. 0.40 since glyphs
        // are hinted like Chrome's (measured 2026-11-17 against the web
        // client: same ink per row of a line); 0.45 fitted the unhinted ones.
        let gamma = select(0.40, MASK_GAMMA, mask);
        coverage = pow(max(coverage, vec3<f32>(0.0)), vec3<f32>(gamma));
        blend = in.color.a * coverage;
        frag_color_gamma = vec4<f32>(in.color.rgb * coverage, (blend.r + blend.g + blend.b) / 3.0);
    }

    // Dither the float color down to eight bits to reduce banding.
    // This step is optional for egui backends.
    if r_locals.dithering == 1u {
        let out_color_gamma_rgb = dither_interleaved(frag_color_gamma.rgb, 256.0, in.position);
        frag_color_gamma = vec4<f32>(out_color_gamma_rgb, frag_color_gamma.a);
    }

    return Shaded(frag_color_gamma, vec4<f32>(blend, frag_color_gamma.a));
}
