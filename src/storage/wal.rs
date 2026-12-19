//! Write-ahead log output and group commit.
//!
//! A committing transaction hands its redo payload to the flusher (under the
//! storage lock, so payloads queue in commit order) and then waits outside
//! the lock until it is durable. Whoever flushes first writes every queued
//! payload in one batch; the others find their record already done.
//!
//! LSNs are assigned when a batch is written, so a batch that fails leaves
//! no hole in the LSN sequence: its transactions are rolled back and the
//! next batch reuses the numbers.
//!
//! Record framing (shared by both sinks):
//!   [len u32][crc32 of body u32][body: lsn u64, payload]
//!
//! Sinks:
//!  * `File`: one file in a local data directory (fdatasync). The file is
//!    zero-filled ahead of the records in `PREALLOC` steps, so a commit's
//!    fdatasync writes only data blocks and not the file size (the journal
//!    commit for the size change roughly doubled the time of each commit).
//!    Readers stop at the first frame that is not valid, which includes the
//!    zeroed tail.
//!  * `Objects`: one create-only object `wal/<first lsn>` per batch. If the
//!    key already exists, another server wrote that part of the history:
//!    this server has been superseded as primary ("fenced") and must not
//!    write again.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::blob::{put_new_checked, BlobStore};
use super::codec::{crc32, Enc};
use crate::error::{PgError, Result};

pub const WAL_PREFIX: &str = "wal/";

/// Step (bytes) in which the local WAL file is zero-filled ahead.
pub const PREALLOC: u64 = 1 << 20;

pub fn wal_key(first_lsn: u64) -> String {
    format!("{WAL_PREFIX}{first_lsn:020}")
}

/// First LSN of a WAL object, from its key.
pub fn wal_key_lsn(key: &str) -> Option<u64> {
    key.strip_prefix(WAL_PREFIX)?.parse().ok()
}

/// A WAL object written or replayed by this server.
#[derive(Debug, Clone)]
pub struct Segment {
    pub key: String,
    pub first: u64,
    pub last: u64,
}

pub enum WalSink {
    File(File),
    Objects(Arc<dyn BlobStore>),
}

struct FlushState {
    /// Every record with seq <= resolved was written or failed.
    resolved: u64,
    next_lsn: u64,
    file_len: u64,
    /// Length of the local file, records plus the zeroed tail.
    alloc_len: u64,
    /// WAL objects after the last checkpoint.
    segments: Vec<Segment>,
    /// Objects the last checkpoint covered. They are kept for one more
    /// checkpoint so a replica that was a little behind can still continue
    /// through it with the WAL instead of reloading the whole database.
    retained: Vec<Segment>,
}

pub struct WalFlusher {
    sink: WalSink,
    /// Payloads waiting to be written, in commit order.
    pending: Mutex<Vec<Vec<u8>>>,
    /// Number of payloads handed in so far (the last seq).
    written: AtomicU64,
    io: Mutex<FlushState>,
    /// `FlushState::resolved`, readable without `io`: a committer whose
    /// record went out in someone else's batch learns it here instead of
    /// queueing for `io` behind the next upload.
    resolved: AtomicU64,
    /// Seq ranges whose batch failed, with the error (most recent last).
    failed: Mutex<Vec<(u64, u64, PgError)>>,
    /// Group commit: whether some committer is writing a batch (the
    /// leader); the others wait on `flushed` for it.
    leader: Mutex<bool>,
    flushed: Condvar,
    // Readable without `io`, which is held during fsync / uploads: callers
    // that hold the storage lock must never wait for I/O.
    fenced: AtomicBool,
    last_lsn: AtomicU64,
    segment_count: AtomicUsize,
}

pub fn fenced_error() -> PgError {
    let mut e = PgError::new(
        "25006",
        "cannot execute a write: another server has taken over as the primary",
    );
    e.hint = Some("Reconnect to the current primary server.".into());
    e
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Frame one record.
pub fn frame(out: &mut Vec<u8>, lsn: u64, payload: &[u8]) {
    let mut e = Enc::new();
    e.u64(lsn);
    e.buf.extend_from_slice(payload);
    out.extend_from_slice(&(e.buf.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(&e.buf).to_le_bytes());
    out.extend_from_slice(&e.buf);
}

/// Split WAL bytes into (lsn, payload) records. Stops at the first record
/// that is incomplete or fails its checksum; returns the byte offset where
/// the valid prefix ends.
pub fn parse_frames(data: &[u8]) -> (Vec<(u64, &[u8])>, usize) {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 8 <= data.len() {
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
        if len < 8 || pos + 8 + len > data.len() {
            break;
        }
        let body = &data[pos + 8..pos + 8 + len];
        if crc32(body) != crc {
            break;
        }
        let lsn = u64::from_le_bytes(body[..8].try_into().unwrap());
        out.push((lsn, &body[8..]));
        pos += 8 + len;
    }
    (out, pos)
}

/// Zero-fill the local WAL file so that it covers `end` bytes, and make the
/// new length durable before records are written into it.
fn preallocate(f: &File, io: &mut FlushState, end: u64) -> std::io::Result<()> {
    if end <= io.alloc_len {
        return Ok(());
    }
    let target = end.div_ceil(PREALLOC) * PREALLOC;
    // the part past the last record may hold a torn write: clear it too
    let from = io.file_len;
    let zeros = vec![0u8; (target - from) as usize];
    f.write_all_at(&zeros, from)?;
    f.sync_all()?;
    io.alloc_len = target;
    Ok(())
}

impl WalFlusher {
    /// `segments` are the WAL objects found; those ending at or before
    /// `redo_lsn` (the checkpoint loaded) are only kept for replicas.
    pub fn new(sink: WalSink, next_lsn: u64, file_len: u64, segments: Vec<Segment>, redo_lsn: u64) -> WalFlusher {
        let (retained, segments): (Vec<Segment>, Vec<Segment>) = segments.into_iter().partition(|s| s.last <= redo_lsn);
        let alloc_len = match &sink {
            WalSink::File(f) => f.metadata().map(|m| m.len()).unwrap_or(file_len).max(file_len),
            WalSink::Objects(_) => 0,
        };
        WalFlusher {
            sink,
            pending: Mutex::new(Vec::new()),
            written: AtomicU64::new(0),
            fenced: AtomicBool::new(false),
            last_lsn: AtomicU64::new(next_lsn - 1),
            segment_count: AtomicUsize::new(segments.len()),
            io: Mutex::new(FlushState { resolved: 0, next_lsn, file_len, alloc_len, segments, retained }),
            resolved: AtomicU64::new(0),
            failed: Mutex::new(Vec::new()),
            leader: Mutex::new(false),
            flushed: Condvar::new(),
        }
    }

    /// Queue a record payload; returns the ticket to pass to `flush_upto`.
    pub fn append(&self, payload: Vec<u8>) -> u64 {
        let mut p = lock(&self.pending);
        p.push(payload);
        self.written.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Wait until record `seq` is durable (or report why it is not).
    ///
    /// Group commit: one committer at a time (the leader) writes everything
    /// queued so far as one batch; the others wait for it and then either
    /// find their record written or one of them leads the next batch.
    /// Waiters are woken together when a batch is done, instead of queueing
    /// on the I/O mutex: that mutex is not fair, and under a steady stream
    /// of commits a committer whose record was already durable could lose
    /// the race for it batch after batch (seconds of extra latency at the
    /// tail when the store takes 20 ms per write).
    pub fn flush_upto(&self, seq: u64) -> Result<()> {
        loop {
            if self.resolved.load(Ordering::SeqCst) >= seq {
                return match lock(&self.failed).iter().rev().find(|(lo, hi, _)| *lo <= seq && seq <= *hi) {
                    Some((_, _, e)) => Err(e.clone()),
                    None => Ok(()),
                };
            }
            let mut leading = lock(&self.leader);
            if self.resolved.load(Ordering::SeqCst) >= seq {
                continue;
            }
            if *leading {
                drop(self.flushed.wait(leading).unwrap_or_else(|p| p.into_inner()));
                continue;
            }
            *leading = true;
            drop(leading);
            // Hands leadership back even if the write panics.
            struct Lead<'a>(&'a WalFlusher);
            impl Drop for Lead<'_> {
                fn drop(&mut self) {
                    *lock(&self.0.leader) = false;
                    self.0.flushed.notify_all();
                }
            }
            let _lead = Lead(self);
            let mut io = lock(&self.io);
            if seq > io.resolved {
                self.write_batch(&mut io);
            }
        }
    }

    /// Write everything queued so far.
    pub fn flush_all(&self) -> Result<()> {
        self.flush_upto(self.written.load(Ordering::SeqCst))
    }

    fn write_batch(&self, io: &mut FlushState) {
        let (batch, last_seq) = {
            let mut p = lock(&self.pending);
            (std::mem::take(&mut *p), self.written.load(Ordering::SeqCst))
        };
        let first_seq = io.resolved + 1;
        io.resolved = last_seq;
        if batch.is_empty() {
            self.resolved.store(last_seq, Ordering::SeqCst);
            return;
        }
        let r = if self.is_fenced() { Err(fenced_error()) } else { self.write_records(io, &batch) };
        if let Err(e) = r {
            let mut failed = lock(&self.failed);
            failed.push((first_seq, last_seq, e));
            if failed.len() > 64 {
                failed.remove(0);
            }
        }
        self.resolved.store(last_seq, Ordering::SeqCst);
    }

    fn write_records(&self, io: &mut FlushState, batch: &[Vec<u8>]) -> Result<()> {
        let first_lsn = io.next_lsn;
        let mut buf = Vec::with_capacity(batch.iter().map(|p| p.len() + 16).sum());
        for (i, p) in batch.iter().enumerate() {
            frame(&mut buf, first_lsn + i as u64, p);
        }
        let last_lsn = first_lsn + batch.len() as u64 - 1;
        match &self.sink {
            WalSink::File(f) => {
                let end = io.file_len + buf.len() as u64;
                let r = preallocate(f, io, end)
                    .and_then(|_| f.write_all_at(&buf, io.file_len))
                    .and_then(|_| f.sync_data());
                if let Err(e) = r {
                    // cut off whatever part of the batch made it, so later
                    // batches start at a record boundary
                    let _ = f.set_len(io.file_len).and_then(|_| f.sync_all());
                    io.alloc_len = io.file_len;
                    return Err(e.into());
                }
                io.file_len += buf.len() as u64;
            }
            WalSink::Objects(store) => {
                let key = wal_key(first_lsn);
                if !put_new_checked(store.as_ref(), &key, &buf)? {
                    self.fence();
                    return Err(fenced_error());
                }
                io.segments.push(Segment { key, first: first_lsn, last: last_lsn });
                self.segment_count.store(io.segments.len(), Ordering::SeqCst);
            }
        }
        io.next_lsn = last_lsn + 1;
        self.last_lsn.store(last_lsn, Ordering::SeqCst);
        Ok(())
    }

    /// LSN of the last durable record.
    pub fn last_lsn(&self) -> u64 {
        self.last_lsn.load(Ordering::SeqCst)
    }

    pub fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::SeqCst)
    }

    /// Number of WAL objects (object sink) still holding records.
    pub fn segment_count(&self) -> usize {
        self.segment_count.load(Ordering::SeqCst)
    }

    /// Mark the server fenced (another server wrote first).
    pub fn fence(&self) {
        self.fenced.store(true, Ordering::SeqCst);
    }

    /// Drop WAL that a checkpoint at `redo_lsn` made unnecessary. With an
    /// object store, what it covers is deleted at the following checkpoint
    /// (replicas follow the WAL across checkpoints): the objects the
    /// previous checkpoint covered are returned for the caller to delete,
    /// which it does without holding this flusher (or the storage), as
    /// that is a round trip per object. A local file is cut at once.
    pub fn truncate(&self, redo_lsn: u64) -> Result<Vec<Segment>> {
        let mut io = lock(&self.io);
        match &self.sink {
            WalSink::File(f) => {
                if io.next_lsn - 1 <= redo_lsn {
                    io.alloc_len = 0;
                    f.set_len(0)?;
                    f.sync_all()?;
                    io.file_len = 0;
                }
                Ok(Vec::new())
            }
            WalSink::Objects(_) => {
                // Only objects this server knows end at or before the
                // checkpoint; anything else may belong to another server.
                let (done, keep): (Vec<Segment>, Vec<Segment>) = io.segments.drain(..).partition(|s| s.last <= redo_lsn);
                io.segments = keep;
                self.segment_count.store(io.segments.len(), Ordering::SeqCst);
                Ok(std::mem::replace(&mut io.retained, done))
            }
        }
    }

    /// Objects returned by `truncate` that could not be deleted: try again
    /// at the next checkpoint.
    pub fn retain_again(&self, segments: Vec<Segment>) {
        lock(&self.io).retained.extend(segments);
    }
}
