use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::config::{AuthConfig, DaemonConfig};
use crate::envelope::Envelope;
use crate::error::{codes, ErrorBody};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope { Read, Execute, Admin }

/// Minimal blocking HTTP/JSON client for the local control plane.
#[derive(Debug, Clone)]
pub struct AgentClient {
    pub host: String,
    pub port: u16,
    pub auth: AuthConfig,
    pub timeout: Duration,
}

pub fn default_home() -> std::path::PathBuf {
    if let Ok(h) = std::env::var("MAA_HOME") {
        if !h.trim().is_empty() { return std::path::PathBuf::from(h); }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() { return std::path::PathBuf::from(local).join("maa-agent"); }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return std::path::PathBuf::from(profile).join(".maa-agent");
    }
    std::path::PathBuf::from(".maa-agent")
}

impl AgentClient {
    pub fn from_home(home: &Path) -> Result<Self, ErrorBody> {
        let cfg_path = home.join("config").join("agentd.json");
        let auth_path = home.join("config").join("auth.json");
        let cfg: DaemonConfig = std::fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .ok_or_else(|| {
                ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("未找到守护进程配置 {}", cfg_path.display()))
                    .hint("先运行 maa-agent setup 完成部署")
            })?;
        let auth: AuthConfig = std::fs::read_to_string(&auth_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .ok_or_else(|| {
                ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("未找到本机令牌文件 {}", auth_path.display()))
                    .hint("先运行 maa-agent setup 完成部署")
            })?;
        Ok(Self {
            host: cfg.host.clone(),
            port: cfg.port,
            auth,
            timeout: Duration::from_secs(30),
        })
    }

    pub fn base(&self) -> String { format!("http://{}:{}", self.host, self.port) }

    fn token(&self, scope: Scope) -> &str {
        match scope {
            Scope::Read => &self.auth.read,
            Scope::Execute => &self.auth.execute,
            Scope::Admin => &self.auth.admin,
        }
    }

    pub fn get(&self, path: &str, scope: Scope) -> Result<Envelope, ErrorBody> {
        self.request("GET", path, scope, None)
    }

    pub fn post(&self, path: &str, scope: Scope, body: Option<&Value>) -> Result<Envelope, ErrorBody> {
        self.request("POST", path, scope, body)
    }

    pub fn request(&self, method: &str, path: &str, scope: Scope, body: Option<&Value>) -> Result<Envelope, ErrorBody> {
        let addr: SocketAddr = format!("{}:{}", self.host, self.port)
            .parse()
            .or_else(|_| {
                use std::net::ToSocketAddrs;
                format!("{}:{}", self.host, self.port)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut it| it.next())
                    .ok_or(())
            })
            .map_err(|_| unavailable(&self.host, self.port))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|_| unavailable(&self.host, self.port))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));
        let payload = match body {
            Some(v) => serde_json::to_vec(v).unwrap_or_default(),
            None => Vec::new(),
        };
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            self.host, self.port, self.token(scope), payload.len()
        ).into_bytes();
        req.extend_from_slice(&payload);
        stream.write_all(&req).map_err(|e| unavailable_detail(&self.host, self.port, &e.to_string()))?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                    return Err(ErrorBody::new(codes::DAEMON_UNAVAILABLE, "守护进程响应超时").retryable(true).hint("稍后重试；任务仍在守护进程中运行"));
                }
                Err(e) => return Err(unavailable_detail(&self.host, self.port, &e.to_string())),
            }
        }
        let text = String::from_utf8_lossy(&raw);
        let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| ErrorBody::new(codes::DAEMON_UNAVAILABLE, "守护进程返回了无法解析的响应"))?;
        let status: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).unwrap_or(0);
        match serde_json::from_str::<Envelope>(body) {
            Ok(env) => Ok(env),
            Err(_) => Err(ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("守护进程返回 HTTP {status} 且响应不是 JSON")).details(serde_json::json!({"status": status, "body": body.chars().take(300).collect::<String>()}))),
        }
    }

    pub fn health(&self) -> bool {
        let addr: SocketAddr = match format!("{}:{}", self.host, self.port).parse() {
            Ok(a) => a,
            Err(_) => return false,
        };
        TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
    }

    /// Fetch raw bytes (artifacts). Returns (content_type, bytes).
    pub fn get_raw(&self, path: &str, scope: Scope) -> Result<(String, Vec<u8>), ErrorBody> {
        use std::io::{Read as _, Write as _};
        let addr: SocketAddr = format!("{}:{}", self.host, self.port).parse().map_err(|_| unavailable(&self.host, self.port))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|_| unavailable(&self.host, self.port))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let req = format!("GET {path} HTTP/1.1\r\nHost: {}:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", self.host, self.port, self.token(scope));
        stream.write_all(req.as_bytes()).map_err(|e| unavailable_detail(&self.host, self.port, &e.to_string()))?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| unavailable_detail(&self.host, self.port, &e.to_string()))?;
        let pos = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| ErrorBody::new(codes::DAEMON_UNAVAILABLE, "artifact 响应无法解析"))?;
        let head = String::from_utf8_lossy(&raw[..pos]).to_string();
        let status: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).unwrap_or(0);
        let body = raw[pos + 4..].to_vec();
        if status != 200 {
            let eb = serde_json::from_slice::<Envelope>(&body).ok().and_then(|e| e.error).unwrap_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("artifact 请求返回 HTTP {status}")));
            return Err(eb);
        }
        let ct = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-type:").map(|v| v.trim().to_string())).unwrap_or_default();
        Ok((ct, body))
    }
}

fn unavailable(host: &str, port: u16) -> ErrorBody {
    ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("无法连接控制面 {host}:{port}"))
        .retryable(true)
        .hint("运行 `maa-agent setup` 或手动启动 maa-agentd")
        .next("maa-agent status")
}

fn unavailable_detail(host: &str, port: u16, detail: &str) -> ErrorBody {
    unavailable(host, port).details(serde_json::json!({"io": detail}))
}
