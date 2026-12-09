// Sparksmith PCB realistic studio shader.
// Combines the ported Solidcraft MIT/Apache shading primitives (bsdf, noise,
// patterns, projection), studio IBL, SSAO, and Sparksmith's 5 static PCB
// surface patterns (Solid, Weave, MaskPeel, MaskPeelOverWeave, Silkscreen).
// Concatenated after bsdf.wgsl, noise.wgsl, patterns.wgsl, and projection.wgsl.

struct U {
    vp: mat4x4<f32>,
    inv_vp: mat4x4<f32>,
    back: vec4<f32>,          // xyz = toward eye, w = 1 if target is linear (sRGB texture)
    eye: vec4<f32>,           // xyz = eye position, w = 1 perspective / 0 ortho
    screen: vec4<f32>,        // viewport width, height (px), 0, 0
    ao: vec4<f32>,            // x = ao_radius, y = ao_samples, z = 0, w = 0
    depth: vec4<f32>,         // x = 1 reversed depth
    look: vec4<f32>,          // exposure, studio intensity, studio rotation, 1
    units: vec4<f32>,         // x = units_per_mm
    look_room: vec4<f32>,     // subject origin x, y, ground z, extent (0: no room)
    look_foot: vec4<f32>,     // floor contact radii x, y
    tint: vec4<f32>,          // hover tint rgb
    sel: vec4<f32>,           // selection tint rgb
    product_lights_meta: vec4<f32>, // x = enabled, y = count
    product_lights: array<vec4<f32>, 84>,
};

@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var pal: texture_2d<u32>;

@group(1) @binding(0) var ao_depth: texture_2d<u32>;
@group(1) @binding(1) var ao_map: texture_2d<f32>;
@group(1) @binding(2) var ao_normal: texture_2d<f32>;

@group(2) @binding(0) var studio_cube: texture_cube<f32>;
@group(2) @binding(1) var studio_smp: sampler;
struct Studio {
    irradiance: array<vec4<f32>, 9>,
    levels: vec4<f32>,
    room: vec4<f32>,
    lights: array<vec4<f32>, 16>,
};
@group(2) @binding(2) var<uniform> studio: Studio;

// 16 KiB uniform page: up to 341 materials of 3 vec4<f32>s each.
// [3r + 0]: (base_r, base_g, base_b, metallic)
// [3r + 1]: (roughness, ior, coat_weight, coat_roughness)
// [3r + 2]: (coat_ior, strength, pattern_id, 0)
struct MatPage {
    m: array<vec4<f32>, 1024>,
};
@group(2) @binding(3) var<uniform> mat_page: MatPage;

// Persistent PDN heatmap overlay (voltage drop / current density) on group 3.
struct PdnHeatmapUniform {
    bounds_mm: vec4<f32>,     // min_x, min_y, max_x, max_y (mm)
    z_and_opacity: vec4<f32>, // x = layer_z_min, y = layer_z_max, z = opacity, w = mode
};
@group(3) @binding(0) var pdn_heatmap_tex: texture_2d<f32>;
@group(3) @binding(1) var pdn_heatmap_smp: sampler;
@group(3) @binding(2) var<uniform> pdn_heatmap: PdnHeatmapUniform;

override FACE_PUSH: f32 = 0.0;

fn reversed() -> bool {
    return u.depth.x > 0.5;
}

fn face_pushed(c: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(c.xy, c.z * (1.0 - FACE_PUSH * 1.1920929e-7), c.w);
}

fn palette_entry(i: u32) -> vec2<u32> {
    return textureLoad(pal, vec2<i32>(i32(i & 2047u), i32(i >> 11u)), 0).xy;
}

fn unpack_color(v: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(v & 255u),
        f32((v >> 8u) & 255u),
        f32((v >> 16u) & 255u),
        f32((v >> 24u) & 255u),
    ) / 255.0;
}

fn palette(i: u32) -> vec4<f32> {
    return unpack_color(palette_entry(i).x);
}

fn srgb_decode(c: vec3<f32>) -> vec3<f32> {
    return select(
        c / 12.92,
        pow((c + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4)),
        c > vec3<f32>(0.04045),
    );
}

fn srgb_encode(c: vec3<f32>) -> vec3<f32> {
    let l = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(
        l * 12.92,
        1.055 * pow(l, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055),
        l > vec3<f32>(0.0031308),
    );
}

fn out_color(c: vec4<f32>) -> vec4<f32> {
    if (u.back.w > 0.5) {
        return vec4<f32>(srgb_decode(c.rgb), c.a);
    }
    return c;
}

// Khronos PBR Neutral tone mapping (Apache-2.0).
fn look_tone(colour: vec3<f32>) -> vec3<f32> {
    var c = max(colour, vec3<f32>(0.0));
    let x = min(c.r, min(c.g, c.b));
    let offset = select(0.04, x - 6.25 * x * x, x < 0.08);
    c = c - vec3<f32>(offset);
    let peak = max(c.r, max(c.g, c.b));
    let d = 0.24;
    let new_peak = 1.0 - d * d / (peak + d - 0.76);
    let g = 1.0 - 1.0 / (0.15 * (peak - new_peak) + 1.0);
    let compressed = mix(c * (new_peak / max(peak, 0.000001)), vec3<f32>(new_peak), g);
    return select(c, compressed, peak >= 0.76);
}

fn look_noise(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn look_dither(p: vec2<f32>) -> f32 {
    return look_noise(p) + look_noise(vec2<f32>(p.y, p.x) + vec2<f32>(19.0, 47.0)) - 1.0;
}

fn look_encode(mapped: vec3<f32>, p: vec2<f32>) -> vec3<f32> {
    let c = clamp(mapped, vec3<f32>(0.0), vec3<f32>(1.0));
    let e = select(
        c * 12.92,
        1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055),
        c > vec3<f32>(0.0031308),
    );
    return clamp(e + vec3<f32>(look_dither(p) / 255.0), vec3<f32>(0.0), vec3<f32>(1.0));
}

// --- Studio IBL & PBR shading (ported from Solidcraft MIT/Apache pbr.rs) ---

fn pbr_poly(c0: vec4<f32>, c1: vec4<f32>, c2: vec4<f32>, r: f32, t: vec4<f32>) -> f32 {
    return dot(c0, t) + r * (dot(c1, t) + r * dot(c2, t));
}

fn pbr_env_brdf(cosine: f32, r: f32) -> vec2<f32> {
    let nv = clamp(cosine, 0.0001, 1.0);
    let a2 = (r * r) * (r * r);
    let q = 1.0 - 2.0 * nv / (nv + sqrt(a2 + (1.0 - a2) * nv * nv));
    let s = 1.0 - nv;
    let t = vec4<f32>(1.0, s, s * s, s * s * s);
    let a = pbr_poly(
        vec4<f32>(1.00560, -0.56397, 2.50123, -2.93657),
        vec4<f32>(0.32333, -0.09745, -2.44274, 2.89048),
        vec4<f32>(-1.07421, 4.87385, -9.53132, 5.20517),
        r,
        t,
    ) + q * pbr_poly(
        vec4<f32>(-27.45309, 62.21089, -24.05595, -10.77288),
        vec4<f32>(10.98918, 41.63909, -157.76627, 106.99327),
        vec4<f32>(9.57360, -85.17991, 167.93185, -93.69565),
        r,
        t,
    );
    let b = pbr_poly(
        vec4<f32>(-0.02603, 0.65203, -2.71929, 3.09764),
        vec4<f32>(0.09148, -3.19509, 11.52730, -9.30966),
        vec4<f32>(-0.07161, 5.26964, -16.16043, 8.05334),
        r,
        t,
    ) + q * pbr_poly(
        vec4<f32>(-30.15892, 134.44678, -183.67455, 78.98073),
        vec4<f32>(44.85160, -207.80167, 299.57468, -136.87570),
        vec4<f32>(-20.09456, 90.78933, -127.08962, 59.86296),
        r,
        t,
    );
    let ab = clamp(vec2<f32>(a, b), vec2<f32>(0.0), vec2<f32>(1.0));
    return ab / max(ab.x + ab.y, 1.0);
}

fn pbr_turn(d: vec3<f32>, rotation: f32) -> vec3<f32> {
    let s = sin(rotation);
    let c = cos(rotation);
    return vec3<f32>(c * d.x + s * d.y, -s * d.x + c * d.y, d.z);
}

fn pbr_irradiance(n: vec3<f32>) -> vec3<f32> {
    let k = studio.irradiance;
    let e = k[0].xyz
        + k[1].xyz * n.x
        + k[2].xyz * n.y
        + k[3].xyz * n.z
        + k[4].xyz * (n.x * n.y)
        + k[5].xyz * (n.y * n.z)
        + k[6].xyz * (n.x * n.z)
        + k[7].xyz * (n.z * n.z)
        + k[8].xyz * (n.x * n.x - n.y * n.y);
    return max(e, vec3<f32>(0.0));
}

fn pbr_room_on() -> bool {
    return u.look_room.w > 0.0;
}

fn pbr_studio_point(wp: vec3<f32>, rotation: f32) -> vec3<f32> {
    if (!pbr_room_on()) { return vec3<f32>(0.0); }
    let q = (wp - u.look_room.xyz) / u.look_room.w - vec3<f32>(0.0, 0.0, 0.5);
    return pbr_turn(q, rotation);
}

fn pbr_room_exit(q: vec3<f32>, r: vec3<f32>) -> vec3<f32> {
    if (!pbr_room_on()) { return r; }
    let lo = vec3<f32>(-studio.room.x, -studio.room.x, studio.room.y);
    let hi = vec3<f32>(studio.room.x, studio.room.x, studio.room.z);
    let p = clamp(q, lo, hi);
    let s = select(r, vec3<f32>(0.000001), abs(r) < vec3<f32>(0.000001));
    let t3 = (select(lo, hi, s > vec3<f32>(0.0)) - p) / s;
    let t = max(min(t3.x, min(t3.y, t3.z)), 0.0);
    return p + t * r;
}

fn pbr_floor_contact(hit: vec3<f32>, rotation: f32) -> f32 {
    if (!pbr_room_on() || hit.z > studio.room.y + 0.001) { return 1.0; }
    let w = pbr_turn(hit, -rotation);
    let f = max(u.look_foot.xy / u.look_room.w, vec2<f32>(0.02));
    let d = length(w.xy / f);
    return 1.0 - 0.4 * (1.0 - smoothstep(0.35, 1.1, d));
}

fn pbr_edge(a: vec3<f32>, b: vec3<f32>, n: vec3<f32>) -> f32 {
    let c = cross(a, b);
    let l = length(c);
    if (l < 0.000001) { return 0.0; }
    return acos(clamp(dot(a, b), -1.0, 1.0)) * dot(n, c) / l;
}

fn pbr_rect_irradiance(v: array<vec3<f32>, 4>, n: vec3<f32>) -> f32 {
    var poly: array<vec3<f32>, 5>;
    var count = 0u;
    for (var i = 0u; i < 4u; i += 1u) {
        let a = v[i];
        let b = v[(i + 1u) % 4u];
        let da = dot(a, n);
        let db = dot(b, n);
        if (da >= 0.0 && count < 5u) { poly[count] = a; count += 1u; }
        if ((da >= 0.0) != (db >= 0.0) && count < 5u) {
            poly[count] = mix(a, b, da / (da - db));
            count += 1u;
        }
    }
    if (count < 3u) { return 0.0; }
    var sum = 0.0;
    for (var i = 0u; i < count; i += 1u) {
        let a = poly[i];
        let b = poly[(i + 1u) % count];
        if (length(a) < 0.000001 || length(b) < 0.000001) { continue; }
        sum += pbr_edge(normalize(a), normalize(b), n);
    }
    return 0.5 * abs(sum);
}

fn pbr_rig_irradiance(q: vec3<f32>, n: vec3<f32>) -> vec3<f32> {
    var e = vec3<f32>(0.0);
    for (var k = 0u; k < min(u32(studio.levels.y), 4u); k += 1u) {
        let c = studio.lights[4u * k];
        let w = studio.lights[4u * k + 1u];
        let h = studio.lights[4u * k + 2u];
        let radiance = studio.lights[4u * k + 3u].xyz;
        if (dot(q - c.xyz, cross(w.xyz, h.xyz)) <= 0.0) { continue; }
        let du = w.xyz * c.w;
        let dv = h.xyz * w.w;
        let o = c.xyz - q;
        let corners = array<vec3<f32>, 4>(o - du - dv, o + du - dv, o + du + dv, o - du + dv);
        e += radiance * pbr_rect_irradiance(corners, n);
    }
    return e;
}

struct PbrIbl {
    specular: vec3<f32>,
    coat: vec3<f32>,
    diffuse: vec3<f32>,
};

fn pbr_studio_layers(
    base: vec3<f32>,
    parameters: vec3<f32>,
    coat: vec3<f32>,
    n: vec3<f32>,
    coat_n: vec3<f32>,
    v: vec3<f32>,
    lookup: vec3<f32>,
    coat_lookup: vec3<f32>,
    irradiance: vec3<f32>,
    contact: f32,
    coat_contact: f32,
) -> PbrIbl {
    let nv = max(dot(n, v), 0.0001);
    let metallic = parameters.x;
    let roughness = parameters.y;
    let ratio = (parameters.z - 1.0) / (parameters.z + 1.0);
    let f0 = mix(vec3<f32>(ratio * ratio), base, metallic);
    let f90 = select(1.0, metallic, parameters.z == 1.0);
    let ab = pbr_env_brdf(nv, roughness);
    let single = f0 * ab.x + vec3<f32>(f90 * ab.y);
    let compensation = vec3<f32>(1.0) + f0 * (1.0 / max(ab.x + ab.y, 0.0001) - 1.0);
    let prefiltered = textureSampleLevel(studio_cube, studio_smp, lookup, roughness * studio.levels.x).rgb * contact;
    let specular = single * compensation;
    let diffuse = base * ((1.0 - metallic) / 3.141592653589793) * max(vec3<f32>(1.0) - specular, vec3<f32>(0.0));
    var out = PbrIbl(prefiltered * specular, vec3<f32>(0.0), diffuse * irradiance);
    if (coat.x > 0.0 && coat.z != 1.0) {
        let cv = max(dot(coat_n, v), 0.0001);
        let coat_ratio = (coat.z - 1.0) / (coat.z + 1.0);
        let cab = pbr_env_brdf(cv, coat.y);
        let albedo = coat.x * (coat_ratio * coat_ratio * cab.x + cab.y);
        let seen = textureSampleLevel(studio_cube, studio_smp, coat_lookup, coat.y * studio.levels.x).rgb * coat_contact;
        out = PbrIbl(out.specular * (1.0 - albedo), seen * albedo, out.diffuse * (1.0 - albedo));
    }
    return out;
}

fn pbr_room_layers(
    base: vec3<f32>,
    parameters: vec3<f32>,
    coat: vec3<f32>,
    n: vec3<f32>,
    coat_n: vec3<f32>,
    v: vec3<f32>,
    r: vec3<f32>,
    rotation: f32,
    wp: vec3<f32>,
) -> PbrIbl {
    let q = pbr_studio_point(wp, rotation);
    let ns = pbr_turn(n, rotation);
    let hit = pbr_room_exit(q, pbr_turn(r, rotation));
    let contact = pbr_floor_contact(hit, rotation);
    var coat_hit = hit;
    var coat_contact = contact;
    if (coat.x > 0.0 && coat.z != 1.0 && any(coat_n != n)) {
        let rc = 2.0 * max(dot(coat_n, v), 0.0001) * coat_n - v;
        coat_hit = pbr_room_exit(q, pbr_turn(rc, rotation));
        coat_contact = pbr_floor_contact(coat_hit, rotation);
    }
    let irradiance = pbr_irradiance(ns) + pbr_rig_irradiance(q, ns);
    return pbr_studio_layers(base, parameters, coat, n, coat_n, v, hit, coat_hit, irradiance, contact, coat_contact);
}

fn pbr_coat_keep(coat: vec3<f32>, cosine: f32) -> f32 {
    if (coat.x <= 0.0 || coat.z == 1.0) { return 1.0; }
    let ratio = (coat.z - 1.0) / (coat.z + 1.0);
    let ab = pbr_env_brdf(max(cosine, 0.0001), coat.y);
    return 1.0 - coat.x * (ratio * ratio * ab.x + ab.y);
}

fn pbr_specular_occlusion(nv: f32, ao: f32, r: f32) -> f32 {
    return clamp(pow(max(nv, 0.0) + ao, exp2(-16.0 * r * r - 1.0)) - 1.0 + ao, 0.0, 1.0);
}

const LOOK_LIGHT_SPREAD: f32 = 0.1;

fn product_light_unit(v: vec3<f32>) -> vec3<f32> {
    let scale = max(max(abs(v.x), abs(v.y)), abs(v.z));
    if (scale == 0.0) { return vec3<f32>(0.0, 0.0, 1.0); }
    return normalize(v / scale);
}

fn product_light_sample(k: u32, p: vec3<f32>) -> mat2x3<f32> {
    let source = u.product_lights[k * 4u];
    let colour = u.product_lights[k * 4u + 1u];
    let axis = u.product_lights[k * 4u + 2u];
    let falloff = u.product_lights[k * 4u + 3u];
    var direction = product_light_unit(source.xyz);
    var weight = 1.0;
    if (source.w > 0.5) {
        let delta = source.xyz - p;
        let distance = max(length(delta), falloff.y);
        direction = product_light_unit(delta);
        weight = falloff.x / max(distance * distance, 0.000001);
        if (source.w == 2.0) {
            let cosine = dot(product_light_unit(axis.xyz), -direction);
            var cone = select(0.0, 1.0, cosine >= colour.w);
            if (axis.w - colour.w > 0.000001) { cone = smoothstep(colour.w, axis.w, cosine); }
            weight *= cone;
        }
        if (source.w == 3.0) { weight *= max(dot(product_light_unit(axis.xyz), -direction), 0.0); }
    }
    return mat2x3<f32>(direction, colour.xyz * weight);
}

// --- Ambient Occlusion (ported from Solidcraft MIT/Apache viewport.wgsl) ---

struct AoDepth {
    @location(0) depth_bits: u32,
    @location(1) normal: vec4<f32>,
};

fn ao_turn(pos: vec2<f32>) -> f32 {
    let x = u32(pos.x) & 3u;
    let y = u32(pos.y) & 3u;
    let v = (((x ^ y) & 1u) << 3u) | ((y & 1u) << 2u) | (((x ^ y) >> 1u) << 1u) | (y >> 1u);
    return (f32(v) + 0.5) / 16.0;
}

fn sample_occlusion(wp: vec3<f32>, n: vec3<f32>) -> f32 {
    let size = vec2<i32>(textureDimensions(ao_map));
    if (u.ao.x <= 0.0 || length(n) < 0.5 || size.x < 2 || size.y < 2) { return 1.0; }
    let q = u.vp * vec4<f32>(wp, 1.0);
    if (q.w <= 0.0) { return 1.0; }
    let uv = vec2<f32>(q.x / q.w * 0.5 + 0.5, 0.5 - q.y / q.w * 0.5);
    return textureLoad(ao_map, clamp(vec2<i32>(uv * vec2<f32>(size)), vec2<i32>(0), size - vec2<i32>(1)), 0).x;
}

fn occlusion_term(pos_xy: vec2<f32>, wp: vec3<f32>, raw_n: vec3<f32>) -> f32 {
    let radius = u.ao.x;
    if (radius <= 0.0 || length(raw_n) < 0.5) { return 1.0; }
    var n = normalize(raw_n);
    if (dot(n, u.back.xyz) < 0.0) { n = -n; }
    let axis = select(vec3<f32>(0.0, 0.0, 1.0), vec3<f32>(0.0, 1.0, 0.0), abs(n.z) > 0.9);
    let tangent = normalize(cross(axis, n));
    let bitangent = cross(n, tangent);
    let size = vec2<i32>(textureDimensions(ao_depth));
    if (size.x < 2 || size.y < 2) { return 1.0; }
    let turn = ao_turn(pos_xy);
    let t = tangent * cos(turn * 6.28318531) + bitangent * sin(turn * 6.28318531);
    let b = cross(n, t);
    let flip = reversed();
    let count = u32(clamp(u.ao.y, 1.0, 32.0));
    var blocked = 0.0;
    for (var j = 0u; j < count; j = j + 1u) {
        let f = (f32(j) + 0.5) / f32(count);
        let angle = f32(j) * 2.39996323;
        let direction = t * (cos(angle) * sqrt(f)) + b * (sin(angle) * sqrt(f)) + n * sqrt(1.0 - f);
        let reach = radius * (0.2 + 0.8 * fract(f32(j) * 0.61803399 + 0.5));
        let sample = wp + n * (radius * 0.025) + direction * reach;
        let q = u.vp * vec4<f32>(sample, 1.0);
        let near = u.vp * vec4<f32>(sample + u.back.xyz * radius, 1.0);
        if (q.w <= 0.0 || near.w <= 0.0) { continue; }
        let ndc = q.xyz / q.w;
        let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
        if (any(uv < vec2<f32>(0.0)) || any(uv >= vec2<f32>(1.0)) || ndc.z < 0.0 || ndc.z > 1.0) { continue; }
        let d0 = bitcast<f32>(textureLoad(ao_depth, vec2<i32>(uv * vec2<f32>(size)), 0).x);
        let zs = select(ndc.z, 1.0 - ndc.z, flip);
        let zn = select(near.z / near.w, 1.0 - near.z / near.w, flip);
        let d = select(d0, 1.0 - d0, flip);
        let span = max(zs - zn, 1e-7);
        let delta = (zs - d) / span;
        if (d < 1.0 && delta > 0.005 && delta < 1.0) {
            blocked = blocked + smoothstep(0.005, 0.15, delta) * (1.0 - smoothstep(0.5, 1.0, delta));
        }
    }
    return 1.0 - 0.85 * blocked / f32(count);
}

@vertex
fn vs_fullscreen(@builtin(vertex_index) v: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((v << 1u) & 2u), f32(v & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_ao_term(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let c = vec2<i32>(pos.xy);
    let normal = textureLoad(ao_normal, c, 0);
    if (normal.a < 0.5) { return vec4<f32>(1.0); }
    let z = bitcast<f32>(textureLoad(ao_depth, c, 0).x);
    let uv = pos.xy / vec2<f32>(textureDimensions(ao_depth));
    let h = u.inv_vp * vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, z, 1.0);
    if (abs(h.w) < 1e-30) { return vec4<f32>(1.0); }
    let wp = h.xyz / h.w;
    let n = normal.xyz * 2.0 - 1.0;
    return vec4<f32>(occlusion_term(pos.xy, wp, n));
}

fn map_depth(p: vec2<i32>) -> f32 {
    let at = clamp(p, vec2<i32>(0), vec2<i32>(textureDimensions(ao_depth)) - vec2<i32>(1));
    let d = bitcast<f32>(textureLoad(ao_depth, at, 0).x);
    return select(d, 1.0 - d, reversed());
}

@fragment
fn fs_ao_blur(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let c = vec2<i32>(pos.xy);
    let d = map_depth(c);
    if (d >= 1.0) { return vec4<f32>(1.0); }
    let left = d - map_depth(c + vec2<i32>(-1, 0));
    let right = map_depth(c + vec2<i32>(1, 0)) - d;
    let above = d - map_depth(c + vec2<i32>(0, -1));
    let below = map_depth(c + vec2<i32>(0, 1)) - d;
    let dx = select(right, left, abs(left) < abs(right));
    let dy = select(below, above, abs(above) < abs(below));
    let tolerance = 1.5 * (abs(dx) + abs(dy)) + 1e-6;
    let last = vec2<i32>(textureDimensions(ao_map)) - vec2<i32>(1);
    var sum = 0.0;
    var weight = 0.0;
    for (var y = -2; y < 2; y = y + 1) {
        for (var x = -2; x < 2; x = x + 1) {
            let p = c + vec2<i32>(x, y);
            let s = map_depth(p);
            if (s < 1.0 && abs(s - (d + dx * f32(x) + dy * f32(y))) <= tolerance) {
                sum = sum + textureLoad(ao_map, clamp(p, vec2<i32>(0), last), 0).x;
                weight = weight + 1.0;
            }
        }
    }
    return vec4<f32>(sum / max(weight, 1.0));
}

// --- PBR shading core ---

struct PbrFragment {
    pos: vec4<f32>,
    wp: vec3<f32>,
    n: vec3<f32>,
    v: vec3<f32>,
    footprint: vec3<f32>,
};

fn pbr_fragment(pos: vec4<f32>, wp: vec3<f32>, n: vec3<f32>) -> PbrFragment {
    let footprint = fwidth(wp);
    var view = u.back.xyz;
    if (u.eye.w > 0.5) { view = u.eye.xyz - wp; }
    return PbrFragment(pos, wp, n, sc_unit(view), footprint);
}

fn pbr_shade_pcb(
    base_in: vec3<f32>,
    parameters: vec3<f32>,
    coat: vec3<f32>,
    n: vec3<f32>,
    coat_n: vec3<f32>,
    f: PbrFragment,
) -> vec4<f32> {
    let v = f.v;
    let base = clamp(base_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let ao = sample_occlusion(f.wp, f.n);
    let ambient = ao * pbr_coat_keep(coat, dot(coat_n, v));
    let lit_coat = vec3<f32>(coat.x, sqrt(min(coat.y * coat.y + LOOK_LIGHT_SPREAD, 1.0)), coat.z);
    var radiance = vec3<f32>(0.0);
    for (var k = 0u; k < min(u32(u.product_lights_meta.y), 21u) && u.product_lights_meta.x > 0.0; k += 1u) {
        let source = u.product_lights[k * 4u];
        let colour = u.product_lights[k * 4u + 1u];
        if (source.w == 4.0) {
            radiance += base * colour.xyz * (1.0 - parameters.x) / 3.141592653589793 * ambient;
            continue;
        }
        let sample = product_light_sample(k, f.wp);
        radiance += sc_coat_layer(
            sc_base_brdf(base, parameters, n, v, sample[0]),
            lit_coat,
            vec3<f32>(1.0),
            coat_n,
            v,
            sample[0],
        ) * sample[1] * max(dot(n, sample[0]), 0.0);
    }
    let p = u.look;
    let r = 2.0 * max(dot(n, v), 0.0001) * n - v;
    let parts = pbr_room_layers(base, parameters, coat, n, coat_n, v, r, p.z, f.wp);
    let nv = dot(n, v);
    let indirect = parts.diffuse * ao
        + parts.specular * pbr_specular_occlusion(nv, ao, parameters.y)
        + parts.coat * pbr_specular_occlusion(dot(coat_n, v), ao, coat.y);
    radiance += indirect * p.y;
    let encoded = look_encode(look_tone(radiance * p.x), f.pos.xy);
    if (u.back.w > 0.5) {
        return vec4<f32>(srgb_decode(encoded), 1.0);
    }
    return vec4<f32>(encoded, 1.0);
}

// --- Static 5-pattern PCB material evaluator ---

fn eval_tri_weave(uv: sc_Triplanar, slope: bool) -> sc_Pattern {
    let pitch = vec2<f32>(0.577, 0.819);
    let px = sc_pattern_weave(uv.x, pitch, 1.0, 7.0, 0.3, false, slope);
    let py = sc_pattern_weave(uv.y, pitch, 1.0, 7.0, 0.3, false, slope);
    let pz = sc_pattern_weave(uv.z, pitch, 1.0, 7.0, 0.3, false, slope);
    return sc_pattern_blend(px, py, pz, uv.w);
}

fn eval_tri_noise(uv: sc_Triplanar, scale_mm: f32, seed: u32, slope: bool) -> sc_Pattern {
    let px = sc_pattern_noise(uv.x, sc_noise_kind_value, 1u, scale_mm, 2.0, 0.5, seed, slope);
    let py = sc_pattern_noise(uv.y, sc_noise_kind_value, 1u, scale_mm, 2.0, 0.5, seed, slope);
    let pz = sc_pattern_noise(uv.z, sc_noise_kind_value, 1u, scale_mm, 2.0, 0.5, seed, slope);
    return sc_pattern_blend(px, py, pz, uv.w);
}

fn eval_peel_normal(uv: sc_Triplanar, n: vec3<f32>, strength: f32) -> vec3<f32> {
    let a = eval_tri_noise(uv, 2.4, 1u, true);
    let b = eval_tri_noise(uv, 0.9, 2u, true);
    let grad = (a.grad + b.grad * 0.1667) * strength;
    return sc_normal_from_height(n, grad, 0.0015);
}

// --- Plain triangle / instanced / highlight / line vertex & fragment shaders ---

struct TOut {
    @invariant @builtin(position) pos: vec4<f32>,
    @location(0) n: vec3<f32>,
    @location(1) c: vec4<f32>,
    @location(2) wp: vec3<f32>,
};

@vertex
fn vs_tri(@location(0) p: vec3<f32>, @location(1) n: vec3<f32>, @location(2) c: u32, @location(3) _value: u32) -> TOut {
    let col = palette(c & 0x7fffffffu);
    return TOut(face_pushed(u.vp * vec4<f32>(p, 1.0)), n, col, p);
}

@vertex
fn vs_inst(
    @location(0) p: vec3<f32>,
    @location(1) n: vec3<f32>,
    @location(3) r0: vec4<f32>,
    @location(4) r1: vec4<f32>,
    @location(5) r2: vec4<f32>,
    @location(6) c: u32,
) -> TOut {
    let q = vec4<f32>(p, 1.0);
    let wp = vec3<f32>(dot(r0, q), dot(r1, q), dot(r2, q));
    let wn = vec3<f32>(dot(r0.xyz, n), dot(r1.xyz, n), dot(r2.xyz, n));
    let col = palette(c & 0x7fffffffu);
    return TOut(face_pushed(u.vp * vec4<f32>(wp, 1.0)), wn, col, wp);
}

@fragment
fn fs_ao_depth(i: TOut) -> AoDepth {
    let wx = dpdx(i.wp);
    let wy = dpdy(i.wp);
    var n = i.n;
    if (dot(n, n) < 1e-12) {
        let toward = select(u.back.xyz, u.eye.xyz - i.wp, u.eye.w > 0.5);
        let facet = cross(wx, wy);
        n = select(facet, -facet, dot(facet, toward) < 0.0);
    }
    if (length(n) < 1e-6) { discard; }
    return AoDepth(bitcast<u32>(i.pos.z), vec4<f32>(normalize(n) * 0.5 + 0.5, 1.0));
}

@fragment
fn fs_solid(i: TOut) -> @location(0) vec4<f32> {
    let wx = dpdx(i.wp);
    let wy = dpdy(i.wp);
    var shading_n = i.n;
    if (dot(shading_n, shading_n) < 1e-12) {
        let toward = select(u.back.xyz, u.eye.xyz - i.wp, u.eye.w > 0.5);
        let facet = cross(wx, wy);
        shading_n = select(facet, -facet, dot(facet, toward) < 0.0);
    }
    if (length(shading_n) < 0.5) {
        return out_color(i.c);
    }
    var view = u.back.xyz;
    if (u.eye.w > 0.5) { view = u.eye.xyz - i.wp; }
    let v = sc_unit(view);
    var n = sc_unit(shading_n);
    if (dot(n, v) < 0.0) { n = -n; }
    let shaded = pbr_shade_pcb(
        srgb_decode(i.c.rgb),
        vec3<f32>(0.0, 0.5, 1.5),
        vec3<f32>(0.0, 1.0, 1.0),
        n,
        n,
        PbrFragment(i.pos, i.wp, n, v, vec3<f32>(0.0)),
    );
    return vec4<f32>(shaded.rgb, i.c.a);
}

// Translucent, faded, shadow, and highlight faces (display-space shading matching Solidcraft).
@fragment
fn fs_trans(i: TOut) -> @location(0) vec4<f32> {
    var shading_n = i.n;
    if (length(shading_n) < 0.5) {
        return out_color(i.c);
    }
    let v = normalize(u.back.xyz);
    var n = normalize(shading_n);
    if (dot(n, v) < 0.0) { n = -n; }
    if (u.product_lights_meta.x > 0.0) {
        var radiance = vec3<f32>(0.0);
        let albedo = srgb_decode(i.c.rgb);
        for (var k = 0u; k < min(u32(u.product_lights_meta.y), 21u); k += 1u) {
            if (u.product_lights[k * 4u].w == 4.0) {
                radiance += albedo * u.product_lights[k * 4u + 1u].xyz / 3.141592653589793;
                continue;
            }
            let sample = product_light_sample(k, i.wp);
            radiance += albedo * sample[1] * (max(dot(n, sample[0]), 0.0) / 3.141592653589793);
        }
        let mapped = radiance / (vec3<f32>(1.0) + radiance);
        if (u.back.w > 0.5) { return vec4<f32>(mapped, i.c.a); }
        return vec4<f32>(srgb_encode(mapped), i.c.a);
    }
    let key = normalize(v * 0.8 + vec3<f32>(-0.3, 0.2, 0.6));
    let diff = max(dot(n, key), 0.0);
    let fill = max(dot(n, v), 0.0);
    let h = normalize(key + v);
    let spec = pow(max(dot(n, h), 0.0), 40.0) * 0.25;
    let k = 0.42 + 0.38 * diff + 0.25 * fill;
    return out_color(vec4<f32>(min(i.c.rgb * k + vec3<f32>(spec), vec3<f32>(1.0)), i.c.a));
}

// --- PCB Material Stream & Instanced Shaded Pass ---

struct PcbOut {
    @invariant @builtin(position) pos: vec4<f32>,
    @location(0) n: vec3<f32>,
    @location(1) wp: vec3<f32>,
    @location(2) op: vec3<f32>,
    @location(3) @interpolate(flat) record: u32,
};

@vertex
fn vs_pcb_stream(@location(0) p: vec3<f32>, @location(1) n: vec3<f32>, @location(2) record: u32) -> PcbOut {
    return PcbOut(u.vp * vec4<f32>(p, 1.0), n, p, p, record);
}

@vertex
fn vs_pcb_inst(
    @location(0) p: vec3<f32>,
    @location(1) n: vec3<f32>,
    @location(3) r0: vec4<f32>,
    @location(4) r1: vec4<f32>,
    @location(5) r2: vec4<f32>,
    @location(7) record: u32,
) -> PcbOut {
    let q = vec4<f32>(p, 1.0);
    let wp = vec3<f32>(dot(r0, q), dot(r1, q), dot(r2, q));
    let wn = vec3<f32>(dot(r0.xyz, n), dot(r1.xyz, n), dot(r2.xyz, n));
    return PcbOut(u.vp * vec4<f32>(wp, 1.0), wn, wp, p, record);
}

@fragment
fn fs_pcb(i: PcbOut) -> @location(0) vec4<f32> {
    let wx = dpdx(i.wp);
    let wy = dpdy(i.wp);
    let toward = select(u.back.xyz, u.eye.xyz - i.wp, u.eye.w > 0.5);
    let facet = cross(wx, wy);
    let shading_n = select(i.n, select(facet, -facet, dot(facet, toward) < 0.0), dot(i.n, i.n) < 1e-12);
    let f = pbr_fragment(i.pos, i.wp, shading_n);
    let mm = 1.0 / max(u.units.x, 1e-30);
    let ox = dpdx(i.op) * mm;
    let oy = dpdy(i.op) * mm;
    let fw = f.footprint * mm;
    let frame = sc_object_frame(wx * mm, wy * mm, ox, oy);
    let n_geom = sc_unit(shading_n);
    let n_object = sc_unit(transpose(frame.to_world) * n_geom);
    let p_object = i.op * mm;
    let fp_world = max(max(fw.x, fw.y), fw.z);

    let r = min(i.record, 340u);
    let m0 = mat_page.m[3u * r];
    let m1 = mat_page.m[3u * r + 1u];
    let m2 = mat_page.m[3u * r + 2u];

    var base = m0.xyz;
    let parameters = vec3<f32>(m0.w, m1.x, m1.y);
    let coat = vec3<f32>(m1.z, m1.w, m2.x);
    let strength = m2.y;
    let pattern = u32(round(m2.z));
    var n = n_geom;
    var coat_n = n_geom;

    if (pattern == 1u) {
        // Pattern::Weave (bare FR-4 laminate and routed edges)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 0.173), 4.0),
            frame,
        );
        let weave = eval_tri_weave(uv, true);
        let face = smoothstep(0.65, 0.75, abs(n_object.z));
        let k = mix(0.25, 1.0, face) * strength;
        let swing = k * 0.2;
        let tint = mix(1.0 - swing, 1.0 + swing, clamp(weave.value, 0.0, 1.0));
        base = base * tint;
        n = sc_normal_from_height(n_geom, weave.grad * k, 0.006);
    } else if (pattern == 2u) {
        // Pattern::MaskPeel (orange peel on coat normal)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 1.0), 4.0),
            frame,
        );
        coat_n = eval_peel_normal(uv, n_geom, strength);
    } else if (pattern == 3u) {
        // Pattern::MaskPeelOverWeave (weave albedo show-through + full peel on coat normal)
        let uv_weave = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 0.173), 4.0),
            frame,
        );
        let weave = eval_tri_weave(uv_weave, false);
        let face = smoothstep(0.65, 0.75, abs(n_object.z));
        let k = mix(0.25, 1.0, face) * strength;
        let swing = k * 0.2;
        let tint = mix(1.0 - swing, 1.0 + swing, clamp(weave.value, 0.0, 1.0));
        base = base * tint;
        coat_n = eval_peel_normal(uv_weave, n_geom, 1.0);
    } else if (pattern == 4u) {
        // Pattern::Silkscreen (fine + coarse ink grain albedo & micro-relief)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 1.0), 4.0),
            frame,
        );
        let fine = eval_tri_noise(uv, 0.05, 3u, true);
        let coarse = eval_tri_noise(uv, 0.16, 4u, true);
        let grain = fine.value + coarse.value;
        let swing = strength * 0.12;
        let tint = mix(1.0 - swing, 1.0 + swing, clamp(grain * 0.5, 0.0, 1.0));
        base = base * tint;
        n = sc_normal_from_height(n_geom, (fine.grad + coarse.grad) * strength, 0.0005);
    }

    let shaded = pbr_shade_pcb(base, parameters, coat, n, coat_n, f);
    let hm_opacity = pdn_heatmap.z_and_opacity.z;
    if (hm_opacity <= 0.0) {
        return shaded;
    }
    let wp_mm = i.wp * mm;
    let z_min = pdn_heatmap.z_and_opacity.x;
    let z_max = pdn_heatmap.z_and_opacity.y;
    let span = pdn_heatmap.bounds_mm.zw - pdn_heatmap.bounds_mm.xy;
    if (wp_mm.z >= z_min && wp_mm.z <= z_max && span.x > 1e-6 && span.y > 1e-6) {
        let uv = (wp_mm.xy - pdn_heatmap.bounds_mm.xy) / span;
        if (all(uv >= vec2<f32>(0.0)) && all(uv <= vec2<f32>(1.0))) {
            let sample = textureSampleLevel(pdn_heatmap_tex, pdn_heatmap_smp, uv, 0.0);
            let blend_alpha = clamp(hm_opacity * sample.a, 0.0, 1.0);
            if (blend_alpha > 0.0) {
                let hm_col = select(sample.rgb, srgb_decode(sample.rgb), u.back.w > 0.5);
                return vec4<f32>(mix(shaded.rgb, hm_col, blend_alpha), shaded.a);
            }
        }
    }
    return shaded;
}

// --- Screen-space wide lines (for hover outlines in hl_slot) ---

struct LOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) c: vec4<f32>,
};

@vertex
fn vs_line(
    @builtin(vertex_index) vi: u32,
    @location(0) a: vec3<f32>,
    @location(1) b: vec3<f32>,
    @location(2) c: u32,
    @location(3) wbits: u32,
) -> LOut {
    let ca = u.vp * vec4<f32>(a, 1.0);
    let cb = u.vp * vec4<f32>(b, 1.0);
    let col = palette(c & 0x7fffffffu);
    let width = max(bitcast<f32>(wbits), 1.0);
    let half = u.screen.xy * 0.5;
    let sa = ca.xy / max(ca.w, 1e-6) * half;
    let sb = cb.xy / max(cb.w, 1e-6) * half;
    var dir = sb - sa;
    let len = length(dir);
    if (len < 1e-4) {
        dir = vec2<f32>(1.0, 0.0);
    } else {
        dir = dir / len;
    }
    let perp = vec2<f32>(-dir.y, dir.x);
    let end = (vi == 1u || vi == 2u || vi == 4u);
    let side = select(-1.0, 1.0, vi == 2u || vi == 4u || vi == 5u);
    let base_clip = select(ca, cb, end);
    let offset = perp * (side * width * 0.5) / max(half, vec2<f32>(1.0));
    return LOut(vec4<f32>(base_clip.xy + offset * base_clip.w, base_clip.z, base_clip.w), col);
}

@fragment
fn fs_line(i: LOut) -> @location(0) vec4<f32> {
    return out_color(i.c);
}
