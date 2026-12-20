struct WallpaperUniforms {
    viewport: vec4f,
    tint: vec4f,
    audio: vec4f,
    geometry: vec4f,
    mouse: vec4f,
}
@group(0) @binding(0) var<uniform> nivox: WallpaperUniforms;

fn canvas(uv: vec2f) -> vec2f {
    return (uv - 0.5) * nivox.geometry.xy + 0.5;
}

fn hash(p: vec2f) -> f32 {
    return fract(sin(dot(p, vec2f(127.1, 311.7))) * 43758.5453);
}

fn noise(p: vec2f) -> f32 {
    let i = floor(p);
    let v = fract(p);
    let f = v * v * (3.0 - 2.0 * v);
    return mix(mix(hash(i), hash(i + vec2f(1, 0)), f.x),
               mix(hash(i + vec2f(0, 1)), hash(i + vec2f(1, 1)), f.x), f.y);
}

fn stars(p: vec2f, density: f32, t: f32) -> f32 {
    let tile = p * density;
    let chance = hash(floor(tile));
    let center = vec2f(hash(floor(tile) + 2.7), hash(floor(tile) + 9.3)) * 0.6 + 0.2;
    return step(0.90, chance) * exp(-length(fract(tile) - center) * 19.0)
        * (0.6 + 0.4 * sin(chance * 90.0 + t));
}

fn result(p: vec2f, rgb: vec3f) -> vec4f {
    if any(p < vec2f(0.0)) || any(p > vec2f(1.0)) {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    return vec4f(max(rgb * nivox.tint.rgb, vec3f(0)), 1.0);
}
