//! Multi-version concurrency control: transaction ids, commit log and
//! snapshots (access/transam, utils/time/snapmgr.c, heapam_visibility.c).

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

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
/// Hasher for transaction ids. They are generated internally (never chosen
/// by clients), so a multiplicative hash is safe and much cheaper than the
/// default SipHash on the per-tuple visibility path.
#[derive(Default, Clone, Copy)]
pub struct XidHasher(u64);

impl Hasher for XidHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

pub type XidHash = BuildHasherDefault<XidHasher>;

#[derive(Debug, Default)]
pub struct Clog {
    status: HashMap<Xid, TxStatus, XidHash>,
}

impl Clog {
    pub fn get(&self, xid: Xid) -> TxStatus {
        if xid == FROZEN_XID {
            return TxStatus::Committed;
        }
        self.status.get(&xid).copied().unwrap_or(TxStatus::Aborted)
    }
    pub fn set(&mut self, xid: Xid, s: TxStatus) {
        self.status.insert(xid, s);
    }
    pub fn forget_all_finished(&mut self) {
        self.status.retain(|_, s| *s == TxStatus::InProgress);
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
    pub active: HashSet<Xid, XidHash>,
}

impl Snapshot {
    fn committed_before(&self, xid: Xid, clog: &Clog) -> bool {
        xid == FROZEN_XID
            || (xid < self.xmax && !self.active.contains(&xid) && clog.get(xid) == TxStatus::Committed)
    }

    /// HeapTupleSatisfiesMVCC.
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
        let mut clog = Clog::default();
        clog.set(3, TxStatus::Committed);
        clog.set(4, TxStatus::InProgress);
        clog.set(5, TxStatus::Aborted);
        let snap = Snapshot { xid: 6, cid: 1, xmax: 7, active: [4].into_iter().collect() };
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
