// A concrete `#[inline]` trait method in a dependency. Several module
// roots take its address through black_box so the dependency itself elects
// one canonical hidden-external definition across its CGUs.
pub struct Tri;

pub struct WithLife<'a>(pub &'a u64);

impl<'a> WithLife<'a> {
    // Non-generic method on a lifetime-parameterized struct: `inst.args` is
    // non-empty (`[ReErased]`), matching `bevy_ecs::BundleInserter<'w>::after_insert`.
    #[inline(always)]
    pub fn biglife(&self, mut x: u64) -> u64 {
        x ^= *self.0;
        x = x.rotate_left(1) ^ (x.wrapping_mul(0x9e37) + 0);
        x = x.rotate_left(2) ^ (x.wrapping_mul(0x9e37) + 1);
        x = x.rotate_left(3) ^ (x.wrapping_mul(0x9e37) + 2);
        x = x.rotate_left(4) ^ (x.wrapping_mul(0x9e37) + 3);
        x = x.rotate_left(5) ^ (x.wrapping_mul(0x9e37) + 4);
        x = x.rotate_left(6) ^ (x.wrapping_mul(0x9e37) + 5);
        x
    }
}

#[inline]
pub fn biggen<T>(_: &T, mut x: u64) -> u64 {
    x = x.rotate_left(1) ^ (x.wrapping_mul(0x9e37) + 10);
    x = x.rotate_left(2) ^ (x.wrapping_mul(0x9e37) + 11);
    x = x.rotate_left(3) ^ (x.wrapping_mul(0x9e37) + 12);
    x = x.rotate_left(4) ^ (x.wrapping_mul(0x9e37) + 13);
    x = x.rotate_left(5) ^ (x.wrapping_mul(0x9e37) + 14);
    x = x.rotate_left(6) ^ (x.wrapping_mul(0x9e37) + 15);
    x
}

pub trait Q {
    fn bigcopy(&self, x: u64) -> u64;
}

impl Q for Tri {
    #[inline]
    fn bigcopy(&self, mut x: u64) -> u64 {
        x = x.rotate_left(1) ^ (x.wrapping_mul(0x9e37) + 0);
        x = x.rotate_left(2) ^ (x.wrapping_mul(0x9e37) + 1);
        x = x.rotate_left(3) ^ (x.wrapping_mul(0x9e37) + 2);
        x = x.rotate_left(4) ^ (x.wrapping_mul(0x9e37) + 3);
        x = x.rotate_left(5) ^ (x.wrapping_mul(0x9e37) + 4);
        x = x.rotate_left(6) ^ (x.wrapping_mul(0x9e37) + 5);
        x
    }
}

macro_rules! keep {
    ($m:ident) => {
        pub mod $m {
            #[inline(never)]
            fn call_life<'a>(
                f: fn(&crate::WithLife<'a>, u64) -> u64,
                w: &crate::WithLife<'a>,
                x: u64,
            ) -> u64 {
                std::hint::black_box(f)(w, x)
            }
            #[inline(never)]
            pub fn keep(x: u64) -> u64 {
                let v = x.wrapping_add(1);
                let w = crate::WithLife(&v);
                let f = std::hint::black_box(crate::Q::bigcopy as fn(&crate::Tri, u64) -> u64);
                let h = std::hint::black_box(crate::biggen::<crate::Tri> as fn(&crate::Tri, u64) -> u64);
                f(&crate::Tri, x) ^ call_life(crate::WithLife::biglife, &w, x) ^ h(&crate::Tri, x)
            }
        }
    };
}

keep!(keep_a);
keep!(keep_b);
keep!(keep_c);
keep!(keep_d);
