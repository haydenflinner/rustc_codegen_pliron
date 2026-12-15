// `PLIRON_CLOSURE_HINT`: a closure has no inline attribute, but rustc must
// be able to inline it, and rustc_codegen_llvm marks such items
// `inlinehint`. The blend stages below are written the way tiny-skia 0.11
// writes its low-precision pipeline: sixteen `u16` lanes in an array, the
// operators lane by lane (`inline(always)`), and one closure per stage that
// the stage calls once per colour channel. The closure is several hundred IR ops (far over
// the limit for a function without a hint) and about a hundred instructions
// once vectorized. With the hint every call in a stage is inlined (no
// `inline` remark for the closure); without it calls stay.
// Output must match stock rustc.
use std::hint::black_box;

#[allow(non_camel_case_types)]
#[derive(Clone, Copy)]
struct u16x16([u16; 16]);

macro_rules! lanes {
    ($a:expr, $op:ident, $b:expr) => {
        u16x16([
            $a.0[0].$op($b.0[0]),
            $a.0[1].$op($b.0[1]),
            $a.0[2].$op($b.0[2]),
            $a.0[3].$op($b.0[3]),
            $a.0[4].$op($b.0[4]),
            $a.0[5].$op($b.0[5]),
            $a.0[6].$op($b.0[6]),
            $a.0[7].$op($b.0[7]),
            $a.0[8].$op($b.0[8]),
            $a.0[9].$op($b.0[9]),
            $a.0[10].$op($b.0[10]),
            $a.0[11].$op($b.0[11]),
            $a.0[12].$op($b.0[12]),
            $a.0[13].$op($b.0[13]),
            $a.0[14].$op($b.0[14]),
            $a.0[15].$op($b.0[15]),
        ])
    };
}

impl u16x16 {
    #[inline(always)]
    fn splat(n: u16) -> Self {
        u16x16([n; 16])
    }
}

impl core::ops::Add for u16x16 {
    type Output = Self;
    #[inline(always)]
    fn add(self, o: Self) -> Self {
        lanes!(self, wrapping_add, o)
    }
}

impl core::ops::Sub for u16x16 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, o: Self) -> Self {
        lanes!(self, wrapping_sub, o)
    }
}

impl core::ops::Mul for u16x16 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, o: Self) -> Self {
        lanes!(self, wrapping_mul, o)
    }
}

impl core::ops::Shr for u16x16 {
    type Output = Self;
    #[inline(always)]
    fn shr(self, o: Self) -> Self {
        lanes!(self, shr, o)
    }
}

#[inline(always)]
fn div255(v: u16x16) -> u16x16 {
    (v + u16x16::splat(255)) >> u16x16::splat(8)
}

#[inline(always)]
fn inv(v: u16x16) -> u16x16 {
    u16x16::splat(255) - v
}

struct Pipeline {
    r: u16x16,
    g: u16x16,
    b: u16x16,
    a: u16x16,
    dr: u16x16,
    dg: u16x16,
    db: u16x16,
    da: u16x16,
}

macro_rules! blend_fn {
    ($name:ident, $f:expr) => {
        #[inline(never)]
        fn $name(p: &mut Pipeline) {
            p.r = $f(p.r, p.dr, p.a, p.da);
            p.g = $f(p.g, p.dg, p.a, p.da);
            p.b = $f(p.b, p.db, p.a, p.da);
            p.a = $f(p.a, p.da, p.a, p.da);
        }
    };
}

blend_fn!(source_over, |s: u16x16, d: u16x16, sa: u16x16, _da: u16x16| s + div255(d * inv(sa)));
blend_fn!(destination_over, |s: u16x16, d: u16x16, _sa: u16x16, da: u16x16| d + div255(s * inv(da)));
blend_fn!(modulate, |s: u16x16, d: u16x16, _sa: u16x16, _da: u16x16| div255(s * d));
blend_fn!(screen, |s: u16x16, d: u16x16, _sa: u16x16, _da: u16x16| s + d - div255(s * d));

fn ramp(seed: u16) -> u16x16 {
    let mut v = [0u16; 16];
    for (i, x) in v.iter_mut().enumerate() {
        *x = (seed.wrapping_mul(31).wrapping_add(i as u16 * 13)) % 256;
    }
    u16x16(v)
}

fn sum(v: u16x16) -> u64 {
    v.0.iter().map(|&x| x as u64).sum()
}

fn main() {
    let stages: [(&str, fn(&mut Pipeline)); 4] = [
        ("source_over", source_over),
        ("destination_over", destination_over),
        ("modulate", modulate),
        ("screen", screen),
    ];
    for (k, (name, stage)) in stages.iter().enumerate() {
        let k = k as u16;
        let mut p = black_box(Pipeline {
            r: ramp(1 + k),
            g: ramp(7 + k),
            b: ramp(23 + k),
            a: ramp(101 + k),
            dr: ramp(3 + k),
            dg: ramp(11 + k),
            db: ramp(57 + k),
            da: ramp(201 + k),
        });
        stage(&mut p);
        println!("{name}: {} {} {} {}", sum(p.r), sum(p.g), sum(p.b), sum(p.a));
    }
}
