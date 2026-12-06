use crate::config::MountConfig;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use nix::sys::stat::stat;
use nix::unistd::Pid;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct StorageDaemon {
    pub name: String,
    pub device: String,
    pub target: String,
    pub pid: u32,
}

#[derive(Debug, Clone)]
pub struct MountOutcome {
    pub name: String,
    pub unit_name: String,
    pub target: String,
    pub ready: bool,
    pub message: Option<String>,
}

fn wait_for_path(path: &Path, timeout: Duration) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Err(format!("path {} has no parent", path.display()));
    };

    // Wait for parent dir to exist first (simple polling, bounded).
    let deadline = Instant::now() + timeout;
    while !parent.exists() {
        if Instant::now() >= deadline {
            return Err(format!("timeout waiting for parent directory {}", parent.display()));
        }
        thread::sleep(Duration::from_millis(50));
    }

    let inotify = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)
        .map_err(|e| format!("inotify_init: {}", e))?;
    inotify
        .add_watch(parent, AddWatchFlags::IN_CREATE | AddWatchFlags::IN_MOVED_TO)
        .map_err(|e| format!("inotify_add_watch {}: {}", parent.display(), e))?;

    if path.exists() {
        return Ok(());
    }

    let mut pollfd = libc::pollfd {
        fd: inotify.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    loop {
        if path.exists() {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timeout waiting for {}", path.display()));
        }
        let remaining = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
        let rc = unsafe { libc::poll(&mut pollfd as *mut libc::pollfd, 1, remaining) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll inotify: {}", err));
        }
        if rc == 0 {
            continue; // timeout loop check will handle
        }
        // Drain events.
        let _ = inotify.read_events();
        if path.exists() {
            return Ok(());
        }
    }
}

fn ensure_dev_fuse(timeout: Duration) -> Result<(), String> {
    if Path::new("/dev/fuse").exists() {
        return Ok(());
    }
    // Best-effort modprobe.
    let _ = std::process::Command::new("modprobe")
        .arg("fuse")
        .status();
    wait_for_path(Path::new("/dev/fuse"), timeout)
}

fn run_command(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("empty command".to_string());
    }
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .map_err(|e| format!("spawn {}: {}", argv[0], e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("command {:?} exited with {}", argv, status))
    }
}

fn resolve_program(name: &str) -> Option<String> {
    if name.contains('/') {
        return Some(name.to_string());
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// Spawn a daemon process with minimal, async-signal-safe child setup.
/// Returns child PID.
pub fn spawn_daemon(argv: &[String], env: &[(String, String)]) -> Result<u32, String> {
    if argv.is_empty() {
        return Err("empty argv".to_string());
    }
    let prog_path = resolve_program(&argv[0]).unwrap_or_else(|| argv[0].clone());
    let mut argv_resolved = argv.to_vec();
    argv_resolved[0] = prog_path;
    // Prepare CStrings before fork.
    let c_argv: Vec<CString> = argv_resolved
        .iter()
        .map(|s| CString::new(s.as_bytes()).map_err(|_| format!("argv contains NUL: {}", s)))
        .collect::<Result<_, _>>()?;
    let c_env: Vec<CString> = env
        .iter()
        .map(|(k, v)| CString::new(format!("{}={}", k, v)).map_err(|_| format!("env contains NUL: {}={}", k, v)))
        .collect::<Result<_, _>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());
    let prog = c_argv[0].as_ptr();

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", io::Error::last_os_error()));
    }
    if pid == 0 {
        // CHILD: async-signal-safe only. No allocations, no locks, no Rust formatting.
        unsafe {
            let _ = libc::setsid();
            // Close stdio to avoid interfering with init console; storage daemons are silent.
            let devnull = libc::open(b"/dev/null\0".as_ptr() as *const libc::c_char, libc::O_RDWR);
            if devnull >= 0 {
                let _ = libc::dup2(devnull, 0);
                let _ = libc::dup2(devnull, 1);
                let _ = libc::dup2(devnull, 2);
                if devnull > 2 {
                    let _ = libc::close(devnull);
                }
            }
            let _ = libc::execve(prog, argv_ptrs.as_ptr(), env_ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    Ok(pid as u32)
}

fn wait_for_stdev_change(target: &Path, before: libc::dev_t, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let st = stat(target).map_err(|e| format!("stat {}: {}", target.display(), e))?;
        if st.st_dev != before {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("timeout waiting for mount st_dev change on {}", target.display()));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn mkdir_p(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("mkdir {}: {}", path.display(), e))
}

pub fn mount_one(cfg: &MountConfig, test_mode: bool) -> (MountOutcome, Option<StorageDaemon>) {
    let outcome = MountOutcome {
        name: cfg.name.clone(),
        unit_name: cfg.unit_name(),
        target: cfg.target.clone(),
        ready: false,
        message: None,
    };

    if test_mode {
        // No real mounting in test mode.
        return (MountOutcome { ready: true, message: Some("test-mode: skipped".to_string()), ..outcome }, None);
    }

    let timeout = Duration::from_millis(cfg.device_timeout_ms);
    let target = PathBuf::from(&cfg.target);
    let device = PathBuf::from(&cfg.device);

    if let Err(e) = mkdir_p(&target) {
        return (MountOutcome { message: Some(e), ..outcome }, None);
    }

    let before = match stat(&target) {
        Ok(st) => st.st_dev,
        Err(e) => return (MountOutcome { message: Some(format!("stat target: {}", e)), ..outcome }, None),
    };

    if cfg.fs == "zonex" {
        if let Err(e) = ensure_dev_fuse(timeout) {
            return (MountOutcome { message: Some(format!("fuse: {}", e)), ..outcome }, None);
        }
        if let Err(e) = wait_for_path(&device, timeout) {
            return (MountOutcome { message: Some(format!("device: {}", e)), ..outcome }, None);
        }
        if cfg.auto_fsck {
            let cmd = vec![
                "zonex".to_string(),
                "fsck".to_string(),
                cfg.device.clone(),
                "--verify-crc".to_string(),
                "--replay-wal".to_string(),
                "--fix".to_string(),
            ];
            if let Err(e) = run_command(&cmd) {
                return (MountOutcome { message: Some(format!("fsck: {}", e)), ..outcome }, None);
            }
        }
        let mut argv = vec![
            "zonex".to_string(),
            "mount".to_string(),
            cfg.device.clone(),
            cfg.target.clone(),
        ];
        argv.extend(cfg.options.clone());
        // Minimal environment for storage daemon.
        let env = vec![
            ("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/sbin:/usr/bin:/sbin:/bin".to_string())),
        ];
        match spawn_daemon(&argv, &env) {
            Ok(pid) => {
                match wait_for_stdev_change(&target, before, Duration::from_millis(5000)) {
                    Ok(()) => (
                        MountOutcome { ready: true, message: None, ..outcome },
                        Some(StorageDaemon { name: cfg.name.clone(), device: cfg.device.clone(), target: cfg.target.clone(), pid }),
                    ),
                    Err(e) => (
                        MountOutcome { message: Some(format!("mount not ready: {}", e)), ..outcome },
                        Some(StorageDaemon { name: cfg.name.clone(), device: cfg.device.clone(), target: cfg.target.clone(), pid }),
                    ),
                }
            }
            Err(e) => (MountOutcome { message: Some(format!("spawn zonex mount: {}", e)), ..outcome }, None),
        }
    } else {
        // Generic mount for non-zonex fs.
        if let Err(e) = wait_for_path(&device, timeout) {
            return (MountOutcome { message: Some(format!("device: {}", e)), ..outcome }, None);
        }
        let mut argv = vec!["mount".to_string(), "-t".to_string(), cfg.fs.clone()];
        if !cfg.options.is_empty() {
            argv.push("-o".to_string());
            argv.push(cfg.options.join(","));
        }
        argv.push(cfg.device.clone());
        argv.push(cfg.target.clone());
        match run_command(&argv) {
            Ok(()) => (MountOutcome { ready: true, message: None, ..outcome }, None),
            Err(e) => (MountOutcome { message: Some(format!("mount: {}", e)), ..outcome }, None),
        }
    }
}

pub fn unmount_all_storage(daemons: &[StorageDaemon], mount_targets: &[String]) {
    // 1) umount2 in reverse order. Kernel sends FUSE_DESTROY; zonex flushes and exits.
    for target in mount_targets.iter().rev() {
        let c = match CString::new(target.as_bytes()) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let rc = unsafe { libc::umount2(c.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            eprintln!("zinit: umount2 {}: {}", target, err);
        } else {
            eprintln!("zinit: umount2 {}: ok", target);
        }
    }

    // 2) Wait for storage daemons up to 3000 ms.
    let deadline = Instant::now() + Duration::from_millis(3000);
    let mut remaining: Vec<u32> = daemons.iter().map(|d| d.pid).collect();
    while !remaining.is_empty() && Instant::now() < deadline {
        let mut still = Vec::new();
        for pid in remaining {
            let mut status: libc::c_int = 0;
            let rc = unsafe { libc::waitpid(pid as i32, &mut status as *mut _, libc::WNOHANG) };
            if rc == 0 {
                still.push(pid);
            }
            // rc == pid => exited, rc < 0 => already gone
        }
        remaining = still;
        if !remaining.is_empty() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    // 3) SIGKILL only on timeout.
    for pid in &remaining {
        let _ = nix::sys::signal::kill(Pid::from_raw(*pid as i32), nix::sys::signal::Signal::SIGKILL);
    }
    // Reap killed ones best-effort with bounded wait.
    let reap_deadline = Instant::now() + Duration::from_millis(1000);
    let mut pending = remaining;
    while !pending.is_empty() && Instant::now() < reap_deadline {
        let mut still = Vec::new();
        for pid in pending {
            let mut status: libc::c_int = 0;
            let rc = unsafe { libc::waitpid(pid as i32, &mut status as *mut _, libc::WNOHANG) };
            if rc == 0 {
                still.push(pid);
            }
            // rc == pid or rc < 0 => done
        }
        pending = still;
        if !pending.is_empty() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    // 4) sync.
    crate::boot::sync();
}
