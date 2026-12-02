use std::hint::black_box;

#[derive(Clone, Copy)]
pub struct Leaf {
    pub cost: f32,
    pub x: f32,
    pub y: f32,
    pub z: u64,
    pub tag: u64,
    pub pad: [u64; 3],
}

#[inline(never)]
fn leaf_cost(id: u32, best: f32) -> Leaf {
    let f = id as f32 + best * 0.001;
    if id == 14 {
        Leaf { cost: f * 0.1, x: f + 9.0, y: f + 10.0, z: 1400, tag: 14, pad: [14, 140, 141] }
    } else {
        Leaf { cost: f + 3.0, x: f + 19.0, y: f + 21.0, z: 200, tag: id as u64, pad: [2, 20, 21] }
    }
}

fn main() {
    let ids = [14u32, 2, 2, 2];
    let mut best_val = Leaf { cost: 0.0, x: 0.0, y: 0.0, z: 0, tag: 0, pad: [0; 3] };
    let mut best_cost = black_box(10.0f32);
    let mut best_id = u32::MAX;
    for i in 0..black_box(ids.len()) {
        let id = ids[i];
        let primitive_val = leaf_cost(black_box(id), best_cost);
        let primitive_score = primitive_val.cost;
        if primitive_score < best_cost {
            best_val = primitive_val;
            best_cost = primitive_score;
            best_id = id;
        } else {
            // A partial write on the copy-bypassing route. Correctly, only
            // x changes; every other byte remains from the accepted leaf.
            unsafe {
                let bp = &mut best_val as *mut Leaf;
                std::ptr::write(std::ptr::addr_of_mut!((*bp).x), black_box(99.0f32));
            }
        }
    }
    // Raw-pointer field reads copy the scalars out without storing a
    // reference to best_val into the formatting machinery (which would
    // publish its address and make every opaque call a legitimate
    // may-read in memcpyopt's scan, hiding the shape being tested).
    let (out_cost, out_x, out_y, out_z, out_tag, out_pad0, out_pad1, out_pad2) = unsafe {
        let bp = &best_val as *const Leaf;
        (
            std::ptr::read(std::ptr::addr_of!((*bp).cost)),
            std::ptr::read(std::ptr::addr_of!((*bp).x)),
            std::ptr::read(std::ptr::addr_of!((*bp).y)),
            std::ptr::read(std::ptr::addr_of!((*bp).z)),
            std::ptr::read(std::ptr::addr_of!((*bp).tag)),
            std::ptr::read(std::ptr::addr_of!((*bp).pad[0])),
            std::ptr::read(std::ptr::addr_of!((*bp).pad[1])),
            std::ptr::read(std::ptr::addr_of!((*bp).pad[2])),
        )
    };
    println!(
        "id={} cost={} x={} y={} z={} tag={} pad=({},{},{})",
        best_id, out_cost, out_x, out_y, out_z, out_tag, out_pad0, out_pad1, out_pad2
    );
}
