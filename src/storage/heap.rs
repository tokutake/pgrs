//! Heap storage with MVCC tuple headers (access/heap, storage/page in PostgreSQL).
//!
//! In memory a relation is a map from tuple id to tuple version. On disk it
//! is written as a sequence of 8 KiB slotted pages, using a layout modelled on
//! PostgreSQL's `PageHeaderData` + `ItemIdData` line pointers.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use super::codec::{Dec, Enc};
use super::mvcc::{Cid, Xid};
use crate::error::{PgError, Result};
use crate::types::Value;

pub const BLCKSZ: usize = 8192;
const PAGE_HEADER: usize = 24;
const ITEM_ID: usize = 4;
pub const MAX_TUPLE: usize = BLCKSZ - PAGE_HEADER - ITEM_ID;

pub type Tid = u64;

#[derive(Debug, Clone)]
pub struct Tuple {
    pub xmin: Xid,
    pub xmax: Xid,
    pub cmin: Cid,
    pub cmax: Cid,
    pub values: Vec<Value>,
}

/// Index key with a total order (NULLs last), used by the in-memory B-tree.
#[derive(Debug, Clone)]
pub struct Key(pub Vec<Value>);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            match a.sort_cmp(b) {
                Ordering::Equal => continue,
                o => return o,
            }
        }
        self.0.len().cmp(&other.0.len())
    }
}

/// Tids under one index key. Almost every key of a unique index (and most
/// keys of others) has a single tid, which is kept inline instead of in a
/// separately allocated vector.
#[derive(Debug, Clone)]
pub enum TidList {
    One(Tid),
    Many(Vec<Tid>),
}

impl TidList {
    #[inline]
    pub fn as_slice(&self) -> &[Tid] {
        match self {
            TidList::One(t) => std::slice::from_ref(t),
            TidList::Many(v) => v,
        }
    }
    fn push(&mut self, tid: Tid) {
        match self {
            TidList::One(t) => *self = TidList::Many(vec![*t, tid]),
            TidList::Many(v) => v.push(tid),
        }
    }
    /// Remove `tid`; returns true if the list is now empty.
    fn remove(&mut self, tid: Tid) -> bool {
        match self {
            TidList::One(t) => *t == tid,
            TidList::Many(v) => {
                v.retain(|t| *t != tid);
                match v.len() {
                    0 => true,
                    1 => {
                        *self = TidList::One(v[0]);
                        false
                    }
                    _ => false,
                }
            }
        }
    }
    fn map_tids(&mut self, f: &impl Fn(Tid) -> Tid) {
        match self {
            TidList::One(t) => *t = f(*t),
            TidList::Many(v) => v.iter_mut().for_each(|t| *t = f(*t)),
        }
    }
}

/// In-memory B-tree index. Keys of a single-column index that are plain
/// integers (the common case: integer primary keys and foreign keys) live
/// in a map keyed by `i64`, which needs no allocation per key and compares
/// with one machine instruction; every other key (NULL, other types,
/// multi-column keys) lives in the general map. In a single-column index
/// the integers sort before the other keys, matching `Key`'s order for an
/// integer column (NULLs last).
#[derive(Debug, Default, Clone)]
pub struct BTreeIndex {
    pub columns: Vec<usize>,
    ints: BTreeMap<i64, TidList>,
    map: BTreeMap<Key, TidList>,
}

/// The (key, tid) pairs of an index over some tuples, sorted by key and
/// then tid: the expensive half of a bulk build, done per heap segment.
#[derive(Debug, Default)]
pub struct IndexPart {
    ints: Vec<(i64, Tid)>,
    others: Vec<(Key, Tid)>,
}

impl IndexPart {
    /// `tuples` must be in increasing tid order.
    pub fn sorted<'a>(columns: &[usize], tuples: impl Iterator<Item = (Tid, &'a [Value])>) -> IndexPart {
        let mut ints: Vec<(i64, Tid)> = Vec::new();
        let mut others: Vec<(Key, Tid)> = Vec::new();
        for (tid, values) in tuples {
            match columns {
                [c] if matches!(values[*c], Value::Int(_)) => {
                    let Value::Int(k) = values[*c] else { unreachable!() };
                    ints.push((k, tid));
                }
                _ => others.push((Key(columns.iter().map(|&c| values[c].clone()).collect()), tid)),
            }
        }
        // (key, tid) order: equal keys keep their tids ascending, as
        // inserting in tid order would
        ints.sort_unstable();
        others.sort_by(|a, b| a.0.cmp(&b.0)); // stable: tids stay in order
        IndexPart { ints, others }
    }
}

impl BTreeIndex {
    pub fn new(columns: Vec<usize>) -> Self {
        BTreeIndex { columns, ints: BTreeMap::new(), map: BTreeMap::new() }
    }
    /// Build an index over tuples given in increasing tid order, all at
    /// once: the keys are sorted and the trees bulk-built, which is several
    /// times faster than inserting them one by one (startup, CREATE INDEX).
    pub fn build<'a>(columns: Vec<usize>, tuples: impl Iterator<Item = (Tid, &'a [Value])>) -> Self {
        let part = IndexPart::sorted(&columns, tuples);
        BTreeIndex::from_parts(columns, vec![part])
    }
    /// Build an index from the sorted keys of consecutive tid ranges (given
    /// in tid order), each sorted on its own thread while the heap loads.
    pub fn from_parts(columns: Vec<usize>, parts: Vec<IndexPart>) -> Self {
        let mut idx = BTreeIndex::new(columns);
        let (mut ints, mut others) = if parts.len() == 1 {
            let p = parts.into_iter().next().unwrap();
            (p.ints, p.others)
        } else {
            let mut ints = Vec::with_capacity(parts.iter().map(|p| p.ints.len()).sum());
            let mut others = Vec::with_capacity(parts.iter().map(|p| p.others.len()).sum());
            for mut p in parts {
                ints.append(&mut p.ints);
                others.append(&mut p.others);
            }
            // the stable sort finds the sorted runs and only merges them
            ints.sort();
            others.sort_by(|a, b| a.0.cmp(&b.0)); // ranges are in tid order
            (ints, others)
        };
        idx.ints = group_sorted(std::mem::take(&mut ints));
        idx.map = group_sorted(std::mem::take(&mut others));
        idx
    }
    pub fn key_of(&self, values: &[Value]) -> Key {
        Key(self.columns.iter().map(|&c| values[c].clone()).collect())
    }
    #[inline]
    fn int_key_of(&self, values: &[Value]) -> Option<i64> {
        match self.columns.as_slice() {
            [c] => match values[*c] {
                Value::Int(i) => Some(i),
                _ => None,
            },
            _ => None,
        }
    }
    #[inline]
    fn int_key(key: &Key) -> Option<i64> {
        match key.0.as_slice() {
            [Value::Int(i)] => Some(*i),
            _ => None,
        }
    }
    pub fn insert(&mut self, values: &[Value], tid: Tid) {
        if let Some(k) = self.int_key_of(values) {
            match self.ints.entry(k) {
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(TidList::One(tid));
                }
                std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().push(tid),
            }
            return;
        }
        match self.map.entry(self.key_of(values)) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(TidList::One(tid));
            }
            std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().push(tid),
        }
    }
    pub fn remove(&mut self, values: &[Value], tid: Tid) {
        if let Some(k) = self.int_key_of(values) {
            if let Some(v) = self.ints.get_mut(&k) {
                if v.remove(tid) {
                    self.ints.remove(&k);
                }
            }
            return;
        }
        let k = self.key_of(values);
        if let Some(v) = self.map.get_mut(&k) {
            if v.remove(tid) {
                self.map.remove(&k);
            }
        }
    }
    pub fn lookup(&self, key: &Key) -> &[Tid] {
        if self.columns.len() == 1 {
            if let Some(k) = Self::int_key(key) {
                return self.lookup_int(k);
            }
        }
        self.map.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }
    /// Tids under the integer key `k` of a single-column index.
    pub fn lookup_int(&self, k: i64) -> &[Tid] {
        self.ints.get(&k).map(|v| v.as_slice()).unwrap_or(&[])
    }
    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.ints.len() + self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Whether the index holds only integer keys and at least one.
    pub fn int_bounds(&self) -> Option<(i64, i64)> {
        if !self.map.is_empty() {
            return None;
        }
        Some((*self.ints.first_key_value()?.0, *self.ints.last_key_value()?.0))
    }
    /// Whether a single-column index holds a NULL key.
    pub fn has_null(&self) -> bool {
        self.map.contains_key(&Key(vec![Value::Null]))
    }
    /// Tid lists of the integer keys within `lo..=hi`, in key order.
    pub fn int_range(&self, lo: Option<i64>, hi: Option<i64>) -> std::collections::btree_map::Range<'_, i64, TidList> {
        use std::ops::Bound;
        let b = |v: Option<i64>| v.map_or(Bound::Unbounded, Bound::Included);
        self.ints.range((b(lo), b(hi)))
    }
    /// Tid lists of the non-integer keys (NULLs, for an integer column), in key order.
    pub fn other_keys(&self) -> impl DoubleEndedIterator<Item = &TidList> {
        self.map.values()
    }
    fn lists_mut(&mut self) -> impl Iterator<Item = &mut TidList> {
        self.ints.values_mut().chain(self.map.values_mut())
    }
    /// Keep only the tids for which `keep` holds, dropping emptied keys.
    pub fn retain_tids(&mut self, keep: impl Fn(Tid) -> bool) {
        let f = |v: &mut TidList| match v {
            TidList::One(t) => keep(*t),
            TidList::Many(ts) => {
                ts.retain(|t| keep(*t));
                match ts.len() {
                    0 => false,
                    1 => {
                        *v = TidList::One(ts[0]);
                        true
                    }
                    _ => true,
                }
            }
        };
        self.ints.retain(|_, v| f(v));
        self.map.retain(|_, v| f(v));
    }
    pub fn map_tids(&mut self, f: impl Fn(Tid) -> Tid) {
        for v in self.lists_mut() {
            v.map_tids(&f);
        }
    }
}

/// Collapse sorted (key, tid) pairs into a tree of tid lists (the tree is
/// built bottom-up from the already sorted keys).
fn group_sorted<K: Ord + PartialEq>(pairs: Vec<(K, Tid)>) -> BTreeMap<K, TidList> {
    let mut grouped: Vec<(K, TidList)> = Vec::with_capacity(pairs.len());
    for (k, tid) in pairs {
        match grouped.last_mut() {
            Some((last, list)) if *last == k => list.push(tid),
            _ => grouped.push((k, TidList::One(tid))),
        }
    }
    grouped.into_iter().collect()
}

/// Tuple versions indexed directly by tid (tids are allocated in increasing
/// order and never reused, so a slot array keeps physical order and makes
/// scans a linear walk instead of a tree traversal).
#[derive(Debug, Clone)]
pub struct TupleMap {
    slots: Vec<Option<Tuple>>,
    len: usize,
    /// No live slot below this index (skips the dead prefix left by vacuum).
    start: usize,
    /// Tid ranges (`RANGE_TIDS` each) where a tuple was added or removed
    /// since `clear_dirty`, one bit each; with `all_dirty`, every range.
    /// A checkpoint encodes only these ranges and keeps the objects it
    /// wrote before for the others.
    dirty: Vec<u64>,
    all_dirty: bool,
}

/// Tids per range tracked by `TupleMap`'s dirty bits (one checkpoint
/// segment covers one range).
pub const RANGE_TIDS: usize = 65_536;

impl Default for TupleMap {
    /// An empty map not loaded from a checkpoint: all of it is new.
    fn default() -> TupleMap {
        TupleMap { slots: Vec::new(), len: 0, start: 0, dirty: Vec::new(), all_dirty: true }
    }
}

impl TupleMap {
    pub fn len(&self) -> usize {
        self.len
    }
    #[inline]
    fn touch(&mut self, i: usize) {
        if self.all_dirty {
            return;
        }
        let r = i / RANGE_TIDS;
        if r / 64 >= self.dirty.len() {
            self.dirty.resize(r / 64 + 1, 0);
        }
        self.dirty[r / 64] |= 1 << (r % 64);
    }
    /// Whether tuples in tid range `r` were added or removed since the last
    /// `clear_dirty`.
    pub fn range_dirty(&self, r: usize) -> bool {
        self.all_dirty || self.dirty.get(r / 64).is_some_and(|w| w & (1 << (r % 64)) != 0)
    }
    /// The values of tuples changed in place (ALTER TABLE): all ranges.
    pub fn mark_all_dirty(&mut self) {
        self.all_dirty = true;
        self.dirty = Vec::new();
    }
    /// Memory now matches what the last checkpoint wrote.
    pub fn clear_dirty(&mut self) {
        self.all_dirty = false;
        self.dirty = Vec::new();
    }
    pub fn insert(&mut self, tid: Tid, t: Tuple) -> Option<Tuple> {
        let i = tid as usize;
        self.touch(i);
        if i >= self.slots.len() {
            self.slots.resize_with(i + 1, || None);
        }
        let old = self.slots[i].replace(t);
        if old.is_none() {
            self.len += 1;
            self.start = self.start.min(i);
        }
        old
    }
    pub fn remove(&mut self, tid: &Tid) -> Option<Tuple> {
        let i = *tid as usize;
        let t = self.slots.get_mut(i)?.take()?;
        self.touch(i);
        self.len -= 1;
        if self.len == 0 {
            self.slots.clear();
            self.start = 0;
        } else if i == self.start {
            while self.slots[self.start].is_none() {
                self.start += 1;
            }
        }
        Some(t)
    }
    #[inline]
    pub fn get(&self, tid: &Tid) -> Option<&Tuple> {
        self.slots.get(*tid as usize)?.as_ref()
    }
    #[inline]
    pub fn get_mut(&mut self, tid: &Tid) -> Option<&mut Tuple> {
        self.slots.get_mut(*tid as usize)?.as_mut()
    }
    pub fn iter(&self) -> impl Iterator<Item = (Tid, &Tuple)> + '_ {
        let start = self.start.min(self.slots.len());
        self.slots[start..].iter().enumerate().filter_map(move |(i, t)| t.as_ref().map(|t| ((start + i) as Tid, t)))
    }
    /// Slot index range that may hold tuples (for splitting a scan).
    pub fn slot_bounds(&self) -> (usize, usize) {
        (self.start.min(self.slots.len()), self.slots.len())
    }
    /// Tuples in slots `lo..hi`, in tid order.
    pub fn slot_range(&self, lo: usize, hi: usize) -> impl Iterator<Item = &Tuple> + '_ {
        let hi = hi.min(self.slots.len());
        self.slots[lo.min(hi)..hi].iter().filter_map(|t| t.as_ref())
    }
    /// Tuples in slots `lo..hi` with their tids, in tid order.
    pub fn slot_range_tid(&self, lo: usize, hi: usize) -> impl Iterator<Item = (Tid, &Tuple)> + '_ {
        let hi = hi.min(self.slots.len());
        let lo = lo.min(hi);
        self.slots[lo..hi].iter().enumerate().filter_map(move |(i, t)| t.as_ref().map(|t| ((lo + i) as Tid, t)))
    }
    pub fn values(&self) -> impl Iterator<Item = &Tuple> + '_ {
        let start = self.start.min(self.slots.len());
        self.slots[start..].iter().filter_map(|t| t.as_ref())
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Tuple> + '_ {
        let start = self.start.min(self.slots.len());
        self.slots[start..].iter_mut().filter_map(|t| t.as_mut())
    }
}

impl TupleMap {
    /// A map of tuples given in increasing tid order.
    pub fn from_sorted(tuples: impl Iterator<Item = (Tid, Tuple)>, capacity: usize) -> TupleMap {
        let mut slots: Vec<Option<Tuple>> = Vec::with_capacity(capacity);
        let mut len = 0;
        for (tid, t) in tuples {
            let i = tid as usize;
            assert!(i >= slots.len(), "tuples out of tid order");
            slots.resize_with(i, || None);
            slots.push(Some(t));
            len += 1;
        }
        let start = slots.iter().position(|t| t.is_some()).unwrap_or(0);
        TupleMap { slots, len, start, dirty: Vec::new(), all_dirty: true }
    }
    /// A map assembled from runs of consecutive slots, each starting at its
    /// tid (`(first tid, slots, live tuples)`); runs must not overlap once
    /// sorted by their first tid. Returns `None` if they do. Moving whole
    /// runs avoids touching each tuple again after the parallel decode.
    pub fn from_runs(mut runs: Vec<(Tid, Vec<Option<Tuple>>, usize)>) -> Option<TupleMap> {
        runs.sort_by_key(|r| r.0);
        let total = runs.last().map_or(0, |r| r.0 as usize + r.1.len());
        let mut slots: Vec<Option<Tuple>> = Vec::with_capacity(total);
        let mut len = 0;
        for (first, mut run, live) in runs {
            if (first as usize) < slots.len() {
                return None;
            }
            slots.resize_with(first as usize, || None);
            slots.append(&mut run);
            len += live;
        }
        let start = slots.iter().position(|t| t.is_some()).unwrap_or(0);
        // runs are what a checkpoint load decodes: memory matches it
        Some(TupleMap { slots, len, start, dirty: Vec::new(), all_dirty: false })
    }
    /// All tuples with their tids, in tid order.
    pub fn into_entries(self) -> impl Iterator<Item = (Tid, Tuple)> {
        self.slots.into_iter().enumerate().filter_map(|(i, t)| t.map(|t| (i as Tid, t)))
    }
    /// Slots left empty by removed versions.
    pub fn holes(&self) -> usize {
        self.slots.len() - self.len
    }
}

impl std::ops::Index<&Tid> for TupleMap {
    type Output = Tuple;
    fn index(&self, tid: &Tid) -> &Tuple {
        self.get(tid).expect("no tuple for tid")
    }
}

#[derive(Debug, Default, Clone)]
pub struct Heap {
    pub tuples: TupleMap,
    pub next_tid: Tid,
    /// Parallel to `TableDef::indexes`.
    pub indexes: Vec<BTreeIndex>,
}

impl Heap {
    pub fn insert_tuple(&mut self, tid: Tid, t: Tuple) {
        for idx in &mut self.indexes {
            idx.insert(&t.values, tid);
        }
        if tid >= self.next_tid {
            self.next_tid = tid + 1;
        }
        self.tuples.insert(tid, t);
    }

    /// Remove many tuple versions at once (`dead` in increasing tid order).
    /// When they are a sizeable share of the heap, each index is swept once
    /// instead of looking up every removed key.
    pub fn remove_tuples(&mut self, dead: &[Tid]) {
        if self.indexes.is_empty() || dead.len() * 16 < self.tuples.len() {
            for &tid in dead {
                self.remove_tuple(tid);
            }
            return;
        }
        let mut is_dead = vec![false; self.tuples.slots.len()];
        for &tid in dead {
            if self.tuples.remove(&tid).is_some() {
                is_dead[tid as usize] = true;
            }
        }
        let gone = |t: Tid| is_dead.get(t as usize).copied().unwrap_or(false);
        for idx in &mut self.indexes {
            idx.retain_tids(|t| !gone(t));
        }
    }

    pub fn remove_tuple(&mut self, tid: Tid) -> Option<Tuple> {
        let t = self.tuples.remove(&tid)?;
        for idx in &mut self.indexes {
            idx.remove(&t.values, tid);
        }
        Some(t)
    }

    /// Renumber the tuples 0..n in their current order, dropping the empty
    /// slots, and rebuild the indexes. Only valid when nothing refers to
    /// tids (no running transaction and no WAL records after this point
    /// that name old tids).
    pub fn compact(&mut self) {
        let old = std::mem::take(&mut self.tuples);
        // new tid of each old slot (slots keep their order, so the index
        // entries only need their tids renumbered, not their keys rebuilt)
        let mut remap: Vec<Tid> = Vec::with_capacity(old.slots.len());
        let mut slots: Vec<Option<Tuple>> = Vec::with_capacity(old.len);
        for t in old.slots {
            remap.push(slots.len() as Tid);
            if t.is_some() {
                slots.push(t);
            }
        }
        self.tuples = TupleMap { len: slots.len(), slots, start: 0, dirty: Vec::new(), all_dirty: true };
        self.next_tid = self.tuples.len() as Tid;
        for idx in &mut self.indexes {
            idx.map_tids(|t| remap[t as usize]);
        }
    }

    pub fn alloc_tid(&mut self) -> Tid {
        let t = self.next_tid;
        self.next_tid += 1;
        t
    }

    pub fn rebuild_index(&mut self, i: usize) {
        let columns = self.indexes[i].columns.clone();
        self.indexes[i] = BTreeIndex::build(columns, self.tuples.iter().map(|(tid, t)| (tid, t.values.as_slice())));
    }

    pub fn add_index(&mut self, columns: Vec<usize>) {
        self.indexes.push(BTreeIndex::new(columns));
        let n = self.indexes.len() - 1;
        self.rebuild_index(n);
    }

    /// Encode tuples as a heap file image in slotted-page format.
    /// Only the given tuples (already filtered for visibility) are written.
    pub fn encode_pages<'a>(tuples: impl Iterator<Item = (Tid, &'a [Value])>) -> Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        let mut page = Page::new();
        for (tid, values) in tuples {
            let mut e = Enc::new();
            e.u64(tid);
            e.values(values);
            if e.buf.len() > MAX_TUPLE {
                return Err(PgError::new(
                    "54000",
                    format!("row is too big: size {}, maximum size {}", e.buf.len(), MAX_TUPLE),
                ));
            }
            if !page.add(&e.buf) {
                out.extend_from_slice(&page.data);
                page = Page::new();
                assert!(page.add(&e.buf));
            }
        }
        if page.count() > 0 {
            out.extend_from_slice(&page.data);
        }
        Ok(out)
    }

    /// Decode a heap file image written by `encode_pages`.
    pub fn decode_pages(data: &[u8], name: &str) -> Result<Vec<(Tid, Vec<Value>)>> {
        if data.len() % BLCKSZ != 0 {
            return Err(PgError::new("XX001", format!("invalid heap file size: {name}")));
        }
        let mut out = Vec::new();
        for chunk in data.chunks(BLCKSZ) {
            for item in page_items(chunk)? {
                let mut d = Dec::new(item);
                let tid = d.u64()?;
                out.push((tid, d.values()?));
            }
        }
        Ok(out)
    }
}

/// A slotted page: header, line pointers growing up, tuples growing down.
struct Page {
    data: Vec<u8>,
}

impl Page {
    fn new() -> Self {
        let mut data = vec![0u8; BLCKSZ];
        // pd_lower / pd_upper / pd_special at the same offsets as PostgreSQL
        data[12..14].copy_from_slice(&(PAGE_HEADER as u16).to_le_bytes());
        data[14..16].copy_from_slice(&(BLCKSZ as u16).to_le_bytes());
        data[16..18].copy_from_slice(&(BLCKSZ as u16).to_le_bytes());
        // pd_pagesize_version: page size | layout version 4
        data[18..20].copy_from_slice(&((BLCKSZ as u16) | 4).to_le_bytes());
        Page { data }
    }
    fn lower(&self) -> usize {
        u16::from_le_bytes([self.data[12], self.data[13]]) as usize
    }
    fn upper(&self) -> usize {
        let u = u16::from_le_bytes([self.data[14], self.data[15]]) as usize;
        if u == 0 { BLCKSZ } else { u }
    }
    fn count(&self) -> usize {
        (self.lower() - PAGE_HEADER) / ITEM_ID
    }
    fn add(&mut self, tuple: &[u8]) -> bool {
        let lower = self.lower();
        let upper = self.upper();
        let len = tuple.len();
        if lower + ITEM_ID + len > upper {
            return false;
        }
        let off = upper - len;
        self.data[off..upper].copy_from_slice(tuple);
        // ItemIdData: lp_off(15) | lp_flags(2) | lp_len(15); we use 16/16 halves.
        self.data[lower..lower + 2].copy_from_slice(&(off as u16).to_le_bytes());
        self.data[lower + 2..lower + 4].copy_from_slice(&(len as u16).to_le_bytes());
        let nl = (lower + ITEM_ID) as u16;
        self.data[12..14].copy_from_slice(&nl.to_le_bytes());
        // pd_upper can be 8192 which doesn't fit u16 in PG either; store 0 for 8192
        let nu = off as u16;
        self.data[14..16].copy_from_slice(&nu.to_le_bytes());
        true
    }
}

/// The tuples of one page image (read in place, without copying the page).
fn page_items(data: &[u8]) -> Result<Vec<&[u8]>> {
    let lower = u16::from_le_bytes([data[12], data[13]]) as usize;
    if !(PAGE_HEADER..=BLCKSZ).contains(&lower) {
        return Err(PgError::new("XX001", "invalid page header"));
    }
    let mut out = Vec::with_capacity((lower - PAGE_HEADER) / ITEM_ID);
    let mut p = PAGE_HEADER;
    while p < lower {
        let off = u16::from_le_bytes([data[p], data[p + 1]]) as usize;
        let len = u16::from_le_bytes([data[p + 2], data[p + 3]]) as usize;
        if off + len > BLCKSZ {
            return Err(PgError::new("XX001", "invalid line pointer"));
        }
        out.push(&data[off..off + len]);
        p += ITEM_ID;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_file_roundtrip() {
        let rows: Vec<(Tid, Vec<Value>)> = (0..2000)
            .map(|i| (i, vec![Value::Int(i as i64), Value::Text(format!("row {i}"))]))
            .collect();
        let data = Heap::encode_pages(rows.iter().map(|(t, v)| (*t, v.as_slice()))).unwrap();
        assert_eq!(data.len() % BLCKSZ, 0);
        assert!(data.len() > BLCKSZ);
        assert_eq!(Heap::decode_pages(&data, "16384").unwrap(), rows);
        assert!(Heap::encode_pages(std::iter::empty()).unwrap().is_empty());
        assert!(Heap::decode_pages(&data[..100], "16384").is_err());
    }
}
