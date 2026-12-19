//! Where durable state lives. The storage manager writes checkpoints and
//! (for object stores) WAL segments as named blobs, so the same database can
//! sit in a local directory or in an object store shared by many servers.
//!
//! Keys are '/'-separated paths:
//!  * `control/<generation>`   checkpoint control record (create-only)
//!  * `base/<generation>-<id>/<oid>`  heap pages of one checkpoint
//!  * `wal/<first lsn>`        a batch of WAL records (create-only, object stores)
//!
//! `put_new` must be atomic create-if-absent: two servers that both believe
//! they are the primary can never overwrite each other's WAL or control
//! records, so the loser notices and stops writing instead of corrupting the
//! database.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{PgError, Result};

pub trait BlobStore: Send + Sync {
    /// The blob's contents, or None if it does not exist.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// Create or replace a blob atomically (readers see old or new, never a mix).
    fn put(&self, key: &str, data: &[u8]) -> Result<()>;
    /// Create a blob only if it does not exist yet. Returns false if it did.
    fn put_new(&self, key: &str, data: &[u8]) -> Result<bool>;
    /// Delete a blob; deleting a missing blob is not an error.
    fn delete(&self, key: &str) -> Result<()>;
    /// All keys starting with `prefix`, sorted.
    fn list(&self, prefix: &str) -> Result<Vec<String>>;
    /// Keys starting with `prefix` that sort after `start_after`, sorted.
    /// Object stores answer this without listing the earlier keys (S3's
    /// `start-after`), so a replica asking for the newest WAL objects gets
    /// a short answer however many older ones are kept.
    fn list_after(&self, prefix: &str, start_after: &str) -> Result<Vec<String>> {
        Ok(self.list(prefix)?.into_iter().filter(|k| k.as_str() > start_after).collect())
    }
    /// For messages: where the data lives.
    fn describe(&self) -> String;
    /// A local directory, if this store is one. The WAL is then kept as a
    /// single append-only file there instead of one object per commit batch.
    fn local_dir(&self) -> Option<&Path> {
        None
    }
}

/// `put_new` that tolerates its own earlier attempt: if the blob exists with
/// exactly these contents (a retried request whose first try succeeded),
/// that is success too.
pub fn put_new_checked(store: &dyn BlobStore, key: &str, data: &[u8]) -> Result<bool> {
    if store.put_new(key, data)? {
        return Ok(true);
    }
    Ok(store.get(key)?.as_deref() == Some(data))
}

/// Delete many blobs concurrently (a checkpoint removes the WAL and heap
/// objects nothing needs any more; one at a time that is a round trip
/// each). Tries every key; returns the indexes of those that failed.
pub fn delete_many(store: &dyn BlobStore, keys: &[String]) -> Vec<usize> {
    const PARALLEL: usize = 32;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    let work = || loop {
        let i = next.fetch_add(1, Ordering::SeqCst);
        if i >= keys.len() {
            break;
        }
        if store.delete(&keys[i]).is_err() {
            failed.lock().unwrap().push(i);
        }
    };
    if keys.len() <= 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..PARALLEL.min(keys.len()) {
                s.spawn(work);
            }
        });
    }
    let mut failed = failed.into_inner().unwrap();
    failed.sort_unstable();
    failed
}

/// Fetch many blobs concurrently (cold starts read every heap and WAL
/// object; over a network that is latency-bound, not bandwidth-bound).
pub fn get_many(store: &dyn BlobStore, keys: &[String]) -> Result<Vec<Option<Vec<u8>>>> {
    let out: Vec<Mutex<Option<Result<Option<Vec<u8>>>>>> = (0..keys.len()).map(|_| Mutex::new(None)).collect();
    get_each(store, keys, &AtomicBool::new(false), |i, r| *out[i].lock().unwrap() = Some(r));
    out.into_iter().map(|r| r.into_inner().unwrap().expect("every key fetched")).collect()
}

/// Fetch many blobs concurrently and hand each one to `f` (with its index
/// in `keys`) as soon as it arrives, so the caller can start working on the
/// first objects while the rest are still in flight. `f` runs on the
/// fetching threads and should only queue the work. Setting `stop` makes
/// the fetchers give up on the keys not yet requested.
pub fn get_each(store: &dyn BlobStore, keys: &[String], stop: &AtomicBool, f: impl Fn(usize, Result<Option<Vec<u8>>>) + Sync) {
    const PARALLEL: usize = 32;
    if keys.len() <= 1 {
        for (i, k) in keys.iter().enumerate() {
            f(i, store.get(k));
        }
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..PARALLEL.min(keys.len()) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= keys.len() || stop.load(Ordering::Relaxed) {
                    break;
                }
                f(i, store.get(&keys[i]));
            });
        }
    });
}

/// Write many blobs concurrently (checkpoints write each heap as one or
/// more segment objects).
pub fn put_many(store: &dyn BlobStore, items: &[(String, &[u8])]) -> Result<()> {
    const PARALLEL: usize = 32;
    if items.len() <= 1 {
        return items.iter().try_for_each(|(k, v)| store.put(k, v));
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let first_err: Mutex<Option<PgError>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..PARALLEL.min(items.len()) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= items.len() || first_err.lock().unwrap().is_some() {
                    break;
                }
                if let Err(e) = store.put(&items[i].0, &items[i].1) {
                    first_err.lock().unwrap().get_or_insert(e);
                }
            });
        }
    });
    match first_err.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Open a store from a location string:
///  * `s3://bucket/prefix` — S3-compatible object storage (needs the `s3` feature)
///  * `memory://` — a process-local store (tests)
///  * `file:///path` or a plain path — a local directory
pub fn open_store(location: &str) -> Result<Arc<dyn BlobStore>> {
    if let Some(rest) = location.strip_prefix("s3://") {
        #[cfg(feature = "s3")]
        {
            return Ok(Arc::new(super::s3::S3Store::from_env(rest)?));
        }
        #[cfg(not(feature = "s3"))]
        {
            let _ = rest;
            return Err(PgError::new(
                "0A000",
                "this pgrs binary was built without object storage support (rebuild with --features s3)",
            ));
        }
    }
    if location == "memory://" {
        return Ok(Arc::new(MemStore::default()));
    }
    let path = location.strip_prefix("file://").unwrap_or(location);
    Ok(Arc::new(FsStore::new(path)?))
}

fn not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

// ---------------------------------------------------------------- local directory

pub struct FsStore {
    root: PathBuf,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl FsStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<FsStore> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(FsStore { root })
    }

    fn path(&self, key: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in key.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p
    }

    /// Write `data` to a fresh temporary file next to `path` and fsync it.
    fn write_tmp(&self, path: &Path, data: &[u8]) -> Result<PathBuf> {
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir)?;
        let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = dir.join(format!("{name}.{}.{n}.tmp", std::process::id()));
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(tmp)
    }

    fn walk(&self, dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if not_found(&e) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for ent in entries {
            let ent = ent?;
            let name = ent.file_name().to_string_lossy().into_owned();
            let key = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if ent.file_type()?.is_dir() {
                self.walk(&ent.path(), &key, out)?;
            } else if !name.ends_with(".tmp") {
                out.push(key);
            }
        }
        Ok(())
    }
}

impl BlobStore for FsStore {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match fs::read(self.path(key)) {
            Ok(d) => Ok(Some(d)),
            Err(e) if not_found(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let path = self.path(key);
        let tmp = self.write_tmp(&path, data)?;
        fs::rename(&tmp, &path)?;
        sync_dir(path.parent().unwrap_or(&self.root));
        Ok(())
    }

    fn put_new(&self, key: &str, data: &[u8]) -> Result<bool> {
        let path = self.path(key);
        let tmp = self.write_tmp(&path, data)?;
        // link(2) fails if the target exists: an atomic create-if-absent of
        // a file that is already complete on disk.
        let r = fs::hard_link(&tmp, &path);
        let _ = fs::remove_file(&tmp);
        match r {
            Ok(()) => {
                sync_dir(path.parent().unwrap_or(&self.root));
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(_) => {
                // file systems without hard links: exclusive create
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(mut f) => {
                        f.write_all(data)?;
                        f.sync_all()?;
                        sync_dir(path.parent().unwrap_or(&self.root));
                        Ok(true)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(e.into()),
                }
            }
        }
    }

    fn delete(&self, key: &str) -> Result<()> {
        let path = self.path(key);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if not_found(&e) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        // drop directories left empty (e.g. an old checkpoint generation)
        let mut dir = path.parent();
        while let Some(d) = dir {
            if d == self.root || fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        Ok(())
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        // start the walk at the deepest directory the prefix names
        let dir_part = match prefix.rfind('/') {
            Some(i) => &prefix[..i],
            None => "",
        };
        let mut out = Vec::new();
        self.walk(&self.path(dir_part), dir_part, &mut out)?;
        out.retain(|k| k.starts_with(prefix));
        out.sort();
        Ok(out)
    }

    fn describe(&self) -> String {
        self.root.display().to_string()
    }

    fn local_dir(&self) -> Option<&Path> {
        Some(&self.root)
    }
}

pub fn sync_dir(dir: &Path) {
    // fsync on a directory makes renames durable (no-op where unsupported)
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

// ---------------------------------------------------------------- in memory

/// A process-local object store. Behaves like a remote one (no local WAL
/// file), so tests can run primaries and replicas against it.
#[derive(Default)]
pub struct MemStore {
    blobs: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl BlobStore for MemStore {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.blobs.lock().unwrap().get(key).cloned())
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.blobs.lock().unwrap().insert(key.to_string(), data.to_vec());
        Ok(())
    }

    fn put_new(&self, key: &str, data: &[u8]) -> Result<bool> {
        let mut b = self.blobs.lock().unwrap();
        if b.contains_key(key) {
            return Ok(false);
        }
        b.insert(key.to_string(), data.to_vec());
        Ok(true)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.blobs.lock().unwrap().remove(key);
        Ok(())
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self.blobs.lock().unwrap().range(prefix.to_string()..).map(|(k, _)| k).take_while(|k| k.starts_with(prefix)).cloned().collect())
    }

    fn list_after(&self, prefix: &str, start_after: &str) -> Result<Vec<String>> {
        use std::ops::Bound;
        let b = self.blobs.lock().unwrap();
        let from = if start_after >= prefix { Bound::Excluded(start_after.to_string()) } else { Bound::Included(prefix.to_string()) };
        Ok(b.range((from, Bound::Unbounded)).map(|(k, _)| k).take_while(|k| k.starts_with(prefix)).cloned().collect())
    }

    fn describe(&self) -> String {
        "memory://".into()
    }
}

/// Error for a store that could not be reached or answered unexpectedly.
pub fn io_error(msg: impl Into<String>) -> PgError {
    PgError::new("58030", msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise(store: &dyn BlobStore) {
        assert_eq!(store.get("a/b").unwrap(), None);
        store.put("a/b", b"1").unwrap();
        store.put("a/b", b"2").unwrap();
        assert_eq!(store.get("a/b").unwrap().as_deref(), Some(&b"2"[..]));
        assert!(store.put_new("wal/001", b"x").unwrap());
        assert!(!store.put_new("wal/001", b"y").unwrap());
        assert!(put_new_checked(store, "wal/001", b"x").unwrap());
        assert!(!put_new_checked(store, "wal/001", b"y").unwrap());
        assert_eq!(store.get("wal/001").unwrap().as_deref(), Some(&b"x"[..]));
        store.put("wal/002", b"").unwrap();
        store.put("walrus", b"").unwrap();
        assert_eq!(store.list("wal/").unwrap(), vec!["wal/001", "wal/002"]);
        assert_eq!(store.list("a/").unwrap(), vec!["a/b"]);
        assert_eq!(store.list_after("wal/", "wal/001").unwrap(), vec!["wal/002"]);
        assert_eq!(store.list_after("wal/", "wal/002").unwrap(), Vec::<String>::new());
        assert_eq!(store.list_after("wal/", "a").unwrap(), vec!["wal/001", "wal/002"]);
        store.delete("wal/001").unwrap();
        store.delete("wal/001").unwrap();
        assert_eq!(store.list("wal/").unwrap(), vec!["wal/002"]);
        let keys: Vec<String> = (0..40).map(|i| format!("many/{i:03}")).collect();
        for k in &keys {
            store.put(k, k.as_bytes()).unwrap();
        }
        let got = get_many(store, &keys).unwrap();
        for (k, v) in keys.iter().zip(got) {
            assert_eq!(v.unwrap(), k.as_bytes());
        }
    }

    #[test]
    fn mem_store() {
        exercise(&MemStore::default());
    }

    #[test]
    fn fs_store() {
        let dir = std::env::temp_dir().join(format!("pgrs-blob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let s = FsStore::new(&dir).unwrap();
        exercise(&s);
        s.delete("a/b").unwrap();
        assert!(!dir.join("a").exists(), "empty directories are removed");
        fs::remove_dir_all(&dir).unwrap();
    }
}
