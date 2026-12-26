pub mod p1 {
    #[inline]
    pub fn dep_shared(mut x: u64, k: u64) -> u64 {
        let mut i = 0u64;
        while i < 12 {
            x = x.rotate_left(((i + k) & 63) as u32).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            if x & 7 == 0 {
                x ^= x >> 13;
            } else if x & 7 == 3 {
                x = x.wrapping_add(k.wrapping_mul(17));
            } else {
                x = x.wrapping_sub(i ^ 0x55aa);
            }
            i += 1;
        }
        x
    }
    #[inline(never)]
    pub fn run1(n: usize) -> u64 {
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            v.push(dep_shared(i as u64 + 11, 1));
        }
        v.into_iter().fold(0u64, u64::wrapping_add)
    }
}

pub mod p2 {
    #[inline(never)]
    pub fn run2(n: usize) -> u64 {
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            v.push(crate::p1::dep_shared(i as u64 + 23, 2));
        }
        v.into_iter().fold(0u64, u64::wrapping_add)
    }
}

pub mod p3 {
    #[inline(never)]
    pub fn run3(n: usize) -> u64 {
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            v.push(crate::p1::dep_shared(i as u64 + 37, 3));
        }
        v.into_iter().fold(0u64, u64::wrapping_add)
    }
}

#[inline(never)]
pub fn dep_total(n: usize) -> u64 {
    p1::run1(n) ^ p2::run2(n) ^ p3::run3(n)
}
