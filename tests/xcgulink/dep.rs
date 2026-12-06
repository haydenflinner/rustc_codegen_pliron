// A concrete `#[inline]` trait method in a dependency. Several module
// roots take its address through black_box so the dependency itself elects
// one canonical hidden-external definition across its CGUs.
pub struct Tri;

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
            pub fn keep(x: u64) -> u64 {
                let f = std::hint::black_box(crate::Q::bigcopy as fn(&crate::Tri, u64) -> u64);
                f(&crate::Tri, x)
            }
        }
    };
}

keep!(keep_a);
keep!(keep_b);
keep!(keep_c);
keep!(keep_d);
