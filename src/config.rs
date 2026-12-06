use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MountsConfig {
    #[serde(default)]
    pub mount: Vec<MountConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountConfig {
    /// Logical name. The mount is exposed in the DAG as `mount-<name>`.
    pub name: String,
    pub device: String,
    pub target: String,
    /// Filesystem type. "zonex" enables ZonexFS-native fsck/mount flow.
    #[serde(default = "default_fs")]
    pub fs: String,
    /// Extra mount options passed through to the mount command.
    #[serde(default)]
    pub options: Vec<String>,
    /// For fs="zonex": run `zonex fsck <dev> --verify-crc --replay-wal --fix` before mount.
    #[serde(default)]
    pub auto_fsck: bool,
    /// DAG dependencies (service names or mount-<name> nodes).
    #[serde(default)]
    pub after: Vec<String>,
    /// If true, mount failure marks the unit failed and blocks dependents.
    #[serde(default = "default_true")]
    pub required: bool,
    /// Wait timeout for device node availability (milliseconds).
    #[serde(default = "default_device_timeout_ms")]
    pub device_timeout_ms: u64,
}

fn default_fs() -> String {
    "zonex".to_string()
}
fn default_true() -> bool {
    true
}
fn default_device_timeout_ms() -> u64 {
    2000
}

impl MountConfig {
    pub fn unit_name(&self) -> String {
        format!("mount-{}", self.name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    Always,
    OnFailure,
    No,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        RestartPolicy::No
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub name: String,
    /// Command argv. Executed directly via execve (no shell).
    pub command: Vec<String>,
    #[serde(default)]
    pub restart: RestartPolicy,
    /// DAG dependencies (service names or mount-<name> nodes).
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Stop timeout before SIGKILL escalation (milliseconds).
    #[serde(default = "default_stop_timeout_ms")]
    pub stop_timeout_ms: u64,
    /// Minimum runtime to reset restart backoff (milliseconds).
    #[serde(default = "default_stable_ms")]
    pub stable_ms: u64,
}

fn default_stop_timeout_ms() -> u64 {
    5000
}
fn default_stable_ms() -> u64 {
    1000
}

impl MountsConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("read {}: {}", path.display(), e))?;
        let cfg: Self =
            toml::from_str(&raw).map_err(|e| format!("parse {}: {}", path.display(), e))?;
        for m in &cfg.mount {
            validate_mount(m).map_err(|e| format!("{}: {}", path.display(), e))?;
        }
        Ok(cfg)
    }
}

fn validate_mount(m: &MountConfig) -> Result<(), String> {
    if m.name.is_empty() {
        return Err("mount.name is required".to_string());
    }
    if m.name.contains('/') || m.name.contains(char::is_whitespace) {
        return Err(format!("mount.name '{}' is invalid", m.name));
    }
    if m.device.is_empty() {
        return Err(format!("mount '{}': device is required", m.name));
    }
    if m.target.is_empty() {
        return Err(format!("mount '{}': target is required", m.name));
    }
    Ok(())
}

impl ServiceConfig {
    pub fn load_file(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("read {}: {}", path.display(), e))?;
        let cfg: Self =
            toml::from_str(&raw).map_err(|e| format!("parse {}: {}", path.display(), e))?;
        validate_service(&cfg).map_err(|e| format!("{}: {}", path.display(), e))?;
        Ok(cfg)
    }

    pub fn load_dir(dir: &Path) -> Result<Vec<Self>, String> {
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .map_err(|e| format!("read dir {}: {}", dir.display(), e))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        entries.sort();
        let mut out = Vec::new();
        for p in entries {
            match Self::load_file(&p) {
                Ok(cfg) => out.push(cfg),
                Err(e) => {
                    eprintln!("zinit: config error (skipping {}): {}", p.display(), e);
                }
            }
        }
        Ok(out)
    }
}

fn validate_service(cfg: &ServiceConfig) -> Result<(), String> {
    if cfg.name.is_empty() {
        return Err("service.name is required".to_string());
    }
    if cfg.name.contains('/') || cfg.name.contains(char::is_whitespace) {
        return Err(format!("service.name '{}' is invalid", cfg.name));
    }
    if cfg.command.is_empty() {
        return Err(format!("service '{}': command is empty", cfg.name));
    }
    if cfg.command.iter().any(|s| s.is_empty()) {
        return Err(format!("service '{}': command contains empty argument", cfg.name));
    }
    Ok(())
}
