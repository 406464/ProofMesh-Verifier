use pm_verifier_contract::http::{ClockMode, Role, ScopedToken, ServerConfig};
use pm_verifier_contract::protocol::{Receipt, Request, MAX_PREVIEW_BYTES};
use pm_verifier_contract::queue::{QueueStore, TrustPolicy};
use serde_json::json;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

fn read_limited_stdin(limit: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let max_read = (limit as u64).saturating_add(1);
    io::stdin()
        .take(max_read)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("read stdin failed: {err}"))?;
    if bytes.len() > limit {
        return Err(format!("stdin exceeds {limit} byte limit"));
    }
    Ok(bytes)
}

fn take_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag {flag}"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_u64_flag(args: &[String], idx: &mut usize, flag: &str) -> Result<u64, String> {
    let raw = take_value(args, idx, flag)?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid u64 value '{raw}' for {flag}"))
}

fn parse_u32_flag(args: &[String], idx: &mut usize, flag: &str) -> Result<u32, String> {
    let raw = take_value(args, idx, flag)?;
    raw.parse::<u32>()
        .map_err(|_| format!("invalid u32 value '{raw}' for {flag}"))
}

fn run_preview() -> Result<String, String> {
    let bytes = read_limited_stdin(MAX_PREVIEW_BYTES)?;
    let value = pm_verifier_contract::preview(&bytes).ok_or_else(|| "invalid input".to_string())?;
    serde_json::to_string(&value).map_err(|err| format!("serialize output failed: {err}"))
}

fn run_enqueue(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut max_attempts: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--max-attempts" => {
                let v = parse_u32_flag(args, &mut i, "--max-attempts")?;
                set_once(&mut max_attempts, v, "--max-attempts")?;
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let bytes = read_limited_stdin(MAX_PREVIEW_BYTES)?;
    let req: Request =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid request JSON: {err}"))?;
    let store = match max_attempts {
        Some(n) => QueueStore::with_max_attempts(&dir, n).map_err(|err| err.to_string())?,
        None => QueueStore::in_state_dir(&dir),
    };
    let res = store
        .transact(|q| q.enqueue(req))
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&res).map_err(|err| format!("serialize output failed: {err}"))
}

fn run_claim(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut worker: Option<String> = None;
    let mut now: Option<u64> = None;
    let mut ttl: Option<u64> = None;
    let mut capabilities: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--worker" => {
                let v = take_value(args, &mut i, "--worker")?;
                set_once(&mut worker, v, "--worker")?;
            }
            "--now" => {
                let v = parse_u64_flag(args, &mut i, "--now")?;
                set_once(&mut now, v, "--now")?;
            }
            "--ttl" => {
                let v = parse_u64_flag(args, &mut i, "--ttl")?;
                set_once(&mut ttl, v, "--ttl")?;
            }
            "--capability" => {
                capabilities.push(take_value(args, &mut i, "--capability")?);
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let worker = worker.ok_or_else(|| "missing required --worker".to_string())?;
    let now = now.ok_or_else(|| "missing required --now".to_string())?;
    let ttl = ttl.ok_or_else(|| "missing required --ttl".to_string())?;

    let store = QueueStore::in_state_dir(&dir);
    let lease = store
        .transact(|q| q.claim(&worker, &capabilities, now, ttl))
        .map_err(|err| err.to_string())?;
    let out = match lease {
        Some(lease) => json!({"status": "claimed", "lease": lease}),
        None => json!({"status": "empty", "lease": null}),
    };
    serde_json::to_string(&out).map_err(|err| format!("serialize output failed: {err}"))
}

fn run_renew(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut request_id: Option<String> = None;
    let mut lease_id: Option<String> = None;
    let mut worker: Option<String> = None;
    let mut now: Option<u64> = None;
    let mut ttl: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--request-id" => {
                let v = take_value(args, &mut i, "--request-id")?;
                set_once(&mut request_id, v, "--request-id")?;
            }
            "--lease-id" => {
                let v = take_value(args, &mut i, "--lease-id")?;
                set_once(&mut lease_id, v, "--lease-id")?;
            }
            "--worker" => {
                let v = take_value(args, &mut i, "--worker")?;
                set_once(&mut worker, v, "--worker")?;
            }
            "--now" => {
                let v = parse_u64_flag(args, &mut i, "--now")?;
                set_once(&mut now, v, "--now")?;
            }
            "--ttl" => {
                let v = parse_u64_flag(args, &mut i, "--ttl")?;
                set_once(&mut ttl, v, "--ttl")?;
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let request_id = request_id.ok_or_else(|| "missing required --request-id".to_string())?;
    let lease_id = lease_id.ok_or_else(|| "missing required --lease-id".to_string())?;
    let worker = worker.ok_or_else(|| "missing required --worker".to_string())?;
    let now = now.ok_or_else(|| "missing required --now".to_string())?;
    let ttl = ttl.ok_or_else(|| "missing required --ttl".to_string())?;

    let store = QueueStore::in_state_dir(&dir);
    let lease = store
        .transact(|q| q.renew(&request_id, &lease_id, &worker, now, ttl))
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&json!({"status": "renewed", "lease": lease}))
        .map_err(|err| format!("serialize output failed: {err}"))
}

fn run_reap(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut now: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--now" => {
                let v = parse_u64_flag(args, &mut i, "--now")?;
                set_once(&mut now, v, "--now")?;
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let now = now.ok_or_else(|| "missing required --now".to_string())?;

    let store = QueueStore::in_state_dir(&dir);
    let summary = store
        .transact(|q| q.reap_expired(now))
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&summary).map_err(|err| format!("serialize output failed: {err}"))
}

fn run_complete(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut now: Option<u64> = None;
    let mut offline_only = false;
    let mut trusted_executor: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--now" => {
                let v = parse_u64_flag(args, &mut i, "--now")?;
                set_once(&mut now, v, "--now")?;
            }
            "--offline-only" => {
                if offline_only {
                    return Err("duplicate flag --offline-only".to_string());
                }
                offline_only = true;
            }
            "--trusted-executor" => {
                let v = take_value(args, &mut i, "--trusted-executor")?;
                set_once(&mut trusted_executor, v, "--trusted-executor")?;
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    if offline_only && trusted_executor.is_some() {
        return Err("--offline-only and --trusted-executor are mutually exclusive".to_string());
    }
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let now = now.ok_or_else(|| "missing required --now".to_string())?;
    let policy = match trusted_executor {
        Some(worker) => TrustPolicy::with_trusted_executor(&worker).map_err(|e| e.to_string())?,
        None => TrustPolicy::offline_only(),
    };
    let bytes = read_limited_stdin(MAX_PREVIEW_BYTES)?;
    let receipt: Receipt =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid receipt JSON: {err}"))?;

    let store = QueueStore::in_state_dir(&dir);
    let result = store
        .transact(|q| q.complete(receipt, &policy, now))
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&result).map_err(|err| format!("serialize output failed: {err}"))
}

fn run_status(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut request_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--request-id" => {
                let v = take_value(args, &mut i, "--request-id")?;
                set_once(&mut request_id, v, "--request-id")?;
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let request_id = request_id.ok_or_else(|| "missing required --request-id".to_string())?;

    let store = QueueStore::in_state_dir(&dir);
    let view = store
        .read(|q| q.status(&request_id))
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&view).map_err(|err| format!("serialize output failed: {err}"))
}

#[derive(Default)]
struct TokenArgs {
    all: Option<String>,
    submit: Option<String>,
    worker: Option<String>,
    executor: Option<String>,
    admin: Option<String>,
    file: Option<String>,
}

fn env_token(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn load_token_file(path: &str) -> Result<Vec<ScopedToken>, String> {
    const MAX_TOKEN_FILE_BYTES: usize = 64 * 1024;
    let file = fs::File::open(path).map_err(|err| format!("read token file failed: {err}"))?;
    let mut bytes = Vec::new();
    file.take((MAX_TOKEN_FILE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("read token file failed: {err}"))?;
    if bytes.len() > MAX_TOKEN_FILE_BYTES {
        return Err("token file exceeds 64 KiB".to_string());
    }
    let text = String::from_utf8(bytes).map_err(|_| "token file is not UTF-8".to_string())?;
    let mut tokens = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Only an exact known role name before `=` is a role prefix. Anything
        // else (for example raw base64 with `=` padding) is one `all` token,
        // and error messages never echo a token value.
        let scoped = line.split_once('=').and_then(|(role, secret)| match role {
            "all" => Some(ScopedToken::all(secret)),
            "submit" => Some(ScopedToken::for_role(Role::Submit, secret)),
            "worker" => Some(ScopedToken::for_role(Role::Worker, secret)),
            "executor" => Some(ScopedToken::for_role(Role::Executor, secret)),
            "admin" => Some(ScopedToken::for_role(Role::Admin, secret)),
            _ => None,
        });
        tokens.push(scoped.unwrap_or_else(|| ScopedToken::all(line)));
    }
    Ok(tokens)
}

fn build_tokens(args: &TokenArgs) -> Result<Vec<ScopedToken>, String> {
    let mut tokens = Vec::new();
    if let Some(token) = args
        .all
        .clone()
        .or_else(|| env_token("PM_VERIFIER_AUTH_TOKEN"))
    {
        tokens.push(ScopedToken::all(token));
    }
    if let Some(token) = args
        .submit
        .clone()
        .or_else(|| env_token("PM_VERIFIER_SUBMIT_TOKEN"))
    {
        tokens.push(ScopedToken::for_role(Role::Submit, token));
    }
    if let Some(token) = args
        .worker
        .clone()
        .or_else(|| env_token("PM_VERIFIER_WORKER_TOKEN"))
    {
        tokens.push(ScopedToken::for_role(Role::Worker, token));
    }
    if let Some(token) = args
        .executor
        .clone()
        .or_else(|| env_token("PM_VERIFIER_EXECUTOR_TOKEN"))
    {
        tokens.push(ScopedToken::for_role(Role::Executor, token));
    }
    if let Some(token) = args
        .admin
        .clone()
        .or_else(|| env_token("PM_VERIFIER_ADMIN_TOKEN"))
    {
        tokens.push(ScopedToken::for_role(Role::Admin, token));
    }
    if let Some(path) = args.file.as_deref() {
        tokens.extend(load_token_file(path)?);
    }
    Ok(tokens)
}

fn run_serve(args: &[String]) -> Result<String, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut bind: Option<String> = None;
    let mut max_attempts: Option<u32> = None;
    let mut logical_clock = false;
    let mut wall_clock = false;
    let mut clock_start: Option<u64> = None;
    let mut allow_client_clock = false;
    let mut trusted_executor: Option<String> = None;
    let mut offline_only = false;
    let mut allow_anonymous_loopback = false;
    let mut allow_non_loopback_bind = false;
    let mut tokens = TokenArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let v = take_value(args, &mut i, "--state-dir")?;
                set_once(&mut state_dir, PathBuf::from(v), "--state-dir")?;
            }
            "--bind" => {
                let v = take_value(args, &mut i, "--bind")?;
                set_once(&mut bind, v, "--bind")?;
            }
            "--max-attempts" => {
                let v = parse_u32_flag(args, &mut i, "--max-attempts")?;
                set_once(&mut max_attempts, v, "--max-attempts")?;
            }
            "--logical-clock" => {
                if logical_clock {
                    return Err("duplicate flag --logical-clock".to_string());
                }
                if wall_clock {
                    return Err(
                        "--logical-clock and --wall-clock are mutually exclusive".to_string()
                    );
                }
                logical_clock = true;
            }
            "--wall-clock" => {
                if wall_clock {
                    return Err("duplicate flag --wall-clock".to_string());
                }
                if logical_clock {
                    return Err(
                        "--logical-clock and --wall-clock are mutually exclusive".to_string()
                    );
                }
                wall_clock = true;
            }
            "--clock-start" => {
                let v = parse_u64_flag(args, &mut i, "--clock-start")?;
                set_once(&mut clock_start, v, "--clock-start")?;
            }
            "--allow-client-clock" => {
                if allow_client_clock {
                    return Err("duplicate flag --allow-client-clock".to_string());
                }
                allow_client_clock = true;
            }
            "--trusted-executor" => {
                let v = take_value(args, &mut i, "--trusted-executor")?;
                set_once(&mut trusted_executor, v, "--trusted-executor")?;
            }
            "--offline-only" => {
                if offline_only {
                    return Err("duplicate flag --offline-only".to_string());
                }
                offline_only = true;
            }
            "--allow-anonymous-loopback" => {
                if allow_anonymous_loopback {
                    return Err("duplicate flag --allow-anonymous-loopback".to_string());
                }
                allow_anonymous_loopback = true;
            }
            "--allow-non-loopback-bind" => {
                if allow_non_loopback_bind {
                    return Err("duplicate flag --allow-non-loopback-bind".to_string());
                }
                allow_non_loopback_bind = true;
            }
            "--auth-token" => {
                let v = take_value(args, &mut i, "--auth-token")?;
                set_once(&mut tokens.all, v, "--auth-token")?;
            }
            "--submit-token" => {
                let v = take_value(args, &mut i, "--submit-token")?;
                set_once(&mut tokens.submit, v, "--submit-token")?;
            }
            "--worker-token" => {
                let v = take_value(args, &mut i, "--worker-token")?;
                set_once(&mut tokens.worker, v, "--worker-token")?;
            }
            "--executor-token" => {
                let v = take_value(args, &mut i, "--executor-token")?;
                set_once(&mut tokens.executor, v, "--executor-token")?;
            }
            "--admin-token" => {
                let v = take_value(args, &mut i, "--admin-token")?;
                set_once(&mut tokens.admin, v, "--admin-token")?;
            }
            "--auth-token-file" => {
                let v = take_value(args, &mut i, "--auth-token-file")?;
                set_once(&mut tokens.file, v, "--auth-token-file")?;
            }
            other => return Err(format!("unknown or unexpected argument '{other}'")),
        }
        i += 1;
    }
    if offline_only && trusted_executor.is_some() {
        return Err("--offline-only and --trusted-executor are mutually exclusive".to_string());
    }
    let clock = if logical_clock {
        ClockMode::Logical {
            start: clock_start.unwrap_or(0),
        }
    } else {
        if clock_start.is_some() {
            return Err("--clock-start requires --logical-clock".to_string());
        }
        ClockMode::Wall
    };
    let dir = state_dir.ok_or_else(|| "missing required --state-dir".to_string())?;
    let configured_tokens = build_tokens(&tokens)?;
    let config = ServerConfig {
        max_attempts,
        trusted_executor: if offline_only { None } else { trusted_executor },
        clock,
        allow_client_clock,
        tokens: configured_tokens,
        allow_anonymous_loopback,
        allow_non_loopback_bind,
        ..ServerConfig::default()
    };
    let mode = if config.trusted_executor.is_some() {
        "controlled"
    } else {
        "offline_only"
    };
    let clock_name = match config.clock {
        ClockMode::Wall => "wall",
        ClockMode::Logical { .. } => "logical",
    };
    let bind_request = bind.unwrap_or_else(|| "127.0.0.1:8787".to_string());
    let resolved: Vec<SocketAddr> = bind_request
        .to_socket_addrs()
        .map_err(|err| format!("resolve bind address {bind_request} failed: {err}"))?
        .collect();
    let chosen = resolved
        .iter()
        .find(|addr| addr.ip().is_loopback())
        .or_else(|| resolved.first())
        .copied()
        .ok_or_else(|| format!("bind address {bind_request} resolved to no socket address"))?;
    // Validate config, auth/trust policy and existing queue state before binding.
    pm_verifier_contract::http::validate_config(&dir, &config, chosen.ip().is_loopback())
        .map_err(|err| err.to_string())?;
    let listener =
        TcpListener::bind(chosen).map_err(|err| format!("bind {chosen} failed: {err}"))?;
    let handle =
        pm_verifier_contract::http::spawn(listener, dir, config).map_err(|e| e.to_string())?;
    // Install handlers before announcing readiness so a supervisor reacting
    // to the "listening" line with SIGTERM is never met by a default action.
    signals::install();
    let line = json!({
        "status": "listening",
        "addr": handle.addr.to_string(),
        "mode": mode,
        "clock": clock_name,
    });
    println!("{line}");
    io::stdout()
        .flush()
        .map_err(|err| format!("flush stdout failed: {err}"))?;
    while !signals::requested() {
        thread::sleep(Duration::from_millis(20));
    }
    handle.shutdown();
    Ok(String::new())
}

fn dispatch(args: &[String]) -> Result<String, String> {
    if args.is_empty() {
        return run_preview();
    }
    match args[0].as_str() {
        "preview" => {
            if args.len() != 1 {
                return Err(format!("unexpected argument '{}'", args[1]));
            }
            run_preview()
        }
        "enqueue" => run_enqueue(&args[1..]),
        "claim" => run_claim(&args[1..]),
        "renew" => run_renew(&args[1..]),
        "reap" => run_reap(&args[1..]),
        "complete" => run_complete(&args[1..]),
        "status" => run_status(&args[1..]),
        "serve" => run_serve(&args[1..]),
        other => Err(format!("unknown command '{other}'")),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
mod signals {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn handle(_sig: i32) {
        STOP.store(true, Ordering::SeqCst);
    }
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    pub fn install() {
        unsafe {
            let _ = signal(2, handle);
            let _ = signal(15, handle);
        }
    }
    pub fn requested() -> bool {
        STOP.load(Ordering::SeqCst)
    }
}

#[cfg(windows)]
mod signals {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STOP: AtomicBool = AtomicBool::new(false);
    unsafe extern "system" fn handle(_ctrl: u32) -> i32 {
        STOP.store(true, Ordering::SeqCst);
        1
    }
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    pub fn install() {
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(handle), 1);
        }
    }
    pub fn requested() -> bool {
        STOP.load(Ordering::SeqCst)
    }
}
