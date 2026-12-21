//! A persistent ordered map: a treap whose priorities are a fixed hash of
//! the key, with `Rc`-shared nodes.
//!
//! Built for `dse`'s per-block demand states. The backward fixpoint keeps
//! one state per block and derives each from its successors' states, and
//! on regex-automata's large bodies a transfer changes about 2 of 33 keys
//! while a merge changes about 6 of 32. With hash maps every step
//! copied or rescanned the whole state. Here a copy is one `Rc` clone, a
//! point update copies one root-to-key path, and `union`, `intersect` and
//! `==` skip subtrees the two operands share.
//!
//! The priority of a key is `splitmix64(code)`, a bijection, so no two
//! keys tie and a key set has exactly one tree shape (heap order on
//! priority, search order on code). Every operation here keeps that shape,
//! so two maps are equal iff their trees are structurally equal, and
//! pointer-equal subtrees are equal without a walk. A map's iteration
//! order is the key order; it never depends on how the map was built.
//!
//! Recursion depth is the tree depth: expected `O(log n)`, the hash being
//! independent of the keys.

use std::rc::Rc;

/// A key with a total order given by `code` (distinct keys, distinct codes).
pub(crate) trait PKey: Copy + Eq {
    fn code(&self) -> u64;
}

/// A value's contribution to the map's running `sum` (e.g. a range
/// list's length), so totals over the map cost nothing to read.
pub(crate) trait Weight {
    fn weight(&self) -> u32;
}

impl Weight for () {
    #[inline]
    fn weight(&self) -> u32 {
        0
    }
}

#[inline]
fn prio(c: u64) -> u64 {
    let mut z = c.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

struct Node<K, V> {
    key: K,
    code: u64,
    pri: u64,
    val: V,
    l: Link<K, V>,
    r: Link<K, V>,
    /// Keys in this subtree.
    n: u32,
    /// Sum of the values' weights in this subtree.
    sum: u32,
}

type Link<K, V> = Option<Rc<Node<K, V>>>;

#[inline]
fn cnt<K, V>(t: &Link<K, V>) -> u32 {
    t.as_ref().map_or(0, |n| n.n)
}

#[inline]
fn wsum<K, V>(t: &Link<K, V>) -> u32 {
    t.as_ref().map_or(0, |n| n.sum)
}

#[inline]
fn same<K, V>(a: &Link<K, V>, b: &Link<K, V>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

fn mk<K: PKey, V: Weight>(key: K, code: u64, pri: u64, val: V, l: Link<K, V>, r: Link<K, V>) -> Rc<Node<K, V>> {
    let n = 1 + cnt(&l) + cnt(&r);
    let sum = val.weight() + wsum(&l) + wsum(&r);
    Rc::new(Node {
        key,
        code,
        pri,
        val,
        l,
        r,
        n,
        sum,
    })
}

/// `n` with children `l`, `r` and value `val` (`None`: keep `n`'s); `n`
/// itself when nothing changed.
fn rebuild<K: PKey, V: Weight + Clone>(
    n: &Rc<Node<K, V>>,
    l: Link<K, V>,
    r: Link<K, V>,
    val: Option<V>,
) -> Rc<Node<K, V>> {
    match val {
        None if same(&l, &n.l) && same(&r, &n.r) => n.clone(),
        None => mk(n.key, n.code, n.pri, n.val.clone(), l, r),
        Some(v) => mk(n.key, n.code, n.pri, v, l, r),
    }
}

/// Keys below `c`, the node at `c` if any, keys above `c`.
fn split<K: PKey, V: Weight + Clone>(t: &Link<K, V>, c: u64) -> (Link<K, V>, Link<K, V>, Link<K, V>) {
    let Some(n) = t else {
        return (None, None, None);
    };
    if c == n.code {
        (n.l.clone(), t.clone(), n.r.clone())
    } else if c < n.code {
        let (ll, m, lr) = split(&n.l, c);
        (ll, m, Some(rebuild(n, lr, n.r.clone(), None)))
    } else {
        let (rl, m, rr) = split(&n.r, c);
        (Some(rebuild(n, n.l.clone(), rl, None)), m, rr)
    }
}

/// Every key of `a` below every key of `b`.
fn join<K: PKey, V: Weight + Clone>(a: Link<K, V>, b: Link<K, V>) -> Link<K, V> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(x), Some(y)) => {
            if x.pri > y.pri {
                let r = join(x.r.clone(), Some(y));
                Some(rebuild(&x, x.l.clone(), r, None))
            } else {
                let l = join(Some(x), y.l.clone());
                Some(rebuild(&y, l, y.r.clone(), None))
            }
        }
    }
}

fn insert<K: PKey, V: Weight + Clone>(t: &Link<K, V>, k: K, c: u64, p: u64, v: V) -> Rc<Node<K, V>> {
    match t {
        Some(n) if n.code == c => rebuild(n, n.l.clone(), n.r.clone(), Some(v)),
        Some(n) if n.pri > p => {
            if c < n.code {
                let l = insert(&n.l, k, c, p, v);
                rebuild(n, Some(l), n.r.clone(), None)
            } else {
                let r = insert(&n.r, k, c, p, v);
                rebuild(n, n.l.clone(), Some(r), None)
            }
        }
        _ => {
            // `k` outranks this subtree's root, so it cannot already be in it.
            let (l, _, r) = split(t, c);
            mk(k, c, p, v, l, r)
        }
    }
}

fn remove<K: PKey, V: Weight + Clone>(t: &Link<K, V>, c: u64) -> Link<K, V> {
    let n = t.as_ref()?;
    if c == n.code {
        join(n.l.clone(), n.r.clone())
    } else if c < n.code {
        let l = remove(&n.l, c);
        Some(rebuild(n, l, n.r.clone(), None))
    } else {
        let r = remove(&n.r, c);
        Some(rebuild(n, n.l.clone(), r, None))
    }
}

fn retain<K: PKey, V: Weight + Clone>(t: &Link<K, V>, f: &mut impl FnMut(&K, &V) -> bool) -> Link<K, V> {
    let n = t.as_ref()?;
    let l = retain(&n.l, f);
    let keep = f(&n.key, &n.val);
    let r = retain(&n.r, f);
    if keep {
        Some(rebuild(n, l, r, None))
    } else {
        join(l, r)
    }
}

/// `a ∪ b`; a key in both takes `merge(a's, b's)` (`None`: keep a's).
/// `merge(v, v)` must be `None`: a subtree both sides share is kept as is.
/// `added` grows by the weight of every key taken from `b` alone and by
/// the weight a merge adds.
fn union<K: PKey, V: Weight + Clone>(
    a: &Link<K, V>,
    b: &Link<K, V>,
    merge: &mut impl FnMut(&V, &V) -> Option<V>,
    added: &mut u64,
) -> Link<K, V> {
    match (a, b) {
        (_, None) => a.clone(),
        (None, Some(y)) => {
            *added += u64::from(y.sum);
            b.clone()
        }
        (Some(x), Some(y)) => {
            if Rc::ptr_eq(x, y) {
                return a.clone();
            }
            if x.pri >= y.pri {
                let (bl, bm, br) = split(b, x.code);
                let l = union(&x.l, &bl, merge, added);
                let r = union(&x.r, &br, merge, added);
                let nv = bm.and_then(|m| merge(&x.val, &m.val));
                if let Some(v) = &nv {
                    *added += u64::from(v.weight() - x.val.weight());
                }
                Some(rebuild(x, l, r, nv))
            } else {
                let (al, am, ar) = split(a, y.code);
                let l = union(&al, &y.l, merge, added);
                let r = union(&ar, &y.r, merge, added);
                match am {
                    Some(m) => {
                        let nv = merge(&m.val, &y.val);
                        if let Some(v) = &nv {
                            *added += u64::from(v.weight() - m.val.weight());
                        }
                        Some(rebuild(&m, l, r, nv))
                    }
                    None => {
                        *added += u64::from(y.val.weight());
                        Some(rebuild(y, l, r, None))
                    }
                }
            }
        }
    }
}

/// What a key in both operands of [`PMap::intersect_with`] keeps.
pub(crate) enum Meet<V> {
    /// The left operand's value, unchanged.
    Same,
    /// A new value.
    New(V),
    /// Nothing: the key goes.
    Empty,
}

/// `a ∩ b`, `f` deciding the value of a key in both; `f(v, v)` must be
/// [`Meet::Same`]: a subtree both sides share is kept as is.
fn inter<K: PKey, V: Weight + Clone>(
    a: &Link<K, V>,
    b: &Link<K, V>,
    f: &mut impl FnMut(&V, &V) -> Meet<V>,
) -> Link<K, V> {
    let (Some(x), Some(y)) = (a, b) else {
        return None;
    };
    if Rc::ptr_eq(x, y) {
        return a.clone();
    }
    // `m` is a's node at the key both have, `bv` b's value there.
    let (l, r, m, bv) = if x.pri >= y.pri {
        let (bl, bm, br) = split(b, x.code);
        let l = inter(&x.l, &bl, f);
        let r = inter(&x.r, &br, f);
        let Some(bm) = bm else {
            return join(l, r);
        };
        (l, r, x.clone(), bm)
    } else {
        let (al, am, ar) = split(a, y.code);
        let l = inter(&al, &y.l, f);
        let r = inter(&ar, &y.r, f);
        let Some(am) = am else {
            return join(l, r);
        };
        (l, r, am, y.clone())
    };
    match f(&m.val, &bv.val) {
        Meet::Same => Some(rebuild(&m, l, r, None)),
        Meet::New(v) => Some(rebuild(&m, l, r, Some(v))),
        Meet::Empty => join(l, r),
    }
}

fn eq<K: PKey, V: PartialEq>(a: &Link<K, V>, b: &Link<K, V>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            Rc::ptr_eq(x, y)
                || (x.code == y.code
                    && x.n == y.n
                    && x.sum == y.sum
                    && x.val == y.val
                    && eq(&x.l, &y.l)
                    && eq(&x.r, &y.r))
        }
        _ => false,
    }
}

pub(crate) struct PMap<K, V> {
    root: Link<K, V>,
}

impl<K, V> Clone for PMap<K, V> {
    #[inline]
    fn clone(&self) -> Self {
        PMap {
            root: self.root.clone(),
        }
    }
}

impl<K, V> Default for PMap<K, V> {
    #[inline]
    fn default() -> Self {
        PMap { root: None }
    }
}

impl<K: PKey, V: PartialEq> PartialEq for PMap<K, V> {
    fn eq(&self, o: &Self) -> bool {
        eq(&self.root, &o.root)
    }
}

impl<K: PKey, V: PartialEq> Eq for PMap<K, V> {}

impl<K: PKey + std::fmt::Debug, V: std::fmt::Debug> std::fmt::Debug for PMap<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: PKey, V: Weight + Clone> PMap<K, V> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    #[inline]
    pub fn len(&self) -> usize {
        cnt(&self.root) as usize
    }

    /// Sum of the values' weights.
    #[inline]
    pub fn sum(&self) -> usize {
        wsum(&self.root) as usize
    }

    pub fn get(&self, k: &K) -> Option<&V> {
        let c = k.code();
        let mut t = &self.root;
        while let Some(n) = t {
            if c == n.code {
                return Some(&n.val);
            }
            t = if c < n.code { &n.l } else { &n.r };
        }
        None
    }

    #[inline]
    pub fn contains_key(&self, k: &K) -> bool {
        self.get(k).is_some()
    }

    pub fn insert(&mut self, k: K, v: V) {
        let c = k.code();
        self.root = Some(insert(&self.root, k, c, prio(c), v));
    }

    pub fn remove(&mut self, k: &K) {
        self.root = remove(&self.root, k.code());
    }

    #[inline]
    pub fn clear(&mut self) {
        self.root = None;
    }

    pub fn retain(&mut self, mut f: impl FnMut(&K, &V) -> bool) {
        self.root = retain(&self.root, &mut f);
    }

    /// `self ∪= o`; see [`union`]. Returns the weight added.
    pub fn union_with(&mut self, o: &Self, mut merge: impl FnMut(&V, &V) -> Option<V>) -> u64 {
        let mut added = 0;
        self.root = union(&self.root, &o.root, &mut merge, &mut added);
        added
    }

    /// Keep the keys `o` also has, with `f(self's, o's)` deciding each value.
    pub fn intersect_with(&mut self, o: &Self, mut f: impl FnMut(&V, &V) -> Meet<V>) {
        self.root = inter(&self.root, &o.root, &mut f);
    }

}

impl<K, V> PMap<K, V> {
    pub fn iter(&self) -> Iter<'_, K, V> {
        let mut it = Iter {
            stack: smallvec::SmallVec::new(),
        };
        it.push_left(&self.root);
        it
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }
}


/// In-order (key-order) iteration.
pub(crate) struct Iter<'a, K, V> {
    stack: smallvec::SmallVec<[&'a Node<K, V>; 24]>,
}

impl<'a, K, V> Iter<'a, K, V> {
    #[inline]
    fn push_left(&mut self, mut t: &'a Link<K, V>) {
        while let Some(n) = t {
            self.stack.push(n);
            t = &n.l;
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        let n = self.stack.pop()?;
        self.push_left(&n.r);
        Some((&n.key, &n.val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct K(u64);
    impl PKey for K {
        fn code(&self) -> u64 {
            self.0
        }
    }
    impl Weight for u32 {
        fn weight(&self) -> u32 {
            *self
        }
    }

    fn check(m: &PMap<K, u32>, r: &BTreeMap<u64, u32>) {
        let got: Vec<(u64, u32)> = m.iter().map(|(k, v)| (k.0, *v)).collect();
        let want: Vec<(u64, u32)> = r.iter().map(|(k, v)| (*k, *v)).collect();
        assert_eq!(got, want);
        assert_eq!(m.len(), r.len());
        assert_eq!(m.sum(), r.values().map(|v| *v as usize).sum::<usize>());
        fn heap(t: &Link<K, u32>, lo: u64, hi: u64, p: u64) {
            if let Some(n) = t {
                assert!(lo <= n.code && n.code < hi && n.pri <= p);
                heap(&n.l, lo, n.code, n.pri);
                heap(&n.r, n.code + 1, hi, n.pri);
            }
        }
        heap(&m.root, 0, u64::MAX, u64::MAX);
    }

    /// Random operations against a `BTreeMap`; maps with equal contents
    /// built by different histories compare equal.
    #[test]
    fn matches_btreemap_and_is_canonical() {
        let mut s = 0x1234_5678u64;
        let mut rnd = |n: u64| {
            s = prio(s);
            s % n
        };
        for _ in 0..200 {
            let (mut a, mut ra) = (PMap::<K, u32>::default(), BTreeMap::new());
            let (mut b, mut rb) = (PMap::<K, u32>::default(), BTreeMap::new());
            for _ in 0..rnd(60) {
                let (k, v) = (rnd(40), 1 + rnd(5) as u32);
                a.insert(K(k), v);
                ra.insert(k, v);
                if rnd(3) == 0 {
                    b = a.clone();
                    rb = ra.clone();
                }
                let (k, v) = (rnd(40), 1 + rnd(5) as u32);
                b.insert(K(k), v);
                rb.insert(k, v);
                if rnd(4) == 0 {
                    let k = rnd(40);
                    a.remove(&K(k));
                    ra.remove(&k);
                }
            }
            check(&a, &ra);
            check(&b, &rb);
            // union: max of the two values where both have the key.
            let mut u = a.clone();
            let added = u.union_with(&b, |x, y| (y > x).then_some(*y));
            let mut ru = ra.clone();
            let mut radded = 0u64;
            for (k, v) in &rb {
                match ru.get(k).copied() {
                    None => {
                        radded += u64::from(*v);
                        ru.insert(*k, *v);
                    }
                    Some(x) if *v > x => {
                        radded += u64::from(*v - x);
                        ru.insert(*k, *v);
                    }
                    _ => {}
                }
            }
            check(&u, &ru);
            assert_eq!(added, radded);
            // intersect: min, dropping a 1 that only one side has (a key
            // with equal values must stay: `f(v, v)` is `Same`).
            let mut i = a.clone();
            i.intersect_with(&b, |x, y| match (*x).min(*y) {
                _ if x == y => Meet::Same,
                1 => Meet::Empty,
                m if m == *x => Meet::Same,
                m => Meet::New(m),
            });
            let ri: BTreeMap<u64, u32> = ra
                .iter()
                .filter_map(|(k, x)| rb.get(k).map(|y| (*k, *x, *y)))
                .filter(|&(_, x, y)| x == y || x.min(y) != 1)
                .map(|(k, x, y)| (k, x.min(y)))
                .collect();
            check(&i, &ri);
            let mut t = a.clone();
            t.retain(|k, _| k.0 % 3 != 0);
            let mut rt = ra.clone();
            rt.retain(|k, _| k % 3 != 0);
            check(&t, &rt);
            // Rebuild `t`'s contents in reverse key order: same tree.
            let mut z = PMap::<K, u32>::default();
            for (k, v) in rt.iter().rev() {
                z.insert(K(*k), *v);
            }
            assert!(z == t);
            assert_eq!(a == b, ra == rb);
        }
    }
}
