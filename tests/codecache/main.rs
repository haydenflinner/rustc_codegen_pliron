// Stanza `codecache`, leg `twins`: two instances of `mix` whose CLIF is
// identical (the marker type changes nothing), each with one stack slot
// (`a`, at frame offset 0). MERGEFN makes the second an alias of the first.
// Compiled serially with PLIRON_CODECACHE on an empty cache, the first
// compile stores its entry and the second replays it: the merge must still
// happen, so the object equals the tier-off one. Before the fix the
// replayed frame layout (a `SecondaryMap` whose trailing default entry the
// round trip dropped) printed differently in the merge key, and the twins
// stayed two bodies.
use std::hint::black_box;

trait Tag {}
struct A;
struct B;
impl Tag for A {}
impl Tag for B {}

#[inline(never)]
fn mix<T: Tag>(x: &[u64; 4], k: u64) -> u64 {
    let mut a = [0u64; 4];
    for i in 0..4 {
        a[i] = x[i].wrapping_mul(k).rotate_left(i as u32 * 7) ^ k;
    }
    black_box(&mut a);
    a[0].wrapping_add(a[1]).wrapping_mul(a[2] | 1).wrapping_sub(a[3])
}

fn main() {
    let x = black_box([1u64, 2, 3, 4]);
    let r = mix::<A>(&x, black_box(3)) ^ mix::<B>(&x, black_box(5)).rotate_left(1);
    println!("{r}");
}
