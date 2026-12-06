use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use zinit::config::{RestartPolicy, ServiceConfig};
use zinit::graph::DependencyGraph;
use zinit::ipc::{self, Request};
use zinit::supervisor::{ShutdownAction, Supervisor};
use std::collections::BTreeMap;

fn tmpdir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("zinit-test-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn svc(name: &str, cmd: Vec<&str>, restart: RestartPolicy) -> ServiceConfig {
    ServiceConfig {
        name: name.to_string(),
        command: cmd.into_iter().map(|s| s.to_string()).collect(),
        restart,
        after: vec![],
        env: BTreeMap::new(),
        cwd: None,
        stop_timeout_ms: 1000,
        stable_ms: 200,
    }
}

fn wait_for_socket(path: &PathBuf, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("socket not ready: {}", path.display());
}

fn send(path: &PathBuf, req: &Request) -> ipc::Response {
    ipc::send_request(path, req).unwrap()
}

#[test]
fn supervisor_runs_services_captures_logs_and_handles_ipc() {
    let dir = tmpdir("supervisor");
    let sock = dir.join("zinit.sock");

    let mut graph = DependencyGraph::new();
    let s1 = svc("echoer", vec!["/bin/sh", "-c", "echo hello-from-zinit; sleep 1"], RestartPolicy::No);
    let s2 = svc("sleeper", vec!["/bin/sleep", "10"], RestartPolicy::No);
    graph.add_service(&s1).unwrap();
    graph.add_service(&s2).unwrap();
    graph.validate().unwrap();

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let mut sup = Supervisor::new(graph, vec![s1, s2], BTreeMap::new(), &sock, true).unwrap();
        let res = sup.run().unwrap();
        match res {
            ShutdownAction::Poweroff | ShutdownAction::Reboot => unsafe { libc::_exit(0) },
        }
    }

    wait_for_socket(&sock, Duration::from_secs(2));

    let resp = send(&sock, &Request::Status);
    assert!(resp.ok, "status failed: {:?}", resp.error);
    let snapshot: ipc::StatusSnapshot = serde_json::from_value(resp.data.clone().unwrap()).unwrap();
    assert!(snapshot.services.iter().any(|s| s.name == "echoer"));
    assert!(snapshot.services.iter().any(|s| s.name == "sleeper"));
    let sleeper = snapshot.services.iter().find(|s| s.name == "sleeper").unwrap();
    assert_eq!(sleeper.state, "running");
    assert!(sleeper.pid.is_some());

    thread::sleep(Duration::from_millis(200));
    let resp = send(&sock, &Request::Logs { name: "echoer".to_string(), lines: Some(50) });
    assert!(resp.ok, "logs failed: {:?}", resp.error);
    let logs: ipc::LogsResponse = serde_json::from_value(resp.data.unwrap()).unwrap();
    let joined = logs.lines.iter().map(|l| l.line.as_str()).collect::<Vec<_>>().join("\n");
    assert!(joined.contains("hello-from-zinit"), "logs missing output: {}", joined);

    let resp = send(&sock, &Request::Stop { name: "sleeper".to_string() });
    assert!(resp.ok, "stop failed: {:?}", resp.error);
    thread::sleep(Duration::from_millis(300));
    let resp = send(&sock, &Request::Status);
    let snapshot: ipc::StatusSnapshot = serde_json::from_value(resp.data.unwrap()).unwrap();
    let sleeper = snapshot.services.iter().find(|s| s.name == "sleeper").unwrap();
    assert!(sleeper.state == "stopped" || sleeper.state == "exited" || sleeper.state == "failed" || sleeper.pid.is_none());

    let _ = send(&sock, &Request::Poweroff);

    let mut status: libc::c_int = 0;
    let rc = unsafe { libc::waitpid(pid, &mut status as *mut _, 0) };
    assert_eq!(rc, pid);
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn supervisor_restarts_crashing_service_with_backoff() {
    let dir = tmpdir("restart");
    let sock = dir.join("zinit.sock");

    let mut graph = DependencyGraph::new();
    let s = ServiceConfig {
        name: "crasher".to_string(),
        command: vec!["/bin/sh".to_string(), "-c".to_string(), "exit 1".to_string()],
        restart: RestartPolicy::Always,
        after: vec![],
        env: BTreeMap::new(),
        cwd: None,
        stop_timeout_ms: 500,
        stable_ms: 60_000,
    };
    graph.add_service(&s).unwrap();
    graph.validate().unwrap();

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        let mut sup = Supervisor::new(graph, vec![s], BTreeMap::new(), &sock, true).unwrap();
        let _ = sup.run().unwrap();
        unsafe { libc::_exit(0) };
    }

    wait_for_socket(&sock, Duration::from_secs(2));
    thread::sleep(Duration::from_millis(900));
    let resp = send(&sock, &Request::Status);
    assert!(resp.ok);
    let snapshot: ipc::StatusSnapshot = serde_json::from_value(resp.data.unwrap()).unwrap();
    let crasher = snapshot.services.iter().find(|s| s.name == "crasher").unwrap();
    assert!(crasher.restarts >= 2, "expected >=2 restarts, got {} (state={})", crasher.restarts, crasher.state);

    let _ = send(&sock, &Request::Poweroff);
    let mut status: libc::c_int = 0;
    unsafe { libc::waitpid(pid, &mut status as *mut _, 0) };
    let _ = fs::remove_dir_all(&dir);
}
