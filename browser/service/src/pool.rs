//! `eidolon-browser --pool`: starts browser instances on demand and holds the
//! machine's memory line.
//!
//! ```text
//! GET  /health                     no auth: instances live, memory, the guard's verdict
//! POST /ensure   {"instance": n}   start instance n if it is not running -> {"port": ...}
//! POST /release  {"instance": n}   SIGTERM it, and record what it cost
//! GET  /usage                      auth: per-instance calls, RSS, idle, headroom
//! ```
//!
//! Instance 1 is the plugin's own service on 8090 and is never touched here.
//! Instance `n >= 2` listens on `8093 + n` and shares instance 1's token file,
//! so a new instance needs no new token and no new grant.
//!
//! `EIDOLON_POOL_MAX` defaults to 0, no cap. The memory guard is always on: the
//! pool may not exceed `EIDOLON_POOL_MEM_PCT` of MemTotal, and nothing is
//! spawned that would leave less than `EIDOLON_POOL_RESERVE_MB` available.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State as Extract;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::{get, post};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

/// Instance `n` listens here: 2 -> 8095, as the tools map it.
pub const BASE_PORT: u16 = 8093;
const DEFAULT_PORT: u16 = 8094;

/// Cost assumed for an instance before any is measured (~1.5 GB observed). The
/// guard re-estimates from the largest live instance.
const DEFAULT_EST_MB: u64 = 1600;

/// One live instance.
struct Live {
    pid: u32,
    port: u16,
    started: SystemTime,
    /// Calls served at spawn time, so the ledger reports what a run cost.
    calls_at_spawn: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// `0` is no cap; the memory guard is the ceiling.
    pub max: usize,
    /// Pool process trees may not exceed this share of MemTotal.
    pub mem_pct: u64,
    /// Never spawn what would leave less than this much available.
    pub reserve_mb: u64,
    pub idle: Duration,
    pub spawn_per_min: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            max: 0,
            mem_pct: 70,
            reserve_mb: 2048,
            idle: Duration::from_secs(900),
            spawn_per_min: 6,
        }
    }
}

/// The one decision worth unit-testing: a pure function of numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// `EIDOLON_POOL_MAX` was reached.
    AtCap,
    /// The pool's share of MemTotal is spent.
    OverMemory,
    /// A spawn would eat the reserve kept for everything else.
    BelowReserve,
}

pub fn admit(
    live: usize,
    pool_mb: u64,
    est_mb: u64,
    total_mb: u64,
    avail_mb: u64,
    s: &Settings,
) -> Verdict {
    if s.max > 0 && live >= s.max {
        return Verdict::AtCap;
    }
    let ceiling = total_mb.saturating_mul(s.mem_pct.min(100)) / 100;
    if pool_mb.saturating_add(est_mb) > ceiling {
        return Verdict::OverMemory;
    }
    if avail_mb < s.reserve_mb.saturating_add(est_mb) {
        return Verdict::BelowReserve;
    }
    Verdict::Allow
}

/// `(MemTotal, MemAvailable)` in MB, from `/proc/meminfo`.
pub fn meminfo_mb() -> (u64, u64) {
    let mut total = 0;
    let mut avail = 0;
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let key = it.next().unwrap_or("");
            let kb: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            match key {
                "MemTotal:" => total = kb / 1024,
                "MemAvailable:" => avail = kb / 1024,
                _ => {}
            }
        }
    }
    (total, avail)
}

fn rss_mb(pid: u32) -> u64 {
    // statm field 2: resident pages, 4 KiB each.
    std::fs::read_to_string(format!("/proc/{pid}/statm"))
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
        })
        .map(|pages| pages * 4 / 1024)
        .unwrap_or(0)
}

fn ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The fields after `comm`, which may itself contain spaces and parentheses.
    let tail = &stat[stat.rfind(')')? + 1..];
    tail.split_whitespace().nth(1)?.parse().ok()
}

/// RSS of a process and every descendant: the service, Chromium, its renderers.
pub fn tree_mb(pid: u32) -> u64 {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(p) = name.parse::<u32>() else { continue };
            if let Some(parent) = ppid(p) {
                children.entry(parent).or_default().push(p);
            }
        }
    }
    let mut total = 0;
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        total += rss_mb(p);
        if let Some(kids) = children.get(&p) {
            stack.extend(kids.iter().copied());
        }
    }
    total
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

pub fn port_for(instance: u32) -> u16 {
    BASE_PORT + instance as u16
}

struct Pool {
    exe: PathBuf,
    settings: Settings,
    token: String,
    /// The instances' token: `/stats` needs it, and every instance shares the file.
    instance_token: String,
    instance_token_file: PathBuf,
    ledger: PathBuf,
    live: Mutex<HashMap<u32, Live>>,
    spawns: Mutex<Vec<Instant>>,
}

/// Entry point. Shares `main`'s runtime rather than blocking a new one inside it.
pub async fn run() -> Result<(), String> {
    serve().await
}

async fn serve() -> Result<(), String> {
    let settings = Settings {
        max: env_u64("EIDOLON_POOL_MAX").unwrap_or(0) as usize,
        mem_pct: env_u64("EIDOLON_POOL_MEM_PCT").unwrap_or(Settings::default().mem_pct),
        reserve_mb: env_u64("EIDOLON_POOL_RESERVE_MB").unwrap_or(Settings::default().reserve_mb),
        idle: Duration::from_secs(env_u64("EIDOLON_POOL_IDLE_S").unwrap_or(900)),
        spawn_per_min: env_u64("EIDOLON_POOL_SPAWN_PER_MIN").unwrap_or(6) as u32,
    };
    let port: u16 = env_u64("EIDOLON_POOL_PORT").unwrap_or(DEFAULT_PORT as u64) as u16;
    let pool_token_file = std::env::var_os("EIDOLON_POOL_TOKEN_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config/eidolon/browser-pool.token"));
    let instance_token_file = std::env::var_os("EIDOLON_BROWSER_TOKEN_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config/eidolon/browser.token"));
    let ledger = std::env::var_os("EIDOLON_POOL_LEDGER")
        .map(PathBuf::from)
        .unwrap_or_else(|| cache().join("eidolon/browser-pool/usage.jsonl"));

    let token = crate::load_token(&pool_token_file)?;
    // One token file for every instance: one grant, whatever n becomes.
    let instance_token = crate::load_token(&instance_token_file)?;
    let exe = std::env::current_exe().map_err(|e| format!("could not find my own binary: {e}"))?;

    let pool = Arc::new(Pool {
        exe,
        settings,
        token,
        instance_token,
        instance_token_file,
        ledger,
        live: Mutex::new(HashMap::new()),
        spawns: Mutex::new(Vec::new()),
    });

    let reaper = pool.clone();
    tokio::spawn(async move { reap_loop(reaper).await });

    let router = Router::new()
        .route("/health", get(health))
        .route("/ensure", post(ensure))
        .route("/release", post(release))
        .route("/usage", get(usage))
        .with_state(pool.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("could not listen on 127.0.0.1:{port}: {e}"))?;
    println!("browser pool on http://127.0.0.1:{port}");
    axum::serve(listener, router)
        .with_graceful_shutdown(crate::shutdown())
        .await
        .map_err(|e| e.to_string())?;
    // Do not leave browsers behind for a supervisor that was asked to stop.
    let orphans: Vec<(u32, Live)> = pool
        .live
        .lock()
        .await
        .drain()
        .map(|(i, l)| (i, Live { pid: l.pid, port: l.port, started: l.started, calls_at_spawn: l.calls_at_spawn }))
        .collect();
    for (instance, l) in orphans {
        stop(pool.clone(), instance, l, "supervisor stopped").await;
    }
    Ok(())
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn cache() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cache"))
}

impl Pool {
    fn authorised(&self, headers: &HeaderMap) -> bool {
        let supplied = headers
            .get("authorization")
            .map_or(&[][..], |v| v.as_bytes());
        let expected = format!("Bearer {}", self.token);
        bool::from(supplied.ct_eq(expected.as_bytes()))
    }

    /// This instance's own usage, from its `/stats`.
    async fn stats(&self, port: u16) -> Option<Value> {
        http_json(port, Some(&self.instance_token), "GET", "/stats", None)
            .await
            .ok()
    }

    fn spawn_instance(&self, instance: u32) -> Result<Live, String> {
        let port = port_for(instance);
        let log_dir = self.ledger.parent().unwrap_or(Path::new("/tmp")).to_path_buf();
        let _ = std::fs::create_dir_all(&log_dir);
        let log = log_dir.join(format!("instance-{instance}.log"));
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| format!("{}: {e}", log.display()))?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let child = Command::new(&self.exe)
            .env("EIDOLON_SERVICE_PORT", port.to_string())
            .env("EIDOLON_BROWSER_TOKEN_FILE", &self.instance_token_file)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", self.exe.display()))?;
        Ok(Live {
            pid: child.id(),
            port,
            started: SystemTime::now(),
            calls_at_spawn: 0,
        })
    }

    fn ledger_row(&self, row: Value) {
        use std::io::Write;
        if let Some(dir) = self.ledger.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.ledger)
        {
            let _ = writeln!(f, "{row}");
        }
    }

    /// Pool footprint now, and what one more instance would cost.
    async fn footprint(&self) -> (u64, u64, usize) {
        let live = self.live.lock().await;
        let mut pool_mb = 0;
        let mut biggest = 0;
        for l in live.values() {
            let mb = tree_mb(l.pid);
            pool_mb += mb;
            biggest = biggest.max(mb);
        }
        let est = if biggest > 0 { biggest } else { DEFAULT_EST_MB };
        (pool_mb, est, live.len())
    }
}

async fn health(Extract(pool): Extract<Arc<Pool>>) -> Json<Value> {
    let (pool_mb, est, live) = pool.footprint().await;
    let (total, avail) = meminfo_mb();
    Json(json!({
        "status": "ok",
        "instances": live,
        "guard": {
            "pool_mb": pool_mb,
            "estimate_mb": est,
            "total_mb": total,
            "available_mb": avail,
            "mem_pct": pool.settings.mem_pct,
            "reserve_mb": pool.settings.reserve_mb,
            "max": pool.settings.max,
            "verdict": format!("{:?}", admit(live, pool_mb, est, total, avail, &pool.settings)),
        },
    }))
}

async fn ensure(
    Extract(pool): Extract<Arc<Pool>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    if !pool.authorised(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "bad token" })));
    }
    let Some(instance) = body_instance(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "ensure needs {\"instance\": n} with n >= 2" })),
        );
    };
    if instance < 2 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "instance 1 is the plugin's own service on 8090 -- `eidolon plugins service start browser`, not the pool",
            })),
        );
    }

    let mut live = pool.live.lock().await;
    if let Some(l) = live.get(&instance) {
        if alive(l.pid) {
            return (StatusCode::OK, Json(json!({ "ok": true, "result": { "port": l.port, "started": false } })));
        }
    }
    live.remove(&instance);

    // Rate-limit spawning: a runaway caller must not create a hundred browsers.
    {
        let mut spawns = pool.spawns.lock().await;
        spawns.retain(|t| t.elapsed() < Duration::from_secs(60));
        if spawns.len() >= pool.settings.spawn_per_min as usize {
            let waited = spawns
                .first()
                .map(|t| 60u64.saturating_sub(t.elapsed().as_secs()))
                .unwrap_or(0);
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "ok": false,
                    "error": format!(
                        "spawning is rate-limited to {} per minute; retry in {waited}s",
                        pool.settings.spawn_per_min
                    ),
                })),
            );
        }
    }

    let (pool_mb, est, count) = {
        let mut pool_mb = 0;
        let mut biggest = 0;
        for l in live.values() {
            let mb = tree_mb(l.pid);
            pool_mb += mb;
            biggest = biggest.max(mb);
        }
        (pool_mb, if biggest > 0 { biggest } else { DEFAULT_EST_MB }, live.len())
    };
    let (total, avail) = meminfo_mb();
    match admit(count, pool_mb, est, total, avail, &pool.settings) {
        Verdict::Allow => {}
        verdict => {
            let (code, why) = match verdict {
                Verdict::AtCap => (
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("EIDOLON_POOL_MAX is {} and {count} instances are live", pool.settings.max),
                ),
                Verdict::OverMemory => (
                    StatusCode::INSUFFICIENT_STORAGE,
                    format!(
                        "memory guard: the pool holds {pool_mb} MB, one more instance is ~{est} MB, \
                         and EIDOLON_POOL_MEM_PCT is {}% of {total} MB",
                        pool.settings.mem_pct
                    ),
                ),
                _ => (
                    StatusCode::INSUFFICIENT_STORAGE,
                    format!(
                        "memory guard: {avail} MB available, reserve is {} MB and one more instance is ~{est} MB",
                        pool.settings.reserve_mb
                    ),
                ),
            };
            return (code, Json(json!({ "ok": false, "error": why })));
        }
    }

    let spawned = match pool.spawn_instance(instance) {
        Ok(l) => l,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e })));
        }
    };
    let port = spawned.port;
    let pid = spawned.pid;

    // Readiness: the /health poll the plugin's own `service start` uses.
    let mut up = false;
    for _ in 0..120 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !alive(pid) {
            break;
        }
        if http_json(port, None, "GET", "/health", None).await.is_ok() {
            up = true;
            break;
        }
    }
    if !up {
        let _ = Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "error": format!(
                    "instance {instance} did not answer on 127.0.0.1:{port} within 30s; see {}",
                    pool.ledger.parent().map(|p| p.join(format!("instance-{instance}.log")).display().to_string()).unwrap_or_default()
                ),
            })),
        );
    }

    let calls = pool
        .stats(port)
        .await
        .and_then(|v| v.get("calls").and_then(Value::as_u64))
        .unwrap_or(0);
    let live_record = Live { calls_at_spawn: calls, ..spawned };
    live.insert(instance, live_record);
    pool.spawns.lock().await.push(Instant::now());
    let (pool_mb, _, _) = {
        let mut pool_mb = 0;
        for l in live.values() {
            pool_mb += tree_mb(l.pid);
        }
        (pool_mb, 0, 0)
    };
    pool.ledger_row(json!({
        "event": "spawned",
        "instance": instance,
        "port": port,
        "pid": pid,
        "at": now_secs(),
        "pool_mb": pool_mb,
        "available_mb": avail,
    }));
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "result": {
                "port": port,
                "pid": pid,
                "started": true,
                "pool_mb": pool_mb,
                "available_mb": avail,
            },
        })),
    )
}

async fn release(
    Extract(pool): Extract<Arc<Pool>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    if !pool.authorised(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "bad token" })));
    }
    let Some(instance) = body_instance(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "release needs {\"instance\": n} with n >= 2" })),
        );
    };
    let mut live = pool.live.lock().await;
    let Some(l) = live.remove(&instance) else {
        return (StatusCode::OK, Json(json!({ "ok": true, "result": { "released": false } })));
    };
    stop(pool.clone(), instance, l, "released").await;
    (StatusCode::OK, Json(json!({ "ok": true, "result": { "released": true } })))
}

async fn usage(Extract(pool): Extract<Arc<Pool>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if !pool.authorised(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "bad token" })));
    }
    let live = pool.live.lock().await;
    let mut rows = Vec::new();
    let mut pool_mb = 0;
    for (instance, l) in live.iter() {
        let mb = tree_mb(l.pid);
        pool_mb += mb;
        let stats = pool.stats(l.port).await;
        let calls = stats.as_ref().and_then(|v| v.get("calls").and_then(Value::as_u64)).unwrap_or(0);
        let last = stats
            .as_ref()
            .and_then(|v| v.get("last_call_unix").and_then(Value::as_u64))
            .filter(|t| *t > 0);
        // Never called: idle since it started, not since 1970.
        let idle_s = match last {
            Some(t) => unix_now().saturating_sub(t),
            None => l.started.elapsed().map(|d| d.as_secs()).unwrap_or(0),
        };
        rows.push(json!({
            "instance": instance,
            "port": l.port,
            "pid": l.pid,
            "uptime_s": l.started.elapsed().map(|d| d.as_secs()).unwrap_or(0),
            "calls": calls.saturating_sub(l.calls_at_spawn),
            "calls_total": calls,
            "idle_s": idle_s,
            "rss_mb": mb,
        }));
    }
    let (total, avail) = meminfo_mb();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "result": {
                "instances": rows,
                "pool_mb": pool_mb,
                "guard": {
                    "mem_pct": pool.settings.mem_pct,
                    "reserve_mb": pool.settings.reserve_mb,
                    "max": pool.settings.max,
                    "total_mb": total,
                    "available_mb": avail,
                    "ceiling_mb": total * pool.settings.mem_pct / 100,
                },
                "ledger": pool.ledger.display().to_string(),
            },
        })),
    )
}

async fn reap_loop(pool: Arc<Pool>) {
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let snapshot: Vec<(u32, Live)> = {
            let live = pool.live.lock().await;
            live.iter().map(|(i, l)| (*i, Live { pid: l.pid, port: l.port, started: l.started, calls_at_spawn: l.calls_at_spawn })).collect()
        };
        for (instance, l) in snapshot {
            if !alive(l.pid) {
                pool.live.lock().await.remove(&instance);
                pool.ledger_row(json!({
                    "event": "exited",
                    "instance": instance,
                    "port": l.port,
                    "pid": l.pid,
                    "at": now_secs(),
                    "uptime_s": l.started.elapsed().map(|d| d.as_secs()).unwrap_or(0),
                }));
                continue;
            }
            let last = pool
                .stats(l.port)
                .await
                .and_then(|v| v.get("last_call_unix").and_then(Value::as_u64))
                .filter(|t| *t > 0);
            // No call yet: idle since spawn. A zero read as a timestamp would reap
            // the instance before its first caller arrived.
            let idle_s = match last {
                Some(t) => unix_now().saturating_sub(t),
                None => l.started.elapsed().map(|d| d.as_secs()).unwrap_or(0),
            };
            if pool.settings.idle.as_secs() > 0 && idle_s >= pool.settings.idle.as_secs() {
                let removed = pool.live.lock().await.remove(&instance);
                if let Some(l) = removed {
                    stop(pool.clone(), instance, l, "idle").await;
                }
            }
        }
    }
}

async fn stop(pool: Arc<Pool>, instance: u32, l: Live, reason: &str) {
    let stats = pool.stats(l.port).await;
    let calls = stats.as_ref().and_then(|v| v.get("calls").and_then(Value::as_u64)).unwrap_or(0);
    let _ = Command::new("kill").arg("-TERM").arg(l.pid.to_string()).status();
    // The instance removes its own profile on the way out; give it the chance.
    for _ in 0..40 {
        if !alive(l.pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if alive(l.pid) {
        let _ = Command::new("kill").arg("-KILL").arg(l.pid.to_string()).status();
    }
    pool.ledger_row(json!({
        "event": "reaped",
        "reason": reason,
        "instance": instance,
        "port": l.port,
        "pid": l.pid,
        "at": now_secs(),
        "uptime_s": l.started.elapsed().map(|d| d.as_secs()).unwrap_or(0),
        "calls": calls.saturating_sub(l.calls_at_spawn),
    }));
}

fn body_instance(body: &Bytes) -> Option<u32> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v.get("instance")
        .and_then(Value::as_u64)
        .filter(|n| *n >= 1 && *n <= u16::MAX as u64 - BASE_PORT as u64)
        .map(|n| n as u32)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix seconds, as the string the ledger writes: sortable, no date dependency.
fn now_secs() -> String {
    format!("{}", unix_now())
}

/// One request to a loopback service: small enough not to want a client crate.
async fn http_json(
    port: u16,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<Value, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| format!("connect to 127.0.0.1:{port} timed out"))?
    .map_err(|e| format!("connect to 127.0.0.1:{port}: {e}"))?;
    let body = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write to 127.0.0.1:{port}: {e}"))?;
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw))
        .await
        .map_err(|_| format!("127.0.0.1:{port} did not answer"))?
        .map_err(|e| format!("read from 127.0.0.1:{port}: {e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("127.0.0.1:{port} sent no HTTP response"))?;
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let value: Value = serde_json::from_str(body).map_err(|e| format!("127.0.0.1:{port} sent {e}"))?;
    if status != 200 {
        return Err(value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("refused")
            .to_string());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(max: usize, pct: u64, reserve: u64) -> Settings {
        Settings { max, mem_pct: pct, reserve_mb: reserve, ..Settings::default() }
    }

    #[test]
    fn ports_match_the_mapping_the_tools_have_always_used() {
        assert_eq!(port_for(2), 8095);
        assert_eq!(port_for(3), 8096);
        assert_eq!(port_for(5), 8098);
        // Unbounded means the formula keeps going, and stops before it wraps.
        assert_eq!(port_for(20), 8113);
    }

    #[test]
    fn no_cap_by_default_is_the_machines_memory_that_decides() {
        let unlimited = s(0, 70, 2048);
        // 15 GB box, a fresh pool, 1.6 GB estimate.
        assert_eq!(admit(0, 0, 1600, 15258, 12000, &unlimited), Verdict::Allow);
        assert_eq!(admit(10, 4000, 1600, 15258, 12000, &unlimited), Verdict::Allow);
    }

    #[test]
    fn the_memory_guard_stops_the_pool_at_the_share_it_was_given() {
        let guard = s(0, 70, 0);
        // 70% of 15258 is 10680: at 9000 MB + 1600 the next one crosses it.
        assert_eq!(admit(6, 9000, 1600, 15258, 8000, &guard), Verdict::Allow);
        assert_eq!(admit(7, 9200, 1600, 15258, 8000, &guard), Verdict::OverMemory);
    }

    #[test]
    fn the_reserve_is_the_other_wall() {
        let guard = s(0, 95, 2048);
        // 4000 available - 1600 still leaves 2400, over the 2048 reserve.
        assert_eq!(admit(2, 2000, 1600, 15258, 4000, &guard), Verdict::Allow);
        // 2500 available - 1600 would leave 900, under the 2048 reserve.
        assert_eq!(admit(2, 2000, 1600, 15258, 2500, &guard), Verdict::BelowReserve);
    }

    #[test]
    fn a_configured_cap_still_binds() {
        let capped = s(4, 70, 0);
        assert_eq!(admit(3, 100, 1600, 15258, 12000, &capped), Verdict::Allow);
        assert_eq!(admit(4, 100, 1600, 15258, 12000, &capped), Verdict::AtCap);
    }

    #[test]
    fn meminfo_reads_a_real_machine() {
        let (total, avail) = meminfo_mb();
        assert!(total > 0, "MemTotal should be readable");
        assert!(avail <= total);
    }
}
