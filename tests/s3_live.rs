//! The database against a real S3-compatible service.
//!
//! Skipped unless `PGRS_TEST_S3` names a location, e.g.
//!
//! ```sh
//! PGRS_TEST_S3=s3://my-bucket/pgrs-test \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_REGION=... \
//! [AWS_ENDPOINT_URL=https://<account>.r2.cloudflarestorage.com] \
//! cargo test --features s3 --test s3_live -- --test-threads=1
//! ```
//!
//! Every run works under a fresh sub-prefix and deletes it afterwards.
#![cfg(feature = "s3")]

mod common;
use common::*;
use pgrs::engine::{Engine, Session};
use pgrs::storage::blob::{open_store, BlobStore};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// A store under a unique prefix, or None when no location is configured.
fn store(name: &str) -> Option<(Arc<dyn BlobStore>, String)> {
    let base = std::env::var("PGRS_TEST_S3").ok().filter(|v| !v.is_empty())?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let location = format!("{}/{name}-{stamp}", base.trim_end_matches('/'));
    Some((open_store(&location).unwrap(), location))
}

struct Cleanup(Arc<dyn BlobStore>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(keys) = self.0.list("") {
            for k in keys {
                let _ = self.0.delete(&k);
            }
        }
    }
}

#[test]
fn live_blob_semantics() {
    let Some((s, location)) = store("blob") else {
        eprintln!("PGRS_TEST_S3 is not set; skipping");
        return;
    };
    let _cleanup = Cleanup(s.clone());
    eprintln!("testing {location}");
    assert_eq!(s.get("missing").unwrap(), None);
    s.put("a/b", b"1").unwrap();
    s.put("a/b", b"2").unwrap();
    assert_eq!(s.get("a/b").unwrap().as_deref(), Some(&b"2"[..]));
    // the conditional write that keeps two primaries from forking the WAL
    assert!(s.put_new("wal/001", b"first").unwrap());
    assert!(!s.put_new("wal/001", b"second").unwrap(), "the store must honour If-None-Match: *");
    assert_eq!(s.get("wal/001").unwrap().as_deref(), Some(&b"first"[..]));
    let big = vec![7u8; 5 * 1024 * 1024 + 3];
    s.put("big", &big).unwrap();
    assert_eq!(s.get("big").unwrap().unwrap().len(), big.len());
    s.put("odd key & more+", b"").unwrap();
    assert_eq!(s.get("odd key & more+").unwrap().as_deref(), Some(&b""[..]));
    assert_eq!(s.list("wal/").unwrap(), vec!["wal/001"]);
    s.delete("wal/001").unwrap();
    s.delete("wal/001").unwrap();
    assert!(s.list("wal/").unwrap().is_empty());
}

#[test]
fn live_database() {
    let Some((store, location)) = store("db") else {
        eprintln!("PGRS_TEST_S3 is not set; skipping");
        return;
    };
    let _cleanup = Cleanup(store.clone());
    let primary = Engine::open_store(store.clone()).unwrap();
    let mut p = Session::new(primary.clone());
    exec(&mut p, "create table t (id serial primary key, v text)");
    for i in 0..10 {
        exec(&mut p, &format!("insert into t (v) values ('row {i}')"));
    }
    let replica = Engine::open_replica(open_store(&location).unwrap(), None).unwrap();
    let mut r = Session::new(replica.clone());
    assert_eq!(val(&mut r, "select count(*) from t"), "10");
    exec(&mut p, "update t set v = 'x' where id <= 3; delete from t where id = 10");
    primary.checkpoint().unwrap();
    exec(&mut p, "insert into t (v) values ('after')");
    replica.refresh().unwrap();
    let q = "select id, v from t order by id";
    assert_eq!(flat(&mut r, q), flat(&mut p, q));
    assert_eq!(err(&mut r, "insert into t (v) values ('no')").code, "25006");

    // failover: a second primary takes over, the first is fenced
    let next = Engine::open_store(open_store(&location).unwrap()).unwrap();
    let mut n = Session::new(next.clone());
    exec(&mut n, "insert into t (v) values ('new primary')");
    assert_eq!(err(&mut p, "insert into t (v) values ('stale')").code, "25006");
    drop((p, primary, n, next, r, replica));

    // a cold start somewhere else sees exactly the committed history
    let engine = Engine::open_store(open_store(&location).unwrap()).unwrap();
    let mut s = Session::new(engine);
    assert_eq!(val(&mut s, "select count(*) from t"), "11");
    assert_eq!(val(&mut s, "select count(*) from t where v = 'stale'"), "0");
}
