// PLIRON_PARTINLINE_SLOT: partinline's guard of a slice's drop glue, whose
// loop counter sits in the glue's own alloca before sroa (`store 0; br
// header; header: load; icmp eq _, len`). The guard is copied in front of
// each call the inliner kept: `len == 0` skips it. Drops are counted and
// summed, so a guard that skipped a non-empty slice, or ran the loop for an
// empty one, changes the output.
use std::hint::black_box;
use std::mem::MaybeUninit;
use std::ptr;

static mut SUM: u64 = 0;
static mut CNT: u64 = 0;

pub struct D(u64, Vec<u8>);
impl Drop for D {
    #[inline(never)]
    fn drop(&mut self) {
        unsafe {
            SUM = SUM.wrapping_mul(31).wrapping_add(self.0 ^ self.1.len() as u64);
            CNT += 1;
        }
    }
}

pub struct List {
    inner: [MaybeUninit<D>; 16],
    curr: usize,
}

impl List {
    #[inline]
    fn new() -> List {
        List { inner: [const { MaybeUninit::uninit() }; 16], curr: 0 }
    }
    #[inline]
    fn push(&mut self, d: D) {
        if self.curr < 16 {
            self.inner[self.curr] = MaybeUninit::new(d);
            self.curr += 1;
        }
    }
    // A second drop loop over a window, as tokio's `wake_all` guard does.
    #[inline]
    fn drop_from(&mut self, start: usize) {
        let s = start.min(self.curr);
        let slice = ptr::slice_from_raw_parts_mut(unsafe { (self.inner.as_mut_ptr() as *mut D).add(s) }, self.curr - s);
        self.curr = s;
        unsafe { ptr::drop_in_place(slice) };
    }
}

impl Drop for List {
    fn drop(&mut self) {
        let slice = ptr::slice_from_raw_parts_mut(self.inner.as_mut_ptr() as *mut D, self.curr);
        unsafe { ptr::drop_in_place(slice) };
    }
}

#[inline(never)]
pub fn release(n: usize, cut: usize) -> usize {
    let mut l = List::new();
    for i in 0..n {
        l.push(D(i as u64 * 7 + 1, vec![0; i % 3]));
    }
    l.drop_from(cut);
    black_box(&mut l);
    l.curr
}

fn main() {
    let mut t = 0usize;
    for n in 0..20 {
        for cut in [0, 1, 3, 20] {
            t = t.wrapping_mul(17).wrapping_add(release(black_box(n), black_box(cut)));
        }
    }
    unsafe { println!("{t} {} {}", *&raw const SUM, *&raw const CNT) };
}
