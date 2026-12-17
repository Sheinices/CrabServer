// Same 33^3 table and integer tetrahedral interpolation as tone::Table.
// One invocation owns one RGB10A2_LE pixel. Preserve both alpha bits.
@group(0) @binding(0) var<storage, read> lut: array<u32>;
@group(0) @binding(1) var<storage, read_write> frame: array<u32>;

fn unpack(pixel: u32) -> vec3<u32> {
    return vec3<u32>(pixel, pixel >> 10u, pixel >> 20u) & vec3<u32>(1023u);
}

@compute @workgroup_size(256)
fn map_pixel(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= arrayLength(&frame)) {
        return;
    }
    let pixel = frame[id.x];
    let color = unpack(pixel);
    let cell = color / vec3<u32>(32u);
    let base = cell.x + 33u * cell.y + 1089u * cell.z;

    var high = vec2<u32>(color.x % 32u, 1u);
    var mid = vec2<u32>(color.y % 32u, 33u);
    var low = vec2<u32>(color.z % 32u, 1089u);
    if (high.x < mid.x) {
        let temp = high;
        high = mid;
        mid = temp;
    }
    if (mid.x < low.x) {
        let temp = mid;
        mid = low;
        low = temp;
    }
    if (high.x < mid.x) {
        let temp = high;
        high = mid;
        mid = temp;
    }

    let sum = unpack(lut[base]) * (32u - high.x)
        + unpack(lut[base + high.y]) * (high.x - mid.x)
        + unpack(lut[base + high.y + mid.y]) * (mid.x - low.x)
        + unpack(lut[base + 1123u]) * low.x;
    let rgb = (sum + vec3<u32>(16u)) / vec3<u32>(32u);
    frame[id.x] = (pixel & 0xc0000000u) | rgb.x | (rgb.y << 10u) | (rgb.z << 20u);
}
