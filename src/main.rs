use anttp::admin::client::{self, Command};
use anttp::config::anttp_config::AntTpConfig;
use clap::Parser;

// musl's built-in allocator is slow under multi-threaded load and with large allocations,
// so static musl builds use jemalloc: ~27% more throughput on fully cached reads (#285)
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const DEFAULT_LOGGING: &'static str = "info,anttp=info,saorsa_transport=error,saorsa_core=error,chunk_streamer=info";

/// The options of AntTP, which starts unless there is a command for one that is running.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(flatten)]
    config: AntTpConfig,
    #[command(subcommand)]
    command: Option<Command>,
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
    if let Some(command) = &cli.command {
        match client::run(&cli.config, command).await {
            Ok(output) => println!("{}", output),
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    // init logging from RUST_LOG env var with info as default
    env_logger::Builder::from_env(env_logger::Env::default()
        .default_filter_or(DEFAULT_LOGGING))
        .format_timestamp_millis()
        .init();
    raise_open_files_limit();
    cli.config.log_options();

    anttp::run_server(cli.config).await
}

// The open files soft limit is often 1024 (e.g. when launched from a desktop session or IDE),
// which a busy proxy can exhaust with browser connections, network sockets and cache files,
// leaving actix unable to accept connections. Raise it to the hard limit, as many servers do.
#[cfg(unix)]
fn raise_open_files_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        log::warn!("Failed to read open files limit: {}", std::io::Error::last_os_error());
        return;
    }
    let target = limit.rlim_max;
    // macOS rejects soft limits above OPEN_MAX, even when the hard limit is unlimited
    #[cfg(target_os = "macos")]
    let target = target.min(libc::OPEN_MAX as libc::rlim_t);
    if limit.rlim_cur >= target {
        log::info!("Open files limit is {}", limit.rlim_cur);
        return;
    }
    let previous = limit.rlim_cur;
    limit.rlim_cur = target;
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
        log::info!("Raised open files limit from {} to {}", previous, target);
    } else {
        log::warn!("Failed to raise open files limit from {} to {}: {}", previous, target, std::io::Error::last_os_error());
    }
}

#[cfg(not(unix))]
fn raise_open_files_limit() {}
