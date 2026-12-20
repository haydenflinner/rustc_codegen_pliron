//! PLIRON: dense columnar side tables — `Vec`-indexed maps/sets keyed by
//! an entity's dense ordinal ([Ptr] arena slot index or [Value] uid),
//! replacing `FxHashMap<K, V>` where probes dominate writes.
//!
//! Slots hold the key beside the value, so `iter`/`keys`/`values` recover
//! entries and a slot reused by a different entity (stale key) compares
//! unequal instead of colliding — the same dangling-key semantics a hash
//! map has when entities are deleted but their facts stay.

use crate::basic_block::BasicBlock;
use crate::context::Ptr;
use crate::operation::Operation;
use crate::value::Value;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

/// PLIRON: opt-in (`PLIRON_COLMAP_HASH=1`) compact open-addressed index for
/// [ColMap]/[ColSet], replacing the full-ordinal-span `Vec<u32>` that wastes
/// ~1-3 MiB per sparse table in `State`. Latched per map on construction.
static COMPACT: AtomicBool = AtomicBool::new(false);

/// PLIRON: enable or disable compact open-addressed backing for newly created
/// [ColMap]s and [ColSet]s.
pub fn set_compact(on: bool) {
    COMPACT.store(on, Ordering::Relaxed);
}

/// PLIRON: whether newly created [ColMap]s/[ColSet]s use compact hash indexing.
#[inline]
pub fn compact() -> bool {
    COMPACT.load(Ordering::Relaxed)
}

#[inline]
fn hash_ord(o: usize, mask: usize) -> usize {
    ((o as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask
}

/// Key into a [ColMap]/[ColSet] — a dense per-[Context](crate::context::Context)
/// ordinal. `Ptr` uses its arena slot index (version excluded — stored
/// keys carry it, so stale slots compare unequal); `Value` uses its
/// monotonic uid.
pub trait ColKey: Copy + Eq {
    /// The dense ordinal this key maps to.
    fn ord(&self) -> usize;
}
impl ColKey for Value {
    #[inline]
    fn ord(&self) -> usize {
        self.uid() as usize
    }
}
impl ColKey for Ptr<Operation> {
    #[inline]
    fn ord(&self) -> usize {
        self.ord()
    }
}
impl ColKey for Ptr<BasicBlock> {
    #[inline]
    fn ord(&self) -> usize {
        self.ord()
    }
}

/// Dense column replacing `FxHashMap<K, V>` where probes dominate:
/// lookup is a bounds check + an index load + key compare, no hashing.
///
/// Sparse-set layout: `idx` spans the whole ordinal space at 4 bytes per
/// entity, `ents` holds only the live entries. Inline `Option<(K, V)>`
/// slots cost `size_of::<(K, V)>()` per *entity in the Context* — a
/// `CallInfo` column reserved ~150 B for every op although few are calls,
/// and every growth step memmoved the lot (inlining mints fresh ordinals
/// constantly).
#[derive(Clone, Debug)]
pub struct ColMap<K: ColKey, V> {
    /// Dense ordinal table (`!hash`): ordinal → 1 + position in `ents`; 0 = empty.
    idx: Vec<u32>,
    /// Open-addressed hash table (`hash`): power-of-2 slots packing
    /// `((ord as u32 as u64) << 32) | (1 + pos as u64)`; `0` = empty.
    /// Keeping `ord` inline avoids chasing into `ents` (e.g. ~200 B `CallInfo`)
    /// on negative probes and collisions.
    hslots: Vec<u64>,
    ents: Vec<(K, V)>,
    hash: bool,
}

impl<K: ColKey, V> Default for ColMap<K, V> {
    fn default() -> Self {
        Self {
            idx: Vec::new(),
            hslots: Vec::new(),
            ents: Vec::new(),
            hash: compact(),
        }
    }
}

enum OrderedIter<'a, K: ColKey, V> {
    Dense {
        idx: core::slice::Iter<'a, u32>,
        ents: &'a [(K, V)],
    },
    Sorted(alloc::vec::IntoIter<&'a (K, V)>),
}

impl<'a, K: ColKey, V> Iterator for OrderedIter<'a, K, V> {
    type Item = &'a (K, V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            OrderedIter::Dense { idx, ents } => loop {
                let &i = idx.next()?;
                if i != 0 {
                    return Some(&ents[i as usize - 1]);
                }
            },
            OrderedIter::Sorted(it) => it.next(),
        }
    }
}

#[inline]
fn pack_slot(ord: usize, pos_plus_1: u32) -> u64 {
    ((ord as u32 as u64) << 32) | (pos_plus_1 as u64)
}

impl<K: ColKey, V> ColMap<K, V> {
    /// Create a map explicitly using compact open-addressed indexing.
    pub fn new_compact() -> Self {
        Self {
            idx: Vec::new(),
            hslots: Vec::new(),
            ents: Vec::new(),
            hash: true,
        }
    }
    /// Create a map explicitly using dense ordinal indexing.
    pub fn new_dense() -> Self {
        Self {
            idx: Vec::new(),
            hslots: Vec::new(),
            ents: Vec::new(),
            hash: false,
        }
    }
    #[inline]
    fn hash_find_pos(&self, o: usize) -> Option<usize> {
        if self.hslots.is_empty() {
            return None;
        }
        let mask = self.hslots.len() - 1;
        let tag = o as u32;
        let mut p = hash_ord(o, mask);
        loop {
            let s = self.hslots[p];
            if s == 0 {
                return None;
            }
            if (s >> 32) as u32 == tag && self.ents[(s as u32) as usize - 1].0.ord() == o {
                return Some(p);
            }
            p = (p + 1) & mask;
        }
    }
    fn hash_rebuild(&mut self, cap: usize) {
        self.hslots.clear();
        if self.ents.is_empty() {
            self.hslots.shrink_to_fit();
            return;
        }
        self.hslots.resize(cap, 0);
        if cap * 4 <= self.hslots.capacity() {
            self.hslots.shrink_to_fit();
        }
        let mask = cap - 1;
        for (i, (k, _)) in self.ents.iter().enumerate() {
            let ord = k.ord();
            let mut p = hash_ord(ord, mask);
            while self.hslots[p] != 0 {
                p = (p + 1) & mask;
            }
            self.hslots[p] = pack_slot(ord, i as u32 + 1);
        }
    }
    #[inline]
    fn hash_insert_slot(&mut self, o: usize, val: u32) {
        if self.ents.len() * 2 > self.hslots.len() {
            let new_cap = (self.ents.len() * 2).next_power_of_two().max(8);
            self.hash_rebuild(new_cap);
            return;
        }
        let mask = self.hslots.len() - 1;
        let mut p = hash_ord(o, mask);
        while self.hslots[p] != 0 {
            p = (p + 1) & mask;
        }
        self.hslots[p] = pack_slot(o, val);
    }
    /// The `ents` position for ordinal `o`, if occupied (by any key).
    #[inline]
    fn slot(&self, o: usize) -> Option<usize> {
        if self.hash {
            let p = self.hash_find_pos(o)?;
            Some((self.hslots[p] as u32) as usize - 1)
        } else {
            match self.idx.get(o) {
                Some(&i) if i != 0 => Some(i as usize - 1),
                _ => None,
            }
        }
    }
    #[inline]
    pub fn get(&self, k: K) -> Option<&V> {
        let e = &self.ents[self.slot(k.ord())?];
        (e.0 == k).then_some(&e.1)
    }
    #[inline]
    pub fn get_mut(&mut self, k: K) -> Option<&mut V> {
        let i = self.slot(k.ord())?;
        let e = &mut self.ents[i];
        (e.0 == k).then_some(&mut e.1)
    }
    /// `HashMap::insert` shape: returns the previous value for the same
    /// key; a stale-keyed slot is overwritten without one.
    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        let o = k.ord();
        if self.hash {
            if let Some(p) = self.hash_find_pos(o) {
                let i = (self.hslots[p] as u32) as usize - 1;
                let (ek, ev) = core::mem::replace(&mut self.ents[i], (k, v));
                return (ek == k).then_some(ev);
            }
            self.ents.push((k, v));
            let val = u32::try_from(self.ents.len()).expect("ColMap: > u32::MAX entries");
            self.hash_insert_slot(o, val);
            return None;
        }
        if let Some(i) = self.slot(o) {
            let (ek, ev) = core::mem::replace(&mut self.ents[i], (k, v));
            return (ek == k).then_some(ev);
        }
        if o >= self.idx.len() {
            self.idx.resize(o + 1, 0);
        }
        self.ents.push((k, v));
        self.idx[o] = u32::try_from(self.ents.len()).expect("ColMap: > u32::MAX entries");
        None
    }
    pub fn remove(&mut self, k: K) -> Option<V> {
        let o = k.ord();
        if self.hash {
            let p = self.hash_find_pos(o)?;
            let i = (self.hslots[p] as u32) as usize - 1;
            if self.ents[i].0 != k {
                return None;
            }
            let mp = (i + 1 < self.ents.len()).then(|| {
                let moved_ord = self.ents[self.ents.len() - 1].0.ord();
                (
                    moved_ord,
                    self.hash_find_pos(moved_ord)
                        .expect("ColMap: moved key missing"),
                )
            });
            let (_, v) = self.ents.swap_remove(i);
            if let Some((moved_ord, mp)) = mp {
                self.hslots[mp] = pack_slot(moved_ord, i as u32 + 1);
            }
            let mask = self.hslots.len() - 1;
            let mut hole = p;
            let mut cur = (hole + 1) & mask;
            loop {
                let s = self.hslots[cur];
                if s == 0 {
                    self.hslots[hole] = 0;
                    break;
                }
                let ideal = hash_ord(self.ents[(s as u32) as usize - 1].0.ord(), mask);
                if (hole.wrapping_sub(ideal) & mask) < (cur.wrapping_sub(ideal) & mask) {
                    self.hslots[hole] = s;
                    hole = cur;
                }
                cur = (cur + 1) & mask;
            }
            return Some(v);
        }
        let i = self.slot(o)?;
        if self.ents[i].0 != k {
            return None;
        }
        self.idx[o] = 0;
        let (_, v) = self.ents.swap_remove(i);
        if let Some(moved) = self.ents.get(i) {
            self.idx[moved.0.ord()] = i as u32 + 1;
        }
        Some(v)
    }
    #[inline]
    pub fn contains(&self, k: K) -> bool {
        self.get(k).is_some()
    }
    /// PLIRON: keep only the entries whose key `f` accepts (a sweep after
    /// bulk erasure: `State::purge_dead`).
    pub fn retain(&mut self, mut f: impl FnMut(&K) -> bool) {
        if self.hash {
            let before = self.ents.len();
            self.ents.retain(|e| f(&e.0));
            if self.ents.len() != before {
                let new_cap = if self.ents.is_empty() {
                    0
                } else {
                    (self.ents.len() * 2).next_power_of_two().max(8)
                };
                self.hash_rebuild(new_cap);
            }
            return;
        }
        let mut i = 0;
        while i < self.ents.len() {
            if f(&self.ents[i].0) {
                i += 1;
                continue;
            }
            let o = self.ents[i].0.ord();
            self.idx[o] = 0;
            self.ents.swap_remove(i);
            if let Some(moved) = self.ents.get(i) {
                self.idx[moved.0.ord()] = i as u32 + 1;
            }
        }
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.ents.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ents.is_empty()
    }
    /// PLIRON: `(index_bytes, entries_bytes)` allocated capacity.
    pub fn mem_bytes(&self) -> (usize, usize) {
        let idx_b = if self.hash {
            self.hslots.capacity() * core::mem::size_of::<u64>()
        } else {
            self.idx.capacity() * core::mem::size_of::<u32>()
        };
        (idx_b, self.ents.capacity() * core::mem::size_of::<(K, V)>())
    }
    /// Entries in ordinal order (walks the index, as the inline-slot
    /// layout did — callers' output order depends on it).
    fn ordered(&self) -> OrderedIter<'_, K, V> {
        if self.hash {
            let mut refs: Vec<&(K, V)> = self.ents.iter().collect();
            refs.sort_unstable_by_key(|(k, _)| k.ord());
            OrderedIter::Sorted(refs.into_iter())
        } else {
            OrderedIter::Dense {
                idx: self.idx.iter(),
                ents: &self.ents,
            }
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = (K, &V)> {
        self.ordered().map(|(k, v)| (*k, v))
    }
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.ordered().map(|(k, _)| *k)
    }
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.ordered().map(|(_, v)| v)
    }
    /// PLIRON: entries in dense storage order (no index scan, no sort).
    /// Only for callers that build an unordered set/map or reduce commutatively.
    #[inline]
    pub fn iter_unordered(&self) -> impl Iterator<Item = (K, &V)> {
        self.ents.iter().map(|(k, v)| (*k, v))
    }
    /// PLIRON: values in dense storage order (no index scan, no sort).
    #[inline]
    pub fn values_unordered(&self) -> impl Iterator<Item = &V> {
        self.ents.iter().map(|(_, v)| v)
    }
    /// `entry(k).or_insert_with(f)` shape — returns the existing or
    /// freshly inserted slot's value.
    pub fn or_insert_with(&mut self, k: K, f: impl FnOnce() -> V) -> &mut V {
        if !self.contains(k) {
            self.insert(k, f());
        }
        self.get_mut(k).expect("or_insert_with: key vanished")
    }
    /// `entry(k).or_default()` shape — requires `V: Default`.
    pub fn or_default(&mut self, k: K) -> &mut V
    where
        V: Default,
    {
        self.or_insert_with(k, V::default)
    }
}

impl<K: ColKey, V> core::ops::Index<K> for ColMap<K, V> {
    type Output = V;
    #[inline]
    fn index(&self, k: K) -> &V {
        self.get(k).expect("ColMap index of absent key")
    }
}

impl<K: ColKey, V> FromIterator<(K, V)> for ColMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(it: I) -> Self {
        let mut m = Self::default();
        for (k, v) in it {
            m.insert(k, v);
        }
        m
    }
}

impl<K: ColKey> FromIterator<K> for ColSet<K> {
    fn from_iter<I: IntoIterator<Item = K>>(it: I) -> Self {
        let mut s = Self::default();
        for k in it {
            s.insert(k);
        }
        s
    }
}

/// Dense set — [ColMap] with a `()` value and set-style verbs.
#[derive(Clone, Debug)]
pub struct ColSet<K: ColKey>(pub ColMap<K, ()>);

impl<K: ColKey> Default for ColSet<K> {
    fn default() -> Self {
        Self(ColMap::default())
    }
}

impl<K: ColKey> ColSet<K> {
    #[inline]
    pub fn contains(&self, k: K) -> bool {
        self.0.contains(k)
    }
    /// Returns true if the key was newly inserted (HashSet::insert shape).
    pub fn insert(&mut self, k: K) -> bool {
        self.0.insert(k, ()).is_none()
    }
    pub fn remove(&mut self, k: K) -> bool {
        self.0.remove(k).is_some()
    }
    /// PLIRON: keep only the keys `f` accepts.
    pub fn retain(&mut self, f: impl FnMut(&K) -> bool) {
        self.0.retain(f)
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = K> + '_ {
        self.0.keys()
    }
}

