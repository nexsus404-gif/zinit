use clap::{Parser, Subcommand};
use std::path::PathBuf;
use zinit::ipc::{self, LogsResponse, Request, StatusSnapshot};

#[derive(Parser, Debug)]
#[command(name = "zctl", version, about = "zinit control client")]
struct Cli {
    /// Output JSON
    #[arg(long, global = true)]
    json: bool,

    /// Control socket path
    #[arg(long, global = true, default_value = zinit::ipc::SOCKET_PATH)]
    socket: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show system and service status
    Status,
    /// Start a service
    Start { service: String },
    /// Stop a service
    Stop { service: String },
    /// Restart a service
    Restart { service: String },
    /// Show service logs
    Logs {
        service: String,
        /// Number of lines
        #[arg(short = 'n', long, default_value_t = 200usize)]
        lines: usize,
    },
    /// Power off the system
    Poweroff,
    /// Reboot the system
    Reboot,
}

fn main() {
    let cli = Cli::parse();
    let req = match &cli.command {
        Command::Status => Request::Status,
        Command::Start { service } => Request::Start { name: service.clone() },
        Command::Stop { service } => Request::Stop { name: service.clone() },
        Command::Restart { service } => Request::Restart { name: service.clone() },
        Command::Logs { service, lines } => Request::Logs { name: service.clone(), lines: Some(*lines) },
        Command::Poweroff => Request::Poweroff,
        Command::Reboot => Request::Reboot,
    };

    match ipc::send_request(&cli.socket, &req) {
        Ok(resp) => {
            if cli.json {
                println!("{}", serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize\"}".to_string()));
            } else {
                print_human(&resp);
            }
            if !resp.ok {
                std::process::exit(1);
            }
        }
        Err(e) => {
            if cli.json {
                println!("{}", serde_json::json!({"ok":false,"error":e}));
            } else {
                eprintln!("zctl: error: {}", e);
            }
            std::process::exit(2);
        }
    }
}

fn kv_escape(v: &str) -> String {
    if v.contains(' ') || v.contains('\t') || v.contains('\n') || v.contains('"') {
        serde_json::to_string(v).unwrap_or_else(|_| format!("\"{}\"", v.replace('"', "\\\"")))
    } else {
        v.to_string()
    }
}

fn print_human(resp: &ipc::Response) {
    if !resp.ok {
        println!("ok=false error={}", kv_escape(resp.error.as_deref().unwrap_or("unknown")));
        return;
    }
    let Some(data) = &resp.data else {
        println!("ok=true");
        return;
    };
    if let Ok(st) = serde_json::from_value::<StatusSnapshot>(data.clone()) {
        println!("ok=true");
        println!("pid={}", st.pid);
        println!("uptime_ms={}", st.uptime_ms);
        println!("boot_time_ms={}", st.boot_time_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()));
        println!("mounts.count={}", st.mounts.len());
        for m in &st.mounts {
            println!("mount.{}.state={}", m.name, m.state);
        }
        println!("services.count={}", st.services.len());
        for s in &st.services {
            println!("service.{}.state={}", s.name, s.state);
            println!("service.{}.pid={}", s.name, s.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string()));
            println!("service.{}.restarts={}", s.name, s.restarts);
            println!("service.{}.exit_code={}", s.name, s.last_exit_code.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()));
            println!("service.{}.signal={}", s.name, s.last_signal.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()));
        }
        return;
    }
    if let Ok(logs) = serde_json::from_value::<LogsResponse>(data.clone()) {
        println!("ok=true");
        println!("logs.name={}", logs.name);
        println!("logs.count={}", logs.lines.len());
        for (i, l) in logs.lines.iter().enumerate() {
            println!("log.{}.stream={}", i, l.stream);
            println!("log.{}.line={}", i, kv_escape(&l.line));
        }
        return;
    }
    if let Some(obj) = data.as_object() {
        println!("ok=true");
        for (k, v) in obj {
            match v {
                serde_json::Value::String(s) => println!("{}={}", k, kv_escape(s)),
                serde_json::Value::Null => println!("{}=-", k),
                other => println!("{}={}", k, other),
            }
        }
        return;
    }
    println!("ok=true");
    println!("data={}", kv_escape(&data.to_string()));
}
