//! The `rgis` command line: parse arguments, set up logging and serve [`rgis::http::router`].

use std::path::PathBuf;
use std::sync::Arc;

use rgis::{Server, Settings};

const USAGE: &str = "\
rGIS – serve QGIS projects over WMS / WFS / OGC API Features

USAGE:
    rgis [OPTIONS] [ADDRESS]          (default address 127.0.0.1:8000)
    rgis --inspect <PROJECT>          print how a project is understood

OPTIONS:
    -p, --project <FILE>       default project when no MAP parameter is given
        --projects-dir <DIR>   only allow MAP to point inside this directory
                               (or under a /vsigs/bucket/prefix/ on GCS)
    -h, --help                 show this help

ENVIRONMENT:
    QGIS_PROJECT_FILE          fixed project, overrides MAP (as in QGIS Server)
    RUST_LOG                   log filter, e.g. info or rgis=debug
    GS_ACCESS_KEY_ID, GS_SECRET_ACCESS_KEY
                               HMAC keys for /vsigs/ data and projects (as GDAL)
    GDAL_HTTP_HEADERS          extra headers for /vsigs/ without HMAC keys,
                               e.g. \"Authorization: Bearer <token>\"
    CPL_GS_ENDPOINT            GCS endpoint (default https://storage.googleapis.com/)
    RGIS_REMOTE_PROJECT_TTL    seconds before a /vsigs/ project is revalidated by ETag
                               (default 300; unchanged projects keep their warm caches)
    RGIS_WARM_PROJECTS         projects to load at startup (names under --projects-dir,
                               comma-separated; * = all in a local directory)
    RGIS_RENDER_BUDGET_MPX     megapixels rendered at once (default 16)
    RGIS_REQUEST_TIMEOUT       seconds before a request gives up with 503 (default 120,
                               0 = never); checked between layers
    RGIS_SLOW_REQUEST_MS       requests slower than this log their access line at warn
                               (default 5000, 0 = never); with RUST_LOG=info,rgis::access=warn
                               only slow and failed requests are logged
    RGIS_HTTP_CACHE_MB         remote-file block cache size (default 256)
    RGIS_HTTP_INFLIGHT_MB      remote reads in flight, not yet cached, process-wide (default 64)
    RGIS_HTTP_MAX_IDLE         idle keep-alive sockets kept per remote host, one pool per process (default 32)
    RGIS_RELEASE_IDLE_SECS     return free heap to the OS after this many idle seconds
                               (default 5, 0 = off)
    RGIS_METRICS_ADDR          address for Prometheus GET /metrics (default: off); a separate
                               port so metrics stay off the public service port
    RGIS_METRICS_DETAIL        1 = label remote reads by file and renders by layer (hundreds
                               of series per pod); default: by folder and project instead
    PGUSER, PGPASSWORD         credentials for postgres layers (override the datasource's)
    RGIS_PG_POOL_SIZE          postgres connections per datasource connection (default 4)

    GET /health answers 200 (liveness); GET /ready answers 503 until the warm-up is done.
";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        // Plain text in containers (no ANSI colours in Loki), coloured on a terminal.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let mut args = std::env::args().skip(1);
    let mut addr = "127.0.0.1:8000".to_string();
    let mut default_project = None;
    let mut projects_dir = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            "--inspect" => {
                let p = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--inspect needs a project file"))?;
                return tokio::task::spawn_blocking(move || rgis::inspect(&p)).await?;
            }
            "-p" | "--project" => {
                default_project = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("-p needs a file"))?,
                ))
            }
            "--projects-dir" => {
                projects_dir =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        anyhow::anyhow!("--projects-dir needs a directory")
                    })?))
            }
            other if !other.starts_with('-') => addr = other.to_string(),
            other => anyhow::bail!("unknown option {other}\n\n{USAGE}"),
        }
    }
    let settings = Settings {
        fixed_project: std::env::var_os("QGIS_PROJECT_FILE")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty()),
        default_project,
        projects_dir,
        request_timeout: match std::env::var("RGIS_REQUEST_TIMEOUT") {
            Ok(v) => match v.trim().parse::<f64>() {
                Ok(s) if s > 0.0 => Some(std::time::Duration::from_secs_f64(s)),
                Ok(_) => None,
                Err(_) => anyhow::bail!("RGIS_REQUEST_TIMEOUT must be a number of seconds"),
            },
            Err(_) => Some(std::time::Duration::from_secs(120)),
        },
        slow_request: match std::env::var("RGIS_SLOW_REQUEST_MS") {
            Ok(v) => match v.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(ms) => Some(std::time::Duration::from_millis(ms)),
                Err(_) => anyhow::bail!("RGIS_SLOW_REQUEST_MS must be a number of milliseconds"),
            },
            Err(_) => Some(std::time::Duration::from_secs(5)),
        },
    };
    let server = Arc::new(Server::new(settings));
    let warm: Vec<String> = std::env::var("RGIS_WARM_PROJECTS")
        .unwrap_or_default()
        .split([',', ' ', '\n'])
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    if !warm.is_empty() {
        let s = server.clone();
        tokio::task::spawn_blocking(move || s.warm(&warm));
    }
    if let Ok(metrics_addr) = std::env::var("RGIS_METRICS_ADDR") {
        let listener = tokio::net::TcpListener::bind(&metrics_addr).await?;
        tracing::info!("metrics on http://{metrics_addr}/metrics");
        tokio::spawn(axum::serve(listener, rgis::metrics::router()).into_future());
    }
    rgis::alloc::start_idle_release();
    rgis::alloc::start_memory_guard();
    let app = rgis::http::router(server);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("rGIS listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    tracing::info!("stopped");
    // Not a plain return: dropping the runtime waits for spawn_blocking work, so a render past
    // its deadline (or the warm-up) would hold the exit until the pod's SIGKILL.
    std::process::exit(0)
}

/// SIGTERM (pod shutdown) or Ctrl-C: in-flight requests finish, new connections are refused.
/// Without a handler a container's PID 1 ignores SIGTERM and sits out the grace period until
/// SIGKILL.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut term) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}
