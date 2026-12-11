use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage: pgrs [-D DATADIR | --store LOCATION | --memory] [--replica] [-p PORT] [-h LISTEN_ADDR]\n\
         \x20           [--max-connections N] [--poll-interval MS]\n\n\
         A PostgreSQL-compatible server written in Rust.\n\n\
         Storage:\n\
         \x20 -D DATADIR            local data directory (default ./data)\n\
         \x20 --store LOCATION      s3://BUCKET/PREFIX (object storage, needs the s3 build feature),\n\
         \x20                       file:///PATH or a path (local directory), memory://\n\
         \x20 --memory              no persistence\n\n\
         Roles (object storage):\n\
         \x20 (default)             primary: the one server that accepts writes\n\
         \x20 --replica             read-only replica following the primary; run as many as needed\n\
         \x20 --poll-interval MS    how often a replica checks for new WAL (default 1000)\n\n\
         Server:\n\
         \x20 -p PORT               default 5432\n\
         \x20 -h LISTEN_ADDR        default 127.0.0.1\n\
         \x20 --max-connections N   refuse clients beyond N with 53300 (default 1000)\n\
         \x20 --ssl-cert FILE       PEM certificate chain; with --ssl-key accepts TLS (build with --features tls)\n\
         \x20 --ssl-key FILE        PEM private key\n\
         \x20 --password PASSWORD   require SCRAM-SHA-256 password authentication (default: trust)\n\n\
         Environment: PGRS_STORE, PGRS_REPLICA=1, PORT, PGRS_HOST, PGRS_MAX_CONNECTIONS,\n\
         PGRS_POLL_INTERVAL_MS, PGRS_PASSWORD; object storage credentials as for the AWS CLI\n\
         (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, AWS_ENDPOINT_URL)."
    );
    std::process::exit(2)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn parse<T: std::str::FromStr>(v: Option<String>) -> T {
    v.and_then(|v| v.parse().ok()).unwrap_or_else(|| usage())
}

fn main() {
    let mut data_dir: Option<PathBuf> = None;
    let mut store: Option<String> = None;
    let mut port: u16 = env("PORT").map(|p| parse(Some(p))).unwrap_or(5432);
    let mut host = env("PGRS_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
    let mut memory = false;
    let mut replica = env("PGRS_REPLICA").is_some_and(|v| v == "1" || v == "true" || v == "on");
    let mut max_connections: usize = env("PGRS_MAX_CONNECTIONS").map(|v| parse(Some(v))).unwrap_or(1000);
    let mut password: Option<String> = env("PGRS_PASSWORD");
    let mut ssl_cert: Option<String> = env("PGRS_SSL_CERT");
    let mut ssl_key: Option<String> = env("PGRS_SSL_KEY");
    let mut poll_ms: u64 = env("PGRS_POLL_INTERVAL_MS").map(|v| parse(Some(v))).unwrap_or(1000);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-D" => data_dir = Some(args.next().map(PathBuf::from).unwrap_or_else(|| usage())),
            "--store" => store = Some(args.next().unwrap_or_else(|| usage())),
            "-p" => port = parse(args.next()),
            "-h" => host = args.next().unwrap_or_else(|| usage()),
            "--memory" => memory = true,
            "--replica" => replica = true,
            "--max-connections" => max_connections = parse(args.next()),
            "--poll-interval" => poll_ms = parse(args.next()),
            "--ssl-cert" => ssl_cert = Some(args.next().unwrap_or_else(|| usage())),
            "--ssl-key" => ssl_key = Some(args.next().unwrap_or_else(|| usage())),
            "--password" => password = Some(args.next().unwrap_or_else(|| usage())),
            _ => usage(),
        }
    }
    if [data_dir.is_some(), store.is_some(), memory].iter().filter(|b| **b).count() > 1 {
        eprintln!("pgrs: use only one of -D, --store and --memory");
        std::process::exit(2);
    }
    if data_dir.is_none() && !memory {
        store = store.or_else(|| env("PGRS_STORE"));
    }
    if max_connections == 0 || poll_ms == 0 {
        usage();
    }
    let engine = if memory {
        if replica {
            eprintln!("pgrs: --replica needs shared storage (--store or -D)");
            std::process::exit(2);
        }
        pgrs::engine::Engine::in_memory()
    } else {
        let location = match (&data_dir, &store) {
            (Some(d), _) => d.display().to_string(),
            (None, Some(s)) => s.clone(),
            (None, None) => "data".to_string(),
        };
        let opened = pgrs::storage::blob::open_store(&location).and_then(|s| {
            if replica {
                pgrs::engine::Engine::open_replica(s, Some(Duration::from_millis(poll_ms)))
            } else {
                pgrs::engine::Engine::open_store(s)
            }
        });
        match opened {
            Ok(e) => e,
            Err(e) => {
                eprintln!("pgrs: could not open {location}: {}", e.message);
                std::process::exit(1);
            }
        }
    };
    let tls = match (&ssl_cert, &ssl_key) {
        (Some(c), Some(k)) => match pgrs::protocol::TlsAcceptor::from_pem_files(c, k) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("pgrs: TLS setup failed: {e}");
                std::process::exit(1);
            }
        },
        (None, None) => None,
        _ => {
            eprintln!("pgrs: --ssl-cert and --ssl-key must be given together");
            std::process::exit(2);
        }
    };
    let opts = pgrs::protocol::ServeOptions { max_connections, password, tls };
    if let Err(e) = pgrs::protocol::serve_with(engine, &format!("{host}:{port}"), opts) {
        eprintln!("pgrs: {e}");
        std::process::exit(1);
    }
}
