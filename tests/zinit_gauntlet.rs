use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use zinit::config::{MountConfig, RestartPolicy, ServiceConfig};
use zinit::graph::DependencyGraph;
use zinit::ipc::{self, Request, Response, StatusSnapshot};
use zinit::supervisor::{ShutdownAction, Supervisor, UnitState};

fn tmpdir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("zinit-gauntlet-{}-{}-{}", name, std::process::id(), unix_ms()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
}

fn write_service(dir: &Path, name: &str, body: &str) {
    fs::create_dir_all(dir.join("services")).unwrap();
    fs::write(dir.join("services").join(format!("{}.toml", name)), body).unwrap();
}

fn write_system(dir: &Path) {
    fs::write(dir.join("system.toml"), "hostname = \"gauntlet\"\n").unwrap();
    fs::write(dir.join("mounts.toml"), "# none\n").unwrap();
}

fn spawn_zinit(cfg: &Path, socket: &Path) -> Child {
    let bin = env!("CARGO_BIN_EXE_zinit");
    Command::new(bin)
        .arg("--test-mode")
        .arg("--config-dir").arg(cfg)
        .arg("--socket").arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn zinit")
}

fn wait_socket(sock: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sock.exists() && UnixStream::connect(sock).is_ok() { return; }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("socket not ready: {}", sock.display());
}

fn send(sock: &Path, req: &Request) -> Response {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match ipc::send_request(sock, req) {
            Ok(r) => return r,
            Err(e) => {
                if Instant::now() >= deadline {
                    panic!("ipc send timeout: {}", e);
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn status(sock: &Path) -> StatusSnapshot {
    let r = send(sock, &Request::Status);
    assert!(r.ok, "status error: {:?}", r.error);
    serde_json::from_value(r.data.unwrap()).unwrap()
}

fn wait_service_state(sock: &Path, name: &str, want: &str, timeout: Duration) -> StatusSnapshot {
    let deadline = Instant::now() + timeout;
    loop {
        let st = status(sock);
        if let Some(s) = st.services.iter().find(|s| s.name == name) {
            if s.state == want { return st; }
        }
        if Instant::now() >= deadline { return st; }
        thread::sleep(Duration::from_millis(30));
    }
}

fn kill_child(mut c: Child) {
    let _ = c.kill();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match c.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = c.kill();
                let _ = c.wait();
                return;
            }
            Err(_) => return,
        }
    }
}

fn read_rss_kb(pid: u32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("VmRSS:") {
            let kb = v.trim().split_whitespace().next()?.parse().ok()?;
            return Some(kb);
        }
    }
    None
}

fn has_zombie_child(pid: u32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else { return false; };
    for e in entries.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else { continue; };
        if !name.chars().all(|c| c.is_ascii_digit()) { continue; }
        let Ok(stat) = fs::read_to_string(p.join("stat")) else { continue; };
        // /proc/pid/stat: pid (comm) state ppid ...
        // comm can contain spaces; find last ')'
        let Some(rp) = stat.rfind(')') else { continue; };
        let rest = &stat[rp + 2..];
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() < 2 { continue; }
        let state = parts[0];
        let ppid: u32 = parts[1].parse().unwrap_or(0);
        if ppid == pid && state == "Z" { return true; }
    }
    false
}

#[test]
fn test_01_log_flood_oom_protection() {
    let dir = tmpdir("t01");
    write_system(&dir);
    // Emit ~50MB total to stdout/stderr.
    write_service(&dir, "flood", r#"
name = "flood"
command = ["/bin/sh", "-c", "i=0; while [ $i -lt 50000 ]; do echo '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCDEFGHIJ'; i=$((i+1)); done; sleep 1"]
restart = "no"
after = []
stop_timeout_ms = 1000
stable_ms = 100
"#);
    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));

    // Let flood run.
    thread::sleep(Duration::from_secs(2));
    let st = status(&sock);
    assert!(st.pid > 0);
    let svc = st.services.iter().find(|s| s.name == "flood").unwrap();
    assert!(svc.state == "running" || svc.state == "exited" || svc.state == "failed");

    // Logs must be bounded (tail only), request should succeed.
    let r = send(&sock, &Request::Logs { name: "flood".to_string(), lines: Some(200) });
    assert!(r.ok, "logs failed: {:?}", r.error);
    let logs: ipc::LogsResponse = serde_json::from_value(r.data.unwrap()).unwrap();
    assert!(logs.lines.len() <= 200);
    let total_bytes: usize = logs.lines.iter().map(|l| l.line.len()).sum();
    assert!(total_bytes < 2 * 1024 * 1024, "logs response unexpectedly large: {}", total_bytes);

    // RSS should remain bounded (ring buffers are fixed 1MiB each stream, plus overhead).
    if let Some(rss_kb) = read_rss_kb(st.pid) {
        assert!(rss_kb < 64 * 1024, "zinit RSS too large under log flood: {} kB", rss_kb);
    }

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

trait WaitTimeoutSafe {
    fn wait_timeout_safe(&mut self) -> Option<std::process::ExitStatus>;
}
impl WaitTimeoutSafe for Child {
    fn wait_timeout_safe(&mut self) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.try_wait() {
                Ok(Some(s)) => return Some(s),
                Ok(None) => {
                    if Instant::now() >= deadline { return None; }
                    thread::sleep(Duration::from_millis(30));
                }
                Err(_) => return None,
            }
        }
    }
}

#[test]
fn test_02_storage_daemon_shutdown_isolation() {
    // Simulate: normal service + storage daemon. On shutdown, only normal service is stopped;
    // storage daemon must remain alive until explicit storage shutdown phase.
    let dir = tmpdir("t02");
    let sock = dir.join("zinit.sock");
    fs::create_dir_all(&dir).unwrap();

    let mut graph = DependencyGraph::new();
    let svc = ServiceConfig {
        name: "worker".to_string(),
        command: vec!["/bin/sleep".to_string(), "30".to_string()],
        restart: RestartPolicy::No,
        after: vec![],
        env: BTreeMap::new(),
        cwd: None,
        stop_timeout_ms: 500,
        stable_ms: 100,
    };
    graph.add_service(&svc).unwrap();
    graph.validate().unwrap();

    // Spawn a fake storage daemon process (simulates zonex mount).
    let mut storage_child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let storage_pid = storage_child.id();

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        let mut sup = Supervisor::new(graph, vec![svc], BTreeMap::new(), &sock, true).unwrap();
        sup.set_storage_daemons(vec![zinit::storage::StorageDaemon {
            name: "data".to_string(),
            device: "/dev/null".to_string(),
            target: "/mnt/data".to_string(),
            pid: storage_pid,
        }]);
        let _ = sup.run().unwrap();
        // After run() returns, regular services are stopped but storage daemon must still be alive.
        let alive = unsafe { libc::kill(storage_pid as i32, 0) } == 0;
        if alive {
            unsafe { libc::_exit(0); }
        } else {
            unsafe { libc::_exit(2); }
        }
    }

    wait_socket(&sock, Duration::from_secs(2));
    let st = status(&sock);
    let worker = st.services.iter().find(|s| s.name == "worker").unwrap();
    assert_eq!(worker.state, "running");

    // Request poweroff (supervisor stops normal services, then run() returns).
    let _ = send(&sock, &Request::Poweroff);

    let mut st_code: libc::c_int = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rc = 0;
    loop {
        rc = unsafe { libc::waitpid(pid, &mut st_code as *mut _, libc::WNOHANG) };
        if rc != 0 { break; }
        if Instant::now() >= deadline { panic!("timeout waiting for supervisor process"); }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rc, pid);
    assert!(libc::WIFEXITED(st_code));
    assert_eq!(libc::WEXITSTATUS(st_code), 0, "storage daemon was not alive after service shutdown phase");

    // Storage daemon should still be alive now (supervisor did not kill it).
    let alive = unsafe { libc::kill(storage_pid as i32, 0) } == 0;
    assert!(alive, "storage daemon was killed unexpectedly");
    let _ = storage_child.kill();
    let _ = storage_child.wait();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_03_crash_loop_backoff_and_recovery() {
    let dir = tmpdir("t03");
    write_system(&dir);
    let counter = dir.join("count.txt");
    fs::write(&counter, "0").unwrap();
    let script = dir.join("svc.sh");
    fs::write(&script, format!(r#"#!/bin/sh
c=$(cat {0} 2>/dev/null || echo 0)
c=$((c+1))
echo "$c" > {0}
if [ "$c" -le 5 ]; then
  exit 1
fi
sleep 30
"#, counter.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    write_service(&dir, "flap", &format!(r#"
name = "flap"
command = ["{}"]
restart = "always"
after = []
stop_timeout_ms = 500
stable_ms = 1500
"#, script.display()));

    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));

    // Observe backoff growth: backoff steps are 100ms,500ms,2000ms,...
    thread::sleep(Duration::from_millis(350));
    let st1 = status(&sock);
    let s1 = st1.services.iter().find(|s| s.name == "flap").unwrap();
    let r1 = s1.restarts;
    assert!(r1 >= 1 && r1 <= 3, "unexpected restart count in early window: {}", r1);

    // Wait for enough crashes/restarts and then recovery.
    thread::sleep(Duration::from_millis(4500));
    let st2 = status(&sock);
    let s2 = st2.services.iter().find(|s| s.name == "flap").unwrap();
    let r2 = s2.restarts;
    assert!(r2 >= 3, "expected >=3 restarts, got {}", r2);

    // Eventually service should stay running (after 5th crash it sleeps 30s, > stable_ms).
    let st = wait_service_state(&sock, "flap", "running", Duration::from_secs(10));
    let s = st.services.iter().find(|s| s.name == "flap").unwrap();
    assert_eq!(s.state, "running", "service did not recover to running");

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_04_sigkill_unresponsive_service_escalation() {
    let dir = tmpdir("t04");
    write_system(&dir);
    write_service(&dir, "stubborn", r#"
name = "stubborn"
command = ["/bin/sh", "-c", "trap '' TERM; while true; do sleep 1; done"]
restart = "no"
after = []
stop_timeout_ms = 500
stable_ms = 100
"#);
    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));
    let st = wait_service_state(&sock, "stubborn", "running", Duration::from_secs(2));
    let svc = st.services.iter().find(|s| s.name == "stubborn").unwrap();
    let pid = svc.pid.expect("pid");

    let t0 = Instant::now();
    let r = send(&sock, &Request::Stop { name: "stubborn".to_string() });
    assert!(r.ok, "stop failed: {:?}", r.error);

    // Should be killed by escalation (SIGKILL) after ~500ms timeout.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut final_state = String::new();
    while Instant::now() < deadline {
        let st = status(&sock);
        let svc = st.services.iter().find(|s| s.name == "stubborn").unwrap();
        final_state = svc.state.clone();
        if svc.pid.is_none() { break; }
        thread::sleep(Duration::from_millis(50));
    }
    let elapsed = t0.elapsed();
    assert!(elapsed >= Duration::from_millis(300), "killed too early: {:?}", elapsed);
    assert!(elapsed < Duration::from_secs(3), "killed too late: {:?}", elapsed);
    let st = status(&sock);
    let svc = st.services.iter().find(|s| s.name == "stubborn").unwrap();
    assert!(svc.pid.is_none(), "service still has pid");
    // Should have been signaled (SIGKILL=9) or exited due to kill.
    let killed = svc.last_signal == Some(9) || svc.last_exit_code.is_some();
    assert!(killed, "expected kill signal/code, got {:?}", svc);

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_05_zombie_reaping_orphan_grandchildren() {
    let dir = tmpdir("t05");
    write_system(&dir);
    // Service spawns a background child and exits immediately.
    // zinit must reap the service process; the orphan grandchild is inherited by PID 1.
    // In this test-mode run, zinit is not system PID 1, but it must still reap its direct child
    // and not accumulate zombies.
    write_service(&dir, "spawner", r#"
name = "spawner"
command = ["/bin/sh", "-c", "sleep 0.5 & echo spawned; exit 0"]
restart = "no"
after = []
stop_timeout_ms = 500
stable_ms = 100
"#);
    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));

    thread::sleep(Duration::from_millis(500));
    let st = status(&sock);
    let svc = st.services.iter().find(|s| s.name == "spawner").unwrap();
    assert!(svc.pid.is_none(), "spawner should have exited");
    assert!(svc.state == "exited" || svc.state == "failed", "unexpected state: {}", svc.state);
    assert!(!has_zombie_child(st.pid), "zinit has zombie children");

    // Ensure supervisor is still responsive after orphaning.
    let r = send(&sock, &Request::Status);
    assert!(r.ok);

    // Give grandchild time to exit and ensure no zombies remain attached to zinit.
    thread::sleep(Duration::from_millis(700));
    assert!(!has_zombie_child(st.pid), "zinit accumulated zombies after grandchild exit");

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_06_dag_dependency_ordering_and_cycle_reject() {
    // Cycle reject (2 mount points + 10 services graph, with an extra cycle case).
    let m1 = MountConfig { name: "data".into(), device: "/dev/null".into(), target: "/data".into(), fs: "zonex".into(), options: vec![], auto_fsck: false, after: vec![], required: true, device_timeout_ms: 1000 };
    let m2 = MountConfig { name: "logs".into(), device: "/dev/null".into(), target: "/logs".into(), fs: "ext4".into(), options: vec![], auto_fsck: false, after: vec!["mount-data".into()], required: true, device_timeout_ms: 1000 };
    let mk = |name: &str, after: &[&str]| ServiceConfig {
        name: name.into(), command: vec!["/bin/true".into()], restart: RestartPolicy::No,
        after: after.iter().map(|s| s.to_string()).collect(), env: BTreeMap::new(), cwd: None, stop_timeout_ms: 1000, stable_ms: 100,
    };
    let services = vec![
        mk("svc01", &["mount-data"]),
        mk("svc02", &["mount-data", "svc01"]),
        mk("svc03", &["svc02"]),
        mk("svc04", &["mount-logs", "svc01"]),
        mk("svc05", &["svc04"]),
        mk("svc06", &["svc03", "svc05"]),
        mk("svc07", &["svc06"]),
        mk("svc08", &["svc07"]),
        mk("svc09", &["svc08", "mount-logs"]),
        mk("svc10", &["svc09"]),
    ];
    let g = zinit::graph::build_graph(&[m1.clone(), m2.clone()], &services).expect("graph should be valid");
    let order = g.topo_order().unwrap();
    let pos = |n: &str| order.iter().position(|x| x == n).unwrap();
    assert!(pos("mount-data") < pos("mount-logs"));
    assert!(pos("mount-logs") < pos("svc04"));
    assert!(pos("svc01") < pos("svc02"));
    assert!(pos("svc02") < pos("svc03"));
    assert!(pos("svc05") < pos("svc06"));
    assert!(pos("svc09") < pos("svc10"));

    // Cycle reject
    let bad = vec![mk("a", &["b"]), mk("b", &["c"]), mk("c", &["a"])];
    let err = zinit::graph::build_graph(&[], &bad).unwrap_err();
    assert!(err.contains("cycle"), "expected cycle error, got: {}", err);

    // Runtime ordering: observe running transitions via IPC (deterministic, no file-append race).
    let dir = tmpdir("t06");
    let sock = dir.join("zinit.sock");
    let mut graph = DependencyGraph::new();
    let make = |name: &str, after: &[&str]| ServiceConfig {
        name: name.into(),
        command: vec!["/bin/sleep".into(), "30".into()],
        restart: RestartPolicy::No,
        after: after.iter().map(|s| s.to_string()).collect(),
        env: BTreeMap::new(), cwd: None, stop_timeout_ms: 500, stable_ms: 100,
    };
    let svcs = vec![
        make("s1", &["mount-data"]),
        make("s2", &["s1"]),
        make("s3", &["s1"]),
        make("s4", &["s2", "s3"]),
        make("s5", &["mount-logs", "s4"]),
        make("s6", &["s5"]),
        make("s7", &["s6"]),
        make("s8", &["s7"]),
        make("s9", &["s8"]),
        make("s10", &["s9"]),
    ];
    for s in &svcs { graph.add_service(s).unwrap(); }
    let m1n = zinit::config::MountConfig { name:"data".into(), device:"/dev/null".into(), target:"/data".into(), fs:"zonex".into(), options:vec![], auto_fsck:false, after:vec![], required:true, device_timeout_ms:1000 };
    let m2n = zinit::config::MountConfig { name:"logs".into(), device:"/dev/null".into(), target:"/logs".into(), fs:"ext4".into(), options:vec![], auto_fsck:false, after:vec!["mount-data".into()], required:true, device_timeout_ms:1000 };
    graph.add_mount(&m1n).unwrap();
    graph.add_mount(&m2n).unwrap();
    graph.validate().unwrap();
    let mut mount_states = BTreeMap::new();
    mount_states.insert("mount-data".to_string(), UnitState::Ready);
    mount_states.insert("mount-logs".to_string(), UnitState::Ready);

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        let mut sup = Supervisor::new(graph, svcs, mount_states, &sock, true).unwrap();
        let _ = sup.run().unwrap();
        unsafe { libc::_exit(0); }
    }
    wait_socket(&sock, Duration::from_secs(2));

    // Poll status and record first-seen running order.
    let mut seen: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = status(&sock);
        for name in ["s1","s2","s3","s4","s5","s6","s7","s8","s9","s10"] {
            if seen.iter().any(|s| s == name) { continue; }
            if let Some(svc) = st.services.iter().find(|s| s.name == name) {
                if svc.state == "running" {
                    // dependency must already be running/seen
                    for dep in &graph.get(name).unwrap().after {
                        if dep.starts_with("mount-") { continue; }
                        assert!(seen.iter().any(|s| s == dep), "dependency order violated: {} started before {}", name, dep);
                    }
                    seen.push(name.to_string());
                }
            }
        }
        if seen.len() == 10 { break; }
        if Instant::now() >= deadline { panic!("timeout waiting for services to start, seen={:?}", seen); }
        thread::sleep(Duration::from_millis(20));
    }

    let pos = |n: &str| seen.iter().position(|x| x == n).unwrap();
    assert!(pos("s1") < pos("s2"));
    assert!(pos("s1") < pos("s3"));
    assert!(pos("s2") < pos("s4"));
    assert!(pos("s3") < pos("s4"));
    assert!(pos("s4") < pos("s5"));
    assert!(pos("s9") < pos("s10"));

    let _ = send(&sock, &Request::Poweroff);
    let mut stc: libc::c_int = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rc = unsafe { libc::waitpid(pid, &mut stc as *mut _, libc::WNOHANG) };
        if rc != 0 { break; }
        if Instant::now() >= deadline { panic!("timeout waiting for supervisor process"); }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_07_concurrent_zctl_ipc_storm() {
    let dir = tmpdir("t07");
    write_system(&dir);
    write_service(&dir, "svc", r#"
name = "svc"
command = ["/bin/sh", "-c", "while true; do echo tick; sleep 0.1; done"]
restart = "always"
after = []
stop_timeout_ms = 500
stable_ms = 100
"#);
    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));
    thread::sleep(Duration::from_millis(200));

    let mut handles = Vec::new();
    for i in 0..20 {
        let sock2 = sock.clone();
        handles.push(thread::spawn(move || {
            for j in 0..10 {
                let req = match (i + j) % 4 {
                    0 => Request::Status,
                    1 => Request::Logs { name: "svc".to_string(), lines: Some(20) },
                    2 => Request::Status,
                    _ => Request::Status,
                };
                if let Ok(resp) = ipc::send_request(&sock2, &req) {
                    assert!(resp.ok || resp.error.is_some());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }));
    }
    for h in handles { h.join().unwrap(); }

    // Supervisor must still be responsive.
    let st = status(&sock);
    assert!(st.services.iter().any(|s| s.name == "svc"));

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_08_malformed_toml_resilience() {
    let dir = tmpdir("t08");
    write_system(&dir);
    // Broken service config
    fs::create_dir_all(dir.join("services")).unwrap();
    fs::write(dir.join("services/broken.toml"), "name = \"broken\"\ncommand = [\n").unwrap();
    // Valid service config
    write_service(&dir, "oksvc", r#"
name = "oksvc"
command = ["/bin/sleep", "30"]
restart = "no"
after = []
stop_timeout_ms = 500
stable_ms = 100
"#);
    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));

    let st = status(&sock);
    assert!(st.services.iter().any(|s| s.name == "oksvc"), "valid service missing");
    let oksvc = st.services.iter().find(|s| s.name == "oksvc").unwrap();
    assert_eq!(oksvc.state, "running");
    // broken service should not crash init; it may be absent
    assert!(!st.services.iter().any(|s| s.name == "broken"));

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_09_service_manual_restart_and_stop() {
    let dir = tmpdir("t09");
    write_system(&dir);
    write_service(&dir, "svc", r#"
name = "svc"
command = ["/bin/sleep", "30"]
restart = "no"
after = []
stop_timeout_ms = 1000
stable_ms = 100
"#);
    let sock = dir.join("zinit.sock");
    let mut child = spawn_zinit(&dir, &sock);
    wait_socket(&sock, Duration::from_secs(3));

    let st = wait_service_state(&sock, "svc", "running", Duration::from_secs(2));
    let svc = st.services.iter().find(|s| s.name == "svc").unwrap();
    let pid1 = svc.pid.expect("pid1");
    assert_eq!(svc.state, "running");

    // restart
    let r = send(&sock, &Request::Restart { name: "svc".to_string() });
    assert!(r.ok, "restart failed: {:?}", r.error);
    thread::sleep(Duration::from_millis(500));
    let st = status(&sock);
    let svc = st.services.iter().find(|s| s.name == "svc").unwrap();
    let pid2 = svc.pid.expect("pid2");
    assert_eq!(svc.state, "running");
    assert_ne!(pid1, pid2, "pid did not change after restart");

    // stop
    let r = send(&sock, &Request::Stop { name: "svc".to_string() });
    assert!(r.ok, "stop failed: {:?}", r.error);
    let st = wait_service_state(&sock, "svc", "stopped", Duration::from_secs(2));
    let svc = st.services.iter().find(|s| s.name == "svc").unwrap();
    assert!(svc.pid.is_none());
    assert!(svc.state == "stopped" || svc.state == "exited" || svc.state == "failed");

    let _ = send(&sock, &Request::Poweroff);
    let _ = child.wait_timeout_safe();
    let _ = kill_child(child);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn test_10_qemu_full_boot_and_zonex_mount() {
    // Requires qemu-system-x86_64, /dev/kvm access (preferred), kernel, zonex binary.
    let qemu = Command::new("sh").arg("-c").arg("command -v qemu-system-x86_64").output();
    if qemu.is_err() || !qemu.unwrap().status.success() {
        eprintln!("skip test_10: qemu-system-x86_64 not found");
        return;
    }
    let zonex = PathBuf::from("/home/nexsus/zonex/target/release/zonex");
    if !zonex.exists() {
        eprintln!("skip test_10: zonex binary not found");
        return;
    }
    let kernel = find_kernel().expect("kernel not found");

    let dir = tmpdir("t10");
    let initramfs = dir.join("initramfs.cpio.gz");
    let img = dir.join("data.img");
    let serial = dir.join("serial.log");
    let qlog = dir.join("qemu.log");

    // Build release binaries.
    let status = Command::new("cargo").args(["build", "--release", "--bin", "zinit", "--bin", "zctl"])
        .current_dir(env!("CARGO_MANIFEST_DIR")).status().unwrap();
    assert!(status.success(), "cargo build failed");
    let zinit_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/release/zinit");
    let zctl_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/release/zctl");

    // Create ZonexFS image.
    let out = Command::new(&zonex).args(["mkfs", img.to_str().unwrap(), "--size-blocks", "131072", "-L", "data"])
        .output().unwrap();
    assert!(out.status.success(), "mkfs failed: {}", String::from_utf8_lossy(&out.stderr));

    // Build initramfs.
    let root = dir.join("root");
    for p in ["bin","sbin","usr/bin","etc/zinit/services","proc","sys","dev","run","tmp","mnt/data","lib","lib64"] {
        fs::create_dir_all(root.join(p)).unwrap();
    }
    fs::copy(&zinit_bin, root.join("usr/bin/zinit")).unwrap();
    fs::copy(&zctl_bin, root.join("usr/bin/zctl")).unwrap();
    fs::copy(&zonex, root.join("usr/bin/zonex")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/zinit", root.join("init")).unwrap();
    fs::write(root.join("etc/zinit/system.toml"), "hostname = \"zonex-qemu\"\n").unwrap();
    fs::write(root.join("etc/zinit/mounts.toml"), r#"
[[mount]]
name = "data"
device = "/dev/vda"
target = "/mnt/data"
fs = "zonex"
options = []
auto_fsck = true
after = []
required = true
device_timeout_ms = 5000
"#).unwrap();
    fs::write(root.join("etc/zinit/services/writer.toml"), r#"
name = "writer"
command = ["/bin/sh", "-c", "echo '===ZONEX_WRITE_BEGIN===' > /dev/console; echo zonex-ok > /mnt/data/hello.txt && cat /mnt/data/hello.txt > /dev/console && echo '===ZONEX_WRITE_END===' > /dev/console; echo '===ZINIT_STATUS_BEGIN===' > /dev/console; /usr/bin/zctl --json status > /dev/console 2>&1; echo '===ZINIT_STATUS_END===' > /dev/console; /usr/bin/zctl --json poweroff > /dev/console 2>&1"]
restart = "no"
after = ["mount-data"]
"#).unwrap();

    // Busybox/shell + tools
    if let Ok(bb) = which("busybox") {
        fs::copy(&bb, root.join("bin/busybox")).unwrap();
        for app in ["sh","sleep","echo","cat","ls","mkdir","mount","umount","grep"] {
            let _ = std::os::unix::fs::symlink("/bin/busybox", root.join(format!("bin/{}", app)));
        }
    } else {
        for b in ["/bin/sh","/usr/bin/sh","/bin/cat","/usr/bin/cat"] {
            if Path::new(b).exists() { let _ = fs::copy(b, root.join(b.trim_start_matches('/'))); }
        }
    }

    // libs
    for bin in [zinit_bin.clone(), zctl_bin.clone(), zonex.clone()] {
        copy_libs_for(&bin, &root);
    }
    // libs for shell
    if root.join("bin/busybox").exists() { copy_libs_for(&root.join("bin/busybox"), &root); }
    if root.join("bin/sh").exists() { copy_libs_for(&root.join("bin/sh"), &root); }

    // device nodes
    let _ = Command::new("mknod").args(["-m","600", root.join("dev/console").to_str().unwrap(), "c","5","1"]).status();
    let _ = Command::new("mknod").args(["-m","666", root.join("dev/null").to_str().unwrap(), "c","1","3"]).status();

    // pack
    let status = Command::new("sh").arg("-c").arg(format!(
        "cd '{}' && find . -print0 | cpio --null -ov --format=newc 2>/dev/null | gzip -9 > '{}'",
        root.display(), initramfs.display()
    )).status().unwrap();
    assert!(status.success(), "cpio failed");

    let mut qemu_args: Vec<String> = Vec::new();
    if Path::new("/dev/kvm").exists() && fs::metadata("/dev/kvm").map(|m| {
        use std::os::unix::fs::PermissionsExt;
        let mode = m.permissions().mode();
        // rough rw check
        mode & 0o006 != 0 || mode & 0o060 != 0 || mode & 0o600 != 0
    }).unwrap_or(false) {
        qemu_args.extend(["-enable-kvm".into(), "-cpu".into(), "host".into()]);
    }
    qemu_args.extend([
        "-display".into(), "none".into(),
        "-serial".into(), format!("file:{}", serial.display()),
        "-no-reboot".into(),
        "-m".into(), "512M".into(),
        "-kernel".into(), kernel.to_string_lossy().to_string(),
        "-initrd".into(), initramfs.to_string_lossy().to_string(),
        "-drive".into(), format!("file={},if=virtio,format=raw", img.display()),
        "-append".into(), "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 rdinit=/init".into(),
    ]);

    let out = Command::new("timeout").arg("30s").arg("qemu-system-x86_64")
        .args(&qemu_args)
        .output().unwrap();
    fs::write(&qlog, &out.stdout).unwrap();
    fs::write(dir.join("qemu.stderr.log"), &out.stderr).unwrap();
    let serial_text = fs::read_to_string(&serial).unwrap_or_default();

    assert!(serial_text.contains("===ZONEX_WRITE_BEGIN==="), "missing write begin. serial:\n{}", tail(&serial_text, 80));
    assert!(serial_text.contains("zonex-ok"), "zonex file content not observed. serial:\n{}", tail(&serial_text, 80));
    assert!(serial_text.contains("===ZINIT_STATUS_BEGIN==="), "missing status. serial:\n{}", tail(&serial_text, 80));
    assert!(serial_text.contains("\"pid\":1"), "not pid1. serial:\n{}", tail(&serial_text, 80));

    // Post-shutdown fsck
    let fsck = Command::new(&zonex).args(["fsck", img.to_str().unwrap(), "--verify-crc"]).output().unwrap();
    assert!(fsck.status.success(), "zonex fsck failed after shutdown: stdout={} stderr={}",
        String::from_utf8_lossy(&fsck.stdout), String::from_utf8_lossy(&fsck.stderr));

    let _ = fs::remove_dir_all(dir);
}

fn find_kernel() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = fs::read_dir("/boot").ok()?
        .flatten().map(|e| e.path())
        .filter(|p| p.file_name().and_then(|s| s.to_str()).map(|n| n.starts_with("vmlinuz")).unwrap_or(false))
        .collect();
    candidates.sort();
    candidates.pop()
}

fn which(name: &str) -> Result<PathBuf, ()> {
    let out = Command::new("sh").arg("-c").arg(format!("command -v {}", name)).output().map_err(|_| ())?;
    if !out.status.success() { return Err(()); }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { Err(()) } else { Ok(PathBuf::from(s)) }
}

fn copy_libs_for(bin: &Path, root: &Path) {
    let out = Command::new("sh").arg("-c").arg(format!("ldd '{}' 2>/dev/null | awk '/=> \\// {{print $3}} /^\\s*\\// {{print $1}}'", bin.display())).output();
    let Ok(out) = out else { return; };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let lib = line.trim();
        if lib.is_empty() { continue; }
        let src = Path::new(lib);
        if !src.exists() { continue; }
        let dst = root.join(lib.trim_start_matches('/'));
        if let Some(parent) = dst.parent() { let _ = fs::create_dir_all(parent); }
        if !dst.exists() { let _ = fs::copy(src, dst); }
    }
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}
