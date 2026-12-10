// FSR1 EASU spatial upscaling, ported from AMD FidelityFX-FSR 1.0
// (ffx_fsr1.h, MIT license, Copyright (c) 2021 Advanced Micro Devices).
// WGSL translation of the non-packed 32-bit (AF) reference path:
// FsrEasuF + FsrEasuTapF + FsrEasuSetF + FsrEasuCon (no viewport offset).
// Constants are computed in-shader from source texture size + scale.

import bevy_core_pipeline::fullscreen_vertex_shader::FullscreenVertexOutput;

struct Fsr1Settings {
    scale: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
}

@group(0) @binding(0) var source_texture: texture_2d<f32>;
@group(0) @binding(1) var common_sampler: sampler;
@group(0) @binding(2) var<uniform> settings: Fsr1Settings;

fn tap_weight(off: vec2<f32>, dir: vec2<f32>, len: vec2<f32>, lob: f32, clp: f32) -> f32 {
    var v = vec2<f32>(off.x * dir.x + off.y * dir.y,
                      off.x * (-dir.y) + off.y * dir.x);
    v *= len;
    let d2 = min(v.x * v.x + v.y * v.y, clp);
    var w_b = 0.4 * d2 - 1.0;
    var w_a = lob * d2 - 1.0;
    w_b *= w_b;
    w_a *= w_a;
    w_b = 1.5625 * w_b - 0.5625;
    return w_b * w_a;
}

// Returns (weighted color rgb, weight) for one tap.
fn easu_tap(_acc: vec2<f32>, off: vec2<f32>, dir: vec2<f32>, len: vec2<f32>,
            lob: f32, clp: f32, c: vec3<f32>) -> vec4<f32> {
    let w = tap_weight(off, dir, len, lob, clp);
    return vec4<f32>(c * w, w);
}

// FsrEasuSetF: acc = (dir.x, dir.y, len) packed as vec3 -> return vec3.
fn easu_set(acc0: vec3<f32>, w: f32,
            l_a: f32, l_b: f32, l_c: f32, l_d: f32, l_e: f32) -> vec3<f32> {
    var dir = vec2<f32>(acc0.x, acc0.y);
    var len = acc0.z;
    // X axis: b c d, centre c.
    let dc = l_d - l_c;
    let cb = l_c - l_b;
    var len_x = 1.0 / max(max(abs(dc), abs(cb)), 1e-6);
    let dir_x = l_d - l_b;
    dir.x += dir_x * w;
    len_x = clamp(abs(dir_x) * len_x, 0.0, 1.0);
    len_x *= len_x;
    len += len_x * w;
    // Y axis: a c e, centre c.
    let ec = l_e - l_c;
    let ca = l_c - l_a;
    var len_y = 1.0 / max(max(abs(ec), abs(ca)), 1e-6);
    let dir_y = l_e - l_a;
    dir.y += dir_y * w;
    len_y = clamp(abs(dir_y) * len_y, 0.0, 1.0);
    len_y *= len_y;
    len += len_y * w;
    return vec3<f32>(dir.x, dir.y, len);
}

const COMP_R: i32 = 0;
const COMP_G: i32 = 1;
const COMP_B: i32 = 2;
fn gather_r(uv: vec2<f32>) -> vec4<f32> { return textureGather(COMP_R, source_texture, common_sampler, uv); }
fn gather_g(uv: vec2<f32>) -> vec4<f32> { return textureGather(COMP_G, source_texture, common_sampler, uv); }
fn gather_b(uv: vec2<f32>) -> vec4<f32> { return textureGather(COMP_B, source_texture, common_sampler, uv); }

@fragment
fn fragment_main(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    let out_size = vec2<f32>(textureDimensions(source_texture)) / select(settings.scale, 1.0, settings.scale <= 0.0);
    let ip = vec2<u32>(in.uv * out_size);
    let in_size = vec2<f32>(textureDimensions(source_texture));
    let scale = select(settings.scale, 1.0, settings.scale <= 0.0);
    // FsrEasuCon: con0 = (scale, scale, .5*scale-.5, .5*scale-.5)
    let con0_xy = vec2<f32>(scale);
    let con0_zw = vec2<f32>(0.5 * scale - 0.5);
    let inv = 1.0 / in_size;
    var pp = vec2<f32>(ip) * con0_xy + con0_zw;
    let fp = floor(pp);
    pp -= fp;

    let p0 = fp * inv + vec2<f32>(inv.x, -inv.y);
    let p1 = p0 + vec2<f32>(-inv.x, 2.0 * inv.y);
    let p2 = p0 + vec2<f32>(inv.x, 2.0 * inv.y);
    let p3 = p0 + vec2<f32>(0.0, 4.0 * inv.y);

    let bczz_r = gather_r(p0); let bczz_g = gather_g(p0); let bczz_b = gather_b(p0);
    let ijfe_r = gather_r(p1); let ijfe_g = gather_g(p1); let ijfe_b = gather_b(p1);
    let klhg_r = gather_r(p2); let klhg_g = gather_g(p2); let klhg_b = gather_b(p2);
    let zzon_r = gather_r(p3); let zzon_g = gather_g(p3); let zzon_b = gather_b(p3);

    let bczz_l = bczz_b * 0.5 + (bczz_r * 0.5 + bczz_g);
    let ijfe_l = ijfe_b * 0.5 + (ijfe_r * 0.5 + ijfe_g);
    let klhg_l = klhg_b * 0.5 + (klhg_r * 0.5 + klhg_g);
    let zzon_l = zzon_b * 0.5 + (zzon_r * 0.5 + zzon_g);

    let b_l = bczz_l.x; let c_l = bczz_l.y;
    let i_l = ijfe_l.x; let j_l = ijfe_l.y; let f_l = ijfe_l.z; let e_l = ijfe_l.w;
    let k_l = klhg_l.x; let l_l = klhg_l.y; let h_l = klhg_l.z; let g_l = klhg_l.w;
    let o_l = zzon_l.z; let n_l = zzon_l.w;

    var acc = vec3<f32>(0.0);
    acc = easu_set(acc, (1.0 - pp.x) * (1.0 - pp.y), b_l, e_l, f_l, g_l, j_l);
    acc = easu_set(acc, pp.x * (1.0 - pp.y), c_l, f_l, g_l, h_l, k_l);
    acc = easu_set(acc, (1.0 - pp.x) * pp.y, f_l, i_l, j_l, k_l, n_l);
    acc = easu_set(acc, pp.x * pp.y, g_l, j_l, k_l, l_l, o_l);
    var dir = vec2<f32>(acc.x, acc.y);
    var len = acc.z;

    let dir2 = dir * dir;
    var dir_r = dir2.x + dir2.y;
    let zro = dir_r < (1.0 / 32768.0);
    dir_r = select(inverseSqrt(dir_r), 1.0, zro);
    dir = select(dir, vec2<f32>(1.0, 0.0), zro);
    dir *= dir_r;

    len = len * 0.5;
    len *= len;
    let stretch_denom = max(abs(dir.x), abs(dir.y));
    let stretch = select((dir.x * dir.x + dir.y * dir.y) / stretch_denom, 1.0, stretch_denom <= 1e-6);
    let len2 = vec2<f32>(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
    let lob = 0.5 + (0.25 - 0.04 - 0.5) * len;
    let clp = 1.0 / lob;

    let f_col = vec3<f32>(ijfe_r.z, ijfe_g.z, ijfe_b.z);
    let g_col = vec3<f32>(klhg_r.w, klhg_g.w, klhg_b.w);
    let j_col = vec3<f32>(ijfe_r.y, ijfe_g.y, ijfe_b.y);
    let k_col = vec3<f32>(klhg_r.x, klhg_g.x, klhg_b.x);
    let min4 = min(min(f_col, g_col), min(j_col, k_col));
    let max4 = max(max(f_col, g_col), max(j_col, k_col));

    // Accumulate color in a_c; easu_tap returns (color_sum, w_sum, w).
    var col_w = vec4<f32>(0.0);
    var a_c = vec3<f32>(0.0);
    var a_w = 0.0;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(0.0, -1.0) - pp, dir, len2, lob, clp, vec3<f32>(bczz_r.x, bczz_g.x, bczz_b.x));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(1.0, -1.0) - pp, dir, len2, lob, clp, vec3<f32>(bczz_r.y, bczz_g.y, bczz_b.y));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(-1.0, 1.0) - pp, dir, len2, lob, clp, vec3<f32>(ijfe_r.x, ijfe_g.x, ijfe_b.x));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(0.0, 1.0) - pp, dir, len2, lob, clp, j_col);
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(0.0, 0.0) - pp, dir, len2, lob, clp, f_col);
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(-1.0, 0.0) - pp, dir, len2, lob, clp, vec3<f32>(ijfe_r.w, ijfe_g.w, ijfe_b.w));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(1.0, 1.0) - pp, dir, len2, lob, clp, k_col);
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(2.0, 1.0) - pp, dir, len2, lob, clp, vec3<f32>(klhg_r.y, klhg_g.y, klhg_b.y));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(2.0, 0.0) - pp, dir, len2, lob, clp, vec3<f32>(klhg_r.z, klhg_g.z, klhg_b.z));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(1.0, 0.0) - pp, dir, len2, lob, clp, g_col);
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(1.0, 2.0) - pp, dir, len2, lob, clp, vec3<f32>(zzon_r.z, zzon_g.z, zzon_b.z));
    a_c += col_w.rgb; a_w += col_w.w;
    col_w = easu_tap(vec2<f32>(0.0), vec2<f32>(0.0, 2.0) - pp, dir, len2, lob, clp, vec3<f32>(zzon_r.w, zzon_g.w, zzon_b.w));
    a_c += col_w.rgb; a_w += col_w.w;

    let pix = min(max4, max(min4, a_c / a_w));
    return vec4<f32>(pix, 1.0);
}
