// opencode-rs: native Rust CLI wrapper for OpenCode on Termux.
//
// The OpenCode engine itself is NOT reimplemented here: this binary wraps the
// installed OpenCode CLI (Node bundle) with Termux/Android boot support,
// fail-closed proxy environment, WARP pool IP rotation, an IP health probe chat
// and a supervised `run` mode with automatic `continue` on stream cuts.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_PROXY: &str = "http://127.0.0.1:8789";
const DEFAULT_PROBE_PROMPT: &str = "responde ok";
const NO_PROXY_LIST: &str = "localhost,127.0.0.1,::1,0.0.0.0";
// Same TLS ClientHello order as OpenTermuxCode/scripts/lane.sh (the free-model
// gateway rejects Node's default order with 429 FreeUsageLimitError).
const TLS_CIPHERS: &str = "TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA";

#[derive(Clone)]
struct Cfg {
    home: PathBuf,
    dest: PathBuf,
    prefix: PathBuf,
    proxy: String,
}

impl Cfg {
    fn from_env() -> Self {
        let home = env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let dest = env::var_os("OUC_WARP_DEST")
            .or_else(|| env::var_os("OPENCODE_RS_DEST"))
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share/opentermuxcode"));
        let prefix = env::var_os("PREFIX")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/data/data/com.termux/files/usr"));
        let proxy = env::var("OUC_WARP_PROXY")
            .or_else(|_| env::var("OPENCODE_RS_PROXY"))
            .unwrap_or_else(|_| DEFAULT_PROXY.to_string());
        Self { home, dest, prefix, proxy }
    }

    fn logs_dir(&self) -> PathBuf {
        self.dest.join("logs")
    }

    fn state_dir(&self) -> PathBuf {
        self.dest.join("run/opencode-rs")
    }

    fn isolated_config_dir(&self) -> PathBuf {
        self.state_dir().join("config")
    }

    fn probe_session_path(&self) -> PathBuf {
        self.state_dir().join("probe-session")
    }

    fn path_env(&self) -> String {
        let mut parts: Vec<PathBuf> = vec![
            self.prefix.join("bin"),
            self.home.join(".local/bin"),
        ];
        if let Some(p) = env::var_os("PATH") {
            parts.extend(env::split_paths(&p));
        }
        let mut seen = HashSet::new();
        let parts: Vec<PathBuf> = parts.into_iter().filter(|p| seen.insert(p.clone())).collect();
        env::join_paths(parts)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn append_log(cfg: &Cfg, msg: &str) {
    let dir = cfg.logs_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("opencode-rs.log"))
    {
        let _ = writeln!(f, "{} [{}] {}", now_secs(), VERSION, msg);
    }
}

fn log_msg(cfg: &Cfg, msg: &str) {
    eprintln!("[opencode-rs] {msg}");
    append_log(cfg, msg);
}

fn log_only(cfg: &Cfg, msg: &str) {
    append_log(cfg, msg);
}

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn truncate(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push_str("...");
    }
    out
}

fn last_nonempty_line(s: &str) -> String {
    s.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// OpenCode process + proxy environment
// ---------------------------------------------------------------------------

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn looks_like_otc_shim(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else { return false; };
    let mut buf = [0u8; 1024];
    use std::io::Read;
    let Ok(n) = f.read(&mut buf) else { return false; };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.contains("otc_find_real_opencode") || head.contains("OpenTermuxCode shim")
}

fn find_real_opencode(cfg: &Cfg) -> Option<PathBuf> {
    for var in ["OTC_REAL_BIN", "OPENCODE_RS_REAL"] {
        if let Some(p) = env::var_os(var) {
            let p = PathBuf::from(p);
            if p.exists() {
                return Some(p);
            }
        }
    }
    let current = env::current_exe().ok();
    let mut candidates = vec![
        cfg.prefix.join("bin/opencode"),
        PathBuf::from("/data/data/com.termux/files/usr/bin/opencode"),
    ];
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            candidates.push(dir.join("opencode"));
        }
    }
    for c in candidates {
        if !c.exists() {
            continue;
        }
        if let Some(cur) = &current {
            if same_file(&c, cur) {
                continue;
            }
        }
        if looks_like_otc_shim(&c) {
            continue;
        }
        return Some(c);
    }
    None
}

fn apply_runtime_env(cmd: &mut Command, cfg: &Cfg) {
    for key in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        cmd.env(key, &cfg.proxy);
    }
    cmd.env("NODE_USE_ENV_PROXY", "1");
    cmd.env("NO_PROXY", NO_PROXY_LIST);
    cmd.env("no_proxy", NO_PROXY_LIST);
    cmd.env("OUC_WARP_DEST", &cfg.dest);
    cmd.env("PATH", cfg.path_env());
    let node_opts = env::var("NODE_OPTIONS").unwrap_or_default();
    if !node_opts.contains("--tls-cipher-list=") {
        let next = if node_opts.trim().is_empty() {
            format!("--tls-cipher-list={TLS_CIPHERS}")
        } else {
            format!("{node_opts} --tls-cipher-list={TLS_CIPHERS}")
        };
        cmd.env("NODE_OPTIONS", next);
    }
}

fn real_command(cfg: &Cfg, args: &[String]) -> Result<Command, String> {
    let real = find_real_opencode(cfg).ok_or_else(|| {
        format!(
            "no se encontro el binario real de OpenCode (buscado en {}/bin/opencode y PATH); define OTC_REAL_BIN",
            cfg.prefix.display()
        )
    })?;
    let mut cmd = Command::new(real);
    cmd.args(args);
    apply_runtime_env(&mut cmd, cfg);
    Ok(cmd)
}

fn exit_code(status: Option<ExitStatus>) -> i32 {
    match status {
        Some(s) => s.code().unwrap_or(1),
        None => 1,
    }
}

fn wait_child_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
}

fn delegate(cfg: &Cfg, args: &[String]) -> i32 {
    let mut cmd = match real_command(cfg, args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[opencode-rs] {e}");
            return 127;
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("[opencode-rs] no se pudo ejecutar OpenCode: {err}");
        127
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(s) => exit_code(Some(s)),
            Err(e) => {
                eprintln!("[opencode-rs] no se pudo ejecutar OpenCode: {e}");
                127
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal JSON line helpers (no external crates)
// ---------------------------------------------------------------------------

fn parse_json_string(rest: &str) -> Option<String> {
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000c}'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let n = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(n).unwrap_or('\u{fffd}'));
                }
                other => out.push(other),
            },
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}

/// Find `"key": "value"` as a JSON object key (not a string value such as
/// the `"text"` inside `"type":"text"`). Returns the first matching value.
fn extract_json_string(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut from = 0usize;
    while let Some(rel) = line[from..].find(&pat) {
        let idx = from + rel;
        from = idx + pat.len();
        let prev = line[..idx].chars().rev().find(|c| !c.is_whitespace());
        if !matches!(prev, Some('{') | Some(',')) {
            continue;
        }
        let rest = line[idx + pat.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim_start();
        if let Some(v) = parse_json_string(rest) {
            return Some(v);
        }
    }
    None
}

fn is_free_limit_line(line: &str) -> bool {
    line.contains("provider.free-limit")
        || line.contains("FreeUsageLimitError")
        || line.contains("Free usage limit reached")
}

// ---------------------------------------------------------------------------
// Supervised child reader
// ---------------------------------------------------------------------------

enum LineMsg {
    Line(String),
    Eof,
    Err(String),
}

#[derive(Debug)]
enum Outcome {
    Exited(i32),
    FreeLimit,
    IdleTimeout,
    TextSeen,
    Error(String),
}

struct RunResult {
    session: Option<String>,
    got_text: bool,
    outcome: Outcome,
}

fn supervise_child(
    mut child: Child,
    want_json: bool,
    show_text: bool,
    stop_on_text: bool,
    idle: Duration,
    initial_session: Option<String>,
    cfg: &Cfg,
) -> RunResult {
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return RunResult {
            session: initial_session,
            got_text: false,
            outcome: Outcome::Error("sin stdout del proceso hijo".into()),
        };
    };
    let (tx, rx) = mpsc::channel::<LineMsg>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(LineMsg::Eof);
                    break;
                }
                Ok(_) => {
                    let l = line.trim_end_matches(['\r', '\n']).to_string();
                    if tx.send(LineMsg::Line(l)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(LineMsg::Err(e.to_string()));
                    break;
                }
            }
        }
    });

    let mut session = initial_session;
    let mut got_text = false;
    let mut printed_text = false;

    loop {
        match rx.recv_timeout(idle) {
            Ok(LineMsg::Line(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(s) = extract_json_string(&line, "sessionID") {
                    if !s.is_empty() {
                        session = Some(s);
                    }
                }
                let typ = extract_json_string(&line, "type").unwrap_or_default();
                if (typ == "retry" || typ == "error") && is_free_limit_line(&line) {
                    if want_json {
                        println!("{line}");
                        let _ = io::stdout().flush();
                    } else {
                        log_msg(cfg, "free usage limit detectado en el stream");
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return RunResult { session, got_text, outcome: Outcome::FreeLimit };
                }
                if typ == "text" {
                    let text = extract_json_string(&line, "text").unwrap_or_default();
                    if !text.trim().is_empty() {
                        got_text = true;
                        if stop_on_text {
                            if want_json {
                                println!("{line}");
                            } else if show_text {
                                print!("{text}");
                            }
                            let _ = io::stdout().flush();
                            let _ = child.kill();
                            let _ = child.wait();
                            return RunResult { session, got_text, outcome: Outcome::TextSeen };
                        }
                        if want_json {
                            println!("{line}");
                        } else if show_text {
                            print!("{text}");
                            printed_text = true;
                        }
                        let _ = io::stdout().flush();
                        continue;
                    }
                }
                if want_json {
                    println!("{line}");
                    let _ = io::stdout().flush();
                } else if typ == "error" {
                    let msg = extract_json_string(&line, "message").unwrap_or_else(|| line.clone());
                    log_msg(cfg, &format!("error del stream: {}", truncate(&msg, 200)));
                }
            }
            Ok(LineMsg::Eof) => {
                let status = child.wait();
                if printed_text {
                    println!();
                    let _ = io::stdout().flush();
                }
                let code = match status {
                    Ok(s) => s.code().unwrap_or(1),
                    Err(_) => 1,
                };
                let _ = io::stdout().flush();
                return RunResult { session, got_text, outcome: Outcome::Exited(code) };
            }
            Ok(LineMsg::Err(e)) => {
                let _ = child.kill();
                let _ = child.wait();
                return RunResult {
                    session,
                    got_text,
                    outcome: Outcome::Error(format!("lectura de stdout: {e}")),
                };
            }
            Err(RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let _ = child.wait();
                return RunResult { session, got_text, outcome: Outcome::IdleTimeout };
            }
            Err(RecvTimeoutError::Disconnected) => {
                let status = child.wait();
                let code = match status {
                    Ok(s) => s.code().unwrap_or(1),
                    Err(_) => 1,
                };
                return RunResult { session, got_text, outcome: Outcome::Exited(code) };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Config isolation for wrapper-managed private server
// ---------------------------------------------------------------------------

fn prepare_isolated_config(cfg: &Cfg) -> Result<PathBuf, String> {
    let dir = cfg.isolated_config_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("creando {}: {e}", dir.display()))?;
    // Keep user/global AGENTS.md instructions (OpenTermuxCode writes its
    // managed block there) without loading the Node retry plugin, which would
    // race this wrapper's own IP rotation.
    let agents = cfg.home.join(".config/opencode/AGENTS.md");
    if agents.exists() {
        let _ = fs::copy(&agents, dir.join("AGENTS.md"));
    }
    let conf = dir.join("opencode.json");
    if !conf.exists() {
        fs::write(&conf, "{}\n").map_err(|e| format!("escribiendo {}: {e}", conf.display()))?;
    }
    Ok(dir)
}

// ---------------------------------------------------------------------------
// WARP pool + probe chat
// ---------------------------------------------------------------------------

fn pool_script(cfg: &Cfg) -> PathBuf {
    cfg.dest.join("scripts/pool.sh")
}

fn run_pool_next(cfg: &Cfg, timeout: Duration) -> Result<String, String> {
    let pool = pool_script(cfg);
    if !pool.exists() {
        return Err(format!("no existe {}", pool.display()));
    }
    let mut cmd = Command::new("bash");
    cmd.arg(&pool)
        .arg("next")
        .env("OUC_WARP_DEST", &cfg.dest)
        .env("OUC_WARP_PROXY", &cfg.proxy)
        .env("PATH", cfg.path_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("ejecutando pool.sh next: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child
                    .wait_with_output()
                    .map_err(|e| format!("leyendo salida de pool.sh next: {e}"))?;
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                if out.status.success() {
                    return Ok(combined);
                }
                return Err(format!(
                    "pool.sh next termino con error: {}",
                    truncate(last_nonempty_line(&combined).as_str(), 240)
                ));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "pool.sh next excedio {}s esperando un tunel sano",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(150));
            }
            Err(e) => return Err(format!("esperando pool.sh next: {e}")),
        }
    }
}

fn load_probe_session(cfg: &Cfg) -> Option<String> {
    fs::read_to_string(cfg.probe_session_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn save_probe_session(cfg: &Cfg, session: &str) {
    let dir = cfg.state_dir();
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(cfg.probe_session_path(), format!("{session}\n"));
    }
}

// ---------------------------------------------------------------------------
// Probe chat archival + 12h deletion countdown
// ---------------------------------------------------------------------------

fn cleanup_queue_path(cfg: &Cfg) -> PathBuf {
    cfg.state_dir().join("deletion-queue")
}

/// Runs a real OpenCode subcommand with a timeout and captures its output.
fn run_opencode_capture(
    cfg: &Cfg,
    args: &[String],
    timeout: Duration,
) -> Result<(bool, String), String> {
    let mut cmd = real_command(cfg, args)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child
                    .wait_with_output()
                    .map_err(|e| format!("leyendo salida: {e}"))?;
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                return Ok((out.status.success(), combined));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timeout ({}s)", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(150));
            }
            Err(e) => return Err(format!("esperando proceso: {e}")),
        }
    }
}

fn api_session(sid: &str) -> String {
    format!("/api/session/{sid}")
}

/// Archive a probe chat through the running OpenCode service; falls back to an
/// isolated private server (--standalone) if the background service is down.
fn archive_session(cfg: &Cfg, sid: &str) -> bool {
    let path = api_session(sid);
    let body = "{\"archived\":true}".to_string();
    let attempts: [(&[&str], Duration); 2] = [
        (&["api", "PATCH", &path, "-d", &body], Duration::from_secs(90)),
        (&["api", "--standalone", "PATCH", &path, "-d", &body], Duration::from_secs(180)),
    ];
    for (raw, timeout) in attempts {
        let args: Vec<String> = raw.iter().map(|s| s.to_string()).collect();
        match run_opencode_capture(cfg, &args, timeout) {
            Ok((true, _)) => return true,
            Ok((false, out)) => log_only(
                cfg,
                &format!("archivar {sid} fallo ({}): {}", raw[0], truncate(last_nonempty_line(&out).as_str(), 200)),
            ),
            Err(e) => log_only(cfg, &format!("archivar {sid} fallo ({}): {e}", raw[0])),
        }
    }
    false
}

/// Delete a session; a missing session counts as success.
fn delete_session(cfg: &Cfg, sid: &str) -> bool {
    let path = api_session(sid);
    let attempts: [(&[&str], Duration); 2] = [
        (&["api", "DELETE", &path], Duration::from_secs(90)),
        (&["api", "--standalone", "DELETE", &path], Duration::from_secs(180)),
    ];
    for (raw, timeout) in attempts {
        let args: Vec<String> = raw.iter().map(|s| s.to_string()).collect();
        match run_opencode_capture(cfg, &args, timeout) {
            Ok((true, _)) => return true,
            Ok((false, out)) => {
                let lower = out.to_lowercase();
                if lower.contains("sessionnotfound") || lower.contains("session not found") {
                    return true;
                }
                log_only(
                    cfg,
                    &format!("borrar {sid} fallo ({}): {}", raw[0], truncate(last_nonempty_line(&out).as_str(), 200)),
                );
            }
            Err(e) => log_only(cfg, &format!("borrar {sid} fallo ({}): {e}", raw[0])),
        }
    }
    false
}

fn parse_queue(content: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let mut parts = line.trim().splitn(2, '\t');
        let (Some(due), Some(sid)) = (parts.next(), parts.next()) else { continue; };
        let sid = sid.trim();
        if let (Ok(due), false) = (due.trim().parse::<u64>(), sid.is_empty()) {
            out.push((due, sid.to_string()));
        }
    }
    out
}

fn write_queue(cfg: &Cfg, entries: &[(u64, String)]) {
    let dir = cfg.state_dir();
    let _ = fs::create_dir_all(&dir);
    let path = cleanup_queue_path(cfg);
    let tmp = path.with_extension("tmp");
    let body: String = entries
        .iter()
        .map(|(due, sid)| format!("{due}\t{sid}\n"))
        .collect();
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn schedule_deletion(cfg: &Cfg, sid: &str, hours: u64) {
    let path = cleanup_queue_path(cfg);
    let mut entries = fs::read_to_string(&path).map(|c| parse_queue(&c)).unwrap_or_default();
    entries.retain(|(_, s)| s != sid);
    entries.push((now_secs().saturating_add(hours.saturating_mul(3600)), sid.to_string()));
    write_queue(cfg, &entries);
}

fn next_queue_due(cfg: &Cfg) -> Option<u64> {
    fs::read_to_string(cleanup_queue_path(cfg))
        .ok()
        .and_then(|c| parse_queue(&c).into_iter().map(|(due, _)| due).min())
}

/// Delete sessions whose countdown expired; failed deletions retry in 15 min.
fn process_deletion_queue(cfg: &Cfg, quiet: bool) -> usize {
    let path = cleanup_queue_path(cfg);
    let Ok(content) = fs::read_to_string(&path) else { return 0; };
    let now = now_secs();
    let mut remaining = Vec::new();
    let mut deleted = 0usize;
    for (due, sid) in parse_queue(&content) {
        if due > now {
            remaining.push((due, sid));
            continue;
        }
        if !quiet {
            log_msg(cfg, &format!("borrando chat de prueba {sid} (contador de 12h cumplido)"));
        }
        if delete_session(cfg, &sid) {
            deleted += 1;
            if !quiet {
                log_msg(cfg, &format!("chat de prueba {sid} borrado"));
            }
        } else {
            if !quiet {
                log_msg(cfg, &format!("no se pudo borrar {sid}; se reintentara en 15 min"));
            }
            remaining.push((now.saturating_add(900), sid));
        }
    }
    if deleted > 0 || remaining.len() != content.lines().filter(|l| !l.trim().is_empty()).count() {
        write_queue(cfg, &remaining);
    }
    deleted
}

fn maybe_process_due(cfg: &Cfg) {
    if let Some(due) = next_queue_due(cfg) {
        if due <= now_secs() {
            process_deletion_queue(cfg, false);
        }
    }
}

/// Detached worker: sleeps until the next scheduled deletion, deletes it, and
/// exits when the queue is empty. The boot/run/probe commands also process due
/// entries opportunistically in case Android killed the worker.
fn spawn_cleanup_worker(cfg: &Cfg) -> bool {
    let Ok(exe) = env::current_exe() else { return false; };
    let child = Command::new(exe)
        .arg("cleanup")
        .arg("--worker")
        .env("HOME", &cfg.home)
        .env("PREFIX", &cfg.prefix)
        .env("OUC_WARP_DEST", &cfg.dest)
        .env("OUC_WARP_PROXY", &cfg.proxy)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(_) => true,
        Err(e) => {
            log_only(cfg, &format!("no se pudo lanzar worker de borrado: {e}"));
            false
        }
    }
}

fn cmd_cleanup(cfg: &Cfg, worker: bool) -> i32 {
    loop {
        process_deletion_queue(cfg, worker);
        if !worker {
            break;
        }
        let Some(due) = next_queue_due(cfg) else { break; };
        let wait = due.saturating_sub(now_secs()).clamp(1, 60);
        thread::sleep(Duration::from_secs(wait));
    }
    0
}

fn probe_once(
    cfg: &Cfg,
    session: Option<&str>,
    prompt: &str,
    timeout: Duration,
) -> (Option<String>, bool, String, bool) {
    let config_dir = match prepare_isolated_config(cfg) {
        Ok(d) => d,
        Err(e) => return (session.map(str::to_string), false, e, true),
    };
    let mut args: Vec<String> = vec![
        "run".into(),
        "--standalone".into(),
        "--format".into(),
        "json".into(),
    ];
    if let Some(sid) = session {
        args.push("--session".into());
        args.push(sid.to_string());
    }
    args.push(prompt.to_string());
    let mut cmd = match real_command(cfg, &args) {
        Ok(c) => c,
        Err(e) => return (session.map(str::to_string), false, e, true),
    };
    cmd.env("OPENCODE_CONFIG_DIR", &config_dir);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (session.map(str::to_string), false, format!("spawn: {e}"), true),
    };
    let res = supervise_child(
        child,
        false,
        false,
        true,
        timeout,
        session.map(str::to_string),
        cfg,
    );
    let ok = matches!(res.outcome, Outcome::TextSeen);
    let keep_session = !matches!(res.outcome, Outcome::Exited(_) | Outcome::Error(_));
    let detail = match &res.outcome {
        Outcome::TextSeen => "ok".to_string(),
        Outcome::FreeLimit => "free usage limit".to_string(),
        Outcome::IdleTimeout => format!("timeout ({}s sin respuesta)", timeout.as_secs()),
        Outcome::Exited(code) => format!("termino con codigo {code} sin texto"),
        Outcome::Error(e) => e.clone(),
    };
    (res.session, ok, detail, keep_session)
}

/// Rotate to a new IP and probe the dedicated chat with "responde ok" until
/// the IP answers. Rotates again on failure. Returns the probe answer.
fn ensure_healthy_ip(
    cfg: &Cfg,
    probe_session: &mut Option<String>,
    probe_prompt: &str,
    probe_timeout: Duration,
    switch_timeout: Duration,
    max_switches: usize,
) -> Result<String, String> {
    let pool = pool_script(cfg);
    if !pool.exists() {
        return Err(format!("no existe {} (instala OpenTermuxCode o define OUC_WARP_DEST)", pool.display()));
    }
    let mut switches = 0usize;
    loop {
        if max_switches > 0 && switches >= max_switches {
            return Err(format!("se agotaron los {max_switches} cambios de IP sin encontrar una IP sana"));
        }
        switches += 1;
        log_msg(cfg, &format!("cambiando de IP (intento {switches})..."));
        match run_pool_next(cfg, switch_timeout) {
            Ok(out) => log_msg(cfg, &format!("pool: {}", truncate(last_nonempty_line(&out).as_str(), 240))),
            Err(e) => {
                log_msg(cfg, &format!("cambio de IP fallo: {e}"));
                thread::sleep(Duration::from_secs(3));
                continue;
            }
        }
        log_msg(cfg, &format!("probando IP con chat de prueba: \"{probe_prompt}\""));
        let had_session = probe_session.is_some();
        let (session, ok, detail, keep_session) =
            probe_once(cfg, probe_session.as_deref(), probe_prompt, probe_timeout);
        if keep_session {
            if session.is_some() && session != *probe_session {
                if let Some(sid) = &session {
                    save_probe_session(cfg, sid);
                }
                *probe_session = session;
            }
        } else if had_session {
            // A broken/pending probe chat can fail with "Transport: fetch failed"
            // on every IP; start a fresh dedicated chat on the next attempt.
            let _ = fs::remove_file(cfg.probe_session_path());
            *probe_session = None;
            log_msg(cfg, "sesion de prueba reiniciada para el siguiente intento");
        }
        if ok {
            log_msg(cfg, "IP sana: el chat de prueba respondio");
            if let Some(sid) = probe_session.clone() {
                if archive_session(cfg, &sid) {
                    log_msg(cfg, &format!("chat de prueba {sid} archivado"));
                } else {
                    log_msg(cfg, &format!("no se pudo archivar {sid}; se programara el borrado igual"));
                }
                let hours = env_u64("OPENCODE_RS_DELETE_HOURS", 12);
                schedule_deletion(cfg, &sid, hours);
                log_msg(cfg, &format!("borrado de {sid} programado en {hours}h"));
                let _ = fs::remove_file(cfg.probe_session_path());
                *probe_session = None;
                spawn_cleanup_worker(cfg);
                maybe_process_due(cfg);
            }
            return Ok("ok".into());
        }
        log_msg(cfg, &format!("la IP no sirve ({detail}); cambiando de nuevo..."));
    }
}

// ---------------------------------------------------------------------------
// run: supervised run with auto-continue
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct Carry {
    server: Option<String>,
    model: Option<String>,
    agent: Option<String>,
    log_level: Option<String>,
    standalone: bool,
    has_server: bool,
    auto: bool,
    thinking: bool,
    print_logs: bool,
}

struct RunOpts {
    want_json: bool,
    session: Option<String>,
    clean_args: Vec<String>,
    carry: Carry,
    probe_session: Option<String>,
    probe_prompt: Option<String>,
    max_continues: Option<usize>,
    isolate: bool,
}

fn take_value(args: &[String], i: &mut usize, inline: Option<&str>) -> Option<String> {
    if let Some(v) = inline {
        return Some(v.to_string());
    }
    if *i + 1 < args.len() {
        *i += 1;
        return Some(args[*i].clone());
    }
    None
}

fn parse_run_args(args: &[String]) -> Result<RunOpts, String> {
    let mut opts = RunOpts {
        want_json: false,
        session: None,
        clean_args: Vec::new(),
        carry: Carry::default(),
        probe_session: None,
        probe_prompt: None,
        max_continues: None,
        isolate: true,
    };
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v)),
            _ => (a.as_str(), None),
        };
        match name {
            "--probe-session" => {
                opts.probe_session = take_value(args, &mut i, inline);
            }
            "--probe-prompt" => {
                opts.probe_prompt = take_value(args, &mut i, inline);
            }
            "--max-continues" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--max-continues requiere un numero".to_string())?;
                opts.max_continues = Some(
                    v.parse::<usize>()
                        .map_err(|_| format!("--max-continues invalido: {v}"))?,
                );
            }
            "--format" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--format requiere un valor".to_string())?;
                opts.want_json = v == "json";
                // always forced to json for the child; not copied to clean_args
            }
            "--session" | "-s" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--session requiere un valor".to_string())?;
                opts.session = Some(v.clone());
                opts.clean_args.push("--session".into());
                opts.clean_args.push(v);
            }
            "--server" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--server requiere un valor".to_string())?;
                opts.carry.server = Some(v.clone());
                opts.carry.has_server = true;
                opts.clean_args.push("--server".into());
                opts.clean_args.push(v);
            }
            "--model" | "-m" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--model requiere un valor".to_string())?;
                opts.carry.model = Some(v.clone());
                opts.clean_args.push("--model".into());
                opts.clean_args.push(v);
            }
            "--agent" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--agent requiere un valor".to_string())?;
                opts.carry.agent = Some(v.clone());
                opts.clean_args.push("--agent".into());
                opts.clean_args.push(v);
            }
            "--log-level" => {
                let v = take_value(args, &mut i, inline)
                    .ok_or_else(|| "--log-level requiere un valor".to_string())?;
                opts.carry.log_level = Some(v.clone());
                opts.clean_args.push("--log-level".into());
                opts.clean_args.push(v);
            }
            "--standalone" => {
                opts.carry.standalone = true;
                opts.clean_args.push("--standalone".into());
            }
            "--auto" => {
                opts.carry.auto = true;
                opts.clean_args.push("--auto".into());
            }
            "--thinking" => {
                opts.carry.thinking = true;
                opts.clean_args.push("--thinking".into());
            }
            "--print-logs" => {
                opts.carry.print_logs = true;
                opts.clean_args.push("--print-logs".into());
            }
            "--title" | "--file" | "-f" | "--worktree" | "-w" | "--fork" | "--archived" | "--continue" | "-c" => {
                // One-shot flags for the initial invocation only; keep them in
                // clean_args verbatim (with their value when they take one).
                opts.clean_args.push(a.clone());
                if inline.is_none() && matches!(name, "--title" | "--file" | "-f" | "--worktree" | "-w") {
                    if i + 1 < args.len() {
                        i += 1;
                        opts.clean_args.push(args[i].clone());
                    }
                }
            }
            _ => {
                // Message tokens and any other flags go to the initial run.
                opts.clean_args.push(a.clone());
                // Preserve "--flag value" shape for unknown long flags so we
                // do not accidentally inline them; leave unchanged.
            }
        }
        i += 1;
    }
    opts.isolate = !opts.carry.has_server;
    Ok(opts)
}

fn initial_run_args(opts: &RunOpts) -> Vec<String> {
    let mut a: Vec<String> = vec!["run".into(), "--format".into(), "json".into()];
    if opts.isolate && !opts.carry.standalone {
        a.push("--standalone".into());
    }
    a.extend(opts.clean_args.iter().cloned());
    a
}

fn continue_run_args(carry: &Carry, session: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec!["run".into(), "--format".into(), "json".into()];
    if !carry.has_server || carry.standalone {
        a.push("--standalone".into());
    }
    if let Some(v) = &carry.server {
        a.push("--server".into());
        a.push(v.clone());
    }
    if let Some(v) = &carry.model {
        a.push("--model".into());
        a.push(v.clone());
    }
    if let Some(v) = &carry.agent {
        a.push("--agent".into());
        a.push(v.clone());
    }
    if let Some(v) = &carry.log_level {
        a.push("--log-level".into());
        a.push(v.clone());
    }
    if carry.auto {
        a.push("--auto".into());
    }
    if carry.thinking {
        a.push("--thinking".into());
    }
    if carry.print_logs {
        a.push("--print-logs".into());
    }
    if let Some(sid) = session {
        a.push("--session".into());
        a.push(sid.to_string());
    }
    a.push("continue".into());
    a
}

fn spawn_run_child(
    cfg: &Cfg,
    args: &[String],
    isolate: bool,
    is_probe: bool,
) -> Result<Child, String> {
    let mut cmd = real_command(cfg, args)?;
    if isolate {
        let dir = prepare_isolated_config(cfg)?;
        cmd.env("OPENCODE_CONFIG_DIR", dir);
    }
    cmd.stdin(if is_probe { Stdio::null() } else { Stdio::inherit() })
        .stdout(Stdio::piped())
        .stderr(if is_probe { Stdio::null() } else { Stdio::inherit() });
    cmd.spawn().map_err(|e| format!("iniciando OpenCode: {e}"))
}

fn cmd_run(cfg: &Cfg, args: &[String]) -> i32 {
    let opts = match parse_run_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[opencode-rs] {e}");
            return 2;
        }
    };
    let want_json = opts.want_json;
    let idle = Duration::from_secs(env_u64("OPENCODE_RS_IDLE_TIMEOUT", 180));
    let probe_timeout = Duration::from_secs(env_u64("OPENCODE_RS_PROBE_TIMEOUT", 180));
    let switch_timeout = Duration::from_secs(env_u64("OPENCODE_RS_SWITCH_TIMEOUT", 260));
    let max_switches = env_u64("OPENCODE_RS_MAX_SWITCHES", 0) as usize;
    let max_continues = opts
        .max_continues
        .unwrap_or_else(|| env_u64("OPENCODE_RS_MAX_CONTINUES", 20) as usize);
    let probe_prompt = opts
        .probe_prompt
        .clone()
        .or_else(|| env::var("OPENCODE_RS_PROBE_PROMPT").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PROBE_PROMPT.to_string());
    let mut probe_session = opts
        .probe_session
        .clone()
        .or_else(|| env::var("OPENCODE_RS_PROBE_SESSION").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| load_probe_session(cfg));

    let initial_args = initial_run_args(&opts);
    let first = match spawn_run_child(cfg, &initial_args, opts.isolate, false) {
        Ok(c) => c,
        Err(e) => {
            log_msg(cfg, &e);
            return 127;
        }
    };
    let mut session = opts.session.clone();
    let mut res = supervise_child(first, want_json, true, false, idle, session.clone(), cfg);
    if let Some(s) = res.session.clone() {
        session = Some(s);
    }
    let mut continues = 0usize;
    let mut last_reason = String::new();

    let mut needs_ip = false;

    loop {
        let mut last_code = 0i32;
        match res.outcome {
            Outcome::Exited(0) => return 0,
            Outcome::Exited(code) => {
                last_code = code;
                last_reason = format!("OpenCode termino con codigo {code}");
                needs_ip = false;
            }
            Outcome::FreeLimit => {
                last_reason = "free usage limit".into();
                needs_ip = true;
            }
            Outcome::IdleTimeout => {
                last_reason = format!("stream cortado ({}s sin datos)", idle.as_secs());
                needs_ip = false;
            }
            Outcome::Error(e) => {
                last_reason = format!("error del stream: {e}");
                needs_ip = false;
            }
            Outcome::TextSeen => return 0,
        }
        if session.is_none() {
            // Nothing to continue (for example OpenCode rejected an invalid flag
            // before creating a session): fail fast instead of looping.
            log_msg(cfg, &format!("{last_reason}; no hay sesion que continuar, abortando"));
            return if last_code != 0 { last_code } else { 1 };
        }
        log_msg(cfg, &format!("{last_reason}; iniciando recuperacion"));
        if max_continues > 0 && continues >= max_continues {
            log_msg(cfg, &format!("se alcanzo el maximo de {max_continues} continues; abortando"));
            return 1;
        }
        if needs_ip {
            if let Err(e) = ensure_healthy_ip(
                cfg,
                &mut probe_session,
                &probe_prompt,
                probe_timeout,
                switch_timeout,
                max_switches,
            ) {
                log_msg(cfg, &format!("no se pudo obtener una IP sana: {e}"));
                return 1;
            }
        }
        continues += 1;
        let retry_args = continue_run_args(&opts.carry, session.as_deref());
        let sid_label = session.as_deref().unwrap_or("(sin sesion)");
        log_msg(cfg, &format!("enviando continue #{continues} a la sesion {sid_label}"));
        let child = match spawn_run_child(cfg, &retry_args, opts.isolate, false) {
            Ok(c) => c,
            Err(e) => {
                log_msg(cfg, &format!("no se pudo relanzar OpenCode: {e}"));
                return 1;
            }
        };
        res = supervise_child(child, want_json, true, false, idle, session.clone(), cfg);
        if let Some(s) = res.session.clone() {
            session = Some(s);
        }
    }
}

// ---------------------------------------------------------------------------
// boot / install-boot
// ---------------------------------------------------------------------------

fn wait_network(timeout: Duration) -> bool {
    let addr: SocketAddr = SocketAddr::from(([1, 1, 1, 1], 443));
    let start = Instant::now();
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn cmd_boot(cfg: &Cfg) -> i32 {
    log_only(cfg, &format!("=== boot {}", now_secs()));
    let wake = cfg.prefix.join("bin/termux-wake-lock");
    if wake.exists() {
        let _ = Command::new(&wake)
            .env("PATH", cfg.path_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    log_msg(cfg, "esperando red...");
    if wait_network(Duration::from_secs(120)) {
        log_msg(cfg, "red disponible");
    } else {
        log_msg(cfg, "sin red tras 120s; continuando igualmente");
    }
    let warp = cfg.dest.join("scripts/warp-start.sh");
    if warp.exists() {
        log_msg(cfg, "iniciando pool WARP/Tor...");
        let bash = cfg.prefix.join("bin/bash");
        let bash = if bash.exists() { bash } else { PathBuf::from("bash") };
        let status = Command::new(bash)
            .arg(&warp)
            .env("OUC_WARP_DEST", &cfg.dest)
            .env("OUC_WARP_PROXY", &cfg.proxy)
            .env("PATH", cfg.path_env())
            .env("HOME", &cfg.home)
            .stdin(Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => log_msg(cfg, "pool WARP/Tor listo"),
            Ok(s) => log_msg(cfg, &format!("warp-start.sh termino con codigo {}", exit_code(Some(s)))),
            Err(e) => log_msg(cfg, &format!("no se pudo ejecutar warp-start.sh: {e}")),
        }
    } else {
        log_msg(cfg, &format!("no existe {}; se omite el pool", warp.display()));
    }
    let args: Vec<String> = vec!["service".into(), "start".into()];
    match real_command(cfg, &args) {
        Ok(mut cmd) => {
            log_msg(cfg, "iniciando servicio OpenCode...");
            cmd.stdin(Stdio::null());
            match cmd.spawn() {
                Ok(mut child) => match wait_child_timeout(&mut child, Duration::from_secs(120)) {
                    Some(s) if s.success() => {
                        log_msg(cfg, "servicio OpenCode iniciado");
                        return 0;
                    }
                    Some(s) => {
                        log_msg(cfg, &format!("service start termino con codigo {}", exit_code(Some(s))));
                        return 1;
                    }
                    None => {
                        log_msg(cfg, "service start excedio 120s");
                        return 1;
                    }
                },
                Err(e) => {
                    log_msg(cfg, &format!("no se pudo iniciar el servicio OpenCode: {e}"));
                    return 1;
                }
            }
        }
        Err(e) => {
            log_msg(cfg, &e);
            127
        }
    }
}

fn cmd_install_boot(cfg: &Cfg) -> i32 {
    let exe = match env::current_exe().and_then(|p| fs::canonicalize(p)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[opencode-rs] no se pudo resolver la ruta del binario: {e}");
            return 1;
        }
    };
    let boot_dir = cfg.home.join(".termux/boot");
    if let Err(e) = fs::create_dir_all(&boot_dir) {
        eprintln!("[opencode-rs] no se pudo crear {}: {e}", boot_dir.display());
        return 1;
    }
    let termux_sh = cfg.prefix.join("bin/sh");
    let sh_path = if termux_sh.exists() {
        termux_sh.to_string_lossy().into_owned()
    } else {
        "/bin/sh".to_string()
    };
    let script = boot_dir.join("opencode-rs.sh");
    let content = format!(
        "#!{sh_path}\n\
# Generated by opencode-rs {VERSION}.\n\
# Native ELF binary: Termux:Boot does not need /usr/bin/env or termux-exec.\n\
export HOME=\"${{HOME:-/data/data/com.termux/files/home}}\"\n\
export PREFIX=\"${{PREFIX:-/data/data/com.termux/files/usr}}\"\n\
export PATH=\"$PREFIX/bin:$HOME/.local/bin:$PATH\"\n\
if [ -f \"$PREFIX/lib/libtermux-exec-ld-preload.so\" ]; then\n\
  case \":${{LD_PRELOAD:-}}:\" in\n\
    *libtermux-exec-ld-preload.so:*) ;;\n\
    *) export LD_PRELOAD=\"$PREFIX/lib/libtermux-exec-ld-preload.so${{LD_PRELOAD:+:$LD_PRELOAD}}\" ;;\n\
  esac\n\
fi\n\
DEST=\"${{OUC_WARP_DEST:-$HOME/.local/share/opentermuxcode}}\"\n\
mkdir -p \"$DEST/logs\" 2>/dev/null || true\n\
( {exe} boot ) >> \"$DEST/logs/boot.log\" 2>&1 < /dev/null &\n",
        exe = shell_quote(&exe.to_string_lossy())
    );
    if let Err(e) = fs::write(&script, content) {
        eprintln!("[opencode-rs] no se pudo escribir {}: {e}", script.display());
        return 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&script, fs::Permissions::from_mode(0o700));
    }
    println!("[ok] boot script instalado: {}", script.display());
    let legacy = boot_dir.join("opentermuxcode.sh");
    if legacy.exists() {
        let ours = fs::read_to_string(&legacy).unwrap_or_default().contains("opentermuxcode");
        if ours {
            let bak = boot_dir.join("opentermuxcode.sh.bak");
            let _ = fs::remove_file(&bak);
            match fs::rename(&legacy, &bak) {
                Ok(_) => println!("[ok] boot legacy desactivado: {} -> {}", legacy.display(), bak.display()),
                Err(e) => eprintln!("[warn] no se pudo apartar {}: {e}", legacy.display()),
            }
        }
    }
    println!("Reinicia Android o ejecuta: {} boot", exe.display());
    0
}

// ---------------------------------------------------------------------------
// ip / probe commands + help
// ---------------------------------------------------------------------------

fn cmd_ip(cfg: &Cfg, args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let pool = pool_script(cfg);
    if !pool.exists() {
        eprintln!("[opencode-rs] no existe {} (define OUC_WARP_DEST)", pool.display());
        return 1;
    }
    let action = match sub {
        "status" | "state" => "status",
        "next" | "rotate" | "switch" | "change" => "next",
        _ => {
            eprintln!("uso: opencode-rs ip [status|next]");
            return 2;
        }
    };
    match Command::new("bash")
        .arg(&pool)
        .arg(action)
        .env("OUC_WARP_DEST", &cfg.dest)
        .env("OUC_WARP_PROXY", &cfg.proxy)
        .env("PATH", cfg.path_env())
        .status()
    {
        Ok(s) => exit_code(Some(s)),
        Err(e) => {
            eprintln!("[opencode-rs] no se pudo ejecutar pool.sh: {e}");
            1
        }
    }
}

fn cmd_probe(cfg: &Cfg, args: &[String]) -> i32 {
    let mut prompt = env::var("OPENCODE_RS_PROBE_PROMPT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PROBE_PROMPT.to_string());
    let mut probe_timeout = Duration::from_secs(env_u64("OPENCODE_RS_PROBE_TIMEOUT", 180));
    let mut switch_timeout = Duration::from_secs(env_u64("OPENCODE_RS_SWITCH_TIMEOUT", 260));
    let mut max_switches = env_u64("OPENCODE_RS_MAX_SWITCHES", 0) as usize;
    let mut i = 0usize;
    while i < args.len() {
        let (name, inline) = match args[i].split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v)),
            _ => (args[i].as_str(), None),
        };
        let mut next_val = |i: &mut usize| -> Option<String> {
            if let Some(v) = inline {
                return Some(v.to_string());
            }
            if *i + 1 < args.len() {
                *i += 1;
                Some(args[*i].clone())
            } else {
                None
            }
        };
        match name {
            "--prompt" => {
                if let Some(v) = next_val(&mut i) {
                    prompt = v;
                }
            }
            "--timeout" => {
                if let Some(v) = next_val(&mut i) {
                    if let Ok(n) = v.parse::<u64>() {
                        probe_timeout = Duration::from_secs(n);
                    }
                }
            }
            "--max-switches" => {
                if let Some(v) = next_val(&mut i) {
                    if let Ok(n) = v.parse::<usize>() {
                        max_switches = n;
                    }
                }
            }
            "--help" | "-h" => {
                println!("uso: opencode-rs probe [--prompt TEXTO] [--timeout SEG] [--max-switches N]");
                return 0;
            }
            other => {
                eprintln!("[opencode-rs] opcion desconocida para probe: {other}");
                return 2;
            }
        }
        i += 1;
    }
    let mut probe_session = env::var("OPENCODE_RS_PROBE_SESSION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| load_probe_session(cfg));
    match ensure_healthy_ip(
        cfg,
        &mut probe_session,
        &prompt,
        probe_timeout,
        switch_timeout,
        max_switches,
    ) {
        Ok(_) => {
            println!("IP sana.");
            0
        }
        Err(e) => {
            eprintln!("[opencode-rs] {e}");
            1
        }
    }
}

fn print_help() {
    println!(
        "opencode-rs {VERSION} - CLI en Rust para OpenCode en Termux\n\
\n\
Uso:\n\
  opencode-rs run [opciones de opencode run] [mensaje]   run supervisado\n\
  opencode-rs ip [status|next]                            estado o cambio de IP (WARP pool)\n\
  opencode-rs probe [--prompt T] [--timeout S]            cambia de IP, prueba con un chat y lo archiva\n\
  opencode-rs boot                                        arranque (red, pool, servicio)\n\
  opencode-rs install-boot                                instala ~/.termux/boot/opencode-rs.sh\n\
  opencode-rs help | --rs-version                         esta ayuda / version\n\
  opencode-rs <cualquier otro comando>                    delega en OpenCode real\n\
\n\
run supervisado:\n\
  Fuerza --format json en OpenCode: si pides --format json recibes el JSON crudo;\n\
  si no, se imprime solo el texto. Si llega free usage limit o el stream se corta,\n\
  cambia de IP, prueba el chat de prueba hasta que responda y envia 'continue' a\n\
  la misma sesion hasta reanudar/completar el stream.\n\
  Opciones propias: --probe-session ID, --probe-prompt TEXTO, --max-continues N\n\
  Variables: OPENCODE_RS_IDLE_TIMEOUT=180 OPENCODE_RS_PROBE_TIMEOUT=180\n\
             OPENCODE_RS_MAX_CONTINUES=20 OPENCODE_RS_MAX_SWITCHES=0 (0=sin limite)\n\
             OPENCODE_RS_PROBE_PROMPT=\"responde ok\" OPENCODE_RS_DELETE_HOURS=12\n\
             OUC_WARP_DEST=... OUC_WARP_PROXY=...\n\
             OPENCODE_RS_REAL=/ruta/al/opencode (o OTC_REAL_BIN)\n\
\n\
El motor OpenCode no se reescribe: opencode-rs envuelve el CLI real y anade el\n\
proxy fail-closed, rotacion de IP, prueba de IP, auto-continue y arranque Android."
    );
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn run_main(cfg: &Cfg, args: &[String]) -> i32 {
    maybe_process_due(cfg);
    match args.first().map(String::as_str) {
        Some("help") | Some("--rs-help") => {
            print_help();
            0
        }
        Some("--rs-version") | Some("rs-version") => {
            println!("opencode-rs {VERSION}");
            0
        }
        Some("boot") => cmd_boot(cfg),
        Some("install-boot") => cmd_install_boot(cfg),
        Some("ip") | Some("rotate") => cmd_ip(cfg, if args.first().map(String::as_str) == Some("rotate") { &args[1..] } else { &args[1..] }),
        Some("probe") => cmd_probe(cfg, &args[1..]),
        Some("cleanup") => cmd_cleanup(cfg, args.get(1).map(String::as_str) == Some("--worker")),
        Some("run") => cmd_run(cfg, &args[1..]),
        _ => delegate(cfg, args),
    }
}

fn main() {
    let cfg = Cfg::from_env();
    let args: Vec<String> = env::args().skip(1).collect();
    let code = run_main(&cfg, &args);
    std::process::exit(code);
}
