use std::path::PathBuf;

fn usage() -> ! {
    eprintln!(
        "usage: pgrs [-D DATADIR] [-p PORT] [-h LISTEN_ADDR] [--memory]\n\n\
         A PostgreSQL-compatible server written in Rust.\n\
         Defaults: -D ./data -p 5432 -h 127.0.0.1"
    );
    std::process::exit(2)
}

fn main() {
    let mut data_dir = PathBuf::from("data");
    let mut port = 5432u16;
    let mut host = "127.0.0.1".to_string();
    let mut memory = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-D" => data_dir = args.next().map(PathBuf::from).unwrap_or_else(|| usage()),
            "-p" => port = args.next().and_then(|p| p.parse().ok()).unwrap_or_else(|| usage()),
            "-h" => host = args.next().unwrap_or_else(|| usage()),
            "--memory" => memory = true,
            _ => usage(),
        }
    }
    let engine = if memory {
        pgrs::engine::Engine::in_memory()
    } else {
        match pgrs::engine::Engine::open(&data_dir) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("pgrs: could not open data directory {}: {e}", data_dir.display());
                std::process::exit(1);
            }
        }
    };
    if let Err(e) = pgrs::protocol::serve(engine, &format!("{host}:{port}")) {
        eprintln!("pgrs: {e}");
        std::process::exit(1);
    }
}
