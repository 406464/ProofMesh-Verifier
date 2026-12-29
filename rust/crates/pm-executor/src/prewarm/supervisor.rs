//! Process lifecycle and session management for the isolated single-threaded
//! Lean 4 prewarm supervisor (`ProofMesh-Verifier#57` Plan C).

use super::protocol::{
    validate_ready_banner, BaselinePin, ReadyBanner, ResponseStatus, VerifyRequest, VerifyResponse,
};
use super::PrewarmConfig;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionKey {
    pub directory: PathBuf,
    pub lean_toolchain: String,
    pub lake_manifest_sha256: String,
    pub project_revision: String,
    pub lean_path_sha256: String,
    pub prewarm_imports: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec<'a> {
    pub supervisor_bin: &'a Path,
    pub directory: &'a Path,
    pub lean_path: Option<&'a OsStr>,
    pub pin: &'a BaselinePin,
    pub startup_timeout: Duration,
}

#[derive(Debug)]
pub enum SessionError {
    Cancelled,
    TimedOut,
    Broken(String),
}

pub trait PrewarmSession: Send {
    fn ready_banner(&self) -> &ReadyBanner;
    fn execute(
        &mut self,
        req: &VerifyRequest,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<VerifyResponse, SessionError>;
    fn terminate(&mut self);
}

pub trait SessionFactory: Send + Sync {
    fn spawn(
        &self,
        spec: &SpawnSpec<'_>,
        cancelled: &AtomicBool,
    ) -> Result<Box<dyn PrewarmSession>, SessionError>;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrewarmStats {
    pub requests_served: u64,
    pub cold_fallbacks: u64,
    pub parent_restarts: u64,
    pub parent_pid: Option<u32>,
}

pub(crate) enum DispatchResult {
    Response(VerifyResponse),
    Cancelled,
    TimedOut,
    FallbackToCold(String),
}

struct ActiveSession {
    key: SessionKey,
    session: Box<dyn PrewarmSession>,
    requests_on_parent: u64,
}

struct PoolSlot {
    busy: bool,
    active: Option<ActiveSession>,
    active_pid: Option<u32>,
    shutdown_requested: bool,
}

struct SlotLease<'a> {
    runtime: &'a PoolRuntime,
    active: Option<ActiveSession>,
}

impl Drop for SlotLease<'_> {
    fn drop(&mut self) {
        let mut to_terminate = None;
        {
            let mut slot = self.runtime.slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.shutdown_requested {
                to_terminate = self.active.take();
                slot.active = None;
                slot.active_pid = None;
            } else {
                slot.active_pid = self
                    .active
                    .as_ref()
                    .map(|a| a.session.ready_banner().parent_pid);
                slot.active = self.active.take();
            }
            slot.busy = false;
            self.runtime.cvar.notify_all();
        }
        if let Some(mut stale) = to_terminate {
            stale.session.terminate();
        }
    }
}

pub(crate) struct PoolRuntime {
    config: PrewarmConfig,
    factory: Box<dyn SessionFactory>,
    slot: Mutex<PoolSlot>,
    cvar: Condvar,
    next_request_id: AtomicU64,
    requests_served: AtomicU64,
    cold_fallbacks: AtomicU64,
    parent_restarts: AtomicU64,
}

impl PoolRuntime {
    pub(crate) fn new(config: PrewarmConfig, factory: Box<dyn SessionFactory>) -> Self {
        Self {
            config,
            factory,
            slot: Mutex::new(PoolSlot {
                busy: false,
                active: None,
                active_pid: None,
                shutdown_requested: false,
            }),
            cvar: Condvar::new(),
            next_request_id: AtomicU64::new(1),
            requests_served: AtomicU64::new(0),
            cold_fallbacks: AtomicU64::new(0),
            parent_restarts: AtomicU64::new(0),
        }
    }

    pub(crate) fn config(&self) -> &PrewarmConfig {
        &self.config
    }

    pub(crate) fn record_cold_fallback(&self) {
        self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn stats(&self) -> PrewarmStats {
        let parent_pid = self
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_pid;
        PrewarmStats {
            requests_served: self.requests_served.load(Ordering::Relaxed),
            cold_fallbacks: self.cold_fallbacks.load(Ordering::Relaxed),
            parent_restarts: self.parent_restarts.load(Ordering::Relaxed),
            parent_pid,
        }
    }

    pub(crate) fn shutdown(&self) {
        let stale = {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.shutdown_requested = true;
            slot.active_pid = None;
            slot.active.take()
        };
        if let Some(mut active) = stale {
            active.session.terminate();
        }
    }

    fn acquire_lease<'a>(
        &'a self,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<SlotLease<'a>, DispatchResult> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        while slot.busy {
            if cancelled.load(Ordering::Acquire) {
                return Err(DispatchResult::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DispatchResult::TimedOut);
            }
            let wait = Duration::from_millis(25).min(remaining);
            let (guard, _) = self
                .cvar
                .wait_timeout(slot, wait)
                .unwrap_or_else(|e| e.into_inner());
            slot = guard;
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(DispatchResult::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(DispatchResult::TimedOut);
        }
        slot.busy = true;
        slot.shutdown_requested = false;
        let active = slot.active.take();
        Ok(SlotLease {
            runtime: self,
            active,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_request(
        &self,
        key: SessionKey,
        directory: &Path,
        lean_path: Option<&OsStr>,
        pin: &BaselinePin,
        mut req: VerifyRequest,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> DispatchResult {
        if cancelled.load(Ordering::Acquire) {
            return DispatchResult::Cancelled;
        }
        let deadline = Instant::now() + timeout;
        let mut lease = match self.acquire_lease(deadline, cancelled) {
            Ok(l) => l,
            Err(early) => return early,
        };

        let needs_recycle = lease.active.as_ref().is_some_and(|a| {
            a.key != key
                || (self.config.max_requests_per_parent > 0
                    && a.requests_on_parent >= self.config.max_requests_per_parent)
        });
        if needs_recycle {
            if let Some(mut old) = lease.active.take() {
                old.session.terminate();
                self.parent_restarts.fetch_add(1, Ordering::Relaxed);
            }
        }

        if lease.active.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return DispatchResult::TimedOut;
            }
            let spawn_timeout = self.config.startup_timeout.min(remaining);
            let spec = SpawnSpec {
                supervisor_bin: &self.config.supervisor_bin,
                directory,
                lean_path,
                pin,
                startup_timeout: spawn_timeout,
            };
            let mut session = match self.factory.spawn(&spec, cancelled) {
                Ok(s) => s,
                Err(SessionError::Cancelled) => return DispatchResult::Cancelled,
                Err(SessionError::TimedOut) => {
                    if Instant::now() >= deadline {
                        return DispatchResult::TimedOut;
                    }
                    self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
                    return DispatchResult::FallbackToCold(
                        "prewarm supervisor startup timed out".into(),
                    );
                }
                Err(SessionError::Broken(msg)) => {
                    self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
                    return DispatchResult::FallbackToCold(msg);
                }
            };
            if let Err(err) = validate_ready_banner(session.ready_banner(), pin) {
                session.terminate();
                self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
                return DispatchResult::FallbackToCold(err);
            }
            lease.active = Some(ActiveSession {
                key,
                session,
                requests_on_parent: 0,
            });
        }

        let remaining_after_spawn = deadline.saturating_duration_since(Instant::now());
        if cancelled.load(Ordering::Acquire) {
            return DispatchResult::Cancelled;
        }
        if remaining_after_spawn.is_zero() {
            return DispatchResult::TimedOut;
        }
        req.timeout_ms = remaining_after_spawn.as_millis().min(u128::from(u64::MAX)) as u64;
        req.request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);

        let active = lease.active.as_mut().expect("active session initialized");
        let exec_res = active.session.execute(&req, deadline, cancelled);

        match exec_res {
            Ok(resp) => {
                if resp.request_id != req.request_id {
                    if let Some(mut bad) = lease.active.take() {
                        bad.session.terminate();
                    }
                    self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                    self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
                    return DispatchResult::FallbackToCold(format!(
                        "prewarm response request_id {} != expected {}",
                        resp.request_id, req.request_id
                    ));
                }
                // Recycle parent on protocol-level timeout or cancellation so
                // transport and protocol termination paths share the same
                // fail-closed lifecycle contract.
                if matches!(
                    resp.status,
                    ResponseStatus::TimedOut | ResponseStatus::Cancelled
                ) {
                    if let Some(mut stale) = lease.active.take() {
                        stale.session.terminate();
                    }
                    self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                    return DispatchResult::Response(resp);
                }
                let anomaly = if resp.status == ResponseStatus::InternalError {
                    Some(format!(
                        "prewarm supervisor reported internal error: {}",
                        resp.diagnostic
                    ))
                } else if !resp.child_isolated {
                    Some("prewarm response lacked child_isolated attestation".into())
                } else {
                    None
                };

                if let Some(reason) = anomaly {
                    if let Some(mut bad) = lease.active.take() {
                        bad.session.terminate();
                    }
                    self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                    self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
                    return DispatchResult::FallbackToCold(reason);
                }

                active.requests_on_parent += 1;
                self.requests_served.fetch_add(1, Ordering::Relaxed);
                DispatchResult::Response(resp)
            }
            Err(SessionError::Cancelled) => {
                if let Some(mut stale) = lease.active.take() {
                    stale.session.terminate();
                }
                self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                DispatchResult::Cancelled
            }
            Err(SessionError::TimedOut) => {
                if let Some(mut stale) = lease.active.take() {
                    stale.session.terminate();
                }
                self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                DispatchResult::TimedOut
            }
            Err(SessionError::Broken(reason)) => {
                if let Some(mut broken) = lease.active.take() {
                    broken.session.terminate();
                }
                self.parent_restarts.fetch_add(1, Ordering::Relaxed);
                self.cold_fallbacks.fetch_add(1, Ordering::Relaxed);
                DispatchResult::FallbackToCold(reason)
            }
        }
    }
}

impl Drop for PoolRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) struct ProcessSessionFactory;

impl SessionFactory for ProcessSessionFactory {
    #[cfg(target_os = "linux")]
    fn spawn(
        &self,
        spec: &SpawnSpec<'_>,
        cancelled: &AtomicBool,
    ) -> Result<Box<dyn PrewarmSession>, SessionError> {
        linux_proc::LinuxProcessSession::spawn(spec, cancelled)
            .map(|s| Box::new(s) as Box<dyn PrewarmSession>)
    }

    #[cfg(not(target_os = "linux"))]
    fn spawn(
        &self,
        _spec: &SpawnSpec<'_>,
        _cancelled: &AtomicBool,
    ) -> Result<Box<dyn PrewarmSession>, SessionError> {
        Err(SessionError::Broken(
            "prewarm fork supervisor requires Linux".into(),
        ))
    }
}

#[cfg(target_os = "linux")]
mod linux_proc {
    use super::{PrewarmSession, SessionError, SpawnSpec};
    use crate::prewarm::protocol::{
        encode_verify_request, max_response_frame_bytes, parse_ready_banner, parse_verify_response,
        ReadyBanner, VerifyRequest, VerifyResponse, MAX_READY_BANNER_BYTES,
    };
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    pub(super) struct LinuxProcessSession {
        child: Option<Child>,
        stdin: Option<ChildStdin>,
        stdout: Option<ChildStdout>,
        read_buf: Vec<u8>,
        banner: ReadyBanner,
    }

    impl LinuxProcessSession {
        pub(super) fn spawn(
            spec: &SpawnSpec<'_>,
            cancelled: &AtomicBool,
        ) -> Result<Self, SessionError> {
            if cancelled.load(Ordering::Acquire) {
                return Err(SessionError::Cancelled);
            }
            let mut cmd = Command::new(spec.supervisor_bin);
            cmd.env_clear()
                .current_dir(spec.directory)
                // Enforce `#57` Gate 1: parent must stay single-threaded during importModules.
                .env("LEAN_NUM_THREADS", "0")
                .env("PM_PREWARM_TOOLCHAIN", &spec.pin.lean_toolchain)
                .env("PM_PREWARM_MANIFEST_SHA256", &spec.pin.lake_manifest_sha256)
                .env("PM_PREWARM_REVISION", &spec.pin.project_revision)
                .env("PM_PREWARM_IMPORTS", spec.pin.prewarm_imports.join(","))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0);
            if let Some(lp) = spec.lean_path {
                cmd.env("LEAN_PATH", lp);
            }
            // SAFETY: async-signal-safe syscalls only before exec.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::prctl(
                        libc::PR_SET_PDEATHSIG,
                        libc::SIGKILL as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                    ) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::prctl(
                        libc::PR_SET_NO_NEW_PRIVS,
                        1 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                    ) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::prctl(
                        libc::PR_SET_DUMPABLE,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                    ) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    let zero = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::setrlimit(libc::RLIMIT_CORE, &zero) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }

            let mut child = cmd
                .spawn()
                .map_err(|e| SessionError::Broken(format!("spawn prewarm supervisor: {e}")))?;
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            if let Some(ref inp) = stdin {
                let fd = inp.as_raw_fd();
                // SAFETY: newly created pipe write end owned by this session.
                if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                    kill_group(&mut child);
                    return Err(SessionError::Broken(format!(
                        "set prewarm stdin nonblocking: {}",
                        io::Error::last_os_error()
                    )));
                }
            }
            if let Some(ref out) = stdout {
                let fd = out.as_raw_fd();
                // SAFETY: newly created pipe read end owned by this session.
                if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                    kill_group(&mut child);
                    return Err(SessionError::Broken(format!(
                        "set prewarm stdout nonblocking: {}",
                        io::Error::last_os_error()
                    )));
                }
            }

            let mut session = Self {
                child: Some(child),
                stdin,
                stdout,
                read_buf: Vec::new(),
                banner: ReadyBanner {
                    lean_version: String::new(),
                    lean_toolchain: String::new(),
                    lake_manifest_sha256: String::new(),
                    project_revision: String::new(),
                    prewarm_imports: Vec::new(),
                    parent_pid: 0,
                    parent_threads: 0,
                },
            };

            let deadline = Instant::now() + spec.startup_timeout;
            let line = match session.read_line_bounded(MAX_READY_BANNER_BYTES, deadline, cancelled)
            {
                Ok(l) => l,
                Err(e) => {
                    session.terminate();
                    return Err(e);
                }
            };
            match parse_ready_banner(&line) {
                Ok(banner) => {
                    session.banner = banner;
                    Ok(session)
                }
                Err(e) => {
                    session.terminate();
                    Err(SessionError::Broken(e))
                }
            }
        }

        fn read_line_bounded(
            &mut self,
            max_bytes: usize,
            deadline: Instant,
            cancelled: &AtomicBool,
        ) -> Result<String, SessionError> {
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(nl) = self.read_buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = self.read_buf.drain(..=nl).collect();
                    return String::from_utf8(line_bytes)
                        .map_err(|_| SessionError::Broken("non-UTF-8 prewarm IPC frame".into()));
                }
                if self.read_buf.len() >= max_bytes {
                    return Err(SessionError::Broken(
                        "prewarm supervisor IPC frame exceeded size limit".into(),
                    ));
                }
                if cancelled.load(Ordering::Acquire) {
                    return Err(SessionError::Cancelled);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(SessionError::TimedOut);
                }
                let Some(ref mut out) = self.stdout else {
                    return Err(SessionError::Broken("prewarm stdout closed".into()));
                };
                match out.read(&mut chunk) {
                    Ok(0) => {
                        return Err(SessionError::Broken(
                            "prewarm supervisor exited unexpectedly".into(),
                        ));
                    }
                    Ok(n) => {
                        let space = max_bytes.saturating_sub(self.read_buf.len());
                        self.read_buf.extend_from_slice(&chunk[..n.min(space)]);
                        if n > space && !self.read_buf.contains(&b'\n') {
                            return Err(SessionError::Broken(
                                "prewarm supervisor IPC frame exceeded size limit".into(),
                            ));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5).min(remaining));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        return Err(SessionError::Broken(format!(
                            "read prewarm supervisor stdout: {e}"
                        )));
                    }
                }
            }
        }
        fn write_all_bounded(
            &mut self,
            data: &[u8],
            deadline: Instant,
            cancelled: &AtomicBool,
        ) -> Result<(), SessionError> {
            let mut written = 0usize;
            while written < data.len() {
                if cancelled.load(Ordering::Acquire) {
                    return Err(SessionError::Cancelled);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(SessionError::TimedOut);
                }
                let Some(ref mut stdin) = self.stdin else {
                    return Err(SessionError::Broken("prewarm stdin closed".into()));
                };
                match stdin.write(&data[written..]) {
                    Ok(0) => {
                        return Err(SessionError::Broken("prewarm stdin closed".into()));
                    }
                    Ok(n) => {
                        written += n;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5).min(remaining));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        return Err(SessionError::Broken(format!("write prewarm request: {e}")));
                    }
                }
            }
            Ok(())
        }
    }

    impl PrewarmSession for LinuxProcessSession {
        fn ready_banner(&self) -> &ReadyBanner {
            &self.banner
        }

        fn execute(
            &mut self,
            req: &VerifyRequest,
            deadline: Instant,
            cancelled: &AtomicBool,
        ) -> Result<VerifyResponse, SessionError> {
            let encoded = encode_verify_request(req);
            self.write_all_bounded(encoded.as_bytes(), deadline, cancelled)?;

            let max_bytes = max_response_frame_bytes(req.output_bytes);
            let line = self.read_line_bounded(max_bytes, deadline, cancelled)?;
            parse_verify_response(&line).map_err(SessionError::Broken)
        }

        fn terminate(&mut self) {
            self.stdin.take();
            self.stdout.take();
            if let Some(mut child) = self.child.take() {
                kill_group(&mut child);
            }
        }
    }

    impl Drop for LinuxProcessSession {
        fn drop(&mut self) {
            self.terminate();
        }
    }

    fn kill_group(child: &mut Child) {
        let pid = child.id() as libc::pid_t;
        // SAFETY: child leads its own process group created via process_group(0).
        unsafe {
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }
}
