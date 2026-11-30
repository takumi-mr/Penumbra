struct ViewportUniform {
    size: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> viewport: ViewportUniform;

struct QuadInstanceInput {
    @location(0) ndc_bounds: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) layer_tag: u32,
    @location(3) flags: u32,
    @location(4) border_width_px: f32,
    @location(5) corner_radius_px: f32,
};

struct VertexOutput {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) local_px: vec2<f32>,
    @location(2) rect_size_px: vec2<f32>,
    @location(3) @interpolate(flat) layer_tag: u32,
    @location(4) @interpolate(flat) flags: u32,
    @location(5) @interpolate(flat) border_width_px: f32,
    @location(6) @interpolate(flat) corner_radius_px: f32,
};

@vertex
fn vs_main(
    @builtin(vertex_index) vid: u32,
    inst: QuadInstanceInput,
) -> VertexOutput {
    var uv = vec2<f32>(0.0, 0.0);
    switch vid {
        case 0u: { uv = vec2<f32>(0.0, 0.0); }
        case 1u: { uv = vec2<f32>(1.0, 0.0); }
        case 2u: { uv = vec2<f32>(0.0, 1.0); }
        case 3u: { uv = vec2<f32>(1.0, 0.0); }
        case 4u: { uv = vec2<f32>(1.0, 1.0); }
        default: { uv = vec2<f32>(0.0, 1.0); }
    }

    let left = inst.ndc_bounds.x;
    let top = inst.ndc_bounds.y;
    let right = inst.ndc_bounds.z;
    let bottom = inst.ndc_bounds.w;

    let x = mix(left, right, uv.x);
    let y = mix(top, bottom, uv.y);

    let width_px = abs(right - left) * 0.5 * viewport.size.x;
    let height_px = abs(top - bottom) * 0.5 * viewport.size.y;
    let rect_size_px = vec2<f32>(width_px, height_px);

    var out: VertexOutput;
    out.clip_pos = vec4<f32>(x, y, 0.0, 1.0);
    out.color = inst.color;
    out.local_px = uv * rect_size_px;
    out.rect_size_px = rect_size_px;
    out.layer_tag = inst.layer_tag;
    out.flags = inst.flags;
    out.border_width_px = inst.border_width_px;
    out.corner_radius_px = inst.corner_radius_px;
    return out;
}

fn rounded_box_sdf(center_rel: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let q = abs(center_rel) - half_size + vec2<f32>(radius, radius);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - radius;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    var col = in.color;
    let half_size = in.rect_size_px * 0.5;
    let center_rel = in.local_px - half_size;
    let max_radius = min(half_size.x, half_size.y);
    let radius = min(in.corner_radius_px, max_radius);

    let dist = rounded_box_sdf(center_rel, half_size, radius);
    if (radius > 0.5 && dist > 0.0) {
        discard;
    }

    if (in.border_width_px > 0.0 && dist > -in.border_width_px) {
        col = vec4<f32>(
            min(col.r + 0.22, 1.0),
            min(col.g + 0.22, 1.0),
            min(col.b + 0.22, 1.0),
            min(col.a + 0.15, 1.0),
        );
    }

    // Layer 1 (QUAD_FLAG_HATCH_PATTERN = 2): AI プレビュー差分の斜めハッチング模様
    if ((in.flags & 2u) != 0u) {
        let diag = (in.clip_pos.x + in.clip_pos.y) % 12.0;
        if (diag >= 0.0 && diag < 3.0) {
            col = vec4<f32>(
                min(col.r + 0.15, 1.0),
                min(col.g + 0.28, 1.0),
                min(col.b + 0.12, 1.0),
                min(col.a + 0.28, 0.95),
            );
        }
    }

    // Layer 2 (QUAD_FLAG_SECURE_FRAME = 4): カーネル保護外周警告フレーム
    if ((in.flags & 4u) != 0u) {
        let stripe = (in.clip_pos.x + in.clip_pos.y) % 16.0;
        if (stripe >= 0.0 && stripe < 4.0) {
            col = vec4<f32>(
                min(col.r + 0.05, 1.0),
                max(col.g - 0.08, 0.0),
                max(col.b - 0.05, 0.0),
                col.a,
            );
        }
    }

    return col;
}
