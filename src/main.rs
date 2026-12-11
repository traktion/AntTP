use anttp::config::anttp_config::AntTpConfig;

// musl's built-in allocator is slow under multi-threaded load and with large allocations,
// so static musl builds use jemalloc: ~27% more throughput on fully cached reads (#285)
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const DEFAULT_LOGGING: &'static str = "info,anttp=info,saorsa_transport=error,saorsa_core=error,chunk_streamer=info";

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    // init logging from RUST_LOG env var with info as default
    env_logger::Builder::from_env(env_logger::Env::default()
        .default_filter_or(DEFAULT_LOGGING))
        .format_timestamp_millis()
        .init();
    let app_config = AntTpConfig::read_args();

    anttp::run_server(app_config).await
}