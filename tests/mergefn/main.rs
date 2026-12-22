// PLIRON_MERGEFN: identical function bodies of one CGU become one body with
// alias symbols (LLVM's MergeFunctions with -mergefunc-use-aliases, what
// stock rustc asks for). Pinned by stock rustc's output.
//
// - `Rect::area` / `Tile::area`: identical bodies, reached directly and
//   through two vtables (address taken): must merge.
// - `call_a` / `call_b`: identical code except for the call target: the
//   relocation differs, so they must stay apart (merging them returns
//   `helper_a`'s value from `call_b`).
// - `guard_a` / `guard_b`: identical bodies with a landing pad (a guard
//   dropped on unwind): merge, and unwinding through either still runs the
//   guard.
// - `exported_a` / `exported_b`: `#[no_mangle]` exports, identical.
// - `fib_a` / `fib_b`: recursive, each calling itself: a self-reference
//   compares equal to the other's, so they merge.
// - `wrap_a` / `wrap_b`: call `leaf_a` / `leaf_b`, which merge; a call to a
//   merged function counts as a call to its target, so the wrappers merge
//   in the next round.
use std::cell::Cell;
use std::hint::black_box;

pub trait Shape {
    fn area(&self) -> u64;
}
pub struct Rect {
    w: u64,
    h: u64,
}
pub struct Tile {
    a: u64,
    b: u64,
}
impl Shape for Rect {
    #[inline(never)]
    fn area(&self) -> u64 {
        self.w.wrapping_mul(self.h).rotate_left(7) ^ 0x5a5a
    }
}
impl Shape for Tile {
    #[inline(never)]
    fn area(&self) -> u64 {
        self.a.wrapping_mul(self.b).rotate_left(7) ^ 0x5a5a
    }
}

#[inline(never)]
fn helper_a(x: u64) -> u64 {
    black_box(x).wrapping_mul(3) + 1
}
#[inline(never)]
fn helper_b(x: u64) -> u64 {
    black_box(x).wrapping_mul(5) + 2
}
#[inline(never)]
fn call_a(x: u64) -> u64 {
    helper_a(black_box(x)) ^ 0x77
}
#[inline(never)]
fn call_b(x: u64) -> u64 {
    helper_b(black_box(x)) ^ 0x77
}

thread_local! {
    static DROPS: Cell<u32> = const { Cell::new(0) };
}
struct Guard(u64);
impl Drop for Guard {
    #[inline(never)]
    fn drop(&mut self) {
        DROPS.with(|d| d.set(d.get() + 1 + (black_box(self.0) as u32 & 0)));
    }
}
#[inline(never)]
fn may_panic(x: u64) -> u64 {
    if black_box(x) == 13 {
        panic!("thirteen");
    }
    x * 2
}
#[inline(never)]
fn guard_a(x: u64) -> u64 {
    let _g = Guard(x);
    may_panic(x) + 1
}
#[inline(never)]
fn guard_b(x: u64) -> u64 {
    let _g = Guard(x);
    may_panic(x) + 1
}

#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn mergefn_exported_a(x: u64) -> u64 {
    black_box(x).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 17
}
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn mergefn_exported_b(x: u64) -> u64 {
    black_box(x).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 17
}

#[inline(never)]
fn fib_a(n: u64) -> u64 {
    if n < 2 { n } else { fib_a(black_box(n - 1)) + fib_a(black_box(n - 2)) }
}
#[inline(never)]
fn fib_b(n: u64) -> u64 {
    if n < 2 { n } else { fib_b(black_box(n - 1)) + fib_b(black_box(n - 2)) }
}

#[inline(never)]
fn leaf_a(x: u64) -> u64 {
    black_box(x).wrapping_mul(0x2545_f491_4f6c_dd1d).rotate_right(9)
}
#[inline(never)]
fn leaf_b(x: u64) -> u64 {
    black_box(x).wrapping_mul(0x2545_f491_4f6c_dd1d).rotate_right(9)
}
#[inline(never)]
fn wrap_a(x: u64) -> u64 {
    leaf_a(black_box(x) ^ 3).wrapping_add(leaf_a(x))
}
#[inline(never)]
fn wrap_b(x: u64) -> u64 {
    leaf_b(black_box(x) ^ 3).wrapping_add(leaf_b(x))
}

fn main() {
    let shapes: Vec<Box<dyn Shape>> = vec![
        Box::new(Rect { w: 3, h: 4 }),
        Box::new(Tile { a: 5, b: 6 }),
        Box::new(Rect { w: 7, h: 8 }),
    ];
    for s in &shapes {
        println!("dyn area {}", s.area());
    }
    println!("direct {} {}", black_box(Rect { w: 9, h: 2 }).area(), black_box(Tile { a: 9, b: 2 }).area());
    let fs: [fn(u64) -> u64; 2] = [call_a, call_b];
    for x in [0u64, 1, 10, 1000] {
        println!("call {} {} {} {}", call_a(x), call_b(x), black_box(fs)[0](x), black_box(fs)[1](x));
    }
    std::panic::set_hook(Box::new(|_| {}));
    for x in [1u64, 13, 20] {
        let a = std::panic::catch_unwind(|| guard_a(black_box(x)));
        let b = std::panic::catch_unwind(|| guard_b(black_box(x)));
        println!("guard {x} {:?} {:?} drops {}", a.ok(), b.ok(), DROPS.with(|d| d.get()));
    }
    println!("exported {} {}", mergefn_exported_a(12345), mergefn_exported_b(678));
    println!("fib {} {}", fib_a(black_box(10)), fib_b(black_box(12)));
    println!("wrap {} {} {}", wrap_a(black_box(77)), wrap_b(black_box(78)), leaf_b(black_box(5)));
}
