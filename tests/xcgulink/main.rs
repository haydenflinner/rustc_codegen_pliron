// Direct calls in several downstream CGUs each get rustc's CGU-private
// inlined copy of the dependency method. Those copies must stay local:
// promoting one to the dependency's hidden-external symbol collides with
// the dependency archive's canonical definition at static-link time.
macro_rules! use_mod {
    ($m:ident, $k:expr) => {
        pub mod $m {
            #[inline(never)]
            pub fn go(x: u64) -> u64 {
                dep::Q::bigcopy(&dep::Tri, x ^ $k)
            }
        }
    };
}

use_mod!(use_a, 0);
use_mod!(use_b, 1);
use_mod!(use_c, 2);
use_mod!(use_d, 3);
use_mod!(use_e, 4);
use_mod!(use_f, 5);
use_mod!(use_g, 6);
use_mod!(use_h, 7);

fn main() {
    let x = use_a::go(1)
        ^ use_b::go(2)
        ^ use_c::go(3)
        ^ use_d::go(4)
        ^ use_e::go(5)
        ^ use_f::go(6)
        ^ use_g::go(7)
        ^ use_h::go(8);
    std::hint::black_box(x);
}
