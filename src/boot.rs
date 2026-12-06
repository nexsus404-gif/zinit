use nix::errno::Errno;
use nix::mount::{mount, MsFlags};
use std::ffi::CString;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct BootConfig {
    pub hostname: String,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self { hostname: "zonex-os".to_string() }
    }
}

impl BootConfig {
    pub fn load(path: &Path) -> Self {
        // Minimal parser: system.toml with `hostname = "..."`
        // Keep dependency surface small and tolerant.
        let mut cfg = Self::default();
        let Ok(raw) = fs::read_to_string(path) else {
            return cfg;
        };
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(v) = line.strip_prefix("hostname") {
                let v = v.trim().strip_prefix('=').map(str::trim);
                if let Some(v) = v {
                    let v = v.trim_matches('"').trim_matches('\'').trim();
                    if !v.is_empty() {
                        cfg.hostname = v.to_string();
                    }
                }
            }
        }
        cfg
    }
}

pub fn set_oom_score_adj(score: i32) -> Result<(), String> {
    fs::write("/proc/self/oom_score_adj", score.to_string())
        .map_err(|e| format!("write /proc/self/oom_score_adj: {}", e))
}

fn ensure_dir(path: &Path) {
    if path.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(path);
}

fn is_mountpoint(path: &Path) -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return false;
    };
    let needle = path.to_string_lossy();
    mounts.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let _src = parts.next();
        let Some(mp) = parts.next() else { return false; };
        mp == needle.as_ref()
    })
}

fn mount_if_needed(
    source: &str,
    target: &str,
    fstype: &str,
    flags: MsFlags,
    data: Option<&str>,
) -> Result<(), String> {
    let p = Path::new(target);
    ensure_dir(p);
    if is_mountpoint(p) {
        return Ok(());
    }
    match mount(Some(source), p, Some(fstype), flags, data) {
        Ok(()) => Ok(()),
        Err(Errno::EBUSY) => Ok(()),
        Err(e) => Err(format!("mount {} on {} ({}): {}", source, target, fstype, e)),
    }
}

/// Phase 1 bootstrap: mount virtual filesystems and set hostname.
/// In test_mode, privileged operations are skipped.
pub fn set_default_env() {
    if std::env::var_os("PATH").is_none() {
        std::env::set_var("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    }
    if std::env::var_os("HOME").is_none() {
        std::env::set_var("HOME", "/root");
    }
}

pub fn early_boot(hostname: &str, test_mode: bool) -> Result<(), String> {
    if test_mode {
        // No privileged mounts/hostname changes on host OS.
        return Ok(());
    }

    ensure_dir(Path::new("/dev"));
    ensure_dir(Path::new("/proc"));
    ensure_dir(Path::new("/sys"));
    ensure_dir(Path::new("/run"));
    ensure_dir(Path::new("/tmp"));

    mount_if_needed("proc", "/proc", "proc", MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV, None)?;
    mount_if_needed("sysfs", "/sys", "sysfs", MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV, None)?;
    // devtmpfs may be unavailable; fallback to tmpfs.
    if let Err(_e) = mount_if_needed("devtmpfs", "/dev", "devtmpfs", MsFlags::MS_NOSUID, Some("mode=0755")) {
        mount_if_needed("tmpfs", "/dev", "tmpfs", MsFlags::MS_NOSUID, Some("mode=0755"))?;
    }
    ensure_dir(Path::new("/dev/pts"));
    ensure_dir(Path::new("/dev/shm"));
    mount_if_needed(
        "devpts",
        "/dev/pts",
        "devpts",
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("mode=0620,gid=5,ptmxmode=666"),
    )
    .or_else(|_| mount_if_needed("devpts", "/dev/pts", "devpts", MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC, None))?;
    mount_if_needed("tmpfs", "/dev/shm", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some("mode=1777"))?;
    mount_if_needed("tmpfs", "/run", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some("mode=0755"))?;
    mount_if_needed("tmpfs", "/tmp", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some("mode=1777"))?;

    if let Ok(c) = CString::new(hostname) {
        unsafe { libc::sethostname(c.as_ptr(), hostname.len()); }
    }
    Ok(())
}

/// Best-effort sync.
pub fn sync() {
    unsafe { libc::sync() };
}
