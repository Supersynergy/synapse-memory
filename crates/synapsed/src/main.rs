//! synapsed — persistent daemon. Unix socket + length-prefixed msgpack.

// mimalloc — 5-15% faster than system malloc for many small allocs (msgpack, vec ops).
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod livequery;
mod metrics;
mod proto;

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use proto::{PutReq, Request, Response};
use rand::Rng;
use rusqlite::params;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex as PlMutex;
use synapse_audit::Action as AuditAction;
use synapse_core::db::rrf_merge_neon;
use synapse_core::turbo::ndarray_search::NdArraySearch;
use synapse_core::{Hit, PutRequest, SearchMode, Store, embedder_trait::TextEmbedder, snap};
use synapse_rerank::{IdentityReranker, Reranker, build_reranker_from_env};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
#[cfg(not(unix))]
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{error, info, warn};

/// Idle timeout between requests on a kept-alive socket. Prevents fd leaks
/// from clients that connect but never send (or never disconnect cleanly).
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const SEARCH_SNIPPET_CHARS: usize = 512;
const QUERY_CACHE_MAX: usize = 4096;
const EMBED_CACHE_MAX: usize = 4096;
const DEFAULT_STATS_TTL_MS: u64 = 30_000;
// DoS bounds (bd -gqd): wire frames are already capped at 256 MiB; these cap
// the fields inside a Put and the fan-out of searches/connections.
const MAX_TITLE_BYTES: usize = 8 * 1024;
const MAX_URI_BYTES: usize = 2 * 1024;
const MAX_META_BYTES: usize = 256 * 1024;
const MAX_SEARCH_LIMIT: usize = 1_000;
const MAX_CONNS: usize = 128;

type DynEmbedder = Box<dyn TextEmbedder>;
type QueryCacheMap = HashMap<String, Vec<Hit>>;
type StatsSnapshot = (Instant, i64, i64, i64);
type EmbedCacheMap = HashMap<String, Vec<f32>>;
type SqlRows = Vec<Vec<serde_json::Value>>;
type SqlResultRows = (Vec<String>, SqlRows);
type DocProjection = (Option<String>, Option<String>, String);
type DocProjectionMap = HashMap<i64, DocProjection>;

#[derive(Parser)]
#[command(name = "synapsed", version, about = "Synapse daemon")]
struct Cli {
    /// Brain DB path. Default: ~/.synapse/brain.db (shared with synx,
    /// synapse-mcp and synapse-ultra). Pass -f to use a different file.
    #[arg(short = 'f', long)]
    file: Option<PathBuf>,
    #[cfg(unix)]
    #[arg(
        short = 's',
        long,
        env = "SYNAPSE_SOCK",
        default_value = "/tmp/synapse.sock"
    )]
    sock: PathBuf,
    /// Windows: TCP `host:port` or a bare port number. Loopback-only unless
    /// `--allow-remote` is passed.
    #[cfg(not(unix))]
    #[arg(
        short = 's',
        long,
        env = "SYNAPSE_SOCK",
        default_value = "127.0.0.1:9477"
    )]
    sock: PathBuf,
    /// Allow binding the daemon socket to non-loopback addresses (Windows TCP).
    #[cfg(not(unix))]
    #[arg(long, default_value_t = false)]
    allow_remote: bool,
    /// Skip loading the embedding model at startup (lazy init on first use)
    #[arg(long, default_value_t = false)]
    lazy_embed: bool,
    /// Persistent embedding cache path (redb). Default: alongside db as .emb-cache.
    #[arg(long)]
    emb_cache: Option<PathBuf>,
    /// Restrict `Snap { out }` to this directory. Default: db parent dir.
    #[arg(long)]
    snap_dir: Option<PathBuf>,
    /// Max bytes accepted per `Put.text`. Default: 16 MiB.
    #[arg(long, default_value_t = 16 * 1024 * 1024)]
    max_put_bytes: usize,
    /// Path to license JWT file (Pro+ tier). Default: ~/.config/synapse/license.jwt
    #[arg(long)]
    license_jwt: Option<PathBuf>,
    /// Ed25519 public key hex (32 bytes) used to verify the license JWT.
    #[arg(
        long,
        default_value = "0000000000000000000000000000000000000000000000000000000000000000"
    )]
    license_pubkey: String,
    /// Prometheus metrics endpoint. Default: 127.0.0.1:9090. Env: SYNAPSE_METRICS_ADDR.
    #[arg(long, env = "SYNAPSE_METRICS_ADDR", default_value = "127.0.0.1:9090")]
    metrics_addr: SocketAddr,
    /// LiveQuery WebSocket endpoint. Default: 127.0.0.1:9091. Env: SYNAPSE_LIVE_ADDR.
    #[arg(long, env = "SYNAPSE_LIVE_ADDR", default_value = "127.0.0.1:9091")]
    live_addr: SocketAddr,
    /// Disable the LiveQuery WebSocket server entirely.
    #[arg(long, env = "SYNAPSE_NO_LIVE", default_value_t = false)]
    no_live: bool,
    /// Path to ONNX cross-encoder model for reranking (requires --features onnx).
    /// Default: ~/.synapse/models/ms-marco-MiniLM-L-6-v2.onnx (auto-download via fastembed).
    /// If not set and onnx feature is active, BGE-reranker-v2-m3 is auto-downloaded on first use.
    #[arg(long)]
    rerank_model: Option<PathBuf>,
}

struct State {
    store: PlMutex<Store>,
    /// Hot ANN index lifted out of store mutex — lock-free reads via RwLock.
    /// Writes (put/put_batch) update both store and this index under store mutex,
    /// then also update this index under write lock (rare, no perf concern).
    ndarray_idx: Arc<parking_lot::RwLock<Option<NdArraySearch>>>,
    embedder: Mutex<Option<DynEmbedder>>,
    embedder_init: Mutex<()>,
    reranker: Box<dyn Reranker>,
    db_path: PathBuf,
    cache_path: PathBuf,
    snap_dir: PathBuf,
    max_put_bytes: usize,
    /// Read-only PRAGMA-tuned connection for Sql op. Avoid per-call open/PRAGMA overhead.
    sql_conn: PlMutex<Option<rusqlite::Connection>>,
    /// Per-query wall-clock deadline enforced by the Sql progress handler.
    sql_deadline: Arc<PlMutex<Instant>>,
    /// Hot read-through cache for repeated user/agent queries. Cleared on writes.
    query_cache: PlMutex<QueryCacheMap>,
    /// Last seen (mtime,len) of brain.db + its -wal file. External writers
    /// (`synx` writes SQLite directly, bypassing this daemon) change it —
    /// query_cache is then dropped on next read instead of serving stale
    /// hits forever (bd -b5q).
    db_seen: PlMutex<Option<DbFingerprint>>,
    /// TTL cache for stats; COUNT over docs_vec is measurable at 178k+ vecs.
    /// Daemon-owned writes update this cache exactly, so hot agent status checks
    /// stay O(1) while external DB writers are still picked up after the TTL.
    stats_cache: PlMutex<Option<StatsSnapshot>>,
    stats_ttl: Duration,
    /// MLX query embeddings are fast after warmup but still milliseconds; cache hot prompts.
    embed_cache: PlMutex<EmbedCacheMap>,
    /// LiveQuery broadcast broker (P2.2). Emits on Put/PutBatch/Merge.
    live_broker: livequery::LiveBroker,
    /// Shared-secret token required for non-Ping/Stats/Auth ops.
    /// `None` only when neither env nor token file could provide one.
    expected_token: Option<String>,
}

impl State {
    async fn ensure_embedder(&self) -> Result<()> {
        {
            let g = self.embedder.lock().await;
            if g.is_some() {
                return Ok(());
            }
        }
        let _init = self.embedder_init.lock().await;
        {
            let g = self.embedder.lock().await;
            if g.is_some() {
                return Ok(());
            }
        }

        info!(
            "loading embedder (BGE-small-en-v1.5) cache={}…",
            self.cache_path.display()
        );
        let t0 = std::time::Instant::now();
        let cache_path = self.cache_path.clone();
        let embedder = tokio::task::spawn_blocking(move || {
            synapse_core::embed::pick_embedder_with_cache(Some(&cache_path))
        })
        .await
        .map_err(|e| anyhow!("embedder init task failed: {e}"))?;
        let mut g = self.embedder.lock().await;
        *g = Some(embedder);
        info!("embedder ready in {:?}", t0.elapsed());
        Ok(())
    }
}

fn build_reranker(_model_path: &Option<PathBuf>) -> Box<dyn Reranker> {
    // Check SYNAPSE_RERANKER env first (supports identity / lightgbm:PATH / onnx).
    if std::env::var("SYNAPSE_RERANKER").is_ok() {
        return build_reranker_from_env();
    }
    // Legacy: feature-flag driven fallback (no env set).
    #[cfg(feature = "onnx")]
    {
        info!("onnx feature active — loading OnnxCrossEncoder (BGE-reranker-v2-m3)…");
        match synapse_rerank::onnx::OnnxCrossEncoder::new() {
            Ok(enc) => {
                info!("reranker ready (BGE-reranker-v2-m3)");
                return Box::new(enc);
            }
            Err(e) => {
                warn!("OnnxCrossEncoder init failed ({e}) — falling back to IdentityReranker");
            }
        }
    }
    #[cfg(not(feature = "onnx"))]
    info!("reranker: IdentityReranker (build without --features onnx for real cross-encoder)");
    Box::new(IdentityReranker)
}

fn env_duration_ms(name: &str, default_ms: u64) -> Duration {
    let ms = std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default_ms);
    Duration::from_millis(ms)
}

fn open_store(
    file: &PathBuf,
    license_jwt_path: &Option<PathBuf>,
    pubkey_hex: &str,
) -> Result<Store> {
    #[cfg(feature = "licensed")]
    {
        let jwt_path = license_jwt_path.clone().unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config/synapse/license.jwt")
        });
        if jwt_path.exists() {
            let jwt = match std::fs::read_to_string(&jwt_path) {
                Ok(s) => s.trim().to_owned(),
                Err(e) => {
                    warn!(
                        "failed to read license file {}: {e} — falling back to free tier",
                        jwt_path.display()
                    );
                    return Store::open(file).context("open store (free tier)");
                }
            };
            let pubkey_bytes = match hex::decode(pubkey_hex) {
                Ok(b) if b.len() == 32 => b,
                _ => {
                    warn!(
                        "invalid --license-pubkey (must be 32-byte hex) — falling back to free tier"
                    );
                    return Store::open(file).context("open store (free tier)");
                }
            };
            match synapse_license::verify_license(&jwt, &pubkey_bytes) {
                Ok(license) => {
                    info!(
                        "license verified: customer={} tier={}",
                        license.customer_id, license.tier
                    );
                    let hw_fp = synapse_license::current_hw_fingerprint();
                    // Use the raw JWT bytes as the "signature" material for brain_key derivation.
                    let brain_key = synapse_core::db::derive_brain_key(jwt.as_bytes(), &hw_fp);
                    info!("brain_key derived — opening encrypted store");
                    return Store::open_with_brain_key(file, &brain_key)
                        .context("open encrypted store");
                }
                Err(e) => {
                    warn!("license invalid ({e}) — falling back to free tier (unencrypted)");
                    return Store::open(file).context("open store (free tier)");
                }
            }
        } else {
            info!(
                "no license file found at {} — running free tier",
                jwt_path.display()
            );
        }
    }
    #[cfg(not(feature = "licensed"))]
    let _ = (license_jwt_path, pubkey_hex);
    Store::open(file).context("open store")
}

/// Default brain location: `~/.synapse/brain.db` — shared with synx,
/// synapse-mcp and synapse-ultra so every surface hits the same brain.
/// Falls back to the legacy project-local `./.synapse/brain.db` when no
/// home directory is resolvable.
fn default_brain_path() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".synapse").join("brain.db"))
        .unwrap_or_else(|| PathBuf::from(".synapse/brain.db"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "synapsed=info".into()),
        )
        .init();
    let cli = Cli::parse();
    let file = cli.file.clone().unwrap_or_else(|| {
        let p = default_brain_path();
        // One-line hint when the old project-local brain exists but the new
        // default doesn't — the common "where did my data go" case.
        if std::path::Path::new(".synapse/brain.db").exists() && !p.exists() {
            warn!(
                "./.synapse/brain.db exists but is no longer the default; \
                 using {} — pass `-f ./.synapse/brain.db` to keep the old file",
                p.display()
            );
        }
        p
    });
    if let Some(p) = file.parent() {
        std::fs::create_dir_all(p).ok();
    }

    // Install Prometheus metrics recorder and spawn HTTP server
    let metrics_handle = metrics::MetricsHandle::install()?;
    let metrics_addr = cli.metrics_addr;
    tokio::spawn(metrics::serve(metrics_handle.handle.clone(), metrics_addr));

    let store = open_store(&file, &cli.license_jwt, &cli.license_pubkey)?;
    if let Err(e) = synapse_audit::init_schema(&store.conn) {
        warn!("audit schema init failed: {e}");
    }
    // Keep startup default-alive: bind the socket first, then warm the turbo
    // matrix in the background. Fast reads use the top-level index once ready.
    let ndarray_idx = Arc::new(parking_lot::RwLock::new(None));
    let cache_path = cli.emb_cache.clone().unwrap_or_else(|| {
        let mut p = file.clone();
        let name = p
            .file_name()
            .map(|n| format!(".{}.emb-cache", n.to_string_lossy()))
            .unwrap_or_else(|| ".emb-cache".into());
        p.set_file_name(name);
        p
    });
    let warm_embedder = !cli.lazy_embed;
    let embedder: Option<Box<dyn TextEmbedder>> = None;
    let snap_dir = cli.snap_dir.clone().unwrap_or_else(|| {
        file.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    });
    std::fs::create_dir_all(&snap_dir).ok();
    let reranker: Box<dyn Reranker> = build_reranker(&cli.rerank_model);
    let stats_ttl = env_duration_ms("SYNAPSE_STATS_TTL_MS", DEFAULT_STATS_TTL_MS);
    // Pre-open PRAGMA-tuned read-only Sql conn for analytics ops.
    let sql_deadline = Arc::new(PlMutex::new(Instant::now()));
    let sql_conn = {
        use rusqlite::{Connection, OpenFlags};
        match Connection::open_with_flags(
            &file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        ) {
            Ok(mut c) => {
                let _ = c.pragma_update(None, "mmap_size", 1_073_741_824_i64);
                let _ = c.pragma_update(None, "cache_size", -262_144_i64);
                let _ = c.pragma_update(None, "temp_store", 2_i64);
                configure_sql_sandbox(&mut c, sql_deadline.clone());
                Some(c)
            }
            Err(e) => {
                tracing::warn!("sql_conn pre-open failed: {e}");
                None
            }
        }
    };
    let expected_token = resolve_auth_token(&file);
    let state = Arc::new(State {
        store: PlMutex::new(store),
        expected_token,
        ndarray_idx,
        embedder: Mutex::new(embedder),
        embedder_init: Mutex::new(()),
        reranker,
        db_path: file.clone(),
        cache_path,
        snap_dir,
        max_put_bytes: cli.max_put_bytes,
        sql_conn: PlMutex::new(sql_conn),
        sql_deadline,
        query_cache: PlMutex::new(HashMap::new()),
        db_seen: PlMutex::new(None),
        stats_cache: PlMutex::new(None),
        stats_ttl,
        embed_cache: PlMutex::new(HashMap::new()),
        live_broker: livequery::LiveBroker::new(256),
    });

    // Spawn LiveQuery WebSocket server (P2.2) — shares the daemon token;
    // --no-live disables it entirely.
    if !cli.no_live {
        let live_broker_clone = state.live_broker.clone();
        let live_addr = cli.live_addr;
        let live_token = state.expected_token.clone();
        tokio::spawn(async move {
            livequery::serve(live_broker_clone, live_addr, live_token).await;
        });
    }

    #[cfg(unix)]
    let listener = {
        let _ = std::fs::remove_file(&cli.sock);
        let l = UnixListener::bind(&cli.sock)
            .with_context(|| format!("bind {}", cli.sock.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) =
                std::fs::set_permissions(&cli.sock, std::fs::Permissions::from_mode(0o600))
            {
                warn!("chmod 0600 {} failed: {e}", cli.sock.display());
            }
        }
        l
    };
    #[cfg(not(unix))]
    let listener = {
        let raw = cli
            .sock
            .to_str()
            .context("--sock must be a host:port or port number")?;
        let addr = parse_sock_addr(raw)?;
        if !addr.ip().is_loopback() && !cli.allow_remote {
            anyhow::bail!("refusing non-loopback bind {addr} (pass --allow-remote to override)");
        }
        TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind {addr}"))?
    };
    info!(
        "listening on {} (db={})",
        cli.sock.display(),
        file.display()
    );

    if warm_embedder {
        let warm_state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = warm_state.ensure_embedder().await {
                warn!("background embedder warmup failed: {e}");
            }
        });
    }

    spawn_turbo_warm(state.clone(), file.clone());
    spawn_wal_checkpoint(file.clone());

    // SIGTERM/SIGINT handler — persist ANN sidecar before exit.
    // Saves 5min HNSW rebuild on next start.
    let sig_state = state.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM");
            let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT");
            tokio::select! {
                _ = sigterm.recv() => info!("SIGTERM received"),
                _ = sigint.recv() => info!("SIGINT received"),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .expect("install Ctrl-C handler");
            info!("Ctrl-C received");
        }
        info!("persisting ANN sidecar before exit…");
        #[cfg(feature = "ann-usearch")]
        {
            let store = sig_state.store.lock();
            if let Err(e) = store.flush_ann() {
                tracing::warn!("flush_ann on signal failed: {e}");
            } else {
                info!("ANN sidecar persisted");
            }
        }
        // Final WAL TRUNCATE so the .db file is self-contained for backup/copy.
        {
            let p = sig_state.db_path.clone();
            if let Ok(c) = rusqlite::Connection::open(&p) {
                let _ = c.pragma_update(None, "busy_timeout", 5_000_i64);
                match c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    r.get::<_, i64>(0)
                }) {
                    Ok(0) => info!("wal truncated on exit"),
                    Ok(_) => info!("wal checkpoint on exit busy — wal file remains"),
                    Err(e) => warn!("wal checkpoint on exit failed: {e}"),
                }
            }
        }
        std::process::exit(0);
    });

    let conn_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONNS));
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(p) => p,
            Err(e) => {
                error!("accept: {e}");
                continue;
            }
        };
        let s = state.clone();
        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
            warn!("conn limit {MAX_CONNS} reached — dropping connection");
            continue;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = handle_conn(stream, s).await {
                warn!("conn: {e}");
            }
        });
    }
}

/// The store runs `wal_autocheckpoint=0` (write-stall avoidance), so nothing
/// else bounds WAL growth. This task runs a PASSIVE checkpoint every
/// `SYNAPSE_WAL_CHECKPOINT_SECS` (default 300s) — non-blocking, readers keep
/// their snapshots; a busy WAL is retried next tick.
fn spawn_wal_checkpoint(db_path: PathBuf) {
    let interval = env_duration_ms("SYNAPSE_WAL_CHECKPOINT_MS", 300_000);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.tick().await; // consume the immediate first tick
        loop {
            tick.tick().await;
            let p = db_path.clone();
            let r = tokio::task::spawn_blocking(move || -> rusqlite::Result<(i64, i64, i64)> {
                let c = rusqlite::Connection::open(&p)?;
                c.pragma_update(None, "busy_timeout", 5_000_i64)?;
                c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
            })
            .await;
            match r {
                Ok(Ok((0, log, ckpt))) => {
                    tracing::debug!("wal checkpoint ok (log={log} ckpt={ckpt})")
                }
                Ok(Ok(_)) => tracing::debug!("wal checkpoint busy — retry next tick"),
                Ok(Err(e)) => warn!("wal checkpoint failed: {e}"),
                Err(e) => warn!("wal checkpoint task failed: {e}"),
            }
        }
    });
}

fn spawn_turbo_warm(state: Arc<State>, db_path: PathBuf) {
    tokio::spawn(async move {
        let build = tokio::task::spawn_blocking(move || -> Result<NdArraySearch> {
            use rusqlite::{Connection, OpenFlags};
            let conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )?;
            let _ = conn.pragma_update(None, "mmap_size", 1_073_741_824_i64);
            let _ = conn.pragma_update(None, "cache_size", -262_144_i64);
            let _ = conn.pragma_update(None, "temp_store", 2_i64);
            NdArraySearch::from_connection(&conn).map_err(Into::into)
        })
        .await;
        match build {
            Ok(Ok(idx)) => {
                let len = idx.len();
                *state.ndarray_idx.write() = Some(idx);
                info!("turbo ndarray_search warmed in background: {len} vectors");
            }
            Ok(Err(e)) => warn!("background turbo warmup failed: {e}"),
            Err(e) => warn!("background turbo warmup task failed: {e}"),
        }
    });
}

/// Parse `--sock`/`SYNAPSE_SOCK` on Windows: `host:port` (SocketAddr) or a
/// bare port number (→ `127.0.0.1:port`).
#[cfg(not(unix))]
fn parse_sock_addr(raw: &str) -> Result<SocketAddr> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(port) = raw.parse::<u16>() {
        return Ok(SocketAddr::from(([127, 0, 0, 1], port)));
    }
    Err(anyhow!(
        "invalid --sock `{raw}` (expected host:port or port)"
    ))
}

async fn handle_conn<S>(mut stream: S, state: Arc<State>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let auth_required = state.expected_token.is_some();
    let mut authed = !auth_required; // session-scoped auth state
    loop {
        let mut lenbuf = [0u8; 4];
        match timeout(IDLE_TIMEOUT, stream.read_exact(&mut lenbuf)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return Ok(()),
            Err(_) => return Ok(()),
        }
        let len = u32::from_le_bytes(lenbuf) as usize;
        if len == 0 || len > 256 * 1024 * 1024 {
            return Err(anyhow::anyhow!("bad frame len {len}"));
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await?;
        let req: Request = rmp_serde::from_slice(&buf).context("decode request")?;
        // P2.4 auth gate: require Auth before any op except Ping/Stats/Auth itself.
        let resp = if !authed {
            match &req {
                Request::Ping | Request::Stats | Request::Auth { .. } => {}
                _ => {
                    let r = Response::Err("auth required: send Auth{token}".into());
                    let encoded = rmp_serde::to_vec_named(&r)?;
                    stream
                        .write_all(&(encoded.len() as u32).to_le_bytes())
                        .await?;
                    stream.write_all(&encoded).await?;
                    stream.flush().await?;
                    continue;
                }
            }
            // Process as normal — only a successful Auth flips the session flag.
            let is_auth = matches!(req, Request::Auth { .. });
            let r = dispatch(&state, req).await;
            if is_auth && matches!(r, Response::Ok) {
                authed = true;
            }
            r
        } else {
            dispatch(&state, req).await
        };
        let encoded = rmp_serde::to_vec_named(&resp)?;
        stream
            .write_all(&(encoded.len() as u32).to_le_bytes())
            .await?;
        stream.write_all(&encoded).await?;
        stream.flush().await?;
    }
}

async fn dispatch(state: &State, req: Request) -> Response {
    match req {
        Request::Ping => Response::Pong,
        Request::Put(p) => {
            let t0 = Instant::now();
            let title = p.title.clone();
            let uri = p.uri.clone();
            let result = put_one(state, p).await;
            metrics::record_put(t0.elapsed());
            match result {
                Ok(id) => {
                    audit(state, AuditAction::Write, &format!("doc:{id}"), None);
                    // P2.2 LiveQuery emit
                    state.live_broker.emit(livequery::LiveEvent {
                        op: "Put".into(),
                        id,
                        title,
                        uri,
                        ts: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0),
                    });
                    Response::Id(id)
                }
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::PutBatch(batch) => {
            let t0 = Instant::now();
            let titles: Vec<_> = batch
                .iter()
                .map(|p| (p.title.clone(), p.uri.clone()))
                .collect();
            let result = put_batch(state, batch).await;
            metrics::record_put(t0.elapsed());
            match result {
                Ok(ids) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    for (id, (title, uri)) in ids.iter().zip(titles.iter()) {
                        state.live_broker.emit(livequery::LiveEvent {
                            op: "PutBatch".into(),
                            id: *id,
                            title: title.clone(),
                            uri: uri.clone(),
                            ts: now,
                        });
                    }
                    {
                        let store = state.store.lock();
                        for id in &ids {
                            let _ = synapse_audit::append(
                                &store.conn,
                                "daemon",
                                AuditAction::Write,
                                &format!("doc:{id}"),
                                None,
                                None,
                            );
                        }
                    }
                    Response::Ids(ids)
                }
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::Search {
            mode,
            q,
            limit,
            embed_query,
        } => {
            let mode_str = match mode {
                SearchMode::Lex => "lex",
                SearchMode::Vec => "vec",
                SearchMode::Hybrid => "hybrid",
            };
            let t0 = Instant::now();
            let result = search(state, mode, &q, limit, embed_query).await;
            metrics::record_query(mode_str, t0.elapsed());
            match result {
                Ok(hits) => Response::Hits(hits),
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::SearchScoped {
            mode,
            q,
            limit,
            embed_query,
            scope_key,
            scope_value,
            candidate_limit,
        } => {
            let mode_str = match mode {
                SearchMode::Lex => "lex_scoped",
                SearchMode::Vec => "vec_scoped",
                SearchMode::Hybrid => "hybrid_scoped",
            };
            let t0 = Instant::now();
            let result = search_scoped(
                state,
                mode,
                &q,
                limit,
                embed_query,
                scope_key.as_deref().unwrap_or("scope"),
                &scope_value,
                candidate_limit,
            )
            .await;
            metrics::record_query(mode_str, t0.elapsed());
            match result {
                Ok(hits) => Response::Hits(hits),
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::Stats => {
            if let Some((at, docs, vecs, _max_id)) = *state.stats_cache.lock()
                && at.elapsed() < state.stats_ttl
            {
                return Response::Stats { docs, vecs };
            }
            match state.store.lock().stats() {
                Ok(s) => {
                    metrics::set_doc_count(s.docs);
                    let max_id = current_max_doc_id(state).unwrap_or(s.docs);
                    *state.stats_cache.lock() = Some((Instant::now(), s.docs, s.vecs, max_id));
                    Response::Stats {
                        docs: s.docs,
                        vecs: s.vecs,
                    }
                }
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::Snap { out, level } => {
            let resolved = match sanitize_snap_path(&state.snap_dir, &out) {
                Ok(p) => p,
                Err(e) => return Response::Err(e.to_string()),
            };
            match snap::export(&state.db_path, &resolved, level) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::Shutdown => {
            info!("shutdown requested — persisting ANN sidecar");
            #[cfg(feature = "ann-usearch")]
            {
                let store = state.store.lock();
                let has_ann = store.has_ann();
                let ann_len = store.ann_len();
                info!("has_ann={} ann_len={}", has_ann, ann_len);
                match store.flush_ann() {
                    Ok(()) => info!("flush_ann OK"),
                    Err(e) => tracing::warn!("flush_ann on shutdown failed: {e}"),
                }
            }
            info!("exit 0");
            std::process::exit(0);
        }
        Request::Merge {
            id,
            state: crdt_state,
        } => match state.store.lock().merge_crdt(id, &crdt_state) {
            Ok(()) => {
                audit(state, AuditAction::Write, &format!("merge:{id}"), None);
                clear_query_cache(state);
                Response::Ok
            }
            Err(e) => Response::Err(e.to_string()),
        },
        Request::Delete { id } => match state.store.lock().delete(id) {
            Ok(_) => {
                audit(state, AuditAction::Delete, &format!("doc:{id}"), None);
                clear_query_cache(state);
                Response::Ok
            }
            Err(e) => Response::Err(e.to_string()),
        },
        Request::Timeline { limit, offset } => match state.store.lock().timeline(limit, offset) {
            Ok(docs) => Response::Docs(docs),
            Err(e) => Response::Err(e.to_string()),
        },
        Request::Verify { id, vk } => {
            let arr_result: std::result::Result<[u8; 32], _> = vk.try_into();
            match arr_result {
                Err(_) => Response::Err("vk must be 32 bytes".into()),
                Ok(arr) => match ed25519_dalek::VerifyingKey::from_bytes(&arr) {
                    Err(e) => Response::Err(e.to_string()),
                    Ok(verifying_key) => match state.store.lock().verify(id, &verifying_key) {
                        Ok(()) => Response::Ok,
                        Err(e) => Response::Err(e.to_string()),
                    },
                },
            }
        }
        Request::Embed { text, dim } => {
            match embed_one(state, &text).await {
                Ok(mut vec) => {
                    // Matryoshka truncation: if dim provided and < native, truncate + L2-renorm.
                    if let Some(d) = dim
                        && d < vec.len()
                        && d > 0
                    {
                        vec.truncate(d);
                        let n: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
                        if n > 1e-10 {
                            for x in vec.iter_mut() {
                                *x /= n;
                            }
                        }
                    }
                    Response::Embed { vec }
                }
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::SnapMerge {
            snapshot_path,
            out_path,
            level,
        } => {
            // Both paths must stay inside --snap-dir: out_path is an arbitrary
            // file-write primitive, snapshot_path an arbitrary read.
            let snap_in = match sanitize_snap_path(&state.snap_dir, &snapshot_path) {
                Ok(p) => p,
                Err(e) => return Response::Err(e.to_string()),
            };
            let snap_out = match sanitize_snap_path(&state.snap_dir, &out_path) {
                Ok(p) => p,
                Err(e) => return Response::Err(e.to_string()),
            };
            let db_path = state.db_path.clone();
            let tmp =
                std::env::temp_dir().join(format!("synapse-snap-{}.brainpack", std::process::id()));
            match synapse_core::snap::export(&db_path, &tmp, level)
                .and_then(|_| synapse_core::snap::merge_packs(&tmp, &snap_in, &snap_out, level))
            {
                Ok(_) => {
                    let _ = std::fs::remove_file(&tmp);
                    audit(
                        state,
                        AuditAction::Write,
                        &format!("snapmerge:{snapshot_path}"),
                        None,
                    );
                    Response::Ok
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    Response::Err(e.to_string())
                }
            }
        }
        Request::SearchVec { embedding, limit } => {
            let limit = limit.min(MAX_SEARCH_LIMIT);
            // Hot path: ANN search on the lifted RwLock index (no Store mutex).
            // Multiple concurrent readers proceed in parallel on the 12-core M4 Max.
            let ann_pairs = {
                let guard = state.ndarray_idx.read();
                if let Some(ref idx) = *guard {
                    if !idx.is_empty() {
                        let binary_k = 4096usize.max(limit * 64).min(idx.len());
                        if binary_k < idx.len() {
                            Some(idx.search_cascade(&embedding, limit, binary_k))
                        } else {
                            Some(idx.search(&embedding, limit))
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(pairs) = ann_pairs {
                // Hydrate id→snippet through the read-only SQL connection.
                // This avoids the Store mutex and avoids pulling multi-KB full texts
                // for search result previews.
                let result =
                    tokio::task::block_in_place(|| hydrate_pairs_from_state(state, &pairs));
                match result {
                    Ok(hits) => Response::Hits(hits),
                    Err(e) => Response::Err(e.to_string()),
                }
            } else {
                // Fallback: full store search (index cold or empty).
                let result = tokio::task::block_in_place(|| {
                    let store = state.store.lock();
                    store.search("", SearchMode::Vec, Some(&embedding), limit)
                });
                match result {
                    Ok(hits) => Response::Hits(hits),
                    Err(e) => Response::Err(e.to_string()),
                }
            }
        }
        Request::Rerank {
            query,
            candidates,
            top_k,
        } => match state.reranker.rerank(&query, candidates, top_k) {
            Ok(hits) => Response::Hits(hits),
            Err(e) => Response::Err(e.to_string()),
        },
        Request::BatchSearch { queries } => {
            // Sequential per-query, single roundtrip — saves N socket cycles.
            let mut all = Vec::with_capacity(queries.len());
            for item in queries {
                match search(state, item.mode, &item.q, item.limit, item.embed_query).await {
                    Ok(hits) => all.push(hits),
                    Err(_) => all.push(Vec::new()),
                }
            }
            Response::BatchHits(all)
        }
        Request::UseTenant { name } => {
            // P4.1 simple multi-tenant: validate name + ATTACH read-only.
            // Tenant DBs at ~/.synapse/tenants/{name}.db.
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Response::Err("invalid tenant name (alnum/_/- only)".into());
            }
            let path = format!(
                "{}/.synapse/tenants/{}.db",
                std::env::var("HOME").unwrap_or_default(),
                name
            );
            if !std::path::Path::new(&path).exists() {
                return Response::Err(format!("tenant db not found: {path}"));
            }
            let result: std::result::Result<(), String> = tokio::task::block_in_place(|| {
                let mut g = state.sql_conn.lock();
                if let Some(conn) = g.as_mut() {
                    conn.execute("DETACH DATABASE tenant", []).ok();
                    conn.execute(
                        &format!("ATTACH DATABASE 'file:{}?mode=ro' AS tenant", path),
                        [],
                    )
                    .map_err(|e| e.to_string())?;
                }
                Ok(())
            });
            match result {
                Ok(()) => Response::Ok,
                Err(e) => Response::Err(e),
            }
        }
        Request::Auth { token } => match &state.expected_token {
            Some(k) => {
                // Constant-time compare to thwart timing attacks (basic).
                if subtle_eq(&token, k) {
                    Response::Ok
                } else {
                    Response::Err("invalid token".into())
                }
            }
            None => Response::Ok, // no token resolvable — auth passes (warned at startup)
        },
        Request::Transaction { ops } => {
            // Atomic batch via put_batch (single SQL transaction in store).
            let result = put_batch(state, ops).await;
            match result {
                Ok(ids) => {
                    {
                        let store = state.store.lock();
                        for id in &ids {
                            let _ = synapse_audit::append(
                                &store.conn,
                                "daemon",
                                AuditAction::Write,
                                &format!("tx-doc:{id}"),
                                None,
                                None,
                            );
                        }
                    }
                    Response::Ids(ids)
                }
                Err(e) => Response::Err(e.to_string()),
            }
        }
        Request::Sql { query, params } => {
            // Read-only raw SQL via pooled PRAGMA-tuned conn (avoid per-call open + PRAGMA cost).
            let result: Result<SqlResultRows, String> = tokio::task::block_in_place(|| {
                use rusqlite::types::ValueRef;
                *state.sql_deadline.lock() = Instant::now() + Duration::from_secs(5);
                let guard = state.sql_conn.lock();
                let conn = guard
                    .as_ref()
                    .ok_or_else(|| "sql_conn unavailable".to_string())?;
                let mut stmt = conn.prepare_cached(&query).map_err(|e| e.to_string())?;
                let cols: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
                let n_cols = cols.len();
                let rusq_params: Vec<rusqlite::types::Value> = params
                    .iter()
                    .map(|v| match v {
                        serde_json::Value::Null => rusqlite::types::Value::Null,
                        serde_json::Value::Bool(b) => rusqlite::types::Value::Integer(*b as i64),
                        serde_json::Value::Number(n) => {
                            if let Some(i) = n.as_i64() {
                                rusqlite::types::Value::Integer(i)
                            } else if let Some(f) = n.as_f64() {
                                rusqlite::types::Value::Real(f)
                            } else {
                                rusqlite::types::Value::Null
                            }
                        }
                        serde_json::Value::String(s) => rusqlite::types::Value::Text(s.clone()),
                        _ => rusqlite::types::Value::Text(v.to_string()),
                    })
                    .collect();
                let param_refs: Vec<&dyn rusqlite::ToSql> = rusq_params
                    .iter()
                    .map(|v| v as &dyn rusqlite::ToSql)
                    .collect();
                let mut rows_out = Vec::new();
                let mut rows_iter = stmt
                    .query(rusqlite::params_from_iter(&param_refs))
                    .map_err(|e| e.to_string())?;
                const MAX_SQL_ROWS: usize = 10_000;
                while let Some(row) = rows_iter.next().map_err(|e| e.to_string())? {
                    if rows_out.len() >= MAX_SQL_ROWS {
                        return Err(format!("row cap {MAX_SQL_ROWS} exceeded"));
                    }
                    let mut row_vals = Vec::with_capacity(n_cols);
                    for i in 0..n_cols {
                        let v = row.get_ref(i).map_err(|e| e.to_string())?;
                        row_vals.push(match v {
                            ValueRef::Null => serde_json::Value::Null,
                            ValueRef::Integer(i) => serde_json::Value::from(i),
                            ValueRef::Real(f) => serde_json::Value::from(f),
                            ValueRef::Text(t) => {
                                serde_json::Value::String(String::from_utf8_lossy(t).into_owned())
                            }
                            ValueRef::Blob(b) => {
                                serde_json::Value::String(format!("<blob:{}b>", b.len()))
                            }
                        });
                    }
                    rows_out.push(row_vals);
                }
                Ok((cols, rows_out))
            });
            match result {
                Ok((cols, rows)) => Response::Rows { cols, rows },
                Err(e) => Response::Err(e),
            }
        }
    }
}

/// Append an audit event on the store conn. Audit failure degrades to a
/// warning — the op itself must not fail because the trail is unavailable.
fn audit(state: &State, action: AuditAction, target: &str, meta: Option<&str>) {
    if let Err(e) = synapse_audit::append(
        &state.store.lock().conn,
        "daemon",
        action,
        target,
        None,
        meta,
    ) {
        warn!("audit append failed: {e}");
    }
}

/// Sandbox the raw-Sql connection: authorizer whitelist (read-only: SELECT,
/// READ, FUNCTION, RECURSIVE, TRANSACTION) so `ATTACH`/`PRAGMA`/writes fail,
/// plus a progress handler that interrupts queries past `sql_deadline`.
fn configure_sql_sandbox(conn: &mut rusqlite::Connection, deadline: Arc<PlMutex<Instant>>) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    if let Err(e) = conn.authorizer(Some(|ctx: AuthContext<'_>| {
        match ctx.action {
            AuthAction::Select
            | AuthAction::Read { .. }
            | AuthAction::Function { .. }
            | AuthAction::Recursive
            | AuthAction::Transaction { .. } => Authorization::Allow,
            // Tenant support needs ATTACH — but only read-only URIs confined
            // to ~/.synapse/tenants/. Everything else stays denied.
            AuthAction::Attach { filename } => {
                let ok = filename.starts_with("file:")
                    && filename.contains("mode=ro")
                    && filename.contains("/.synapse/tenants/");
                if ok {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            AuthAction::Detach { database_name, .. } => {
                if database_name == "tenant" {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            _ => Authorization::Deny,
        }
    })) {
        warn!("sql authorizer install failed: {e}");
    }
    if let Err(e) = conn.progress_handler(1_000, Some(move || Instant::now() > *deadline.lock())) {
        warn!("sql progress_handler install failed: {e}");
    }
}

/// Resolve the shared-secret token for socket auth. `SYNAPSE_API_KEY` wins;
/// otherwise a per-brain `auth.token` file (0600) is created next to the DB so
/// auth is on by default without breaking local UX for the owner.
fn resolve_auth_token(db_path: &Path) -> Option<String> {
    if let Ok(k) = std::env::var("SYNAPSE_API_KEY")
        && !k.is_empty()
    {
        return Some(k);
    }
    let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
    let tok_path = dir.join("auth.token");
    if let Ok(t) = std::fs::read_to_string(&tok_path) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    match write_auth_token(&tok_path) {
        Ok(t) => {
            info!("generated auth token at {} (0600)", tok_path.display());
            Some(t)
        }
        Err(e) => {
            warn!(
                "auth token file {} unusable ({e}) — daemon accepts unauthenticated ops",
                tok_path.display()
            );
            None
        }
    }
}

fn write_auth_token(path: &Path) -> std::io::Result<String> {
    use std::io::Write;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(token.as_bytes())?;
    f.write_all(b"\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(token)
}

/// Constant-time equality compare — prevents timing attacks on token check.
fn subtle_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc: u8 = 0;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

async fn embed_one(state: &State, text: &str) -> Result<Vec<f32>> {
    state.ensure_embedder().await?;
    let g = state.embedder.lock().await;
    let e = g.as_ref().expect("embedder present after ensure");
    Ok(e.embed_one(text)?)
}

fn sanitize_snap_path(base: &std::path::Path, out: &str) -> Result<PathBuf> {
    let p = PathBuf::from(out);
    let absolute = if p.is_absolute() { p } else { base.join(p) };
    let canon_base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    // If the file exists, canonicalize it fully — catches symlink escapes
    // inside snap_dir (canonicalizing the parent alone would miss those).
    if absolute.exists() {
        let canon = absolute
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("canonicalize {}: {e}", absolute.display()))?;
        if !canon.starts_with(&canon_base) {
            anyhow::bail!(
                "snap path escapes --snap-dir via symlink ({})",
                canon_base.display()
            );
        }
        return Ok(canon);
    }
    // Canonicalize what we can; canonicalize won't work if file doesn't exist yet, so canonicalize parent.
    let parent = absolute
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no parent"))?;
    let canon_parent = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    if !canon_parent.starts_with(&canon_base) {
        anyhow::bail!("snap path outside --snap-dir ({})", canon_base.display());
    }
    let fname = absolute
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("no filename"))?;
    Ok(canon_parent.join(fname))
}

/// Field-level DoS bounds shared by put_one/put_batch (bd -gqd).
fn check_put_bounds(p: &PutReq, max_put_bytes: usize) -> Result<()> {
    if p.text.len() > max_put_bytes {
        anyhow::bail!("text too large: {} > {}", p.text.len(), max_put_bytes);
    }
    if let Some(t) = &p.title
        && t.len() > MAX_TITLE_BYTES
    {
        anyhow::bail!("title too large: {} > {}", t.len(), MAX_TITLE_BYTES);
    }
    if let Some(u) = &p.uri
        && u.len() > MAX_URI_BYTES
    {
        anyhow::bail!("uri too large: {} > {}", u.len(), MAX_URI_BYTES);
    }
    if let Some(m) = &p.meta
        && m.to_string().len() > MAX_META_BYTES
    {
        anyhow::bail!("meta too large > {}", MAX_META_BYTES);
    }
    Ok(())
}

async fn put_one(state: &State, p: PutReq) -> Result<i64> {
    check_put_bounds(&p, state.max_put_bytes)?;
    let embedding = if let Some(v) = p.embedding.clone() {
        Some(v)
    } else if p.embed {
        state.ensure_embedder().await?;
        let g = state.embedder.lock().await;
        let e = g.as_ref().expect("embedder present");
        Some(e.embed_one(&p.text)?)
    } else {
        None
    };
    let mut req: PutRequest = p.into();
    req.embedding = embedding;
    let id = tokio::task::block_in_place(|| {
        let mut store = state.store.lock();
        store.put(&req)
    })?;
    adjust_stats_cache_after_put(state, id, req.embedding.is_some());
    if let Some(ref emb) = req.embedding {
        update_lifted_ndarray(state, id, emb);
    }
    clear_query_cache(state);
    Ok(id)
}

async fn put_batch(state: &State, batch: Vec<PutReq>) -> Result<Vec<i64>> {
    for r in &batch {
        check_put_bounds(r, state.max_put_bytes)?;
    }
    let need_server_embed: Vec<bool> = batch
        .iter()
        .map(|r| r.embed && r.embedding.is_none())
        .collect();
    let any_embed = need_server_embed.iter().any(|b| *b);
    let server_embeddings = if any_embed {
        state.ensure_embedder().await?;
        let texts: Vec<String> = batch.iter().map(|r| r.text.clone()).collect();
        let g = state.embedder.lock().await;
        let e = g.as_ref().expect("embedder present");
        Some(e.embed_batch(&texts)?)
    } else {
        None
    };
    let reqs: Vec<PutRequest> = batch
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let emb = if let Some(v) = p.embedding.clone() {
                Some(v)
            } else if need_server_embed[i] {
                server_embeddings.as_ref().map(|v| v[i].clone())
            } else {
                None
            };
            let mut r: PutRequest = p.into();
            r.embedding = emb;
            r
        })
        .collect();
    let ids = tokio::task::block_in_place(|| {
        let mut store = state.store.lock();
        store.put_batch(&reqs)
    })?;
    adjust_stats_cache_after_batch(state, &ids, &reqs);
    for (id, req) in ids.iter().zip(reqs.iter()) {
        if let Some(ref emb) = req.embedding {
            update_lifted_ndarray(state, *id, emb);
        }
    }
    clear_query_cache(state);
    Ok(ids)
}

fn update_lifted_ndarray(state: &State, id: i64, embedding: &[f32]) {
    let mut guard = state.ndarray_idx.write();
    let Some(ref mut idx) = *guard else {
        return;
    };
    if let Err(e) = idx.add_row(id, embedding) {
        warn!("lifted ndarray add_row id {id} failed: {e}; invalidating hot index");
        *guard = None;
    }
}

async fn search(
    state: &State,
    mode: SearchMode,
    q: &str,
    limit: usize,
    embed_query: bool,
) -> Result<Vec<synapse_core::Hit>> {
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    if let Some(hits) = get_cached_hits(state, mode, q, limit, embed_query) {
        return Ok(hits);
    }

    let emb = if embed_query {
        if let Some(v) = get_cached_embedding(state, q) {
            Some(v)
        } else {
            state.ensure_embedder().await?;
            let g = state.embedder.lock().await;
            let e = g.as_ref().expect("embedder present");
            let v = e.embed_one(q)?;
            put_cached_embedding(state, q, &v);
            Some(v)
        }
    } else {
        None
    };

    let fast_t0 = std::time::Instant::now();
    if let Some(hits) = tokio::task::block_in_place(|| {
        fast_search_from_state(state, mode, q, emb.as_deref(), limit)
    })? {
        let latency_us = fast_t0.elapsed().as_micros() as u64;
        let cnt = hits.len();
        let top = hits.first().map(|x| x.score).unwrap_or(0.0);
        let log_err = {
            let store = state.store.lock();
            store.log_query(q, mode, latency_us, cnt, top).err()
        };
        if let Some(e) = log_err {
            warn!("query_log insert failed (non-fatal): {e}");
        }
        put_cached_hits(state, mode, q, limit, embed_query, &hits);
        return Ok(hits);
    }

    let t0 = std::time::Instant::now();
    let q_owned = q.to_owned();
    let emb_owned = emb;
    let (hits, latency_us, hit_count, top_score, log_err) = tokio::task::block_in_place(|| {
        let store = state.store.lock();
        let h = store.search(&q_owned, mode, emb_owned.as_deref(), limit)?;
        let lat = t0.elapsed().as_micros() as u64;
        let cnt = h.len();
        let top = h.first().map(|x| x.score).unwrap_or(0.0);
        let lerr = store.log_query(&q_owned, mode, lat, cnt, top).err();
        Ok::<_, synapse_core::Error>((h, lat, cnt, top, lerr))
    })?;
    if let Some(e) = log_err {
        warn!("query_log insert failed (non-fatal): {e}");
    }
    let _ = (latency_us, hit_count, top_score);
    put_cached_hits(state, mode, q, limit, embed_query, &hits);
    Ok(hits)
}

#[allow(clippy::too_many_arguments)]
async fn search_scoped(
    state: &State,
    mode: SearchMode,
    q: &str,
    limit: usize,
    embed_query: bool,
    scope_key: &str,
    scope_value: &str,
    candidate_limit: Option<usize>,
) -> Result<Vec<synapse_core::Hit>> {
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let fetch_k = candidate_limit
        .unwrap_or_else(|| limit.saturating_mul(10))
        .max(limit)
        .min(MAX_SEARCH_LIMIT * 10);
    let scope_key = sanitize_meta_key(scope_key)?;

    let mut candidates = tokio::task::block_in_place(|| {
        scoped_lex_from_state(state, q, &scope_key, scope_value, fetch_k)
    })?;

    if candidates.len() < limit && !matches!(mode, SearchMode::Lex) {
        let global = search(state, mode, q, fetch_k, embed_query).await?;
        let filtered = tokio::task::block_in_place(|| {
            filter_hits_by_meta(state, &global, &scope_key, scope_value)
        })?;
        candidates.extend(filtered);
    }

    Ok(rank_scoped_hits(q, candidates, limit))
}

fn mode_cache_tag(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Lex => "lex",
        SearchMode::Vec => "vec",
        SearchMode::Hybrid => "hybrid",
    }
}

fn search_cache_key(mode: SearchMode, q: &str, limit: usize, embed_query: bool) -> String {
    format!(
        "{}:{}:{}:{}",
        mode_cache_tag(mode),
        limit.max(1),
        embed_query as u8,
        q
    )
}

fn sanitize_meta_key(key: &str) -> Result<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("scope_key must not be empty"));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(anyhow!(
            "scope_key may only contain ASCII letters, digits and underscore"
        ));
    }
    Ok(trimmed.to_string())
}

fn scoped_lex_from_state(
    state: &State,
    q: &str,
    scope_key: &str,
    scope_value: &str,
    limit: usize,
) -> Result<Vec<Hit>> {
    let guard = state.sql_conn.lock();
    let conn = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("sql_conn unavailable"))?;
    let json_path = format!("$.{scope_key}");
    let use_bm25 = should_rank_lex_with_bm25(q);
    if let Some(fts_query) = fts5_loose_match_query(q) {
        let sql = if use_bm25 {
            format!(
                "SELECT d.id,d.uri,d.title,substr(d.text,1,{SEARCH_SNIPPET_CHARS}),bm25(docs_fts) as score
                 FROM docs_fts JOIN docs d ON d.id = docs_fts.rowid
                 WHERE docs_fts MATCH ?1
                   AND d.meta IS NOT NULL AND json_valid(d.meta)
                   AND json_extract(d.meta, ?2) = ?3
                 ORDER BY score LIMIT ?4"
            )
        } else {
            format!(
                "SELECT d.id,d.uri,d.title,substr(d.text,1,{SEARCH_SNIPPET_CHARS}),0.0 as score
                 FROM docs_fts JOIN docs d ON d.id = docs_fts.rowid
                 WHERE docs_fts MATCH ?1
                   AND d.meta IS NOT NULL AND json_valid(d.meta)
                   AND json_extract(d.meta, ?2) = ?3
                 LIMIT ?4"
            )
        };
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(
            params![fts_query, json_path, scope_value, limit as i64],
            |r| {
                let raw_score = r.get::<_, f64>(4)?;
                Ok(Hit {
                    id: r.get(0)?,
                    uri: r.get(1)?,
                    title: r.get(2)?,
                    text: r.get(3)?,
                    score: if use_bm25 { -raw_score } else { raw_score },
                    meta: None,
                    ts: None,
                })
            },
        )?;
        return Ok(rows.collect::<rusqlite::Result<_>>()?);
    }

    let sql = format!(
        "SELECT id,uri,title,substr(text,1,{SEARCH_SNIPPET_CHARS}),0.0 as score
         FROM docs
         WHERE meta IS NOT NULL AND json_valid(meta)
           AND json_extract(meta, ?1) = ?2
         ORDER BY ts DESC, id DESC LIMIT ?3"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![json_path, scope_value, limit as i64], |r| {
        Ok(Hit {
            id: r.get(0)?,
            uri: r.get(1)?,
            title: r.get(2)?,
            text: r.get(3)?,
            score: r.get(4)?,
            meta: None,
            ts: None,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn filter_hits_by_meta(
    state: &State,
    hits: &[Hit],
    scope_key: &str,
    scope_value: &str,
) -> Result<Vec<Hit>> {
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    let guard = state.sql_conn.lock();
    let conn = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("sql_conn unavailable"))?;
    let json_path = format!("$.{scope_key}");
    let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
    let placeholders = (0..ids.len())
        .map(|i| format!("?{}", i + 3))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id FROM docs
         WHERE meta IS NOT NULL AND json_valid(meta)
           AND json_extract(meta, ?1) = ?2
           AND id IN ({placeholders})"
    );
    let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&json_path, &scope_value];
    for id in &ids {
        params_vec.push(id);
    }
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_vec.as_slice(), |r| r.get::<_, i64>(0))?;
    let scoped_ids: std::collections::HashSet<i64> = rows.collect::<rusqlite::Result<_>>()?;
    Ok(hits
        .iter()
        .filter(|hit| scoped_ids.contains(&hit.id))
        .cloned()
        .collect())
}

fn rank_scoped_hits(q: &str, hits: Vec<Hit>, limit: usize) -> Vec<Hit> {
    let terms = query_terms(q);
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::with_capacity(hits.len());
    for hit in hits {
        if seen.insert(hit.id) {
            unique.push(hit);
        }
    }
    unique.sort_by(|a, b| {
        let sa = scoped_hit_score(q, &terms, a);
        let sb = scoped_hit_score(q, &terms, b);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });
    unique.truncate(limit);
    unique
}

fn scoped_hit_score(q: &str, terms: &[String], hit: &Hit) -> f64 {
    let q_lower = q.to_ascii_lowercase();
    let blob = format!(
        "{} {} {}",
        hit.title.as_deref().unwrap_or(""),
        hit.uri.as_deref().unwrap_or(""),
        hit.text
    )
    .to_ascii_lowercase();
    let exact = if blob.contains(&q_lower) { 1000.0 } else { 0.0 };
    let overlap = terms
        .iter()
        .filter(|term| blob.contains(term.as_str()))
        .count() as f64;
    exact + overlap * 10.0 + hit.score
}

fn query_terms(q: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut token = String::new();
    for c in q.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            token.push(c.to_ascii_lowercase());
        } else if token.len() > 1 {
            if seen.insert(token.clone()) {
                terms.push(std::mem::take(&mut token));
            } else {
                token.clear();
            }
        } else {
            token.clear();
        }
        if terms.len() >= 16 {
            break;
        }
    }
    if token.len() > 1 && terms.len() < 16 && seen.insert(token.clone()) {
        terms.push(token);
    }
    terms
}

/// (mtime, len) of brain.db and its -wal sidecar. WAL mode means external
/// writes often touch only the -wal file until a checkpoint, so both are
/// fingerprinted.
#[derive(Clone, Copy, PartialEq)]
struct DbFingerprint {
    m: Option<std::time::SystemTime>,
    l: u64,
    wm: Option<std::time::SystemTime>,
    wl: u64,
}

fn db_fingerprint(db_path: &Path) -> DbFingerprint {
    let stat = |p: &Path| -> (Option<std::time::SystemTime>, u64) {
        std::fs::metadata(p)
            .map(|m| (m.modified().ok(), m.len()))
            .unwrap_or_default()
    };
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let (m, l) = stat(db_path);
    let (wm, wl) = stat(Path::new(&wal_os));
    DbFingerprint { m, l, wm, wl }
}

fn get_cached_hits(
    state: &State,
    mode: SearchMode,
    q: &str,
    limit: usize,
    embed_query: bool,
) -> Option<Vec<Hit>> {
    let fp = db_fingerprint(&state.db_path);
    {
        let mut seen = state.db_seen.lock();
        if *seen != Some(fp) {
            *seen = Some(fp);
            drop(seen);
            state.query_cache.lock().clear();
            return None;
        }
    }
    let key = search_cache_key(mode, q, limit, embed_query);
    state.query_cache.lock().get(&key).cloned()
}

fn put_cached_hits(
    state: &State,
    mode: SearchMode,
    q: &str,
    limit: usize,
    embed_query: bool,
    hits: &[Hit],
) {
    let key = search_cache_key(mode, q, limit, embed_query);
    let mut cache = state.query_cache.lock();
    if cache.len() >= QUERY_CACHE_MAX {
        cache.clear();
    }
    cache.insert(key, hits.to_vec());
}

fn get_cached_embedding(state: &State, q: &str) -> Option<Vec<f32>> {
    state.embed_cache.lock().get(q).cloned()
}

fn put_cached_embedding(state: &State, q: &str, embedding: &[f32]) {
    let mut cache = state.embed_cache.lock();
    if cache.len() >= EMBED_CACHE_MAX {
        cache.clear();
    }
    cache.insert(q.to_string(), embedding.to_vec());
}

fn clear_query_cache(state: &State) {
    state.query_cache.lock().clear();
}

fn adjust_stats_cache_after_put(state: &State, id: i64, has_vec: bool) {
    let mut cache = state.stats_cache.lock();
    if let Some((at, docs, vecs, max_id)) = cache.as_mut() {
        *at = Instant::now();
        if id > *max_id {
            *docs += 1;
            *vecs += i64::from(has_vec);
            *max_id = id;
        }
    }
}

fn adjust_stats_cache_after_batch(state: &State, ids: &[i64], reqs: &[PutRequest]) {
    let mut cache = state.stats_cache.lock();
    if let Some((at, docs, vecs, max_id)) = cache.as_mut() {
        *at = Instant::now();
        for (id, req) in ids.iter().zip(reqs.iter()) {
            if *id > *max_id {
                *docs += 1;
                *vecs += i64::from(req.embedding.is_some());
                *max_id = *id;
            }
        }
    }
}

fn current_max_doc_id(state: &State) -> Result<i64> {
    let guard = state.sql_conn.lock();
    let conn = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("sql_conn unavailable"))?;
    Ok(conn.query_row("SELECT COALESCE(MAX(id),0) FROM docs", [], |r| r.get(0))?)
}

fn fast_search_from_state(
    state: &State,
    mode: SearchMode,
    q: &str,
    emb: Option<&[f32]>,
    limit: usize,
) -> Result<Option<Vec<Hit>>> {
    if std::env::var("SYNAPSE_DISABLE_FAST_SEARCH").ok().as_deref() == Some("1") {
        return Ok(None);
    }
    let limit = limit.max(1);
    let k = limit.saturating_mul(3).max(limit);
    match mode {
        SearchMode::Lex => Ok(fast_lex_from_state(state, q, limit)?
            .map(Some)
            .unwrap_or(None)),
        SearchMode::Vec => {
            let Some(emb) = emb else {
                return Ok(None);
            };
            fast_vec_from_state(state, emb, limit)
        }
        SearchMode::Hybrid => {
            let Some(emb) = emb else {
                return Ok(None);
            };
            let lex = fast_lex_from_state(state, q, k)?.unwrap_or_default();
            let vec = fast_vec_from_state(state, emb, k)?.unwrap_or_default();
            if lex.is_empty() && vec.is_empty() {
                Ok(None)
            } else {
                Ok(Some(rrf_merge_neon(lex, vec, limit)))
            }
        }
    }
}

fn fast_lex_from_state(state: &State, q: &str, limit: usize) -> Result<Option<Vec<Hit>>> {
    let Some(fts_query) = fts5_match_query(q) else {
        return Ok(Some(Vec::new()));
    };
    let guard = state.sql_conn.lock();
    let Some(conn) = guard.as_ref() else {
        return Ok(None);
    };
    let use_bm25 = should_rank_lex_with_bm25(q);
    let sql = if use_bm25 {
        format!(
            "SELECT d.id,d.uri,d.title,substr(d.text,1,{SEARCH_SNIPPET_CHARS}),bm25(docs_fts) as score
             FROM docs_fts JOIN docs d ON d.id = docs_fts.rowid
             WHERE docs_fts MATCH ?1
             ORDER BY score LIMIT ?2"
        )
    } else {
        format!(
            "SELECT d.id,d.uri,d.title,substr(d.text,1,{SEARCH_SNIPPET_CHARS}),0.0 as score
             FROM docs_fts JOIN docs d ON d.id = docs_fts.rowid
             WHERE docs_fts MATCH ?1
             LIMIT ?2"
        )
    };
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![fts_query, limit as i64], |r| {
        let raw_score = r.get::<_, f64>(4)?;
        Ok(Hit {
            id: r.get(0)?,
            uri: r.get(1)?,
            title: r.get(2)?,
            text: r.get(3)?,
            score: if use_bm25 { -raw_score } else { raw_score },
            meta: None,
            ts: None,
        })
    })?;
    Ok(Some(rows.collect::<rusqlite::Result<_>>()?))
}

fn fts5_match_query(q: &str) -> Option<String> {
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c.is_ascii_whitespace())
    {
        return Some(trimmed.to_string());
    }

    let mut tokens = Vec::new();
    let mut token = String::new();
    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            token.push(c);
        } else if token.len() > 1 {
            tokens.push(std::mem::take(&mut token));
        } else {
            token.clear();
        }
        if tokens.len() >= 16 {
            break;
        }
    }
    if token.len() > 1 && tokens.len() < 16 {
        tokens.push(token);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(
            tokens
                .into_iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR "),
        )
    }
}

fn fts5_loose_match_query(q: &str) -> Option<String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    for c in q.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            token.push(c);
        } else if token.len() > 1 {
            tokens.push(std::mem::take(&mut token));
        } else {
            token.clear();
        }
        if tokens.len() >= 16 {
            break;
        }
    }
    if token.len() > 1 && tokens.len() < 16 {
        tokens.push(token);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(
            tokens
                .into_iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR "),
        )
    }
}

fn should_rank_lex_with_bm25(q: &str) -> bool {
    let mut token_count = 0usize;
    for token in q.split_whitespace() {
        if token.chars().any(|c| c.is_ascii_alphanumeric()) {
            token_count += 1;
            if token_count > 1 {
                return true;
            }
        }
    }
    false
}

fn fast_vec_from_state(state: &State, emb: &[f32], limit: usize) -> Result<Option<Vec<Hit>>> {
    let pairs = {
        let guard = state.ndarray_idx.read();
        let Some(ref idx) = *guard else {
            return Ok(None);
        };
        if idx.is_empty() {
            return Ok(None);
        }
        let binary_k = 4096usize.max(limit * 64).min(idx.len());
        if binary_k < idx.len() {
            idx.search_cascade(emb, limit, binary_k)
        } else {
            idx.search(emb, limit)
        }
    };
    if pairs.is_empty() {
        return Ok(None);
    }
    hydrate_pairs_from_state(state, &pairs).map(Some)
}

fn hydrate_pairs_from_state(state: &State, pairs: &[(i64, f32)]) -> Result<Vec<Hit>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let guard = state.sql_conn.lock();
    let conn = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("sql_conn unavailable"))?;
    let placeholders = (0..pairs.len())
        .map(|i| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id,uri,title,substr(text,1,{SEARCH_SNIPPET_CHARS}) FROM docs WHERE id IN ({placeholders})"
    );
    let ids: Vec<i64> = pairs.iter().map(|(id, _)| *id).collect();
    let params_iter: Vec<&dyn rusqlite::ToSql> =
        ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut by_id: DocProjectionMap = Default::default();
    let rows = stmt.query_map(params_iter.as_slice(), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (id, uri, title, text) = row?;
        by_id.insert(id, (uri, title, text));
    }
    let mut out = Vec::with_capacity(pairs.len());
    for (id, dist) in pairs {
        if let Some((uri, title, text)) = by_id.remove(id) {
            out.push(Hit {
                id: *id,
                uri,
                title,
                text,
                score: 1.0_f64 / (1.0_f64 + *dist as f64),
                meta: None,
                ts: None,
            });
        }
    }
    Ok(out)
}
