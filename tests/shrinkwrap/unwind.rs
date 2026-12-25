// PLIRON_SHRINKWRAP_FRAME=1: the frame record moves to the save block with
// the callee saves. A panic below the save block must still unwind through
// the function (its CFI now starts at the save block) and run the drop of
// a local that lives there; the early return must not touch the frame.
struct G(u64);
impl Drop for G {
    fn drop(&mut self) {
        println!("drop {}", self.0);
    }
}
#[inline(never)]
fn boom(x: u64) -> u64 {
    if x > 5 {
        panic!("boom {x}")
    }
    x
}
#[inline(never)]
pub fn early(x: &[u64], k: u64) -> u64 {
    if x.len() < 2 {
        return 7;
    }
    let g = G(k);
    let mut s = 0;
    for &a in x {
        s += boom(std::hint::black_box(a)) * g.0;
    }
    s
}
fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    let v: Vec<u64> = (0..std::hint::black_box(8u64)).collect();
    println!("{}", early(&v[..1], 2));
    println!("{}", early(&v[..4], 5));
    let r = std::panic::catch_unwind(|| early(&v, 3));
    println!("{}", r.is_err());
}
