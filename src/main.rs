use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage: pgrs [-D DATADIR | --store LOCATION | --memory] [--replica] [-p PORT] [-h LISTEN_ADDR]\n\
         \x20           [--http-port PORT] [--no-pg] [--max-connections N] [--poll-interval MS]\n\n\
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
         \x20 -p PORT               PostgreSQL protocol port (default 5432)\n\
         \x20 --no-pg               don't serve the PostgreSQL protocol (HTTP only)\n\
         \x20 --http-port PORT      also serve SQL over HTTP and health checks (POST /sql,\n\
         \x20                       GET /healthz, /primary, /replica, /status)\n\
         \x20 -h LISTEN_ADDR        default 127.0.0.1\n\
         \x20 --max-connections N   refuse clients beyond N (default 1000)\n\n\
         Environment: PGRS_STORE, PGRS_REPLICA=1, PGRS_PORT, PGRS_HTTP_PORT (or PORT, as set by\n\
         Cloud Run and similar platforms), PGRS_NO_PG=1, PGRS_HOST, PGRS_MAX_CONNECTIONS,\n\
         PGRS_POLL_INTERVAL_MS; object storage credentials as for the AWS CLI\n\
         (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, AWS_ENDPOINT_URL).\n\
         On AWS Lambda (AWS_LAMBDA_RUNTIME_API set) pgrs runs as the function's runtime."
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
    let flag = |name: &str| env(name).is_some_and(|v| v == "1" || v == "true" || v == "on");
    let mut port: u16 = env("PGRS_PORT").map(|p| parse(Some(p))).unwrap_or(5432);
    let mut http_port: Option<u16> = env("PGRS_HTTP_PORT").or_else(|| env("PORT")).map(|p| parse(Some(p)));
    let mut no_pg = flag("PGRS_NO_PG");
    let mut host = env("PGRS_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
    let mut memory = false;
    let mut replica = flag("PGRS_REPLICA");
    let mut max_connections: usize = env("PGRS_MAX_CONNECTIONS").map(|v| parse(Some(v))).unwrap_or(1000);
    let mut poll_ms: u64 = env("PGRS_POLL_INTERVAL_MS").map(|v| parse(Some(v))).unwrap_or(1000);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-D" => data_dir = Some(args.next().map(PathBuf::from).unwrap_or_else(|| usage())),
            "--store" => store = Some(args.next().unwrap_or_else(|| usage())),
            "-p" => port = parse(args.next()),
            "--http-port" => http_port = Some(parse(args.next())),
            "--no-pg" => no_pg = true,
            "-h" => host = args.next().unwrap_or_else(|| usage()),
            "--memory" => memory = true,
            "--replica" => replica = true,
            "--max-connections" => max_connections = parse(args.next()),
            "--poll-interval" => poll_ms = parse(args.next()),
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
    let lambda_api = env("AWS_LAMBDA_RUNTIME_API");
    if lambda_api.is_none() && no_pg && http_port.is_none() {
        eprintln!("pgrs: --no-pg needs --http-port");
        std::process::exit(2);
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
                // Lambda freezes the process between invocations: catch up
                // per invocation instead of in a background thread
                let poll = if lambda_api.is_some() { None } else { Some(Duration::from_millis(poll_ms)) };
                pgrs::engine::Engine::open_replica(s, poll)
            } else {
                pgrs::engine::Engine::open_store(s)
            }
        });
        match opened {
            Ok(e) => e,
            Err(e) => {
                let msg = format!("could not open {location}: {}", e.message);
                if let Some(api) = &lambda_api {
                    pgrs::lambda::report_init_error(api, &msg);
                }
                eprintln!("pgrs: {msg}");
                std::process::exit(1);
            }
        }
    };
    if let Some(api) = lambda_api {
        if let Err(e) = pgrs::lambda::run(engine, &api) {
            eprintln!("pgrs: {e}");
            std::process::exit(1);
        }
        return;
    }
    let fail = |e: std::io::Error| -> ! {
        eprintln!("pgrs: {e}");
        std::process::exit(1)
    };
    let http = http_port.map(|p| std::net::TcpListener::bind(format!("{host}:{p}")).unwrap_or_else(|e| fail(e)));
    if no_pg {
        let r = pgrs::http::serve_listener(engine, http.expect("checked above"), max_connections);
        r.unwrap_or_else(|e| fail(e));
        return;
    }
    if let Some(listener) = http {
        let engine = engine.clone();
        std::thread::spawn(move || pgrs::http::serve_listener(engine, listener, max_connections).unwrap_or_else(|e| fail(e)));
    }
    let opts = pgrs::protocol::ServeOptions { max_connections };
    pgrs::protocol::serve_with(engine, &format!("{host}:{port}"), opts).unwrap_or_else(|e| fail(e));
}
