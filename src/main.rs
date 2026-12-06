use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;
use zinit::boot::{self, BootConfig};
use zinit::config::{MountsConfig, ServiceConfig};
use zinit::graph::build_graph;
use zinit::storage::{self, StorageDaemon};
use zinit::supervisor::{ShutdownAction, Supervisor, UnitState};

#[derive(Parser, Debug)]
#[command(name = "zinit", version, about = "zinit - minimal PID 1 for ZonexOS")]
struct Args {
    /// Test mode: do not perform privileged host boot/mount/reboot actions.
    #[arg(long)]
    test_mode: bool,

    /// Base config directory (system.toml, mounts.toml, services/).
    #[arg(long, default_value = "/etc/zinit")]
    config_dir: PathBuf,

    /// Path to system config (hostname). Overrides --config-dir.
    #[arg(long)]
    system_config: Option<PathBuf>,

    /// Path to mounts config. Overrides --config-dir.
    #[arg(long)]
    mounts_config: Option<PathBuf>,

    /// Path to services directory. Overrides --config-dir.
    #[arg(long)]
    services_dir: Option<PathBuf>,

    /// Path to control socket.
    #[arg(long, default_value = zinit::ipc::SOCKET_PATH)]
    socket: PathBuf,
}

fn main() {
    let args = Args::parse();
    if let Err(e) = run(args) {
        eprintln!("zinit: fatal: {}", e);
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<(), String> {
    // OOM protection (best-effort).
    let _ = boot::set_oom_score_adj(-1000);
    boot::set_default_env();
    println!("zinit: pid={} booting...", std::process::id());
    use std::io::Write as _;
    let _ = std::io::stdout().flush();

    let system_config = args.system_config.clone().unwrap_or_else(|| args.config_dir.join("system.toml"));
    let mounts_config = args.mounts_config.clone().unwrap_or_else(|| args.config_dir.join("mounts.toml"));
    let services_dir = args.services_dir.clone().unwrap_or_else(|| args.config_dir.join("services"));

    let sys = BootConfig::load(&system_config);
    let hostname = if sys.hostname.is_empty() { "zonex-os".to_string() } else { sys.hostname };

    // Phase 1: early boot.
    boot::early_boot(&hostname, args.test_mode)?;

    // Phase 2: mounts.
    let mounts_cfg = MountsConfig::load(&mounts_config)?;
    let mut mount_states: BTreeMap<String, UnitState> = BTreeMap::new();
    let mut storage_daemons: Vec<StorageDaemon> = Vec::new();
    let mut zonex_targets: Vec<String> = Vec::new();

    for m in &mounts_cfg.mount {
        // Register node as pending in mount state map (Failed until Ready).
        let unit = m.unit_name();
        let (outcome, daemon) = storage::mount_one(m, args.test_mode);
        if outcome.ready {
            mount_states.insert(unit, UnitState::Ready);
            if m.fs == "zonex" {
                zonex_targets.push(m.target.clone());
            }
            if let Some(d) = daemon {
                storage_daemons.push(d);
            }
        } else {
            eprintln!("zinit: mount {} failed: {}", m.name, outcome.message.unwrap_or_else(|| "unknown".to_string()));
            mount_states.insert(unit, UnitState::Failed);
            // If daemon was spawned but not ready, keep it for cleanup.
            if let Some(d) = daemon {
                storage_daemons.push(d);
            }
            if m.required {
                // Required mount failed: continue? strict behavior is to block dependents via DAG state.
                // We keep going so IPC/status is available for diagnostics.
            }
        }
    }

    // Phase 3: services + supervisor.
    let services = ServiceConfig::load_dir(&services_dir)?;
    let graph = build_graph(&mounts_cfg.mount, &services)?;
    let mut sup = Supervisor::new(graph, services, mount_states, &args.socket, args.test_mode)?;
    sup.set_storage_daemons(storage_daemons.clone());

    let action = sup.run()?;

    // Phase 4: safe shutdown for storage.
    // Use the supervisor's known storage daemon list (some may have exited/reaped).
    // We pass the original daemon list PIDs for wait; unmount targets in reverse.
    storage::unmount_all_storage(&storage_daemons, &zonex_targets);
    boot::sync();

    if !args.test_mode {
        match action {
            ShutdownAction::Poweroff => {
                eprintln!("zinit: poweroff");
                unsafe { libc::reboot(libc::RB_POWER_OFF); }
            }
            ShutdownAction::Reboot => {
                eprintln!("zinit: reboot");
                unsafe { libc::reboot(libc::RB_AUTOBOOT); }
            }
        }
    } else {
        eprintln!("zinit: test-mode shutdown: {:?}", action);
    }

    Ok(())
}
