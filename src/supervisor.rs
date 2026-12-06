use crate::config::{RestartPolicy, ServiceConfig};
use crate::graph::DependencyGraph;
use crate::ipc::{self, LogLine, Request, Response, ServiceStatus, StatusSnapshot};
use crate::ringbuf::RingBuffer;
use crate::storage::StorageDaemon;
use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_EVENTS: usize = 64;
const BACKOFF_STEPS_MS: [u64; 4] = [100, 500, 2000, 10000];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
    Exited,
    Ready, // for mounts
}

impl UnitState {
    pub fn as_str(&self) -> &'static str {
        match self {
            UnitState::Stopped => "stopped",
            UnitState::Starting => "starting",
            UnitState::Running => "running",
            UnitState::Stopping => "stopping",
            UnitState::Failed => "failed",
            UnitState::Exited => "exited",
            UnitState::Ready => "ready",
        }
    }
}

pub struct ServiceRuntime {
    pub cfg: ServiceConfig,
    pub state: UnitState,
    pub pid: Option<u32>,
    pub stdout_buf: RingBuffer,
    pub stderr_buf: RingBuffer,
    stdout_fd: Option<RawFd>,
    stderr_fd: Option<RawFd>,
    pub restarts: u32,
    backoff_idx: usize,
    restart_at: Option<Instant>,
    stop_deadline: Option<Instant>,
    started_at: Option<Instant>,
    pub last_exit_code: Option<i32>,
    pub last_signal: Option<i32>,
    stop_requested: bool,
}

impl ServiceRuntime {
    pub fn new(cfg: ServiceConfig) -> Self {
        Self {
            cfg,
            state: UnitState::Stopped,
            pid: None,
            stdout_buf: RingBuffer::new(),
            stderr_buf: RingBuffer::new(),
            stdout_fd: None,
            stderr_fd: None,
            restarts: 0,
            backoff_idx: 0,
            restart_at: None,
            stop_deadline: None,
            started_at: None,
            last_exit_code: None,
            last_signal: None,
            stop_requested: false,
        }
    }

    fn close_pipes(&mut self) {
        if let Some(fd) = self.stdout_fd.take() {
            unsafe { libc::close(fd) };
        }
        if let Some(fd) = self.stderr_fd.take() {
            unsafe { libc::close(fd) };
        }
    }
}

pub struct Supervisor {
    pub services: BTreeMap<String, ServiceRuntime>,
    pub mount_states: BTreeMap<String, UnitState>, // mount-<name> -> Ready/Failed
    pub storage_daemons: Vec<StorageDaemon>,
    graph: DependencyGraph,
    epfd: RawFd,
    sigfd: RawFd,
    timerfd: RawFd,
    listener: UnixListener,
    pipe_index: HashMap<RawFd, (String, bool)>, // fd -> (service, is_stdout)
    boot_start: Instant,
    boot_time_ms: Option<u64>,
    shutdown: Option<ShutdownAction>,
    running: bool,
    _test_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownAction {
    Poweroff,
    Reboot,
}

impl Supervisor {
    pub fn new(
        graph: DependencyGraph,
        services: Vec<ServiceConfig>,
        mount_states: BTreeMap<String, UnitState>,
        socket_path: &Path,
        test_mode: bool,
    ) -> Result<Self, String> {
        let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epfd < 0 {
            return Err(format!("epoll_create1: {}", io::Error::last_os_error()));
        }
        let sigfd = setup_signalfd()?;
        let timerfd = setup_timerfd()?;
        epoll_add(epfd, sigfd, sigfd as u64)?;
        epoll_add(epfd, timerfd, timerfd as u64)?;

        if socket_path.exists() {
            let _ = fs::remove_file(socket_path);
        }
        if let Some(parent) = socket_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let listener = UnixListener::bind(socket_path)
            .map_err(|e| format!("bind {}: {}", socket_path.display(), e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking listener: {}", e))?;
        epoll_add(epfd, listener.as_raw_fd(), listener.as_raw_fd() as u64)?;

        let mut map = BTreeMap::new();
        for cfg in services {
            map.insert(cfg.name.clone(), ServiceRuntime::new(cfg));
        }

        Ok(Self {
            services: map,
            mount_states,
            storage_daemons: Vec::new(),
            graph,
            epfd,
            sigfd,
            timerfd,
            listener,
            pipe_index: HashMap::new(),
            boot_start: Instant::now(),
            boot_time_ms: None,
            shutdown: None,
            running: true,
            _test_mode: test_mode,
        })
    }

    pub fn set_storage_daemons(&mut self, daemons: Vec<StorageDaemon>) {
        self.storage_daemons = daemons;
    }

    pub fn boot_time_ms(&self) -> Option<u64> {
        self.boot_time_ms
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    fn deps_ready(&self, name: &str) -> bool {
        let Some(node) = self.graph.get(name) else { return false; };
        for dep in &node.after {
            if dep.starts_with("mount-") {
                match self.mount_states.get(dep) {
                    Some(UnitState::Ready) => {}
                    _ => return false,
                }
            } else if let Some(svc) = self.services.get(dep) {
                if svc.state != UnitState::Running {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }

    pub fn start_ready_services(&mut self) {
        // Fixed-point pass: dependency order may not match BTreeMap name order.
        let mut progressed = true;
        while progressed {
            progressed = false;
            let names: Vec<String> = self.services.keys().cloned().collect();
            for name in names {
                let can = {
                    let Some(svc) = self.services.get(&name) else { continue; };
                    (svc.state == UnitState::Stopped || svc.state == UnitState::Exited || svc.state == UnitState::Failed)
                        && !svc.stop_requested
                        && svc.restart_at.is_none()
                        && self.deps_ready(&name)
                };
                if can {
                    let _ = self.start_service(&name);
                    progressed = true;
                }
            }
        }
        if self.boot_time_ms.is_none() {
            // Boot is considered ready when initial start pass is done.
            self.boot_time_ms = Some(self.boot_start.elapsed().as_millis() as u64);
        }
    }

    pub fn start_service(&mut self, name: &str) -> Result<(), String> {
        if !self.deps_ready(name) {
            return Err(format!("dependencies not ready for {}", name));
        }
        let (argv, env, cwd) = {
            let svc = self.services.get(name).ok_or_else(|| format!("unknown service: {}", name))?;
            if svc.pid.is_some() {
                return Err(format!("service {} is already running", name));
            }
            (svc.cfg.command.clone(), svc.cfg.env.clone(), svc.cfg.cwd.clone())
        };
        let (pid, out_fd, err_fd) = spawn_service_process(&argv, &env, cwd.as_deref())?;

        // Register pipes in epoll.
        epoll_add(self.epfd, out_fd, out_fd as u64).map_err(|e| { unsafe { libc::close(out_fd); libc::close(err_fd); } e })?;
        epoll_add(self.epfd, err_fd, err_fd as u64).map_err(|e| { unsafe { libc::close(out_fd); libc::close(err_fd); } e })?;
        self.pipe_index.insert(out_fd, (name.to_string(), true));
        self.pipe_index.insert(err_fd, (name.to_string(), false));

        let svc = self.services.get_mut(name).unwrap();
        svc.pid = Some(pid);
        svc.stdout_fd = Some(out_fd);
        svc.stderr_fd = Some(err_fd);
        svc.state = UnitState::Running;
        svc.started_at = Some(Instant::now());
        svc.stop_requested = false;
        svc.stop_deadline = None;
        svc.restart_at = None;
        svc.last_exit_code = None;
        svc.last_signal = None;
        Ok(())
    }

    pub fn stop_service(&mut self, name: &str) -> Result<(), String> {
        let timeout_ms = {
            let svc = self.services.get(name).ok_or_else(|| format!("unknown service: {}", name))?;
            svc.cfg.stop_timeout_ms
        };
        let svc = self.services.get_mut(name).unwrap();
        svc.stop_requested = true;
        svc.restart_at = None;
        if let Some(pid) = svc.pid {
            svc.state = UnitState::Stopping;
            svc.stop_deadline = Some(Instant::now() + Duration::from_millis(timeout_ms));
            unsafe { libc::kill(pid as i32, libc::SIGTERM); }
            Ok(())
        } else {
            svc.state = UnitState::Stopped;
            svc.stop_deadline = None;
            Ok(())
        }
    }

    pub fn restart_service(&mut self, name: &str) -> Result<(), String> {
        // Stop then mark for immediate restart once exited.
        let _ = self.stop_service(name);
        if let Some(svc) = self.services.get_mut(name) {
            svc.stop_requested = false; // restart requested
            svc.restart_at = None;
            // If it was not running, start now.
            if svc.pid.is_none() {
                svc.backoff_idx = 0;
                return self.start_service(name);
            }
            // When it exits, handle_exit will see restart policy? we force restart via flag.
            // Use a sentinel: set restart_at to now but keep stop_requested false and mark state Stopping.
            svc.restart_at = Some(Instant::now()); // will be honored after reap
        }
        Ok(())
    }

    pub fn request_shutdown(&mut self, action: ShutdownAction) {
        self.shutdown = Some(action);
        self.stop_all_services();
    }

    fn stop_all_services(&mut self) {
        // Reverse dependency order for services.
        let mut names: Vec<String> = self
            .graph
            .shutdown_order()
            .unwrap_or_else(|_| self.services.keys().cloned().collect())
            .into_iter()
            .filter(|n| self.services.contains_key(n))
            .collect();
        if names.is_empty() {
            names = self.services.keys().cloned().collect();
            names.reverse();
        }
        for name in names {
            let _ = self.stop_service(&name);
        }
    }

    pub fn run(&mut self) -> Result<ShutdownAction, String> {
        self.start_ready_services();
        arm_timerfd(self.timerfd, 100)?; // periodic tick

        while self.running {
            let mut events = [libc::epoll_event { events: 0, u64: 0 }; MAX_EVENTS];
            let n = unsafe { libc::epoll_wait(self.epfd, events.as_mut_ptr(), MAX_EVENTS as i32, -1) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(format!("epoll_wait: {}", err));
            }
            for i in 0..(n as usize) {
                let fd = events[i].u64 as RawFd;
                if fd == self.sigfd {
                    self.handle_signalfd();
                } else if fd == self.timerfd {
                    self.handle_timerfd()?;
                } else if fd == self.listener.as_raw_fd() {
                    self.accept_clients();
                } else if self.pipe_index.contains_key(&fd) {
                    self.drain_pipe(fd);
                } else {
                    // unknown fd; ignore
                }
            }

            if let Some(action) = self.shutdown {
                if self.all_services_stopped() {
                    self.running = false;
                    return Ok(action);
                }
            }
        }

        Ok(self.shutdown.unwrap_or(ShutdownAction::Poweroff))
    }

    fn all_services_stopped(&self) -> bool {
        self.services.values().all(|s| s.pid.is_none())
    }

    fn handle_signalfd(&mut self) {
        loop {
            let mut buf = [0u8; std::mem::size_of::<libc::signalfd_siginfo>()];
            let n = unsafe { libc::read(self.sigfd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            if (n as usize) < buf.len() {
                break;
            }
            let info: libc::signalfd_siginfo = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
            let signo = info.ssi_signo as i32;
            match signo {
                x if x == libc::SIGCHLD => self.reap_children(),
                x if x == libc::SIGTERM || x == libc::SIGINT => {
                    if self.shutdown.is_none() {
                        self.request_shutdown(ShutdownAction::Poweroff);
                    }
                }
                x if x == libc::SIGUSR1 => {
                    if self.shutdown.is_none() {
                        self.request_shutdown(ShutdownAction::Reboot);
                    }
                }
                x if x == libc::SIGUSR2 => {
                    if self.shutdown.is_none() {
                        self.request_shutdown(ShutdownAction::Poweroff);
                    }
                }
                _ => {}
            }
        }
    }

    fn reap_children(&mut self) {
        loop {
            let mut status: libc::c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status as *mut _, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            let pid = pid as u32;
            let (code, sig) = decode_wait_status(status);

            // Check storage daemons first (tracked separately).
            if let Some(sd) = self.storage_daemons.iter_mut().find(|d| d.pid == pid) {
                eprintln!("zinit: storage daemon '{}' (pid {}) exited code={:?} sig={:?}", sd.name, pid, code, sig);
                // Keep record but mark pid 0 by removing from active list is easier at shutdown;
                // here we just log. Storage daemons are not restarted by supervisor.
                // Remove exited daemon from active tracking.
                self.storage_daemons.retain(|d| d.pid != pid);
                continue;
            }

            // Find service.
            let mut found: Option<String> = None;
            for (name, svc) in self.services.iter() {
                if svc.pid == Some(pid) {
                    found = Some(name.clone());
                    break;
                }
            }
            if let Some(name) = found {
                self.handle_service_exit(&name, code, sig);
            }
            // else: unknown child, already reaped.
        }
    }

    fn handle_service_exit(&mut self, name: &str, code: Option<i32>, sig: Option<i32>) {
        let (restart_policy, stop_requested, was_restart) = {
            let svc = match self.services.get_mut(name) {
                Some(s) => s,
                None => return,
            };
            svc.pid = None;
            svc.last_exit_code = code;
            svc.last_signal = sig;
            // Drain remaining pipe data before closing.
            drain_remaining_pipe(svc.stdout_fd, &mut svc.stdout_buf);
            drain_remaining_pipe(svc.stderr_fd, &mut svc.stderr_buf);
            // Remove pipe index entries (fds will be closed by close_pipes).
            let stable = svc
                .started_at
                .map(|t| t.elapsed() >= Duration::from_millis(svc.cfg.stable_ms))
                .unwrap_or(false);
            if stable {
                svc.backoff_idx = 0;
            }
            let failed = code.unwrap_or(1) != 0 || sig.is_some();
            svc.state = if failed { UnitState::Failed } else { UnitState::Exited };
            let was_restart = svc.restart_at.is_some() && !svc.stop_requested;
            let rp = svc.cfg.restart.clone();
            let sr = svc.stop_requested;
            svc.close_pipes();
            (rp, sr, was_restart)
        };
        // Clean pipe index entries for this service (fds already closed).
        self.pipe_index.retain(|_, (n, _)| n != name);

        if self.shutdown.is_some() {
            // During shutdown: don't restart unless explicitly needed; we asked to stop.
            if let Some(svc) = self.services.get_mut(name) {
                svc.stop_deadline = None;
                svc.restart_at = None;
            }
            return;
        }

        let should_restart = if was_restart {
            true
        } else if stop_requested {
            false
        } else {
            match restart_policy {
                RestartPolicy::Always => true,
                RestartPolicy::OnFailure => code.unwrap_or(1) != 0 || sig.is_some(),
                RestartPolicy::No => false,
            }
        };

        if should_restart {
            let svc = self.services.get_mut(name).unwrap();
            let delay = BACKOFF_STEPS_MS[svc.backoff_idx.min(BACKOFF_STEPS_MS.len() - 1)];
            if svc.backoff_idx < BACKOFF_STEPS_MS.len() - 1 {
                svc.backoff_idx += 1;
            }
            svc.restart_at = Some(Instant::now() + Duration::from_millis(delay));
            svc.restarts += 1;
            svc.stop_requested = false;
            svc.stop_deadline = None;
        } else if let Some(svc) = self.services.get_mut(name) {
            svc.restart_at = None;
            svc.stop_deadline = None;
        }
    }

    fn handle_timerfd(&mut self) -> Result<(), String> {
        // drain timerfd
        let mut buf = [0u8; 8];
        loop {
            let n = unsafe { libc::read(self.timerfd, buf.as_mut_ptr() as *mut libc::c_void, 8) };
            if n <= 0 {
                break;
            }
        }

        let now = Instant::now();
        // Restart timers.
        let names: Vec<String> = self.services.keys().cloned().collect();
        for name in names {
            let due = self.services.get(&name).and_then(|s| s.restart_at).map(|t| t <= now).unwrap_or(false);
            if due {
                let can = self.deps_ready(&name) && self.services.get(&name).map(|s| s.pid.is_none()).unwrap_or(false);
                if can {
                    if let Some(svc) = self.services.get_mut(&name) {
                        svc.restart_at = None;
                    }
                    let _ = self.start_service(&name);
                }
            }
        }

        // Stop timeouts -> SIGKILL.
        let names: Vec<String> = self.services.keys().cloned().collect();
        for name in names {
            let kill = {
                let svc = match self.services.get(&name) { Some(s) => s, None => continue };
                svc.state == UnitState::Stopping
                    && svc.pid.is_some()
                    && svc.stop_deadline.map(|d| now >= d).unwrap_or(false)
            };
            if kill {
                if let Some(svc) = self.services.get_mut(&name) {
                    if let Some(pid) = svc.pid {
                        unsafe { libc::kill(pid as i32, libc::SIGKILL); }
                        svc.stop_deadline = None; // already escalated
                    }
                }
            }
        }

        // If shutdown requested and all stopped, loop will exit.
        // Keep periodic tick armed.
        arm_timerfd(self.timerfd, 100)?;
        Ok(())
    }

    fn drain_pipe(&mut self, fd: RawFd) {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                let (name, is_stdout) = match self.pipe_index.get(&fd) {
                    Some(v) => v.clone(),
                    None => return,
                };
                if let Some(svc) = self.services.get_mut(&name) {
                    if is_stdout {
                        svc.stdout_buf.push_bytes(&buf[..n as usize]);
                    } else {
                        svc.stderr_buf.push_bytes(&buf[..n as usize]);
                    }
                }
            } else if n == 0 {
                // EOF
                self.close_pipe_fd(fd);
                return;
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EAGAIN) {
                    break;
                }
                self.close_pipe_fd(fd);
                return;
            }
        }
    }

    fn close_pipe_fd(&mut self, fd: RawFd) {
        if let Some((name, is_stdout)) = self.pipe_index.remove(&fd) {
            if let Some(svc) = self.services.get_mut(&name) {
                if is_stdout {
                    if svc.stdout_fd == Some(fd) { svc.stdout_fd = None; }
                } else if svc.stderr_fd == Some(fd) { svc.stderr_fd = None; }
            }
            unsafe { libc::close(fd) };
        }
    }

    fn accept_clients(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    // Handle synchronously (short request/response) to keep single-threaded model simple.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let resp = self.handle_client(&mut stream);
                    let _ = ipc::write_response(&mut stream, &resp);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn handle_client(&mut self, stream: &mut UnixStream) -> Response {
        let req = match ipc::read_request(stream) {
            Ok(r) => r,
            Err(e) => return Response::err(e),
        };
        match req {
            Request::Status => {
                let mut services = Vec::new();
                for (name, svc) in &self.services {
                    services.push(ServiceStatus {
                        name: name.clone(),
                        state: svc.state.as_str().to_string(),
                        pid: svc.pid,
                        restarts: svc.restarts,
                        last_exit_code: svc.last_exit_code,
                        last_signal: svc.last_signal,
                    });
                }
                let mut mounts = Vec::new();
                for (name, st) in &self.mount_states {
                    mounts.push(ipc::MountStatus { name: name.clone(), state: st.as_str().to_string() });
                }
                Response::ok(StatusSnapshot {
                    pid: std::process::id(),
                    uptime_ms: self.boot_start.elapsed().as_millis() as u64,
                    boot_time_ms: self.boot_time_ms,
                    services,
                    mounts,
                })
            }
            Request::Start { name } => match self.start_service(&name) {
                Ok(()) => Response::ok_msg("started"),
                Err(e) => Response::err(e),
            },
            Request::Stop { name } => match self.stop_service(&name) {
                Ok(()) => Response::ok_msg("stopping"),
                Err(e) => Response::err(e),
            },
            Request::Restart { name } => match self.restart_service(&name) {
                Ok(()) => Response::ok_msg("restarting"),
                Err(e) => Response::err(e),
            },
            Request::Logs { name, lines } => {
                let svc = match self.services.get(&name) {
                    Some(s) => s,
                    None => return Response::err(format!("unknown service: {}", name)),
                };
                let max = lines.unwrap_or(200);
                let mut out = Vec::new();
                for l in svc.stdout_buf.tail_lines(max) {
                    out.push(LogLine { stream: "stdout".to_string(), line: l });
                }
                // If stdout empty, also include stderr tail (useful); but keep simple/explicit.
                if out.is_empty() {
                    for l in svc.stderr_buf.tail_lines(max) {
                        out.push(LogLine { stream: "stderr".to_string(), line: l });
                    }
                }
                Response::ok(ipc::LogsResponse { name, lines: out })
            }
            Request::Poweroff => {
                self.request_shutdown(ShutdownAction::Poweroff);
                Response::ok_msg("poweroff")
            }
            Request::Reboot => {
                self.request_shutdown(ShutdownAction::Reboot);
                Response::ok_msg("reboot")
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Best-effort cleanup.
        for svc in self.services.values_mut() {
            svc.close_pipes();
        }
        unsafe {
            if self.sigfd >= 0 { libc::close(self.sigfd); }
            if self.timerfd >= 0 { libc::close(self.timerfd); }
            if self.epfd >= 0 { libc::close(self.epfd); }
        }
    }
}

fn setup_signalfd() -> Result<RawFd, String> {
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGCHLD);
        libc::sigaddset(&mut mask, libc::SIGTERM);
        libc::sigaddset(&mut mask, libc::SIGINT);
        libc::sigaddset(&mut mask, libc::SIGUSR1);
        libc::sigaddset(&mut mask, libc::SIGUSR2);
        if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
            return Err(format!("sigprocmask: {}", io::Error::last_os_error()));
        }
        let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
        if fd < 0 {
            return Err(format!("signalfd: {}", io::Error::last_os_error()));
        }
        Ok(fd)
    }
}

fn setup_timerfd() -> Result<RawFd, String> {
    let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!("timerfd_create: {}", io::Error::last_os_error()));
    }
    Ok(fd)
}

fn arm_timerfd(fd: RawFd, interval_ms: i64) -> Result<(), String> {
    let its = libc::itimerspec {
        it_interval: libc::timespec { tv_sec: (interval_ms / 1000) as i64, tv_nsec: ((interval_ms % 1000) * 1_000_000) as i64 },
        it_value: libc::timespec { tv_sec: (interval_ms / 1000) as i64, tv_nsec: ((interval_ms % 1000) * 1_000_000) as i64 },
    };
    let rc = unsafe { libc::timerfd_settime(fd, 0, &its as *const _, std::ptr::null_mut()) };
    if rc < 0 {
        return Err(format!("timerfd_settime: {}", io::Error::last_os_error()));
    }
    Ok(())
}

fn epoll_add(epfd: RawFd, fd: RawFd, token: u64) -> Result<(), String> {
    let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: token };
    let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev as *mut _) };
    if rc < 0 {
        return Err(format!("epoll_ctl add {}: {}", fd, io::Error::last_os_error()));
    }
    Ok(())
}

fn decode_wait_status(status: libc::c_int) -> (Option<i32>, Option<i32>) {
    if libc::WIFEXITED(status) {
        (Some(libc::WEXITSTATUS(status)), None)
    } else if libc::WIFSIGNALED(status) {
        (None, Some(libc::WTERMSIG(status)))
    } else {
        (None, None)
    }
}

fn resolve_program(name: &str) -> String {
    if name.contains('/') {
        return name.to_string();
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(name);
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    name.to_string()
}

/// Spawn a service process with pipes for stdout/stderr.
/// Child path is async-signal-safe: no Rust allocations after fork.
fn spawn_service_process(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
) -> Result<(u32, RawFd, RawFd), String> {
    if argv.is_empty() {
        return Err("empty argv".to_string());
    }
    let prog_path = resolve_program(&argv[0]);
    let mut argv_resolved = argv.to_vec();
    argv_resolved[0] = prog_path;
    // Prepare all C strings before fork.
    let c_argv: Vec<CString> = argv_resolved
        .iter()
        .map(|s| CString::new(s.as_bytes()).map_err(|_| format!("argv contains NUL: {}", s)))
        .collect::<Result<_, _>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let prog = c_argv[0].as_ptr();

    // Environment: inherit PATH minimally + configured vars.
    let mut env_pairs: Vec<(String, String)> = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        env_pairs.push(("PATH".to_string(), path));
    } else {
        env_pairs.push(("PATH".to_string(), "/usr/sbin:/usr/bin:/sbin:/bin".to_string()));
    }
    for (k, v) in env {
        env_pairs.push((k.clone(), v.clone()));
    }
    let c_env: Vec<CString> = env_pairs
        .iter()
        .map(|(k, v)| CString::new(format!("{}={}", k, v)).map_err(|_| "env contains NUL".to_string()))
        .collect::<Result<_, _>>()?;
    let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    let c_cwd: Option<CString> = match cwd {
        Some(p) => Some(CString::new(p.as_os_str().as_encoded_bytes()).map_err(|_| "cwd contains NUL".to_string())?),
        None => None,
    };

    let mut out_pipe = [0 as RawFd; 2];
    let mut err_pipe = [0 as RawFd; 2];
    let rc = unsafe { libc::pipe2(out_pipe.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc < 0 {
        return Err(format!("pipe2 stdout: {}", io::Error::last_os_error()));
    }
    let rc = unsafe { libc::pipe2(err_pipe.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc < 0 {
        unsafe { libc::close(out_pipe[0]); libc::close(out_pipe[1]); }
        return Err(format!("pipe2 stderr: {}", io::Error::last_os_error()));
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(out_pipe[0]); libc::close(out_pipe[1]);
            libc::close(err_pipe[0]); libc::close(err_pipe[1]);
        }
        return Err(format!("fork: {}", err));
    }

    if pid == 0 {
        // CHILD: async-signal-safe only. No allocations, no formatting, no locks.
        unsafe {
            let _ = libc::setsid();

            // stdout
            let _ = libc::dup2(out_pipe[1], libc::STDOUT_FILENO);
            // stderr
            let _ = libc::dup2(err_pipe[1], libc::STDERR_FILENO);

            // close pipe fds
            libc::close(out_pipe[0]);
            libc::close(out_pipe[1]);
            libc::close(err_pipe[0]);
            libc::close(err_pipe[1]);

            // Restore default signal handlers / unblock in child.
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            let _ = libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
            let _ = libc::signal(libc::SIGTERM, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGINT, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGUSR1, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGUSR2, libc::SIG_DFL);

            if let Some(ref c) = c_cwd {
                let _ = libc::chdir(c.as_ptr());
            }

            let _ = libc::execve(prog, argv_ptrs.as_ptr(), env_ptrs.as_ptr());
            // exec failed
            libc::_exit(127);
        }
    }

    // PARENT
    unsafe {
        libc::close(out_pipe[1]);
        libc::close(err_pipe[1]);
    }
    // Set read ends nonblocking.
    set_nonblock(out_pipe[0])?;
    set_nonblock(err_pipe[0])?;

    Ok((pid as u32, out_pipe[0], err_pipe[0]))
}

fn drain_remaining_pipe(fd: Option<RawFd>, buf: &mut RingBuffer) {
    let Some(fd) = fd else { return; };
    let mut tmp = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
        if n > 0 {
            buf.push_bytes(&tmp[..n as usize]);
        } else {
            break;
        }
    }
}

fn set_nonblock(fd: RawFd) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(format!("fcntl F_GETFL: {}", io::Error::last_os_error()));
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(format!("fcntl F_SETFL O_NONBLOCK: {}", io::Error::last_os_error()));
    }
    Ok(())
}
