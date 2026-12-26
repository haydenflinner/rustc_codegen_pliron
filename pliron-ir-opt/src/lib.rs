//! Optimizations over the pliron LLVM dialect: the passes run before
//! Cranelift lowering and share their state through [`state::State`].
//!
//! rustc-independent: this crate builds on stable Rust. `PLIRON_*`
//! configuration comes from `pliron-cfg` (re-exported at the root).

pub mod config {
    //! `PLIRON_*` configuration snapshot (shared with `pliron-clif-opt`).
    pub use pliron_cfg::*;
}
pub use pliron_cfg::{bisect, bisect_in, env_get, env_is, env_set, pass_enabled};

mod helpers;
pub use helpers::{Syms, address_taken, address_taken_ex, bisect_name, bodied, dump_fact, has_body, opt_body, opt_skip_init};

pub mod callgvn;
pub mod cleanup;
pub mod constload;
pub mod qstats;
pub mod dbg;
pub mod devirt;
pub mod fmtfast;
pub mod domcheck;
pub mod guardelim;
pub mod h2s;
pub mod inline;
pub mod inline_cost;
pub mod instcombine;
pub mod ipoheat;
pub mod irstat;
pub mod irunroll;
pub mod lutcorr;
pub mod memcpyopt;
pub mod nnret;
pub mod facts;
pub mod fastpath;
pub mod nocapture;
pub mod nounwind;
pub mod nowrite;
pub mod partinline;
pub mod pgo;
pub mod phisimp;
pub mod ptrfwd;
pub mod retarg;
pub mod sccp;
pub mod spec;
pub mod sroa;
pub mod state;
pub mod xcguout;
pub mod types;
pub mod xclone;
pub mod willreturn;
pub mod xoridem;
