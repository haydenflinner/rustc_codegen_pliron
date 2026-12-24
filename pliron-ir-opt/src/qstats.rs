//! `PLIRON_INLINE_QSTATS=1` (observability): how many of the inliner's
//! cost-model computations repeat one made earlier in the same CGU, for
//! the same callee body and the same inputs. Each `inline::run` memoizes
//! its own queries; this measures what a memo that outlives one run could
//! still save. A body is identified by a fingerprint of its blocks, ops
//! and operands (ordinal identities), taken when the query is computed.
//! Reports one `qstats` line per run on `pliron::stats`.

use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};

use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::operation::Operation;
use rustc_hash::{FxHashMap, FxHasher};

/// Query kinds.
pub const INFO: usize = 0;
pub const TAGS: usize = 1;
pub const SETUP: usize = 2;
pub const COST: usize = 3;
const KINDS: [&str; 4] = ["info", "tags", "setup", "cost"];

#[derive(Default)]
struct Q {
    cgu: String,
    label: &'static str,
    /// (kind, function op ordinal, input key) -> body fingerprint.
    seen: FxHashMap<(usize, usize, u64), u64>,
    /// Per kind: computations, ops walked, repeats, ops walked by repeats.
    run: [[u64; 4]; 4],
}

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static Q: RefCell<Q> = RefCell::new(Q::default());
}

#[inline]
pub fn on() -> bool {
    ON.with(|c| c.get())
}

/// Reports the run when dropped.
pub struct Run;

impl Drop for Run {
    fn drop(&mut self) {
        end();
    }
}

/// Start of an `inline::run`: reads the knob (once per run).
pub fn begin(cgu: &str, label: &'static str) -> Run {
    let on = crate::env_is("PLIRON_INLINE_QSTATS", "1");
    ON.with(|c| c.set(on));
    if !on {
        return Run;
    }
    Q.with(|q| {
        let mut q = q.borrow_mut();
        if q.cgu != cgu {
            q.seen.clear();
            q.cgu = cgu.to_string();
        }
        q.label = label;
        q.run = [[0; 4]; 4];
    });
    Run
}

/// End of an `inline::run`: one report line.
fn end() {
    if !on() {
        return;
    }
    Q.with(|q| {
        let q = q.borrow();
        let mut s = String::new();
        for (k, r) in q.run.iter().enumerate() {
            s.push_str(&format!(" {}={}/{}/{}/{}", KINDS[k], r[0], r[1], r[2], r[3]));
        }
        tracing::info!(target: "pliron::stats", "qstats {} {}:{s}", q.cgu, q.label);
    });
    ON.with(|c| c.set(false));
}

fn fingerprint(ctx: &Context, f: Ptr<Operation>) -> (u64, u64) {
    let mut h = FxHasher::default();
    let mut n = 0u64;
    for b in crate::inline::blocks_iter(ctx, f) {
        b.ord().hash(&mut h);
        for a in b.deref(ctx).arguments(ctx) {
            a.uid().hash(&mut h);
        }
        for op in b.deref(ctx).iter(ctx) {
            n += 1;
            op.ord().hash(&mut h);
            let o = op.deref(ctx);
            for i in 0..o.get_num_operands() {
                o.get_operand(ctx, i).uid().hash(&mut h);
            }
            for i in 0..o.get_num_successors() {
                o.get_successor(ctx, i).ord().hash(&mut h);
            }
            o.get_num_results().hash(&mut h);
        }
    }
    (h.finish(), n)
}

/// A computation of `kind` for function `f` with inputs hashed to `key`.
pub fn note(ctx: &Context, kind: usize, f: Ptr<Operation>, key: u64) {
    let (fp, n) = fingerprint(ctx, f);
    Q.with(|q| {
        let mut q = q.borrow_mut();
        let rep = q.seen.insert((kind, f.ord(), key), fp) == Some(fp);
        let r = &mut q.run[kind];
        r[0] += 1;
        r[1] += n;
        if rep {
            r[2] += 1;
            r[3] += n;
        }
    });
}

/// Hash of any input key.
pub fn key<T: Hash>(t: &T) -> u64 {
    let mut h = FxHasher::default();
    t.hash(&mut h);
    h.finish()
}
