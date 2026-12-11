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
//!  * `File`: one append-only file in a local data directory (fdatasync).
//!  * `Objects`: one create-only object `wal/<first lsn>` per batch. If the
//!    key already exists, another server wrote that part of the history:
//!    this server has been superseded as primary ("fenced") and must not
//!    write again.

use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::blob::{put_new_checked, BlobStore};
use super::codec::{crc32, Enc};
use crate::error::{PgError, Result};

pub const WAL_PREFIX: &str = "wal/";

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

/// Who is writing, and what has been written. Kept apart from the I/O
/// state so that a committer can learn that its record was written by
/// another one's batch without queueing for the I/O lock (a mutex is not
/// fair: the thread that just wrote can take it again and again while the
/// others, whose records are long durable, keep waiting).
struct Progress {
    /// Every record with seq <= resolved was written or failed.
    resolved: u64,
    /// A committer is writing a batch; the others wait for `done`.
    flushing: bool,
    /// Seq ranges whose batch failed, with the error (most recent last).
    failed: Vec<(u64, u64, PgError)>,
}

struct FlushState {
    next_lsn: u64,
    file_len: u64,
    segments: Vec<Segment>,
}

pub struct WalFlusher {
    sink: WalSink,
    /// Payloads waiting to be written, in commit order.
    pending: Mutex<Vec<Vec<u8>>>,
    /// Number of payloads handed in so far (the last seq).
    written: AtomicU64,
    io: Mutex<FlushState>,
    progress: Mutex<Progress>,
    done: Condvar,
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

impl WalFlusher {
    pub fn new(sink: WalSink, next_lsn: u64, file_len: u64, segments: Vec<Segment>) -> WalFlusher {
        WalFlusher {
            sink,
            pending: Mutex::new(Vec::new()),
            written: AtomicU64::new(0),
            fenced: AtomicBool::new(false),
            last_lsn: AtomicU64::new(next_lsn - 1),
            segment_count: AtomicUsize::new(segments.len()),
            io: Mutex::new(FlushState { next_lsn, file_len, segments }),
            progress: Mutex::new(Progress { resolved: 0, flushing: false, failed: Vec::new() }),
            done: Condvar::new(),
        }
    }

    /// Queue a record payload; returns the ticket to pass to `flush_upto`.
    pub fn append(&self, payload: Vec<u8>) -> u64 {
        let mut p = lock(&self.pending);
        p.push(payload);
        self.written.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Wait until record `seq` is durable (or report why it is not).
    /// One waiter at a time writes everything queued so far (group commit);
    /// the others wait for it and are done if their record was in it.
    pub fn flush_upto(&self, seq: u64) -> Result<()> {
        let mut p = lock(&self.progress);
        loop {
            if seq <= p.resolved {
                return match p.failed.iter().rev().find(|(lo, hi, _)| *lo <= seq && seq <= *hi) {
                    Some((_, _, e)) => Err(e.clone()),
                    None => Ok(()),
                };
            }
            if p.flushing {
                p = self.done.wait(p).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            p.flushing = true;
            let first_seq = p.resolved + 1;
            drop(p);
            let (last_seq, r) = self.write_batch();
            p = lock(&self.progress);
            p.flushing = false;
            p.resolved = last_seq.max(p.resolved);
            if let Err(e) = r {
                p.failed.push((first_seq, last_seq, e));
                if p.failed.len() > 64 {
                    p.failed.remove(0);
                }
            }
            self.done.notify_all();
        }
    }

    /// Write everything queued so far.
    pub fn flush_all(&self) -> Result<()> {
        self.flush_upto(self.written.load(Ordering::SeqCst))
    }

    /// Write what is queued; returns the last seq it covered.
    fn write_batch(&self) -> (u64, Result<()>) {
        let mut io = lock(&self.io);
        let (batch, last_seq) = {
            let mut p = lock(&self.pending);
            (std::mem::take(&mut *p), self.written.load(Ordering::SeqCst))
        };
        if batch.is_empty() {
            return (last_seq, Ok(()));
        }
        let r = if self.is_fenced() { Err(fenced_error()) } else { self.write_records(&mut io, &batch) };
        (last_seq, r)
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
                let r = (&*f).write_all(&buf).and_then(|_| f.sync_data());
                if let Err(e) = r {
                    // cut off whatever part of the batch made it, so later
                    // batches start at a record boundary
                    let _ = f.set_len(io.file_len);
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

    /// Drop WAL that a checkpoint at `redo_lsn` made unnecessary.
    pub fn truncate(&self, redo_lsn: u64) -> Result<()> {
        let mut io = lock(&self.io);
        match &self.sink {
            WalSink::File(f) => {
                if io.next_lsn - 1 <= redo_lsn {
                    f.set_len(0)?;
                    f.sync_all()?;
                    io.file_len = 0;
                }
            }
            WalSink::Objects(store) => {
                // Only objects this server knows end at or before the
                // checkpoint; anything else may belong to another server.
                let (done, keep): (Vec<Segment>, Vec<Segment>) = io.segments.drain(..).partition(|s| s.last <= redo_lsn);
                io.segments = keep;
                self.segment_count.store(io.segments.len(), Ordering::SeqCst);
                for s in done {
                    store.delete(&s.key)?;
                }
            }
        }
        Ok(())
    }
}
