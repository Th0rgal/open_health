//! `oura dashboard` — a local web health dashboard following
//! `notes/dashboard-v2-brainstorm.md`.
//!
//! Rust owns the DB + every non-model calculation (per-night HRV/RHR/skin-temp,
//! SpO2 % via Oura's calibration, device/data-health, baselines + deltas, the
//! digest) and the HTTP server. The torch models (sleep hypnogram, activity, CVA)
//! run through the Python runners, shelled out exactly like `oura sessions`. All
//! data stays on this machine.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use oura_summary::{
    bedtime_overrides_path, feature_modes_path, profile_path, write_bedtime_override, ModelInputs,
    ModelOutputs, ModelRunner,
};
// Re-exported so `dashboard::Demographics` (main.rs) and the profile/feature
// handlers keep working after the summary logic moved into `oura-summary`.
pub use oura_summary::{read_profile, write_feature_mode, write_profile, Demographics};

const INDEX_HTML: &str = include_str!("../../../dashboard/web/index.html");
const STYLES_CSS: &str = include_str!("../../../dashboard/web/styles.css");
const APP_JS: &str = include_str!("../../../dashboard/web/app.js");
const DNA_HTML: &str = include_str!("../../../dashboard/web/dna.html");
const DNA_JS: &str = include_str!("../../../dashboard/web/dna.js");
const DNA_CSS: &str = include_str!("../../../dashboard/web/dna.css");
const BLOOD_HTML: &str = include_str!("../../../dashboard/web/blood.html");
const BLOOD_JS: &str = include_str!("../../../dashboard/web/blood.js");
const BLOOD_CSS: &str = include_str!("../../../dashboard/web/blood.css");
const MANIFEST: &str = include_str!("../../../dashboard/web/manifest.webmanifest");

fn read_ring_key(path: Option<&Path>) -> Result<String> {
    let path = path.ok_or_else(|| anyhow!("dashboard was started without --key-file"))?;
    let key = std::fs::read_to_string(path)
        .with_context(|| format!("reading key file {}", path.display()))?;
    validate_ring_key(&key)
}

fn write_ring_key(path: Option<&Path>, key: &str) -> Result<String> {
    let path = path.ok_or_else(|| anyhow!("dashboard was started without --key-file"))?;
    let key = validate_ring_key(key)?;
    std::fs::write(path, format!("{key}\n"))
        .with_context(|| format!("writing key file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

fn validate_ring_key(key: &str) -> Result<String> {
    let key = key.trim();
    if key.len() != 32 || !key.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Err(anyhow!("auth key must be exactly 16 bytes of hex"));
    }
    Ok(key.to_ascii_lowercase())
}

// ── python model orchestration (shared with `oura sessions` via `pyrunner`) ────
fn repo_root() -> Option<PathBuf> {
    crate::pyrunner::repo_root(Path::new("tools/run_activity_model.py"))
}

fn python_bin(root: &Path) -> PathBuf {
    crate::pyrunner::venv_python(root)
}

/// Bound model subprocesses and drain stdout concurrently (large results must not
/// fill the pipe while the parent waits). A stalled runner is killed and reaped.
fn model_output(
    mut command: Command,
    input: Option<&[u8]>,
    timeout: std::time::Duration,
) -> Option<Value> {
    use std::io::{Read, Write};
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(32 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    if let Some(input) = input {
        if child
            .stdin
            .take()
            .and_then(|mut pipe| pipe.write_all(input).ok())
            .is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return None;
        }
    }
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                tracing::warn!("model runner timed out or could not be monitored");
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().ok()?.ok()?;
    if !status?.success() {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn run_py_json(root: &Path, py: &Path, script: &str, args: &[String]) -> Option<Value> {
    run_py_json_stdin_optional(root, py, script, args, None)
}

fn run_py_json_stdin(
    root: &Path,
    py: &Path,
    script: &str,
    args: &[String],
    input: &[u8],
) -> Option<Value> {
    run_py_json_stdin_optional(root, py, script, args, Some(input))
}

fn run_py_json_stdin_optional(
    root: &Path,
    py: &Path,
    script: &str,
    args: &[String],
    input: Option<&[u8]>,
) -> Option<Value> {
    let mut command = Command::new(py);
    command.current_dir(root).arg(root.join(script)).args(args);
    model_output(command, input, std::time::Duration::from_secs(180))
}

/// The web dashboard's [`ModelRunner`]: shells out to the Python torch runners,
/// exactly as before, and falls back to Rust signal-based sleep staging when the
/// Python environment or private `.pt` model file is unavailable on a user's PC.
struct PythonRunner;
impl ModelRunner for PythonRunner {
    fn run(&self, input: ModelInputs) -> ModelOutputs {
        let ModelInputs {
            db,
            tz,
            demo,
            sleep_ranges,
        } = input;
        let root = repo_root();
        let py = root.as_deref().map(python_bin);
        let sleep_stdin = serde_json::to_vec(sleep_ranges).unwrap_or_default();
        let sleep_args = vec![
            db.display().to_string(),
            tz.to_string(),
            "--json".into(),
            "--batch".into(),
        ];
        let cva_args = vec![
            db.display().to_string(),
            "--json".into(),
            "--sex".into(),
            demo.sex.to_string(),
            "--age".into(),
            demo.age.to_string(),
            "--height".into(),
            demo.height_m.to_string(),
            "--weight".into(),
            demo.weight_kg.to_string(),
            "--ring".into(),
            demo.ring_size.to_string(),
        ];
        let act_args = vec![
            db.display().to_string(),
            "--tz".into(),
            tz.to_string(),
            "--json".into(),
        ];
        let illness_args = vec![db.display().to_string(), tz.to_string(), "--json".into()];

        let (mut sleep_batch, cva, activity, illness) = match (root.as_deref(), py.as_deref()) {
            (Some(r), Some(p)) => std::thread::scope(|s| {
                let sh = s.spawn(|| {
                    run_py_json_stdin(r, p, "tools/run_sleep_model.py", &sleep_args, &sleep_stdin)
                });
                let ch = s.spawn(|| run_py_json(r, p, "tools/run_cva_model.py", &cva_args));
                let ah = s.spawn(|| run_py_json(r, p, "tools/run_activity_model.py", &act_args));
                let ih = s.spawn(|| run_py_json(r, p, "tools/run_illness_model.py", &illness_args));
                (
                    sh.join().ok().flatten(),
                    ch.join().ok().flatten(),
                    ah.join().ok().flatten(),
                    ih.join().ok().flatten(),
                )
            }),
            _ => (None, None, None, None),
        };
        if sleep_batch_needs_fallback(sleep_batch.as_ref(), sleep_ranges.len())
            && !sleep_ranges.is_empty()
        {
            let signals = oura_summary::stage_nights_from_signals(db, sleep_ranges);
            sleep_batch = merge_sleep_fallback(sleep_batch, signals);
        }
        ModelOutputs {
            sleep_batch,
            cva,
            activity,
            illness,
        }
    }
}

/// Whether the Python sleep batch must be topped up from the signal estimator.
///
/// `run_sleep_model.py --batch` returns one entry per sleep range, in order: a staged
/// dict, or `null` for a window it couldn't stage (no torch/models, or NSSA inputs
/// missing), still exiting 0. A top-up is needed when the batch is missing, the wrong
/// length (the per-range contract was broken), or carries any null night. Kept beside
/// [`merge_sleep_fallback`] so the "when to fall back" and the "what to replace" stay
/// in agreement — this predicate is the line whose all-or-nothing form was the bug.
fn sleep_batch_needs_fallback(batch: Option<&Value>, range_count: usize) -> bool {
    match batch.and_then(|v| v.as_array()) {
        None => true,
        Some(a) => a.len() != range_count || a.iter().any(Value::is_null),
    }
}

/// Fill the Python sleep batch's missing per-night entries with the signal-derived
/// fallback. `signals` is authoritative on night count and order (exactly one entry
/// per sleep range), so the merged result has one entry per range: the Python staging
/// where present, otherwise the signal estimate.
///
/// A Python `null` (window the model couldn't stage) is replaced by its signal
/// estimate — otherwise the night keeps its physiology but shows no sleep at all.
/// Nights Python staged are preserved. A Python entry with no signal counterpart
/// (length mismatch — not expected from the current producer) is dropped, since
/// without a range it cannot be mapped onto a night anyway; a missing Python entry is
/// simply the signal estimate. If signals are unavailable, the Python batch is
/// returned untouched.
fn merge_sleep_fallback(python: Option<Value>, signals: Option<Value>) -> Option<Value> {
    let Some(Value::Array(sig)) = signals else {
        return python;
    };
    let py = match python {
        Some(Value::Array(py)) => py,
        _ => Vec::new(),
    };
    let merged = sig
        .into_iter()
        .enumerate()
        .map(|(i, s)| match py.get(i) {
            Some(p) if !p.is_null() => p.clone(),
            _ => s,
        })
        .collect();
    Some(Value::Array(merged))
}

/// `build_summary` for the web dashboard — runs the models via Python.
fn build_summary(db: &Path, tz: f64) -> Result<Value> {
    oura_summary::build_summary(db, tz, &PythonRunner)
}

// ── summary cache ─────────────────────────────────────────────────────────────
// build_summary spawns torch subprocesses (~seconds); without a cache every page
// load re-pays that. We memoise the last result and reuse it until the inputs
// change — the DB (a sync appends events) or profile.json (an edit changes the CVA
// inputs / weight-based kcal). Both are cheap mtime stats, so a sync or profile
// edit transparently invalidates the cache with no explicit wiring.
struct SummaryCache {
    db: PathBuf,
    tz: f64,
    token: CacheToken, // (db, profile.json, feature_modes.json, bedtime_overrides.json) mtimes
    value: Arc<Value>,
}

type CacheToken = (
    Option<SystemTime>,
    Option<SystemTime>,
    Option<SystemTime>,
    Option<SystemTime>,
    i64,
);

/// mtimes of every input the summary depends on plus the store decoder version — any
/// change rebuilds it. Covers a sync (oura.db), a profile edit (profile.json), a
/// feature toggle (feature_modes.json), a manual bedtime adjustment
/// (bedtime_overrides.json), and historical decode migrations.
fn summary_token(db: &Path) -> CacheToken {
    (
        mtime(db),
        mtime(&profile_path(db)),
        mtime(&feature_modes_path(db)),
        mtime(&bedtime_overrides_path(db)),
        oura_store::storage::DECODER_VERSION,
    )
}

fn summary_cache() -> &'static Mutex<Option<SummaryCache>> {
    static C: OnceLock<Mutex<Option<SummaryCache>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Cached `build_summary`: recompute only when oura.db, profile.json, or
/// feature_modes.json changes.
fn cached_summary(db: &Path, tz: f64) -> Result<Arc<Value>> {
    let _ = oura_store::storage::Store::migrate_if_writable(db);
    let token = summary_token(db);
    if let Some(c) = summary_cache().lock().unwrap().as_ref() {
        if c.db == db && c.tz == tz && c.token == token {
            return Ok(c.value.clone());
        }
    }
    // build outside the lock so concurrent first-loads don't serialise on it
    let value = Arc::new(build_summary(db, tz)?);
    // re-stat the inputs: if any changed while we were building (e.g. a sync landed),
    // the result may predate that change — don't cache it, so the next request
    // rebuilds against the new state instead of serving stale data.
    let token_after = summary_token(db);
    if token_after == token {
        let mut guard = summary_cache().lock().unwrap();
        // don't clobber a fresher entry a concurrent build already stored (compare
        // the DB mtime, which a sync advances)
        let newer_exists = guard
            .as_ref()
            .is_some_and(|c| c.db == db && c.tz == tz && c.token.0 > token.0);
        if !newer_exists {
            *guard = Some(SummaryCache {
                db: db.to_path_buf(),
                tz,
                token,
                value: value.clone(),
            });
        }
    }
    Ok(value)
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    port: u16,
    db: PathBuf,
    tz: f64,
    name: String,
    key_file: Option<PathBuf>,
    seed: Demographics,
    allow_hosts: Vec<String>,
    auto_sync_hours: f64,
) -> Result<()> {
    // seed profile.json from the CLI demographics on first run; afterwards the
    // file is the editable source of truth.
    if !profile_path(&db).exists() {
        let _ = write_profile(&db, &seed.to_json());
    }
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .context("binding port")?;
    println!("open_oura dashboard running — open http://127.0.0.1:{port} in your browser");
    for host in &allow_hosts {
        println!("also answering for host {host} (e.g. behind `tailscale serve`)");
    }
    if auto_sync_hours > 0.0 {
        match &key_file {
            Some(key) => {
                COLLECTOR.lock().unwrap().every_s = auto_sync_hours * 3600.0;
                println!(
                    "auto-sync: syncing the ring whenever the newest sync is {auto_sync_hours} h old"
                );
                tokio::spawn(auto_sync_loop(db.clone(), name.clone(), key.clone()));
            }
            None => eprintln!("auto-sync is off: it needs the ring's auth key (--key-file)"),
        }
    }
    let allow_hosts: Arc<[String]> = allow_hosts.into();
    loop {
        let (sock, _) = listener.accept().await?;
        let (db, name, key_file) = (db.clone(), name.clone(), key_file.clone());
        let allow_hosts = Arc::clone(&allow_hosts);
        tokio::spawn(async move {
            let _ = handle(sock, port, &allow_hosts, db, tz, name, key_file).await;
        });
    }
}

/// Serve a web asset: prefer the on-disk file under `dashboard/web/` (so the UI
/// can be edited and refreshed without recompiling) and fall back to the copy
/// embedded at build time.
fn asset(name: &str, embedded: &'static str) -> Vec<u8> {
    if let Some(root) = repo_root() {
        if let Ok(bytes) = std::fs::read(root.join("dashboard/web").join(name)) {
            return bytes;
        }
    }
    embedded.as_bytes().to_vec()
}

/// Look up a `key` in a `a=b&c=d` query string, percent-decoding the value.
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

/// Minimal application/x-www-form-urlencoded decode: `%XX` escapes and `+` → space.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn header<'a>(req: &'a str, name: &str) -> Option<&'a str> {
    req.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// DNS-rebind guard: accept `127.0.0.1:PORT` / `localhost:PORT`, plus any host the
/// user opted into with `--allow-host`, on any port (e.g. the Mac's `tailscale serve`
/// name: the proxy forwards the phone's own Host header). The listener stays
/// loopback-only either way.
fn host_allowed(host: Option<&str>, port: u16, allow_hosts: &[String]) -> bool {
    let Some((name, host_port)) = host.map(|h| h.rsplit_once(':').unwrap_or((h, ""))) else {
        return false;
    };
    ((name == "127.0.0.1" || name == "localhost") && host_port.parse::<u16>().ok() == Some(port))
        || allow_hosts.iter().any(|a| a.eq_ignore_ascii_case(name))
}

async fn write_resp(sock: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body).await?;
    Ok(())
}

async fn json_resp(sock: &mut TcpStream, v: &Value) -> Result<()> {
    write_resp(
        sock,
        "200 OK",
        "application/json",
        serde_json::to_vec(v)?.as_slice(),
    )
    .await
}

/// Largest request (headers + body) the dashboard accepts.
const MAX_REQUEST: usize = 1 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Read one HTTP request: keep reading until the header block ends, then until
/// `Content-Length` body bytes have arrived. A browser `fetch` POST often sends the
/// headers and the JSON body in separate TCP segments, so a single `read` can miss
/// the body entirely (→ "EOF while parsing a value").
async fn read_request(sock: &mut TcpStream) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let mut want: Option<usize> = None; // total bytes = header end + Content-Length
    loop {
        if let Some(total) = want {
            if buf.len() >= total {
                buf.truncate(total);
                return Ok(buf);
            }
        }
        let n = tokio::time::timeout(READ_TIMEOUT, sock.read(&mut chunk))
            .await
            .map_err(|_| anyhow!("request read timed out"))??;
        if n == 0 {
            if let Some(total) = want {
                if buf.len() < total {
                    return Err(anyhow!("truncated request body"));
                }
            }
            return Ok(buf);
        }
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_REQUEST {
            return Err(anyhow!("request too large"));
        }
        if want.is_none() {
            if let Some(rel) = buf[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
                let pos = scan_from + rel;
                let head = String::from_utf8_lossy(&buf[..pos]);
                let len = header(&head, "content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let total = pos
                    .checked_add(4)
                    .and_then(|h| h.checked_add(len))
                    .ok_or_else(|| anyhow!("request too large"))?;
                if total > MAX_REQUEST {
                    return Err(anyhow!("request too large"));
                }
                want = Some(total);
            }
        }
    }
}

async fn handle(
    mut sock: TcpStream,
    port: u16,
    allow_hosts: &[String],
    db: PathBuf,
    tz: f64,
    name: String,
    key_file: Option<PathBuf>,
) -> Result<()> {
    let raw = read_request(&mut sock).await?;
    let req = String::from_utf8_lossy(&raw);
    let method = req.split_whitespace().next().unwrap_or("GET");
    let target = req.split_whitespace().nth(1).unwrap_or("/");
    // route on the path only — a query string (e.g. cache-buster) must not 404 the API
    let path = target.split('?').next().unwrap_or(target);
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

    // DNS-rebind guard: loopback names, plus hosts opted into with --allow-host.
    if !host_allowed(header(&req, "host"), port, allow_hosts) {
        return write_resp(&mut sock, "403 Forbidden", "text/plain", b"forbidden").await;
    }
    // vendored SVG icons (Phosphor) and the PNG app icons, served from disk
    let icon_type = if path.ends_with(".svg") {
        Some("image/svg+xml")
    } else if path.ends_with(".png") {
        Some("image/png")
    } else {
        None
    };
    if let Some(ctype) = icon_type.filter(|_| path.starts_with("/icons/") && !path.contains("..")) {
        if let Some(root) = repo_root() {
            if let Ok(bytes) = std::fs::read(
                root.join("dashboard/web")
                    .join(path.trim_start_matches('/')),
            ) {
                return write_resp(&mut sock, "200 OK", ctype, &bytes).await;
            }
        }
        return write_resp(&mut sock, "404 Not Found", "text/plain", b"not found").await;
    }

    // CSRF guard for mutating/action endpoints: a same-origin fetch can set this
    // header; an <img>/<form> or cross-origin fetch cannot (CORS preflight we never approve).
    // GET /api/ring-key is guarded too — it discloses the ring auth key, so only the
    // dashboard's own same-origin page (which sets the header) may read it.
    let csrf_ok = header(&req, "x-oura-dash").is_some();
    let forbid = matches!(
        (method, path),
        ("POST", "/api/profile")
            | ("POST", "/api/research-marker")
            | ("POST", "/api/bedtime")
            | ("POST", "/api/sync")
            | ("POST", "/api/live-hr")
            | ("POST", "/api/feature")
            | ("POST", "/api/ring-key")
            | ("GET", "/api/ring-key")
            | ("POST", "/api/dna/fetch")
            | ("POST", "/api/blood/import-dir")
            | ("POST", "/api/blood/import")
    ) && !csrf_ok;
    if forbid {
        return write_resp(&mut sock, "403 Forbidden", "text/plain", b"forbidden").await;
    }

    // A dashboard can own only one BLE operation at a time (shared with auto-sync).
    let _ble_guard = if method == "POST"
        && matches!(path, "/api/sync" | "/api/live-hr" | "/api/feature")
    {
        match BLE_GATE.try_lock() {
            Ok(guard) => Some(guard),
            Err(_) => {
                let busy = json!({"ok": false, "error": "Ring is busy; wait for the current operation to finish.", "message": "Ring is busy; wait for the current operation to finish."});
                if path == "/api/live-hr" {
                    // The live client consumes newline-delimited records.
                    return write_resp(&mut sock, "200 OK", "application/x-ndjson", format!("{busy}\n").as_bytes()).await;
                }
                return json_resp(&mut sock, &busy).await;
            }
        }
    } else {
        None
    };
    let effective_tz = if tz == 0.0 {
        query_param(query, "tz")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|h| h.is_finite() && (-24.0..=24.0).contains(h))
            .unwrap_or(tz)
    } else {
        tz
    };
    match (method, path) {
        (_, "/") | (_, "/index.html") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/html; charset=utf-8",
                &asset("index.html", INDEX_HTML),
            )
            .await
        }
        (_, "/styles.css") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/css; charset=utf-8",
                &asset("styles.css", STYLES_CSS),
            )
            .await
        }
        (_, "/app.js") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/javascript; charset=utf-8",
                &asset("app.js", APP_JS),
            )
            .await
        }
        (_, "/dna") | (_, "/dna.html") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/html; charset=utf-8",
                &asset("dna.html", DNA_HTML),
            )
            .await
        }
        (_, "/dna.js") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/javascript; charset=utf-8",
                &asset("dna.js", DNA_JS),
            )
            .await
        }
        (_, "/dna.css") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/css; charset=utf-8",
                &asset("dna.css", DNA_CSS),
            )
            .await
        }
        (_, "/blood") | (_, "/blood.html") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/html; charset=utf-8",
                &asset("blood.html", BLOOD_HTML),
            )
            .await
        }
        (_, "/blood.js") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/javascript; charset=utf-8",
                &asset("blood.js", BLOOD_JS),
            )
            .await
        }
        (_, "/blood.css") => {
            write_resp(
                &mut sock,
                "200 OK",
                "text/css; charset=utf-8",
                &asset("blood.css", BLOOD_CSS),
            )
            .await
        }
        (_, "/manifest.webmanifest") => {
            write_resp(
                &mut sock,
                "200 OK",
                "application/manifest+json",
                &asset("manifest.webmanifest", MANIFEST),
            )
            .await
        }
        ("GET", "/api/collector") => {
            let last_sync = tokio::task::spawn_blocking(move || last_sync_unix(&db))
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &collector_status(last_sync)).await
        }
        ("GET", "/api/blood/report") => {
            let v = tokio::task::spawn_blocking(crate::blood::report)
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("POST", "/api/blood/import-dir") => {
            let v = tokio::task::spawn_blocking(crate::blood::import_dir)
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("POST", "/api/blood/import") => {
            let req =
                serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
            let path = req["path"].as_str().unwrap_or("").to_string();
            let v = tokio::task::spawn_blocking(move || crate::blood::import_path(&path))
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("GET", "/api/dna/files") => {
            let v = tokio::task::spawn_blocking(crate::dna::list_files)
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("GET", "/api/dna/report") => {
            // parsing a genome is CPU/IO-heavy → off the async executor; cached per
            // (genome, selected scores).
            let file = query_param(query, "file").unwrap_or_default();
            let scores = query_param(query, "scores").unwrap_or_default();
            let v = tokio::task::spawn_blocking(move || crate::dna::report(&file, &scores))
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("POST", "/api/dna/fetch") => {
            // downloads a PUBLIC PGS Catalog score definition from EBI (no genome
            // data leaves). CSRF-gated like the other action endpoints.
            let req =
                serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
            let id = req["pgs_id"].as_str().unwrap_or("").to_string();
            let v = tokio::task::spawn_blocking(move || crate::dna::fetch(&id))
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("GET", "/api/dna/lookup") => {
            let file = query_param(query, "file").unwrap_or_default();
            let q = query_param(query, "q").unwrap_or_default();
            let v = tokio::task::spawn_blocking(move || crate::dna::lookup(&file, &q))
                .await
                .map_err(|e| anyhow!(e))?;
            json_resp(&mut sock, &v).await
        }
        ("GET", "/api/summary") => {
            // building the summary shells out to torch models → off the async
            // executor; cached so only the first load (or post-sync/edit) pays for it.
            let body = tokio::task::spawn_blocking(move || cached_summary(&db, effective_tz))
                .await
                .map_err(|e| anyhow!(e))?;
            match body {
                Ok(v) => json_resp(&mut sock, &v).await,
                Err(e) => json_resp(&mut sock, &json!({ "error": e.to_string() })).await,
            }
        }
        ("GET", "/api/hourly-hr") => {
            // HR bars per `minutes` slot (default hourly, the iOS HeartRate screen's
            // data); `days` = 0 → all of them, the day page picks out the day it shows
            let days = query_param(query, "days")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let minutes = query_param(query, "minutes")
                .and_then(|v| v.parse().ok())
                .unwrap_or(60);
            let body = tokio::task::spawn_blocking(move || {
                oura_summary::hourly_hr::hr_bins(&db, effective_tz, days, minutes)
            })
            .await
            .map_err(|e| anyhow!(e))?;
            match body {
                Ok(v) => json_resp(&mut sock, &v).await,
                Err(e) => json_resp(&mut sock, &json!({ "error": e.to_string() })).await,
            }
        }
        ("GET", "/api/research-export") => {
            // ZIP of raw per-beat / per-window CSVs for [start, end) — the same
            // `research_export` the iOS app and `oura research-export` use.
            let num = |k: &str| query_param(query, k).and_then(|v| v.parse::<f64>().ok());
            let (Some(start), Some(end)) = (num("start"), num("end")) else {
                return write_resp(&mut sock, "400 Bad Request", "text/plain", b"start and end (unix seconds) are required").await;
            };
            let streams: Vec<_> = query_param(query, "streams")
                .unwrap_or_default()
                .split(',')
                .filter_map(oura_summary::research_export::Stream::from_id)
                .collect();
            let tz = num("tz").unwrap_or(effective_tz);
            let built = tokio::task::spawn_blocking(move || {
                use oura_summary::research_export as rx;
                let export = rx::build(&db, &rx::Request { start_unix: start, end_unix: end, streams, tz_offset_hours: tz })?;
                let name = rx::bundle_name(start, tz);
                Ok::<_, anyhow::Error>((rx::to_zip(&export, &name)?, name))
            })
            .await
            .map_err(|e| anyhow!(e))?;
            match built {
                Ok((zip, name)) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename=\"{name}.zip\"\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                        zip.len()
                    );
                    sock.write_all(head.as_bytes()).await?;
                    sock.write_all(&zip).await?;
                    Ok(())
                }
                Err(e) => write_resp(&mut sock, "400 Bad Request", "text/plain", e.to_string().as_bytes()).await,
            }
        }
        ("POST", "/api/research-marker") => {
            let label = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v["label"].as_str().map(str::to_owned))
                .unwrap_or_default();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as f64 / 1000.0)
                .unwrap_or(0.0);
            match oura_summary::research_export::add_marker(&db, now, &label) {
                Ok(()) => json_resp(&mut sock, &json!({ "ok": true, "unix": now })).await,
                Err(e) => json_resp(&mut sock, &json!({ "error": e.to_string() })).await,
            }
        }
        ("GET", "/api/profile") => json_resp(&mut sock, &read_profile(&db).to_json()).await,
        ("POST", "/api/profile") => {
            match serde_json::from_str::<Value>(body.trim_end_matches('\0')) {
                Ok(v) => match write_profile(&db, &v) {
                    Ok(d) => json_resp(&mut sock, &d.to_json()).await,
                    Err(e) => json_resp(&mut sock, &json!({ "error": e.to_string() })).await,
                },
                Err(e) => json_resp(&mut sock, &json!({ "error": e.to_string() })).await,
            }
        }
        ("POST", "/api/bedtime") => {
            let req =
                serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
            let raw_start_ds = req["raw_start_ds"].as_i64();
            let captured_unix = req["captured_unix"].as_i64();
            let reset = req["reset"].as_bool().unwrap_or(false);
            let (start_ds, end_ds) = if reset {
                (None, None)
            } else {
                match (req["start_ds"].as_i64(), req["end_ds"].as_i64()) {
                    (Some(s), Some(e)) => (Some(s), Some(e)),
                    _ => {
                        return json_resp(
                            &mut sock,
                            &json!({ "ok": false, "error": "start_ds and end_ds are required" }),
                        )
                        .await;
                    }
                }
            };
            let Some(raw_start_ds) = raw_start_ds else {
                return json_resp(
                    &mut sock,
                    &json!({ "ok": false, "error": "raw_start_ds is required" }),
                )
                .await;
            };
            match write_bedtime_override(&db, raw_start_ds, captured_unix, start_ds, end_ds) {
                Ok(v) => json_resp(&mut sock, &v).await,
                Err(e) => {
                    json_resp(&mut sock, &json!({ "ok": false, "error": e.to_string() })).await
                }
            }
        }
        ("GET", "/api/ring-key") => match read_ring_key(key_file.as_deref()) {
            Ok(key) => json_resp(&mut sock, &json!({ "ok": true, "key": key })).await,
            Err(e) => json_resp(&mut sock, &json!({ "ok": false, "message": e.to_string() })).await,
        },
        ("POST", "/api/ring-key") => {
            let req =
                serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
            match write_ring_key(key_file.as_deref(), req["key"].as_str().unwrap_or("")) {
                Ok(_) => json_resp(&mut sock, &json!({ "ok": true })).await,
                Err(e) => {
                    json_resp(&mut sock, &json!({ "ok": false, "message": e.to_string() })).await
                }
            }
        }
        ("POST", "/api/sync") => {
            // someone is waiting on the button: rescan a couple of times on a miss
            let res = tokio::task::spawn_blocking(move || {
                run_sync(&db, &name, key_file.as_deref(), PAGE_SYNC_SCAN_RETRIES)
            })
            .await
            .map_err(|e| anyhow!(e))?;
            let v = match res {
                Ok(msg) => json!({ "ok": true, "message": msg }),
                Err(e) => json!({ "ok": false, "message": e.to_string() }),
            };
            json_resp(&mut sock, &v).await
        }
        ("POST", "/api/live-hr") => live_hr(&mut sock, &db, &name, key_file.as_deref()).await,
        ("POST", "/api/feature") => {
            let req =
                serde_json::from_str::<Value>(body.trim_end_matches('\0')).unwrap_or(Value::Null);
            let feature = req["feature"].as_str().unwrap_or("").to_string();
            let mode = req["mode"].as_str().unwrap_or("").to_string();
            let res = tokio::task::spawn_blocking(move || {
                run_feature(&db, &name, key_file.as_deref(), &feature, &mode)
            })
            .await
            .map_err(|e| anyhow!(e))?;
            let v = match res {
                Ok(msg) => json!({ "ok": true, "message": msg }),
                Err(e) => json!({ "ok": false, "message": e.to_string() }),
            };
            json_resp(&mut sock, &v).await
        }
        _ => write_resp(&mut sock, "404 Not Found", "text/plain", b"not found").await,
    }
}

/// Drain the ring by invoking our own binary's `sync` subcommand (reuses all the
/// BLE + cursor logic). Returns the last stdout line on success.
///
// BLE scanning on macOS is flaky: the ring advertises only periodically (and not at
// all for a few seconds after a disconnect), so a single short scan often misses a
// ring that is right there. We use a longer scan window and rescan after a "no
// matching ring" miss up to `scan_retries` times. A link that drops mid-drain is
// resumed right away (up to [`SYNC_RESUMES`] times): the ring is evidently in range.
//
// The child is bounded by `SYNC_ATTEMPT_TIMEOUT_SECS`: oura-link's scan loop makes
// unbounded CoreBluetooth calls that can hang forever when the OS Bluetooth session
// is wedged, so the child must never be trusted to exit on its own.

/// Hard per-attempt bound for the `sync` child, in seconds. The child's own worst
/// case is 40 s × 3 internal retries + 30 s GATT = 150 s, so 180 s gives healthy
/// scans room to finish while still catching a wedged OS Bluetooth session.
const SYNC_ATTEMPT_TIMEOUT_SECS: u64 = 180;
/// How often to poll the sync child while waiting for it to exit.
const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Rescans after a scan miss when the page asks for a sync (3 attempts in all). The
/// background collector passes 0: it tries again on its next round anyway.
const PAGE_SYNC_SCAN_RETRIES: usize = 2;
/// Resumes after mid-drain link drops, per sync. Each continues from the checkpointed
/// cursor, so a big backlog keeps making progress over a flaky link.
const SYNC_RESUMES: usize = 3;
/// Consecutive wedged syncs after which we exit(75) (opt-in via OURA_DASH_SELF_RESTART)
/// so the supervisor launchd restarts us with a fresh Bluetooth session.
const WEDGED_RESTART_THRESHOLD: usize = 3;

/// Consecutive wedged sync outcomes, used to trigger the opt-in self-restart.
static CONSECUTIVE_WEDGED: AtomicUsize = AtomicUsize::new(0);

/// Outcome of a single `sync` child attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncFailure {
    /// Child exited 0.
    Success,
    /// Transient scan miss ("no matching" / "not found" / "no device").
    ScanMiss,
    /// The link dropped mid-drain. The cursor is checkpointed, so reconnecting at
    /// once resumes where it stopped.
    LinkLost,
    /// Child blew the 120 s hard bound: OS Bluetooth session is wedged.
    Wedged,
    /// Any other non-zero exit.
    Failed,
}

/// Classify a sync child's stderr into an outcome.
fn classify_sync_failure(stderr: &str) -> SyncFailure {
    let last_line = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(stderr);
    let l = last_line.to_lowercase();
    if l.contains("sync again to resume") {
        return SyncFailure::LinkLost;
    }
    if l.contains("no matching")
        || l.contains("not found")
        || l.contains("no device")
        || l.contains("scan timeout")
        || l.contains("scan timed out")
    {
        return SyncFailure::ScanMiss;
    }
    if l.contains("timed out") || l.contains("timeout") {
        return SyncFailure::Wedged;
    }
    SyncFailure::Failed
}

/// Retry policy per outcome: ScanMiss is rescanned `scan_retries` times, LinkLost is
/// resumed up to [`SYNC_RESUMES`] times, Wedged is retried at most once (a wedged OS
/// session will not un-wedge by re-scanning), Failed never. `attempt` is 0-based and
/// counts link-loss resumes separately from the other attempts.
fn should_retry(outcome: SyncFailure, attempt: usize, scan_retries: usize) -> bool {
    match outcome {
        SyncFailure::ScanMiss => attempt < scan_retries,
        SyncFailure::LinkLost => attempt < SYNC_RESUMES,
        SyncFailure::Wedged => attempt < 1,
        SyncFailure::Failed | SyncFailure::Success => false,
    }
}

/// One-line diagnostic on stderr so /tmp/oura-dashboard.log carries sync telemetry.
fn log_sync_diagnostic(attempt: usize, outcome: SyncFailure, elapsed: Duration, stderr: &str) {
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let snippet: String = stderr.chars().take(80).collect();
    eprintln!(
        "sync diagnostic: ts={ts} attempt={} outcome={outcome:?} duration={:.1}s stderr={snippet:?}",
        attempt + 1,
        elapsed.as_secs_f64()
    );
}

/// Drain a child pipe to a String on its own thread so a chatty child cannot
/// deadlock on a full pipe while we poll try_wait().
fn drain_pipe<R: std::io::Read + Send + 'static>(pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn run_sync(db: &Path, name: &str, key_file: Option<&Path>, scan_retries: usize) -> Result<String> {
    let exe = std::env::current_exe().context("locating oura binary")?;
    // set by every attempt; the loop only ends by returning or by `break` after one
    let mut last: String;
    let mut last_outcome: SyncFailure;
    let (mut attempt, mut resumes) = (0, 0);
    loop {
        let started = std::time::Instant::now();
        let mut c = Command::new(&exe);
        c.arg("--db")
            .arg(db)
            .arg("--name")
            .arg(name)
            .arg("--scan-timeout")
            .arg("40"); // global flag; wider than the 25 s default
        if let Some(k) = key_file {
            c.arg("--key-file").arg(k);
        }
        c.arg("sync");
        // Pipes are drained by threads so a chatty child cannot deadlock on a full
        // pipe while we poll try_wait().
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().context("running `oura sync`")?;
        let stdout_pipe = child.stdout.take().context("sync child stdout")?;
        let stderr_pipe = child.stderr.take().context("sync child stderr")?;
        let stdout_handle = drain_pipe(stdout_pipe);
        let stderr_handle = drain_pipe(stderr_pipe);

        let mut timed_out = false;
        let mut poll_error: Option<std::io::Error> = None;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if started.elapsed() >= Duration::from_secs(SYNC_ATTEMPT_TIMEOUT_SECS) {
                        timed_out = true;
                        break None;
                    }
                    std::thread::sleep(SYNC_POLL_INTERVAL);
                }
                Err(e) => {
                    poll_error = Some(e);
                    break None;
                }
            }
        };
        if timed_out || poll_error.is_some() {
            // Kill then reap so no zombie lingers holding the BLE session or pipes.
            let _ = child.kill();
            let _ = child.wait();
        }
        let stdout_text = stdout_handle.join().unwrap_or_default();
        let mut stderr_text = stderr_handle.join().unwrap_or_default();
        if let Some(e) = poll_error {
            stderr_text = format!("sync child poll error: {e}");
        }

        let outcome = if timed_out {
            SyncFailure::Wedged
        } else if status.map(|s| s.success()).unwrap_or(false) {
            SyncFailure::Success
        } else {
            classify_sync_failure(&stderr_text)
        };
        last_outcome = outcome;
        let elapsed = started.elapsed();
        log_sync_diagnostic(attempt + resumes, outcome, elapsed, &stderr_text);

        if outcome == SyncFailure::Success {
            CONSECUTIVE_WEDGED.store(0, Ordering::Relaxed);
            return Ok(stdout_text.lines().last().unwrap_or("synced").trim().to_string());
        }

        last = if timed_out {
            format!(
                "sync child timed out ({SYNC_ATTEMPT_TIMEOUT_SECS}s): the OS Bluetooth session appears wedged"
            )
        } else {
            stderr_text
                .lines()
                .last()
                .unwrap_or("sync failed")
                .trim()
                .to_string()
        };

        let tries = if outcome == SyncFailure::LinkLost {
            &mut resumes
        } else {
            &mut attempt
        };
        if should_retry(outcome, *tries, scan_retries) {
            *tries += 1;
        } else {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    if last_outcome == SyncFailure::Wedged {
        let n = CONSECUTIVE_WEDGED.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= WEDGED_RESTART_THRESHOLD {
            if std::env::var("OURA_DASH_SELF_RESTART").as_deref() == Ok("1") {
                eprintln!(
                    "dashboard: {n} consecutive wedged syncs, exiting so the supervisor launchd restarts us with a fresh Bluetooth session"
                );
                std::process::exit(75);
            }
            eprintln!(
                "dashboard: warning: {n} consecutive wedged syncs (set OURA_DASH_SELF_RESTART=1 to enable automatic restart)"
            );
        }
    } else if last_outcome == SyncFailure::ScanMiss {
        // ScanMiss proves the BLE stack responded normally.
        CONSECUTIVE_WEDGED.store(0, Ordering::Relaxed);
    }
    Err(anyhow!("{last}"))
}

// ── background collector (`--auto-sync-hours`) ─────────────────────────────────

/// A dashboard can own only one BLE operation at a time: the page's Sync, Live HR
/// and feature toggles, and the background collector all take this gate.
static BLE_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How often the collector checks whether a sync is due. tokio's clock stops while
/// the Mac sleeps, so comparing wall-clock times catches up within a tick of waking.
const AUTO_SYNC_TICK: std::time::Duration = std::time::Duration::from_secs(60);
/// Pause after a failed auto-sync (ring out of range, link dropped) before the next
/// try. Each try scans for the ring, so this also bounds the Bluetooth duty cycle.
const AUTO_SYNC_RETRY_S: f64 = 600.0;

/// What the collector is doing, for `GET /api/collector`.
struct Collector {
    /// Sync once the newest sync is this old (seconds); 0 = auto-sync off.
    every_s: f64,
    syncing: bool,
    last_attempt_unix: Option<f64>,
    last_ok_unix: Option<f64>,
    last_error: Option<String>,
}

static COLLECTOR: Mutex<Collector> = Mutex::new(Collector {
    every_s: 0.0,
    syncing: false,
    last_attempt_unix: None,
    last_ok_unix: None,
    last_error: None,
});

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The newest sync recorded in the DB, from any source: the collector, the page's
/// Sync button, or a CLI `oura sync`.
fn last_sync_unix(db: &Path) -> Option<f64> {
    let store = oura_store::storage::Store::open_read_only(db).ok()?;
    let (_, _, _, _, _, _, last_sync, _) = store.device_info().ok().flatten()?;
    (last_sync > 0).then_some(last_sync as f64)
}

/// When the collector should next try a sync (Unix seconds; 0 = now): once at
/// startup, then once the newest good sync is `every_s` old — never sooner than
/// [`AUTO_SYNC_RETRY_S`] after its own last try, and right then if that try failed
/// (ring out of range, or a link drop that left a partial, checkpointed drain).
fn collector_next(c: &Collector, db_last_sync: Option<f64>) -> f64 {
    // A checkpointed partial drain also bumps the DB's sync time, so a fresh-looking
    // DB may still hold a backlog: catch up once whenever the dashboard starts.
    let Some(attempt) = c.last_attempt_unix else {
        return 0.0;
    };
    let retry_at = attempt + AUTO_SYNC_RETRY_S;
    if c.last_error.is_some() {
        return retry_at;
    }
    // a sync that found nothing new leaves the DB's time alone; count it anyway
    let last_ok = db_last_sync.into_iter().chain(c.last_ok_unix).reduce(f64::max);
    last_ok.map_or(0.0, |t| t + c.every_s).max(retry_at)
}

/// Keep the DB fresh without a button press. Skips a tick while the page holds
/// [`BLE_GATE`] (Sync, Live HR, a feature toggle) rather than queueing behind it.
async fn auto_sync_loop(db: PathBuf, name: String, key_file: PathBuf) {
    loop {
        tokio::time::sleep(AUTO_SYNC_TICK).await;
        let db_last_sync = {
            let db = db.clone();
            tokio::task::spawn_blocking(move || last_sync_unix(&db))
                .await
                .ok()
                .flatten()
        };
        let now = unix_now();
        if now < collector_next(&COLLECTOR.lock().unwrap(), db_last_sync) {
            continue;
        }
        let Ok(_gate) = BLE_GATE.try_lock() else {
            continue;
        };
        {
            let mut c = COLLECTOR.lock().unwrap();
            c.syncing = true;
            c.last_attempt_unix = Some(now);
        }
        let (d, n, k) = (db.clone(), name.clone(), key_file.clone());
        // one scan per try: nobody is waiting, and the next try is only minutes away
        let res = tokio::task::spawn_blocking(move || run_sync(&d, &n, Some(&k), 0))
            .await
            .unwrap_or_else(|e| Err(anyhow!(e)));
        let mut c = COLLECTOR.lock().unwrap();
        c.syncing = false;
        match res {
            Ok(msg) => {
                println!("auto-sync: {msg}");
                c.last_ok_unix = Some(unix_now());
                c.last_error = None;
            }
            Err(e) => {
                println!("auto-sync failed: {e}");
                c.last_error = Some(e.to_string());
            }
        }
    }
}

/// `GET /api/collector`: the collector's state, plus the DB's newest sync so the
/// page can reload once new data has landed (from any source).
fn collector_status(db_last_sync: Option<f64>) -> Value {
    let c = COLLECTOR.lock().unwrap();
    let enabled = c.every_s > 0.0;
    json!({
        "enabled": enabled,
        "every_hours": c.every_s / 3600.0,
        "syncing": c.syncing,
        "last_sync_unix": db_last_sync,
        "last_attempt_unix": c.last_attempt_unix,
        "last_error": c.last_error,
        "next_unix": enabled.then(|| collector_next(&c, db_last_sync)),
    })
}

/// How long one dashboard live heart-rate session streams (the page can stop it early).
const LIVE_HR_SECONDS: u64 = 60;

/// Stream live heart rate as newline-delimited JSON while our own `live-hr`
/// subcommand runs (BLE stays in the CLI, as for sync). Lines: `{"status":"live"}`
/// once connected, `{"bpm":..,"ibi_ms":..}` per beat, then `{"done":true}` or
/// `{"error":".."}`; the body ends with the connection. If the page stops early the
/// child is killed, and the ring leaves live mode on its own within ~20 s.
async fn live_hr(
    sock: &mut TcpStream,
    db: &Path,
    name: &str,
    key_file: Option<&Path>,
) -> Result<()> {
    sock.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
    )
    .await?;
    let (mut rd, mut wr) = sock.split();
    let Some(key_file) = key_file else {
        let msg = "live heart rate needs the ring's auth key: start the dashboard with --key-file";
        return send_line(&mut wr, &json!({ "error": msg })).await;
    };
    let exe = std::env::current_exe().context("locating oura binary")?;
    let mut child = tokio::process::Command::new(&exe)
        .arg("--db")
        .arg(db)
        .arg("--name")
        .arg(name)
        .arg("--scan-timeout")
        .arg("120") // a worn ring advertises only in sparse bursts
        .arg("--key-file")
        .arg(key_file)
        .arg("live-hr")
        .arg("--seconds")
        .arg(LIVE_HR_SECONDS.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running `oura live-hr`")?;
    let stderr = child.stderr.take().context("child stderr")?;
    let stderr_task = tokio::spawn(read_stderr_tail(stderr));
    let mut lines = tokio::io::BufReader::new(child.stdout.take().context("child stdout")?).lines();
    let mut probe = [0u8; 1];
    let session = tokio::time::timeout(std::time::Duration::from_secs(210), async {
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line? else { break };
                    let msg = if line.starts_with("Streaming live heart rate") {
                        json!({ "status": "live" })
                    } else if let Some((bpm, ibi_ms)) = parse_beat_line(&line) {
                        json!({ "bpm": bpm, "ibi_ms": ibi_ms })
                    } else { continue };
                    send_line(&mut wr, &msg).await?;
                }
                n = rd.read(&mut probe) => if matches!(n, Ok(0) | Err(_)) {
                    return Err(anyhow!("client disconnected"));
                },
            }
        }
        Ok::<_, anyhow::Error>(child.wait().await?.success())
    })
    .await;
    let ok = match session {
        Ok(Ok(ok)) => ok,
        _ => {
            // Retain the BLE gate until the process is killed and reaped.
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            return send_line(
                &mut wr,
                &json!({"error": "Live heart rate stopped or timed out."}),
            )
            .await;
        }
    };
    let stderr = stderr_task.await.unwrap_or_default();
    let last = if ok {
        json!({ "done": true })
    } else {
        let msg = stderr
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("live heart rate failed");
        json!({ "error": msg.trim() })
    };
    send_line(&mut wr, &last).await
}

async fn read_stderr_tail(mut reader: impl tokio::io::AsyncRead + Unpin) -> String {
    let mut tail = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 8192 {
            tail.drain(..tail.len() - 8192);
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

async fn send_line(wr: &mut (impl AsyncWriteExt + Unpin), v: &Value) -> Result<()> {
    wr.write_all(format!("{v}\n").as_bytes()).await?;
    Ok(())
}

/// Parse one `oura live-hr` beat line, e.g. `  81 bpm (IBI 733 ms)`.
fn parse_beat_line(line: &str) -> Option<(u16, u16)> {
    let (bpm, ibi) = line.trim().strip_suffix(" ms)")?.split_once(" bpm (IBI ")?;
    Some((bpm.parse().ok()?, ibi.parse().ok()?))
}

/// Toggle an on-ring feature via our `feature-mode` subcommand (BLE, auth-gated).
/// `feature` is whitelisted; `mode` is off|automatic. Writing a feature mode REQUIRES
/// the auth key, so we fail early (with a clear message) if the dashboard was launched
/// without `--key-file`. Scan misses retry; the ring's "already in that mode" rejection
/// (result `0x20`) is reported as a no-op success rather than an error.
fn run_feature(
    db: &Path,
    name: &str,
    key_file: Option<&Path>,
    feature: &str,
    mode: &str,
) -> Result<String> {
    const FEATS: &[&str] = &[
        "daytime_hr",
        "spo2",
        "exercise_hr",
        "real_steps",
        "cva_ppg",
        "ambient",
        "resting_hr",
    ];
    if !FEATS.contains(&feature) {
        return Err(anyhow!("unknown feature"));
    }
    if mode != "off" && mode != "automatic" {
        return Err(anyhow!("invalid mode"));
    }
    let key_file = key_file.ok_or_else(|| {
        anyhow!("can't change ring features: the dashboard was started without --key-file (auth key needed to write feature modes)")
    })?;
    let exe = std::env::current_exe().context("locating oura binary")?;
    let on = if mode == "off" { "off" } else { "on" };
    let mut last = String::from("toggle failed");
    for attempt in 0..3 {
        let mut c = Command::new(&exe);
        c.arg("--db")
            .arg(db)
            .arg("--name")
            .arg(name)
            .arg("--scan-timeout")
            .arg("40")
            .arg("--key-file")
            .arg(key_file)
            .arg("feature-mode")
            .arg(feature)
            .arg("--mode")
            .arg(mode);
        let out = c.output().context("running `oura feature-mode`")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // 0 = off, 1 = automatic — keep feature_modes.json in step with the toggle so
        // the dashboard shows the new state on the next reload, not only after a sync.
        let mode_int = if mode == "off" { 0 } else { 1 };
        if stdout.contains("SUCCESS") {
            write_feature_mode(db, feature, mode_int);
            return Ok(format!("{feature} turned {on}"));
        }
        if stdout.contains("result 0x20") {
            // ring refuses to set a mode it's already in → it's already in that state
            write_feature_mode(db, feature, mode_int);
            return Ok(format!("{feature} is already {on} (no change needed)"));
        }
        last = stdout
            .lines()
            .chain(stderr.lines())
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("toggle failed")
            .trim()
            .to_string();
        let transient = {
            let l = last.to_lowercase();
            l.contains("no matching")
                || l.contains("not found")
                || l.contains("no device")
                || l.contains("timed out")
                || l.contains("timeout")
        };
        if !transient || attempt == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    Err(anyhow!("{last}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_fills_only_null_nights_and_keeps_python_stages() {
        // Python staged nights 0 and 2 but emitted null for night 1 (NSSA could not
        // stage it, or no torch). The fallback must fill exactly night 1 from signals
        // and leave the Python results untouched.
        let python = json!([{"source": "nssa", "stages": [1, 2]}, null, {"source": "nssa"}]);
        let signals = json!([{"source": "signals"}, {"source": "signals", "stages": [2, 3]}, {"source": "signals"}]);
        let out = merge_sleep_fallback(Some(python), Some(signals)).unwrap();
        assert_eq!(
            out,
            json!([
                {"source": "nssa", "stages": [1, 2]},
                {"source": "signals", "stages": [2, 3]},
                {"source": "nssa"},
            ])
        );
    }

    #[test]
    fn fallback_takes_whole_signal_array_when_python_absent_or_empty() {
        let signals = json!([{"source": "signals"}]);
        // Python crashed (no torch) → None.
        assert_eq!(
            merge_sleep_fallback(None, Some(signals.clone())),
            Some(signals.clone())
        );
        // Python returned an empty batch.
        assert_eq!(
            merge_sleep_fallback(Some(json!([])), Some(signals.clone())),
            Some(signals)
        );
    }

    #[test]
    fn fallback_length_follows_signals_one_per_range() {
        // Signals are authoritative on night count/order (one per range). A Python
        // batch shorter than signals must not drop the uncovered nights, and a Python
        // batch longer must not append orphans that map to no range.
        let signals = json!([{"n": 0}, {"n": 1}]);
        // Python shorter (only night 0 staged): night 1 comes from signals.
        assert_eq!(
            merge_sleep_fallback(Some(json!([{"py": 0}])), Some(signals.clone())),
            Some(json!([{"py": 0}, {"n": 1}]))
        );
        // Python longer: the orphan third entry is dropped.
        assert_eq!(
            merge_sleep_fallback(
                Some(json!([null, {"py": 1}, {"orphan": true}])),
                Some(signals)
            ),
            Some(json!([{"n": 0}, {"py": 1}]))
        );
    }

    #[test]
    fn fallback_is_a_noop_when_signals_unavailable() {
        // No events to stage from: keep whatever Python returned rather than blanking.
        let python = json!([null]);
        assert_eq!(
            merge_sleep_fallback(Some(python.clone()), None),
            Some(python)
        );
    }

    #[test]
    fn needs_fallback_fires_on_null_missing_or_wrong_length_only() {
        // The gate that was the bug: a fully-staged batch of the right length needs
        // nothing; a null night, a missing batch, or a per-range count mismatch do.
        assert!(!sleep_batch_needs_fallback(Some(&json!([{"s": 1}, {"s": 2}])), 2));
        assert!(sleep_batch_needs_fallback(Some(&json!([{"s": 1}, null])), 2));
        assert!(sleep_batch_needs_fallback(None, 2));
        assert!(sleep_batch_needs_fallback(Some(&json!([{"s": 1}])), 2)); // too short
        assert!(sleep_batch_needs_fallback(Some(&json!([])), 1)); // empty vs one range
        assert!(!sleep_batch_needs_fallback(Some(&json!([])), 0)); // no ranges, no work
    }


    #[tokio::test]
    async fn live_stderr_is_drained_without_unbounded_retention() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let task = tokio::spawn(async move {
            writer.write_all(&vec![b'x'; 200000]).await.unwrap();
            writer.write_all(b"\nlast error\n").await.unwrap();
        });
        let tail = tokio::time::timeout(std::time::Duration::from_secs(2), read_stderr_tail(reader)).await.unwrap();
        task.await.unwrap();
        assert_eq!(tail.len(), 8192);
        assert!(tail.ends_with("last error\n"));
    }

    #[test]
    fn stalled_runner_is_killed_and_reaped() {
        let mut command = Command::new("python3");
        command.args(["-c", "import time; time.sleep(30)"]);
        assert!(model_output(command, None, std::time::Duration::from_millis(60)).is_none());
    }
    #[test]
    fn large_runner_output_does_not_deadlock_and_input_reaches_eof() {
        let mut command = Command::new("python3");
        command.args([
            "-c",
            "import json,sys; print(json.dumps({'input':sys.stdin.read(),'data':'x'*200000}))",
        ]);
        let value =
            model_output(command, Some(b"window"), std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(value["input"], "window");
        assert_eq!(value["data"].as_str().unwrap().len(), 200000);
    }
    #[test]
    fn parses_live_hr_beat_lines() {
        assert_eq!(parse_beat_line("  81 bpm (IBI 733 ms)"), Some((81, 733)));
        assert_eq!(
            parse_beat_line("No beats captured. Make sure the ring is worn."),
            None
        );
    }
    #[test]
    fn classifies_sync_failures() {
        assert_eq!(
            classify_sync_failure("Error: no matching Oura ring found"),
            SyncFailure::ScanMiss
        );
        assert_eq!(
            classify_sync_failure("Error: no device found"),
            SyncFailure::ScanMiss
        );
        assert_eq!(
            classify_sync_failure("Error: GATT operation timed out"),
            SyncFailure::Wedged
        );
        assert_eq!(
            classify_sync_failure("Error: scan timeout after 40s"),
            SyncFailure::ScanMiss
        );
        assert_eq!(
            classify_sync_failure("Error: authentication failed"),
            SyncFailure::Failed
        );
        assert_eq!(
            classify_sync_failure(
                "Error: protocol error: protocol error: event batch ended without a summary \
                 packet (184 packet(s) received) — BLE link lost mid-batch? cursor 11474272 \
                 is checkpointed; reconnect and sync again to resume"
            ),
            SyncFailure::LinkLost
        );
    }

    #[test]
    fn host_guard_accepts_loopback_and_opted_in_hosts_only() {
        let tailnet = ["mac.tail1234.ts.net".to_string()];
        assert!(host_allowed(Some("127.0.0.1:8090"), 8090, &[]));
        assert!(host_allowed(Some("localhost:8090"), 8090, &[]));
        // another local port, or no Host at all
        assert!(!host_allowed(Some("localhost:8091"), 8090, &tailnet));
        assert!(!host_allowed(None, 8090, &tailnet));
        // DNS rebinding: an attacker's name that resolves to 127.0.0.1
        assert!(!host_allowed(Some("evil.example:8090"), 8090, &tailnet));
        assert!(!host_allowed(Some("mac.tail1234.ts.net.evil.example"), 8090, &tailnet));
        // `tailscale serve` forwards the phone's Host, with the proxy's HTTPS port
        assert!(host_allowed(Some("mac.tail1234.ts.net:8447"), 8090, &tailnet));
        assert!(host_allowed(Some("MAC.tail1234.ts.net"), 8090, &tailnet));
        assert!(!host_allowed(Some("mac.tail1234.ts.net:8447"), 8090, &[]));
    }

    #[test]
    fn auto_sync_waits_until_stale_and_retries_failures_sooner() {
        let h = 3600.0;
        let state = |attempt: Option<f64>, ok: Option<f64>, error: Option<&str>| Collector {
            every_s: 2.0 * h,
            syncing: false,
            last_attempt_unix: attempt,
            last_ok_unix: ok,
            last_error: error.map(str::to_string),
        };
        // first tick after startup: catch up even if the DB looks fresh
        assert_eq!(collector_next(&state(None, None, None), Some(10.0 * h)), 0.0);
        // after a good sync, wait until the data is 2 h old ...
        let synced = state(Some(13.0 * h), Some(13.0 * h + 40.0), None);
        assert_eq!(collector_next(&synced, Some(13.0 * h + 40.0)), 15.0 * h + 40.0);
        // ... counting a later sync from anywhere (the page's button, the CLI)
        assert_eq!(collector_next(&synced, Some(14.0 * h)), 16.0 * h);
        // and its own success, even when the sync found nothing new to record
        assert_eq!(collector_next(&synced, Some(10.0 * h)), 15.0 * h + 40.0);
        // ring out of range: try again 10 min after the miss, not on every tick
        let missed = state(Some(13.0 * h), None, Some("no matching Oura ring found"));
        assert_eq!(collector_next(&missed, Some(10.0 * h)), 13.0 * h + AUTO_SYNC_RETRY_S);
        // link lost after a checkpoint bumped the DB's sync time: resume in 10 min,
        // not after another 2 h
        let dropped = state(Some(13.0 * h), None, Some("reconnect and sync again to resume"));
        assert_eq!(collector_next(&dropped, Some(13.0 * h + 30.0)), 13.0 * h + AUTO_SYNC_RETRY_S);
    }

    #[test]
    fn sync_retry_policy() {
        // ScanMiss retries for the full 3 attempts (0-based attempt < 2) on a page sync.
        assert!(should_retry(SyncFailure::ScanMiss, 0, PAGE_SYNC_SCAN_RETRIES));
        assert!(should_retry(SyncFailure::ScanMiss, 1, PAGE_SYNC_SCAN_RETRIES));
        assert!(!should_retry(SyncFailure::ScanMiss, 2, PAGE_SYNC_SCAN_RETRIES));
        // The background collector doesn't rescan: its next round comes soon enough.
        assert!(!should_retry(SyncFailure::ScanMiss, 0, 0));
        // A dropped link resumes from the checkpoint a few times per sync.
        assert!(should_retry(SyncFailure::LinkLost, SYNC_RESUMES - 1, 0));
        assert!(!should_retry(SyncFailure::LinkLost, SYNC_RESUMES, 0));
        // Wedged is retried at most once.
        assert!(should_retry(SyncFailure::Wedged, 0, PAGE_SYNC_SCAN_RETRIES));
        assert!(!should_retry(SyncFailure::Wedged, 1, PAGE_SYNC_SCAN_RETRIES));
        // Failed and Success never retry.
        assert!(!should_retry(SyncFailure::Failed, 0, PAGE_SYNC_SCAN_RETRIES));
        assert!(!should_retry(SyncFailure::Success, 0, PAGE_SYNC_SCAN_RETRIES));
    }
}
