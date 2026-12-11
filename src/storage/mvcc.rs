//! Multi-version concurrency control: transaction ids, commit log and
//! snapshots (access/transam, utils/time/snapmgr.c, heapam_visibility.c).



use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering as AtomicOrdering};

use super::heap::Tuple;

pub type Xid = u64;
pub type Cid = u32;

pub const INVALID_XID: Xid = 0;
/// Tuples restored from disk are frozen: visible to everybody.
pub const FROZEN_XID: Xid = 2;
pub const FIRST_NORMAL_XID: Xid = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    InProgress,
    Committed,
    Aborted,
}

/// The commit log (pg_xact). Kept in memory only: after a restart every
/// surviving tuple is frozen.
///
/// Readers look statuses up without any lock (scans check visibility for
/// every tuple while other sessions begin and commit transactions), so the
/// log is a fixed directory of lazily allocated pages of atomic bytes.
/// Xids that were never recorded (or were forgotten) read as aborted.
pub struct Clog {
    pages: Box<[AtomicPtr<ClogPage>]>,
}

const CLOG_PAGE_BITS: u32 = 16;
const CLOG_PAGE: usize = 1 << CLOG_PAGE_BITS;
/// 2^18 pages of 2^16 xids: room for about 17 billion transactions.
const CLOG_DIR: usize = 1 << 18;

type ClogPage = [AtomicU8; CLOG_PAGE];

const ST_UNKNOWN: u8 = 0;
const ST_IN_PROGRESS: u8 = 1;
const ST_COMMITTED: u8 = 2;
const ST_ABORTED: u8 = 3;

impl Default for Clog {
    fn default() -> Self {
        Clog { pages: (0..CLOG_DIR).map(|_| AtomicPtr::new(std::ptr::null_mut())).collect() }
    }
}

impl std::fmt::Debug for Clog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clog")
    }
}

impl Drop for Clog {
    fn drop(&mut self) {
        for p in self.pages.iter_mut() {
            let ptr = std::mem::replace(p.get_mut(), std::ptr::null_mut());
            if !ptr.is_null() {
                // SAFETY: the pointer came from Box::into_raw in `page_for`
                drop(unsafe { Box::from_raw(ptr) });
            }
        }
    }
}

fn new_page() -> Box<ClogPage> {
    let v: Vec<AtomicU8> = (0..CLOG_PAGE).map(|_| AtomicU8::new(ST_UNKNOWN)).collect();
    v.into_boxed_slice().try_into().unwrap_or_else(|_| unreachable!())
}

impl Clog {
    #[inline]
    pub fn get(&self, xid: Xid) -> TxStatus {
        if xid == FROZEN_XID {
            return TxStatus::Committed;
        }
        let Some(slot) = self.pages.get((xid >> CLOG_PAGE_BITS) as usize) else {
            return TxStatus::Aborted;
        };
        let ptr = slot.load(AtomicOrdering::Acquire);
        if ptr.is_null() {
            return TxStatus::Aborted;
        }
        // SAFETY: pages are only freed with exclusive access (&mut self)
        let page = unsafe { &*ptr };
        match page[(xid as usize) & (CLOG_PAGE - 1)].load(AtomicOrdering::Acquire) {
            ST_IN_PROGRESS => TxStatus::InProgress,
            ST_COMMITTED => TxStatus::Committed,
            _ => TxStatus::Aborted,
        }
    }

    fn page_for(&self, xid: Xid) -> &ClogPage {
        let slot = self.pages.get((xid >> CLOG_PAGE_BITS) as usize).expect("transaction id space exhausted");
        let mut ptr = slot.load(AtomicOrdering::Acquire);
        if ptr.is_null() {
            let fresh = Box::into_raw(new_page());
            match slot.compare_exchange(std::ptr::null_mut(), fresh, AtomicOrdering::AcqRel, AtomicOrdering::Acquire) {
                Ok(_) => ptr = fresh,
                Err(existing) => {
                    // SAFETY: `fresh` was never shared
                    drop(unsafe { Box::from_raw(fresh) });
                    ptr = existing;
                }
            }
        }
        // SAFETY: see `get`
        unsafe { &*ptr }
    }

    pub fn set(&self, xid: Xid, s: TxStatus) {
        let v = match s {
            TxStatus::InProgress => ST_IN_PROGRESS,
            TxStatus::Committed => ST_COMMITTED,
            TxStatus::Aborted => ST_ABORTED,
        };
        self.page_for(xid)[(xid as usize) & (CLOG_PAGE - 1)].store(v, AtomicOrdering::Release);
    }

    /// Forget every finished transaction (they then read as aborted); used
    /// once no tuple refers to them any more.
    pub fn forget_all_finished(&mut self) {
        for p in self.pages.iter_mut() {
            let ptr = *p.get_mut();
            if ptr.is_null() {
                continue;
            }
            // SAFETY: exclusive access
            let page = unsafe { &mut *ptr };
            let mut any = false;
            for st in page.iter_mut() {
                let v = st.get_mut();
                if *v == ST_IN_PROGRESS {
                    any = true;
                } else {
                    *v = ST_UNKNOWN;
                }
            }
            if !any {
                *p.get_mut() = std::ptr::null_mut();
                drop(unsafe { Box::from_raw(ptr) });
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The transaction taking the snapshot.
    pub xid: Xid,
    /// Command id of the current command inside `xid`.
    pub cid: Cid,
    /// All xids >= this are invisible.
    pub xmax: Xid,
    /// Transactions in progress when the snapshot was taken.
    /// Sorted.
    pub active: Vec<Xid>,
}

impl Snapshot {
    fn committed_before(&self, xid: Xid, clog: &Clog) -> bool {
        xid == FROZEN_XID
            || (xid < self.xmax && (self.active.is_empty() || self.active.binary_search(&xid).is_err()) && clog.get(xid) == TxStatus::Committed)
    }

    /// HeapTupleSatisfiesMVCC.
    #[inline]
    pub fn visible(&self, t: &Tuple, clog: &Clog) -> bool {
        let inserted = if t.xmin == self.xid {
            t.cmin < self.cid
        } else {
            self.committed_before(t.xmin, clog)
        };
        if !inserted {
            return false;
        }
        if t.xmax == INVALID_XID {
            return true;
        }
        let deleted = if t.xmax == self.xid {
            t.cmax < self.cid
        } else {
            self.committed_before(t.xmax, clog)
        };
        !deleted
    }
}

/// Whether a tuple might be live for *some* transaction (used for unique
/// checks). Returns None if the tuple is definitely dead, otherwise the xid
/// we may have to wait for (or INVALID_XID if it is simply live).
pub fn live_or_pending(t: &Tuple, me: Xid, clog: &Clog) -> Option<Xid> {
    let xmin_status = if t.xmin == me { TxStatus::Committed } else { clog.get(t.xmin) };
    match xmin_status {
        TxStatus::Aborted => return None,
        TxStatus::InProgress => return Some(t.xmin),
        TxStatus::Committed => {}
    }
    if t.xmax == INVALID_XID {
        return Some(INVALID_XID);
    }
    if t.xmax == me {
        return None;
    }
    match clog.get(t.xmax) {
        TxStatus::Committed => None,
        TxStatus::Aborted => Some(INVALID_XID),
        TxStatus::InProgress => Some(t.xmax),
    }
}

/// A tuple is dead for everybody if it was inserted by an aborted xact or
/// deleted by a committed one, and no transaction is running.
pub fn dead_for_all(t: &Tuple, clog: &Clog) -> bool {
    clog.get(t.xmin) == TxStatus::Aborted
        || (t.xmax != INVALID_XID && clog.get(t.xmax) == TxStatus::Committed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Value;

    fn tup(xmin: Xid, xmax: Xid) -> Tuple {
        Tuple { xmin, xmax, cmin: 0, cmax: 0, values: vec![Value::Int(1)] }
    }

    #[test]
    fn visibility_rules() {
        let clog = Clog::default();
        clog.set(3, TxStatus::Committed);
        clog.set(4, TxStatus::InProgress);
        clog.set(5, TxStatus::Aborted);
        let snap = Snapshot { xid: 6, cid: 1, xmax: 7, active: vec![4] };
        assert!(snap.visible(&tup(3, 0), &clog));
        assert!(!snap.visible(&tup(4, 0), &clog));
        assert!(!snap.visible(&tup(5, 0), &clog));
        assert!(snap.visible(&tup(3, 4), &clog)); // deleter still running
        assert!(snap.visible(&tup(3, 5), &clog)); // deleter aborted
        assert!(!snap.visible(&tup(3, 3), &clog));
        // own changes respect command ids
        let mut t = tup(6, 0);
        t.cmin = 1;
        assert!(!snap.visible(&t, &clog));
        t.cmin = 0;
        assert!(snap.visible(&t, &clog));
    }
}
