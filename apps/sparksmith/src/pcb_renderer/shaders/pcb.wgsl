// Sparksmith PCB studio-grade photorealistic shader (Tier 1).
// Features:
// - 2048² directional shadow map with rotated Vogel-disk PCSS soft penumbra
// - Switchable 3D shadow-receiving studio cyclorama floor (Dark CAD / Studio Light / Studio Dark)
// - Dual-radius horizon GTAO (~0.3 mm pin/lead crevices + ~2.0 mm component body occlusion)
//   with separable 2-pass depth+normal edge-preserving bilateral blur & direct-light micro-occlusion
// - Blurred 2048² copper-height normal relief under solder mask for curved specular shoulders
// - Brushed metallic anisotropy (sc_pattern_brushed + sc_aniso_base_brdf + sc_aniso_reflect)
// - Dedicated EDM micro-grain for IC epoxy & fibrous horizontal FR-4 routed edge strata
// - Scene-referred linear HDR output into Rgba16Float (tone-mapped in fullscreen AgX post pass;
//   strictly tack-sharp edge-to-edge with ZERO shallow depth-of-field blur).
// Concatenated after bsdf.wgsl, noise.wgsl, patterns.wgsl, and projection.wgsl.

struct U {
    vp: mat4x4<f32>,
    inv_vp: mat4x4<f32>,
    shadow_vp: mat4x4<f32>,
    back: vec4<f32>,          // xyz = toward eye, w = 1 if final swapchain is linear (sRGB)
    eye: vec4<f32>,           // xyz = eye position, w = 1 perspective / 0 ortho
    screen: vec4<f32>,        // viewport width, height (px), 1/width, 1/height
    ao: vec4<f32>,            // x = macro_radius_mm, y = ao_slices, z = micro_radius_mm, w = ao_enabled
    depth: vec4<f32>,         // x = 1 reversed depth, y = shadow_enabled, z = shadow_texel_mm, w = shadow_light_size
    look: vec4<f32>,          // exposure, studio intensity, studio rotation, 1
    units: vec4<f32>,         // x = units_per_mm, y = backdrop_mode (0=DarkCad,1=StudioLight,2=StudioDark), z = floor_z, w = board_diag
    look_room: vec4<f32>,     // subject origin x, y, ground z, extent (0: no room)
    look_foot: vec4<f32>,     // floor half-extents x, y; board center x, y
    shadow_dir: vec4<f32>,    // xyz = unit dir toward key light, w = shadow_strength
    tint: vec4<f32>,          // hover tint rgb
    sel: vec4<f32>,           // selection tint rgb
    product_lights_meta: vec4<f32>, // x = enabled, y = count, z = tonemap_mode, w = 0
    product_lights: array<vec4<f32>, 84>,
};

@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var pal: texture_2d<u32>;

@group(1) @binding(0) var ao_depth: texture_2d<u32>;
@group(1) @binding(1) var ao_map: texture_2d<f32>;
@group(1) @binding(2) var ao_normal: texture_2d<f32>;
@group(1) @binding(3) var shadow_map: texture_depth_2d;
@group(1) @binding(4) var shadow_cmp_smp: sampler_comparison;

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
// [3r + 2]: (coat_ior, strength, pattern_id, anisotropy)
struct MatPage {
    m: array<vec4<f32>, 1024>,
};
@group(2) @binding(3) var<uniform> mat_page: MatPage;

// Board surface maps on group 3: PDN heatmap overlay + 2048² copper-height relief.
struct PdnHeatmapUniform {
    bounds_mm: vec4<f32>,     // min_x, min_y, max_x, max_y (mm)
    z_and_opacity: vec4<f32>, // x = layer_z_min, y = layer_z_max, z = opacity, w = mode
};
struct CopperReliefUniform {
    bounds_inv: vec4<f32>,    // min_x, min_y, inv_span_x, inv_span_y
    params: vec4<f32>,        // x = enabled, y = texel_du, z = texel_dv, w = relief_mm
};
@group(3) @binding(0) var pdn_heatmap_tex: texture_2d<f32>;
@group(3) @binding(1) var pdn_heatmap_smp: sampler;
@group(3) @binding(2) var<uniform> pdn_heatmap: PdnHeatmapUniform;
@group(3) @binding(3) var copper_relief_tex: texture_2d<f32>;
@group(3) @binding(4) var<uniform> copper_relief: CopperReliefUniform;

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

fn look_noise(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

// --- Directional 2048² Shadow Map (Rotated Vogel-Disk PCSS) ---

fn vogel_disk(index: u32, count: u32, phi: f32) -> vec2<f32> {
    let r = sqrt((f32(index) + 0.5) / f32(count));
    let theta = f32(index) * 2.39996323 + phi;
    return vec2<f32>(cos(theta), sin(theta)) * r;
}

fn sample_shadow(wp: vec3<f32>, n: vec3<f32>, pos_xy: vec2<f32>) -> f32 {
    if (u.depth.y < 0.5) {
        return 1.0;
    }
    let l = u.shadow_dir.xyz;
    let ndotl = dot(n, l);
    if (ndotl <= 0.0) {
        return 0.0;
    }
    let texel_mm = max(u.depth.z, 0.01);
    let slope_scale = clamp(1.0 - ndotl, 0.0, 1.0);
    let normal_offset = n * (texel_mm * (0.45 + 1.15 * slope_scale));
    let sc = u.shadow_vp * vec4<f32>(wp + normal_offset, 1.0);
    if (abs(sc.w) < 1e-6) {
        return 1.0;
    }
    let ndc = sc.xyz / sc.w;
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if (any(uv <= vec2<f32>(0.002)) || any(uv >= vec2<f32>(0.998)) || ndc.z <= 0.0 || ndc.z >= 1.0) {
        return 1.0;
    }
    let shadow_dims = vec2<f32>(textureDimensions(shadow_map));
    let inv_dims = 1.0 / max(shadow_dims, vec2<f32>(1.0));
    let phi = look_noise(pos_xy) * 6.28318531;
    let receiver_z = ndc.z - 0.00035 - 0.0005 * slope_scale;

    // Step 1: 8-tap rotated Vogel-disk blocker search for PCSS soft penumbra.
    let search_radius = clamp(u.depth.w, 1.5, 10.0) * inv_dims;
    var blocker_sum = 0.0;
    var blocker_count = 0.0;
    let max_coord = vec2<i32>(shadow_dims) - vec2<i32>(1);
    for (var i = 0u; i < 8u; i += 1u) {
        let tap_uv = clamp(uv + vogel_disk(i, 8u, phi) * search_radius, vec2<f32>(0.0), vec2<f32>(0.9999));
        let tap_px = clamp(vec2<i32>(tap_uv * shadow_dims), vec2<i32>(0), max_coord);
        let d = textureLoad(shadow_map, tap_px, 0);
        if (d < receiver_z) {
            blocker_sum += d;
            blocker_count += 1.0;
        }
    }
    if (blocker_count < 0.5) {
        return 1.0;
    }

    // Step 2: Estimate softbox penumbra width from blocker-to-receiver separation.
    let avg_blocker = blocker_sum / blocker_count;
    let dist_ratio = clamp((receiver_z - avg_blocker) / max(1.0 - avg_blocker, 0.05), 0.0, 1.0);
    let filter_px = mix(1.0, clamp(u.depth.w * 2.2, 2.5, 16.0), clamp(dist_ratio * 9.0, 0.0, 1.0));
    let filter_radius = filter_px * inv_dims;

    // Step 3: 16-tap rotated Vogel-disk hardware PCF.
    var vis = 0.0;
    for (var j = 0u; j < 16u; j += 1u) {
        let offset = vogel_disk(j, 16u, phi + 0.785398) * filter_radius;
        vis += textureSampleCompareLevel(shadow_map, shadow_cmp_smp, uv + offset, receiver_z);
    }
    let raw = vis / 16.0;
    return mix(1.0, raw, clamp(u.shadow_dir.w, 0.0, 1.0));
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
    return 1.0 - 0.35 * (1.0 - smoothstep(0.35, 1.15, d));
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

const LOOK_LIGHT_SPREAD: f32 = 0.08;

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

// --- Dual-Radius Horizon GTAO + Separable Edge-Preserving Bilateral Blur ---

struct AoDepth {
    @location(0) depth_bits: u32,
    @location(1) normal: vec4<f32>,
};

fn sample_occlusion(wp: vec3<f32>, n: vec3<f32>) -> f32 {
    let size = vec2<i32>(textureDimensions(ao_map));
    if (u.ao.w < 0.5 || u.ao.x <= 0.0 || length(n) < 0.5 || size.x < 2 || size.y < 2) { return 1.0; }
    let q = u.vp * vec4<f32>(wp, 1.0);
    if (q.w <= 0.0) { return 1.0; }
    let uv = vec2<f32>(q.x / q.w * 0.5 + 0.5, 0.5 - q.y / q.w * 0.5);
    return textureLoad(ao_map, clamp(vec2<i32>(uv * vec2<f32>(size)), vec2<i32>(0), size - vec2<i32>(1)), 0).x;
}

fn unproject_ao(uv: vec2<f32>, z: f32) -> vec3<f32> {
    let h = u.inv_vp * vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, z, 1.0);
    if (abs(h.w) < 1e-30) { return vec3<f32>(0.0); }
    return h.xyz / h.w;
}

fn ao_is_far(z: f32) -> bool {
    let d = select(z, 1.0 - z, reversed());
    return d >= 0.999999;
}

// Single-radius tangent-plane horizon GTAO (exact 1.0 on unobstructed flat planes).
fn gtao_scale(
    pos_xy: vec2<f32>,
    wp: vec3<f32>,
    n: vec3<f32>,
    v: vec3<f32>,
    radius: f32,
    slices: u32,
    size_f: vec2<f32>,
    max_coord: vec2<i32>,
    seed_offset: f32,
) -> f32 {
    if (radius <= 1e-5) { return 1.0; }
    // Estimate screen-space pixel radius for physical world `radius`.
    let right_axis = select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(v.x) > 0.9);
    let cam_right = normalize(cross(right_axis, v));
    let p0 = u.vp * vec4<f32>(wp, 1.0);
    let p1 = u.vp * vec4<f32>(wp + cam_right * radius, 1.0);
    if (p0.w <= 1e-6 || p1.w <= 1e-6) { return 1.0; }
    let ndc0 = p0.xy / p0.w;
    let ndc1 = p1.xy / p1.w;
    let px_radius = clamp(length((ndc1 - ndc0) * 0.5 * size_f), 0.0, 44.0);
    if (px_radius < 1.25) { return 1.0; }

    let noise_phi = look_noise(pos_xy + vec2<f32>(seed_offset, seed_offset * 1.7));
    let noise_step = look_noise(pos_xy.yx + vec2<f32>(13.3 + seed_offset, 29.7));
    let steps = 4u;
    var vis_sum = 0.0;

    for (var s = 0u; s < slices; s += 1u) {
        let phi = (f32(s) + noise_phi) * (3.14159265 / f32(slices));
        let omega = vec2<f32>(cos(phi), sin(phi));
        var max_pos = 0.0;
        var max_neg = 0.0;

        for (var st = 0u; st < steps; st += 1u) {
            let t = (f32(st) + 0.35 + 0.65 * noise_step) / f32(steps);
            let step_px = max(px_radius * t * t, 1.0);

            // +omega direction
            let sp_pos = pos_xy + omega * step_px;
            if (sp_pos.x >= 0.0 && sp_pos.y >= 0.0 && sp_pos.x < size_f.x && sp_pos.y < size_f.y) {
                let c_pos = clamp(vec2<i32>(sp_pos), vec2<i32>(0), max_coord);
                let z_pos = bitcast<f32>(textureLoad(ao_depth, c_pos, 0).x);
                if (!ao_is_far(z_pos)) {
                    let wp_pos = unproject_ao((vec2<f32>(c_pos) + 0.5) / size_f, z_pos);
                    let delta = wp_pos - wp;
                    let dist = length(delta);
                    if (dist > 1e-4 && dist < radius * 2.2) {
                        let elev = dot(delta / dist, n) - 0.05;
                        if (elev > 0.0) {
                            let falloff = 1.0 - smoothstep(radius * 0.45, radius * 1.15, dist);
                            let thick = 1.0 - smoothstep(radius * 1.15, radius * 2.2, dist);
                            max_pos = max(max_pos, clamp(elev, 0.0, 1.0) * max(falloff, 0.15 * thick));
                        }
                    }
                }
            }

            // -omega direction
            let sp_neg = pos_xy - omega * step_px;
            if (sp_neg.x >= 0.0 && sp_neg.y >= 0.0 && sp_neg.x < size_f.x && sp_neg.y < size_f.y) {
                let c_neg = clamp(vec2<i32>(sp_neg), vec2<i32>(0), max_coord);
                let z_neg = bitcast<f32>(textureLoad(ao_depth, c_neg, 0).x);
                if (!ao_is_far(z_neg)) {
                    let wp_neg = unproject_ao((vec2<f32>(c_neg) + 0.5) / size_f, z_neg);
                    let delta = wp_neg - wp;
                    let dist = length(delta);
                    if (dist > 1e-4 && dist < radius * 2.2) {
                        let elev = dot(delta / dist, n) - 0.05;
                        if (elev > 0.0) {
                            let falloff = 1.0 - smoothstep(radius * 0.45, radius * 1.15, dist);
                            let thick = 1.0 - smoothstep(radius * 1.15, radius * 2.2, dist);
                            max_neg = max(max_neg, clamp(elev, 0.0, 1.0) * max(falloff, 0.15 * thick));
                        }
                    }
                }
            }
        }

        // Exact tangent-plane hemisphere visibility: 1.0 on flat surfaces, 0.5 in 90 deg corners.
        let vis_pos = sqrt(max(1.0 - max_pos * max_pos, 0.0));
        let vis_neg = sqrt(max(1.0 - max_neg * max_neg, 0.0));
        vis_sum += 0.5 * (vis_pos + vis_neg);
    }
    return clamp(vis_sum / f32(slices), 0.0, 1.0);
}

fn occlusion_term(pos_xy: vec2<f32>, wp: vec3<f32>, raw_n: vec3<f32>) -> f32 {
    if (u.ao.w < 0.5 || u.ao.x <= 0.0 || length(raw_n) < 0.5) { return 1.0; }
    var n = normalize(raw_n);
    var v = u.back.xyz;
    if (u.eye.w > 0.5) { v = sc_unit(u.eye.xyz - wp); }
    if (dot(n, v) < 0.0) { n = -n; }
    let dims = textureDimensions(ao_depth);
    if (dims.x < 2u || dims.y < 2u) { return 1.0; }
    let size_f = vec2<f32>(dims);
    let max_coord = vec2<i32>(dims) - vec2<i32>(1);
    let slices = u32(clamp(u.ao.y, 2.0, 4.0));

    // Dual-radius GTAO: micro (~0.30 mm pin/lead crevices) + macro (~2.0 mm component body contact).
    let r_micro = max(u.ao.z, 0.25 * max(u.units.x, 1e-6));
    let r_macro = max(u.ao.x, r_micro * 2.0);
    let ao_micro = gtao_scale(pos_xy, wp, n, v, r_micro, slices, size_f, max_coord, 0.0);
    let ao_macro = gtao_scale(pos_xy, wp, n, v, r_macro, slices, size_f, max_coord, 17.0);
    let combined = min(ao_micro, ao_macro) * 0.65 + (ao_micro * ao_macro) * 0.35;
    return clamp(pow(combined, 1.15), 0.08, 1.0);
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
    if (ao_is_far(z)) { return vec4<f32>(1.0); }
    let uv = pos.xy / vec2<f32>(textureDimensions(ao_depth));
    let wp = unproject_ao(uv, z);
    let n = normal.xyz * 2.0 - 1.0;
    return vec4<f32>(occlusion_term(pos.xy, wp, n));
}

fn map_depth(p: vec2<i32>) -> f32 {
    let at = clamp(p, vec2<i32>(0), vec2<i32>(textureDimensions(ao_depth)) - vec2<i32>(1));
    let d = bitcast<f32>(textureLoad(ao_depth, at, 0).x);
    return select(d, 1.0 - d, reversed());
}

fn ao_bilateral_blur(pos_xy: vec2<f32>, axis: vec2<i32>) -> vec4<f32> {
    let c = vec2<i32>(pos_xy);
    let d0 = map_depth(c);
    if (d0 >= 0.999999) { return vec4<f32>(1.0); }
    let n0_raw = textureLoad(ao_normal, c, 0);
    if (n0_raw.a < 0.5) { return vec4<f32>(1.0); }
    let n0 = normalize(n0_raw.xyz * 2.0 - 1.0);

    let d_prev = d0 - map_depth(c - axis);
    let d_next = map_depth(c + axis) - d0;
    let dd = select(d_next, d_prev, abs(d_prev) < abs(d_next));
    let depth_tol = 2.0 * abs(dd) + 2e-5;
    let last = vec2<i32>(textureDimensions(ao_map)) - vec2<i32>(1);

    let weights = array<f32, 5>(0.227027, 0.1945946, 0.1216216, 0.054054, 0.016216);
    var sum = textureLoad(ao_map, clamp(c, vec2<i32>(0), last), 0).x * weights[0];
    var w_total = weights[0];

    for (var k = 1; k <= 4; k += 1) {
        for (var sgn = -1; sgn <= 1; sgn += 2) {
            let step = k * sgn;
            let p = clamp(c + axis * step, vec2<i32>(0), last);
            let ds = map_depth(p);
            if (ds >= 0.999999) { continue; }
            let expected = d0 + dd * f32(step);
            let depth_err = abs(ds - expected) / depth_tol;
            if (depth_err > 3.0) { continue; }
            let ns_raw = textureLoad(ao_normal, p, 0);
            if (ns_raw.a < 0.5) { continue; }
            let ns = normalize(ns_raw.xyz * 2.0 - 1.0);
            let w_n = pow(max(dot(n0, ns), 0.0), 8.0);
            let w_d = exp(-depth_err * depth_err * 0.5);
            let w = weights[k] * w_n * w_d;
            sum += textureLoad(ao_map, p, 0).x * w;
            w_total += w;
        }
    }
    return vec4<f32>(sum / max(w_total, 1e-5));
}

@fragment
fn fs_ao_blur_h(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return ao_bilateral_blur(pos.xy, vec2<i32>(1, 0));
}

@fragment
fn fs_ao_blur_v(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return ao_bilateral_blur(pos.xy, vec2<i32>(0, 1));
}

// --- PBR shading core (scene-referred linear HDR output) ---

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
    anisotropy: f32,
    aniso_t: vec3<f32>,
    f: PbrFragment,
) -> vec4<f32> {
    let v = f.v;
    let base = clamp(base_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let ao = sample_occlusion(f.wp, f.n);
    let shadow_vis = sample_shadow(f.wp, f.n, f.pos.xy);
    let ambient = ao * pbr_coat_keep(coat, dot(coat_n, v));
    let lit_coat = vec3<f32>(coat.x, sqrt(min(coat.y * coat.y + LOOK_LIGHT_SPREAD, 1.0)), coat.z);
    let use_aniso = anisotropy > 0.01 && dot(aniso_t, aniso_t) > 0.25;
    let aniso_alpha = sc_aniso_alpha(parameters.y, anisotropy);
    var radiance = vec3<f32>(0.0);

    for (var k = 0u; k < min(u32(u.product_lights_meta.y), 21u) && u.product_lights_meta.x > 0.0; k += 1u) {
        let source = u.product_lights[k * 4u];
        let colour = u.product_lights[k * 4u + 1u];
        if (source.w == 4.0) {
            radiance += base * colour.xyz * (1.0 - parameters.x) / 3.141592653589793 * ambient;
            continue;
        }
        let sample = product_light_sample(k, f.wp);
        var base_brdf: vec3<f32>;
        if (use_aniso) {
            base_brdf = sc_aniso_base_brdf(base, parameters, aniso_alpha, n, aniso_t, v, sample[0]);
        } else {
            base_brdf = sc_base_brdf(base, parameters, n, v, sample[0]);
        }
        // Light 0 is paired with the 2048² PCSS directional shadow map + subtle micro-crevice AO.
        // Non-shadowed fill/rim/bounce lights receive direct-light micro-occlusion (1.0 on open surfaces).
        let light_vis = select(
            mix(0.35, 1.0, ao),
            shadow_vis * mix(0.65, 1.0, ao),
            k == 0u,
        );
        radiance += sc_coat_layer(
            base_brdf,
            lit_coat,
            vec3<f32>(1.0),
            coat_n,
            v,
            sample[0],
        ) * sample[1] * max(dot(n, sample[0]), 0.0) * light_vis;
    }

    let p = u.look;
    let r = select(
        2.0 * max(dot(n, v), 0.0001) * n - v,
        sc_aniso_reflect(n, aniso_t, v, parameters.y, anisotropy),
        use_aniso,
    );
    let parts = pbr_room_layers(base, parameters, coat, n, coat_n, v, r, p.z, f.wp);
    let nv = dot(n, v);
    // Subtle IBL shadow grounding where direct key shadow falls on diffuse/coat surfaces.
    let shadow_ibl = mix(0.84, 1.0, shadow_vis);
    let indirect = parts.diffuse * ao * shadow_ibl
        + parts.specular * pbr_specular_occlusion(nv, ao, parameters.y) * mix(0.90, 1.0, shadow_vis)
        + parts.coat * pbr_specular_occlusion(dot(coat_n, v), ao, coat.y) * mix(0.88, 1.0, shadow_vis);
    radiance += indirect * p.y;

    // Scene-referred linear HDR output (exposure applied here; AgX tone mapping runs in fs_post).
    return vec4<f32>(max(radiance * p.x, vec3<f32>(0.0)), 1.0);
}

// --- Procedural PCB Material Evaluators ---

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

fn eval_tri_brushed(uv: sc_Triplanar, slope: bool) -> sc_Pattern {
    let px = sc_pattern_brushed(uv.x, 9.0, 3.2, 0.45, 0.30, 7u, slope);
    let py = sc_pattern_brushed(uv.y, 9.0, 3.2, 0.45, 0.30, 7u, slope);
    let pz = sc_pattern_brushed(uv.z, 9.0, 3.2, 0.45, 0.30, 7u, slope);
    return sc_pattern_blend(px, py, pz, uv.w);
}

fn eval_peel_normal(uv: sc_Triplanar, n: vec3<f32>, strength: f32) -> vec3<f32> {
    let a = eval_tri_noise(uv, 2.4, 1u, true);
    let b = eval_tri_noise(uv, 0.9, 2u, true);
    let micro = eval_tri_noise(uv, 0.22, 5u, true);
    let grad = (a.grad + b.grad * 0.18 + micro.grad * 0.045) * strength;
    return sc_normal_from_height(n, grad, 0.0015);
}

// Sample the blurred 2048² copper-height map to produce smooth curved conformal
// solder-mask normal shoulders over underlying top/bottom copper traces & pours.
// Attenuated on curved 3D tent domes (which already carry true 3D dome geometry)
// and at extreme grazing angles / far footprints to prevent 1-px specular aliasing.
fn sample_copper_relief_grad(wp_mm: vec3<f32>, n_geom: vec3<f32>, v: vec3<f32>, fp_world: f32) -> vec3<f32> {
    if (copper_relief.params.x < 0.5) {
        return vec3<f32>(0.0);
    }
    let flat_mask = smoothstep(0.985, 0.998, abs(n_geom.z));
    let view_aa = smoothstep(0.24, 0.46, abs(dot(n_geom, v)))
        * (1.0 - smoothstep(0.18, 0.38, fp_world));
    let weight = flat_mask * view_aa;
    if (weight <= 0.001) {
        return vec3<f32>(0.0);
    }
    let uv = (wp_mm.xy - copper_relief.bounds_inv.xy) * copper_relief.bounds_inv.zw;
    if (any(uv <= vec2<f32>(0.001)) || any(uv >= vec2<f32>(0.999))) {
        return vec3<f32>(0.0);
    }
    let du = vec2<f32>(copper_relief.params.y, 0.0);
    let dv = vec2<f32>(0.0, copper_relief.params.z);
    let is_top = n_geom.z > 0.0;
    let s_r = textureSampleLevel(copper_relief_tex, pdn_heatmap_smp, uv + du, 0.0);
    let s_l = textureSampleLevel(copper_relief_tex, pdn_heatmap_smp, uv - du, 0.0);
    let s_u = textureSampleLevel(copper_relief_tex, pdn_heatmap_smp, uv + dv, 0.0);
    let s_d = textureSampleLevel(copper_relief_tex, pdn_heatmap_smp, uv - dv, 0.0);
    let h_r = select(s_r.g, s_r.r, is_top);
    let h_l = select(s_l.g, s_l.r, is_top);
    let h_u = select(s_u.g, s_u.r, is_top);
    let h_d = select(s_d.g, s_d.r, is_top);
    // Physical texel spacing in mm: span_x * du = du / inv_span_x.
    let dx_mm = max(copper_relief.params.y / max(copper_relief.bounds_inv.z, 1e-6), 1e-4);
    let dy_mm = max(copper_relief.params.z / max(copper_relief.bounds_inv.w, 1e-6), 1e-4);
    let dh_dx = (h_r - h_l) / (2.0 * dx_mm);
    let dh_dy = (h_u - h_d) / (2.0 * dy_mm);
    let sign_z = select(-1.0, 1.0, is_top);
    return vec3<f32>(dh_dx * sign_z, dh_dy * sign_z, 0.0) * weight;
}

// --- Directional Shadow Map Depth-Only Vertex Shaders ---

@vertex
fn vs_shadow_tri(@location(0) p: vec3<f32>, @location(1) _n: vec3<f32>, @location(2) _c: u32, @location(3) _value: u32) -> @builtin(position) vec4<f32> {
    return u.shadow_vp * vec4<f32>(p, 1.0);
}

@vertex
fn vs_shadow_inst(
    @location(0) p: vec3<f32>,
    @location(1) _n: vec3<f32>,
    @location(3) r0: vec4<f32>,
    @location(4) r1: vec4<f32>,
    @location(5) r2: vec4<f32>,
    @location(6) _c: u32,
) -> @builtin(position) vec4<f32> {
    let q = vec4<f32>(p, 1.0);
    let wp = vec3<f32>(dot(r0, q), dot(r1, q), dot(r2, q));
    return u.shadow_vp * vec4<f32>(wp, 1.0);
}

// --- Infinite 3D Studio Floor / Cyclorama Shadow Catcher ---

struct FloorOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) wp: vec3<f32>,
};

@vertex
fn vs_studio_floor(@builtin(vertex_index) vi: u32) -> FloorOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(-1.0, 1.0),
    );
    let c = corners[vi % 6u];
    let radius = max(u.units.w * 4.5, 80.0);
    let wp = vec3<f32>(
        u.look_foot.z + c.x * radius,
        u.look_foot.w + c.y * radius,
        u.units.z,
    );
    return FloorOut(u.vp * vec4<f32>(wp, 1.0), wp);
}

@fragment
fn fs_studio_floor(i: FloorOut) -> @location(0) vec4<f32> {
    let mode = u32(round(u.units.y));
    if (mode == 0u) {
        discard;
    }
    // Fade out cleanly when orbiting below the board so underside inspection is unobstructed.
    let view_above = select(
        smoothstep(-0.02, 0.12, u.back.z),
        smoothstep(u.units.z + 0.1, u.units.z + 4.0, u.eye.z),
        u.eye.w > 0.5,
    );
    if (view_above <= 0.001) {
        discard;
    }

    let rel = i.wp.xy - u.look_foot.zw;
    let radius = max(u.units.w * 4.5, 80.0);
    let radial = length(rel) / max(u.units.w, 10.0);
    // Smooth radial fade into the matching egui sweep at the horizon.
    let edge_fade = 1.0 - smoothstep(1.2, 3.6, radial);
    if (edge_fade <= 0.001) {
        discard;
    }

    let n = vec3<f32>(0.0, 0.0, 1.0);
    let shadow = sample_shadow(i.wp, n, i.pos.xy);

    // Tight rectangular rounded-box board-edge contact occlusion on the studio sweep.
    let half_ext = max(u.look_foot.xy, vec2<f32>(1.0));
    let q_box = abs(rel) - half_ext;
    let box_dist = length(max(q_box, vec2<f32>(0.0))) + min(max(q_box.x, q_box.y), 0.0);
    let contact_soft = max(u.units.w * 0.045, 1.8);
    let contact_tight = max(u.units.w * 0.012, 0.45);
    let contact_ao = mix(0.62, 1.0, smoothstep(-0.2, contact_tight, box_dist))
        * mix(0.86, 1.0, smoothstep(0.0, contact_soft, box_dist));

    // Studio cyclorama paper / matte-satin sweep shading.
    let is_light = mode == 1u;
    let base_albedo = select(
        vec3<f32>(0.036, 0.040, 0.047), // Studio Dark architectural slate
        vec3<f32>(0.76, 0.775, 0.795),  // Studio Light high-key seamless cyclorama
        is_light,
    );
    let vignette = mix(1.0, 0.90, smoothstep(0.3, 2.6, radial));
    let shadow_weight = select(0.58, 0.48, is_light);
    let shadow_factor = mix(1.0 - shadow_weight, 1.0, shadow);

    var view = u.back.xyz;
    if (u.eye.w > 0.5) { view = u.eye.xyz - i.wp; }
    let v = sc_unit(view);
    let r = 2.0 * max(dot(n, v), 0.0001) * n - v;
    let studio_spec = textureSampleLevel(studio_cube, studio_smp, pbr_turn(r, u.look.z), 0.72 * studio.levels.x).rgb;
    let fresnel = 0.025 + 0.06 * pow(1.0 - max(dot(n, v), 0.0), 4.0);
    let lit = base_albedo * vignette * shadow_factor * contact_ao * u.look.x
        + studio_spec * fresnel * shadow_factor * contact_ao * select(0.18, 0.06, is_light);

    let alpha = clamp(edge_fade * view_above, 0.0, 1.0);
    // Output straight HDR (pipeline blends SrcAlpha / OneMinusSrcAlpha into premultiplied HDR buffer).
    return vec4<f32>(max(lit, vec3<f32>(0.0)), alpha);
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
        return vec4<f32>(srgb_decode(i.c.rgb), i.c.a);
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
        0.0,
        vec3<f32>(0.0),
        PbrFragment(i.pos, i.wp, n, v, vec3<f32>(0.0)),
    );
    return vec4<f32>(shaded.rgb, i.c.a);
}

// Translucent, faded, and shadow faces (linear HDR output for fs_post).
fn shade_trans(i: TOut) -> vec4<f32> {
    var shading_n = i.n;
    if (length(shading_n) < 0.5) {
        return vec4<f32>(srgb_decode(i.c.rgb), i.c.a);
    }
    var view = u.back.xyz;
    if (u.eye.w > 0.5) { view = u.eye.xyz - i.wp; }
    let v = sc_unit(view);
    var n = normalize(shading_n);
    if (dot(n, v) < 0.0) { n = -n; }
    var albedo = srgb_decode(i.c.rgb);
    let ndotv = clamp(dot(n, v), 0.0, 1.0);

    // When Follow-the-Net X-Ray is active (`u.tint.w > 0.5`), slightly deepen
    // the ghosted dark-glass FR4 / board backdrop so glowing copper traces pop.
    let xray_ghost = u.tint.w > 0.5 && i.c.a < 0.20;
    if (xray_ghost) {
        albedo = albedo * vec3<f32>(0.44, 0.48, 0.56);
    }

    if (u.product_lights_meta.x > 0.0) {
        var radiance = vec3<f32>(0.0);
        for (var k = 0u; k < min(u32(u.product_lights_meta.y), 21u); k += 1u) {
            if (u.product_lights[k * 4u].w == 4.0) {
                radiance += albedo * u.product_lights[k * 4u + 1u].xyz / 3.141592653589793;
                continue;
            }
            let sample = product_light_sample(k, i.wp);
            radiance += albedo * sample[1] * (max(dot(n, sample[0]), 0.0) / 3.141592653589793);
        }
        var out_rgb = max(radiance * u.look.x, vec3<f32>(0.0));
        if (xray_ghost) {
            let glass_rim = pow(1.0 - ndotv, 3.0) * 0.055;
            out_rgb = out_rgb * 0.68 + vec3<f32>(0.09, 0.11, 0.15) * glass_rim;
        }
        return vec4<f32>(out_rgb, i.c.a);
    }
    let key = normalize(v * 0.8 + vec3<f32>(-0.3, 0.2, 0.6));
    let diff = max(dot(n, key), 0.0);
    let fill = max(dot(n, v), 0.0);
    let h = normalize(key + v);
    let spec = pow(max(dot(n, h), 0.0), 40.0) * 0.25;
    let k = 0.48 + 0.42 * diff + 0.28 * fill;
    var out_rgb = albedo * k + vec3<f32>(spec);
    if (xray_ghost) {
        let glass_rim = pow(1.0 - ndotv, 3.0) * 0.055;
        out_rgb = out_rgb * 0.65 + vec3<f32>(0.09, 0.11, 0.15) * glass_rim;
    }
    return vec4<f32>(out_rgb, i.c.a);
}

@fragment
fn fs_trans(i: TOut) -> @location(0) vec4<f32> {
    return shade_trans(i);
}

// Highlight & Follow-the-Net HDR self-emissive metallic copper/gold/silver glow.
// When `u.sel.w > 0.5` and alpha indicates a net/selection highlight (`>= 0.5`),
// emits physically grounded metallic radiance + Fresnel rim cleanly above
// `fs_post`'s `1.35` linear HDR bloom threshold.
@fragment
fn fs_hl(i: TOut) -> @location(0) vec4<f32> {
    if (u.sel.w > 0.5 && i.c.a >= 0.5) {
        var view = u.back.xyz;
        if (u.eye.w > 0.5) { view = u.eye.xyz - i.wp; }
        let v = sc_unit(view);
        var n = i.n;
        if (length(n) < 0.5) {
            n = v;
        } else {
            n = normalize(n);
            if (dot(n, v) < 0.0) { n = -n; }
        }
        let ndotv = clamp(dot(n, v), 0.0, 1.0);
        let key = normalize(v * 0.65 + vec3<f32>(-0.25, 0.22, 0.70));
        let h = normalize(key + v);
        let spec_sheen = pow(max(dot(n, h), 0.0), 28.0) * 0.36;
        let fresnel_rim = pow(1.0 - ndotv, 2.6) * 0.44;
        // Selected primary item (higher palette alpha ~0.97) gets a subtle hot-core boost.
        let primary_boost = select(1.0, 1.14, i.c.a > 0.92);
        let core = u.sel.xyz * (0.86 + 0.18 * ndotv) * primary_boost;
        let rim_tint = mix(u.sel.xyz, vec3<f32>(2.45, 2.25, 1.85), 0.28);
        let hdr_glow = core + rim_tint * (fresnel_rim + spec_sheen);
        return vec4<f32>(max(hdr_glow, vec3<f32>(0.0)), i.c.a);
    }
    return shade_trans(i);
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
    let wp_mm = i.wp * mm;
    let fp_world = max(max(fw.x, fw.y), fw.z);

    let r = min(i.record, 340u);
    let m0 = mat_page.m[3u * r];
    let m1 = mat_page.m[3u * r + 1u];
    let m2 = mat_page.m[3u * r + 2u];

    var base = m0.xyz;
    var parameters = vec3<f32>(m0.w, m1.x, m1.y);
    let coat = vec3<f32>(m1.z, m1.w, m2.x);
    let strength = m2.y;
    let pattern = u32(round(m2.z));
    let anisotropy = clamp(m2.w, 0.0, 0.95);
    var n = n_geom;
    var coat_n = n_geom;
    var aniso_t = vec3<f32>(0.0);

    if (pattern == 1u) {
        // Pattern::Weave (FR-4 fiberglass substrate + fibrous horizontal routed edge strata)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 0.173), 4.0),
            frame,
        );
        let weave = eval_tri_weave(uv, true);
        let face = smoothstep(0.55, 0.75, abs(n_object.z));
        // On vertical routed edges, emphasize horizontal fiberglass ply striations
        // and subtly differentiate resin-rich prepreg vs. dense core plies (±8%).
        let ply = 0.5 + 0.5 * sin(p_object.z * 38.0 + weave.value * 4.5);
        let k = mix(0.65, 1.0, face) * strength;
        let swing = k * 0.22;
        let weave_val = mix(mix(weave.value, ply, 0.45), weave.value, face);
        let tint = mix(1.0 - swing, 1.0 + swing, clamp(weave_val, 0.0, 1.0));
        let strata_shift = clamp((strength - 0.72) * 0.28, -0.08, 0.08);
        let strata_tint = mix(
            vec3<f32>(1.0 + strata_shift, 1.0 + strata_shift * 0.45, 1.0 - strata_shift * 0.6),
            vec3<f32>(1.0),
            face,
        );
        base = base * tint * strata_tint;
        n = sc_normal_from_height(n_geom, weave.grad * k, mix(0.009, 0.006, face));
    } else if (pattern == 2u) {
        // Pattern::MaskPeel (orange peel + fine micro-satin + curved copper-height normal relief)
        // Evaluate in world-mm space so solder mask coating is continuous across board & tented vias.
        let uv = sc_tc_triplanar(wp_mm, n_geom, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 1.0), 4.0);
        let cu_grad = sample_copper_relief_grad(wp_mm, n_geom, f.v, fp_world);
        let cu_relief = copper_relief.params.w;
        n = sc_normal_from_height(n_geom, cu_grad, cu_relief * 0.70);
        let peel_n = eval_peel_normal(uv, n_geom, strength);
        coat_n = sc_normal_from_height(peel_n, cu_grad, cu_relief);
    } else if (pattern == 3u) {
        // Pattern::MaskPeelOverWeave (weave show-through + peel + curved copper-height normal relief)
        let uv_weave = sc_tc_triplanar(wp_mm, n_geom, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 0.173), 4.0);
        let weave = eval_tri_weave(uv_weave, false);
        let face = smoothstep(0.65, 0.75, abs(n_geom.z));
        let k = mix(0.25, 1.0, face) * strength;
        let swing = k * 0.2;
        let tint = mix(1.0 - swing, 1.0 + swing, clamp(weave.value, 0.0, 1.0));
        base = base * tint;
        let cu_grad = sample_copper_relief_grad(wp_mm, n_geom, f.v, fp_world);
        let cu_relief = copper_relief.params.w;
        n = sc_normal_from_height(n_geom, cu_grad, cu_relief * 0.70);
        let peel_n = eval_peel_normal(uv_weave, n_geom, 1.0);
        coat_n = sc_normal_from_height(peel_n, cu_grad, cu_relief);
    } else if (pattern == 4u) {
        // Pattern::Silkscreen (fine + coarse legend ink grain albedo & micro-relief)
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
    } else if (pattern == 5u) {
        // Pattern::BrushedMetal (stainless/USB-C shields, RF cans, gold header pins)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 1.0), 4.0),
            frame,
        );
        let brushed = eval_tri_brushed(uv, true);
        let delta = brushed.value - 0.5;
        base = base * (1.0 + delta * 0.12 * strength);
        parameters.y = clamp(parameters.y + delta * 0.12 * strength, 0.16, 0.90);
        n = sc_normal_from_height(n_geom, brushed.grad * strength, 0.00085);
        aniso_t = sc_aniso_tangent(n, frame.to_world[0], 0.0);
        if (dot(aniso_t, aniso_t) < 0.25) {
            aniso_t = sc_aniso_tangent(n, frame.to_world[1], 0.0);
        }
    } else if (pattern == 6u) {
        // Pattern::EdmMicroGrain (matte charcoal IC epoxy mould compound with silica sparkle)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 1.0), 4.0),
            frame,
        );
        let fine = eval_tri_noise(uv, 0.04, 11u, true);
        let med = eval_tri_noise(uv, 0.11, 13u, true);
        let grain = 0.55 * fine.value + 0.45 * med.value;
        base = base * mix(0.92, 1.08, clamp(grain, 0.0, 1.0));
        parameters.y = clamp(parameters.y + (grain - 0.5) * 0.14 * strength, 0.34, 0.72);
        n = sc_normal_from_height(n_geom, (fine.grad * 0.65 + med.grad * 0.35) * strength, 0.00055);
    } else if (pattern == 7u) {
        // Pattern::LaserEtch (micro-recessed matte ablated silica markings on charcoal IC epoxy)
        let uv = sc_tri_to_world(
            sc_tc_triplanar(p_object, n_object, fp_world, vec3<f32>(0.0), vec3<f32>(1.0, 1.0, 1.0), 4.0),
            frame,
        );
        let pit_fine = eval_tri_noise(uv, 0.028, 19u, true);
        let pit_med = eval_tri_noise(uv, 0.075, 23u, true);
        let ablation = 0.60 * pit_fine.value + 0.40 * pit_med.value;
        // Grazing micro-recess shadowing makes laser-ablated marks read as etched into the epoxy.
        let recess_grazing = mix(0.84, 1.0, smoothstep(0.18, 0.68, abs(dot(n_geom, f.v))));
        base = base * mix(0.90, 1.06, clamp(ablation, 0.0, 1.0)) * recess_grazing;
        parameters.y = clamp(parameters.y + (ablation - 0.5) * 0.10 * strength, 0.76, 0.90);
        // Negated gradient models shallow concave laser-ablation micro-pits.
        n = sc_normal_from_height(n_geom, -(pit_fine.grad * 0.65 + pit_med.grad * 0.35) * strength, 0.00075);
    }

    let shaded = pbr_shade_pcb(base, parameters, coat, n, coat_n, anisotropy, aniso_t, f);
    let hm_opacity = pdn_heatmap.z_and_opacity.z;
    if (hm_opacity <= 0.0) {
        return shaded;
    }
    let z_min = pdn_heatmap.z_and_opacity.x;
    let z_max = pdn_heatmap.z_and_opacity.y;
    let span = pdn_heatmap.bounds_mm.zw - pdn_heatmap.bounds_mm.xy;
    if (wp_mm.z >= z_min && wp_mm.z <= z_max && span.x > 1e-6 && span.y > 1e-6) {
        let uv = (wp_mm.xy - pdn_heatmap.bounds_mm.xy) / span;
        if (all(uv >= vec2<f32>(0.0)) && all(uv <= vec2<f32>(1.0))) {
            let sample = textureSampleLevel(pdn_heatmap_tex, pdn_heatmap_smp, uv, 0.0);
            let blend_alpha = clamp(hm_opacity * sample.a, 0.0, 1.0);
            if (blend_alpha > 0.0) {
                let hm_col = srgb_decode(sample.rgb);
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
    return vec4<f32>(srgb_decode(i.c.rgb), i.c.a);
}
