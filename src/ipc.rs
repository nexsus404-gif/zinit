use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub const SOCKET_PATH: &str = "/run/zinit.sock";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    Start { name: String },
    Stop { name: String },
    Restart { name: String },
    Logs { name: String, #[serde(default)] lines: Option<usize> },
    Poweroff,
    Reboot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok<T: Serialize>(data: T) -> Self {
        Self {
            ok: true,
            data: Some(serde_json::to_value(data).unwrap_or(serde_json::Value::Null)),
            error: None,
        }
    }

    pub fn ok_msg(msg: &str) -> Self {
        Self::ok(serde_json::json!({ "message": msg }))
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, data: None, error: Some(msg.into()) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub pid: u32,
    pub uptime_ms: u64,
    pub boot_time_ms: Option<u64>,
    pub services: Vec<ServiceStatus>,
    pub mounts: Vec<MountStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub state: String,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub last_exit_code: Option<i32>,
    pub last_signal: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountStatus {
    pub name: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub stream: String,
    pub line: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsResponse {
    pub name: String,
    pub lines: Vec<LogLine>,
}

pub fn read_request(stream: &mut UnixStream) -> Result<Request, String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| format!("clone stream: {}", e))?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| format!("read request: {}", e))?;
    if line.trim().is_empty() {
        return Err("empty request".to_string());
    }
    serde_json::from_str::<Request>(line.trim()).map_err(|e| format!("invalid json request: {}", e))
}

pub fn write_response(stream: &mut UnixStream, resp: &Response) -> io::Result<()> {
    let mut data = serde_json::to_vec(resp)?;
    data.push(b'\n');
    stream.write_all(&data)?;
    stream.flush()
}

pub fn send_request(socket_path: &Path, req: &Request) -> Result<Response, String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("connect {}: {}", socket_path.display(), e))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    let mut data = serde_json::to_vec(req).map_err(|e| format!("serialize: {}", e))?;
    data.push(b'\n');
    stream.write_all(&data).map_err(|e| format!("write: {}", e))?;
    stream.flush().map_err(|e| format!("flush: {}", e))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| format!("read response: {}", e))?;
    if line.trim().is_empty() {
        return Err("empty response".to_string());
    }
    serde_json::from_str::<Response>(line.trim()).map_err(|e| format!("invalid json response: {}", e))
}

pub fn default_socket_path() -> PathBuf {
    PathBuf::from(SOCKET_PATH)
}
