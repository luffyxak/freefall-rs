//! The v1 WebSocket hub and the local control socket (server/__init__.py).
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;

use crate::config::Config;
use crate::session::{Fault, Session};

pub const MAX_MESSAGE: usize = 8 << 20;

pub struct Hub {
    pub cfg: Config,
    sessions: RefCell<Vec<Rc<Session>>>,
}

impl Hub {
    pub fn new(cfg: Config) -> Rc<Hub> {
        Rc::new(Hub { cfg, sessions: RefCell::default() })
    }

    /// One client connection, start to finish.
    pub async fn websocket(self: Rc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let path = Rc::new(RefCell::new(String::new()));
        let seen = path.clone();
        // websockets' origins=[None]: a browser page (any Origin header) is refused.
        let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            *seen.borrow_mut() = req.uri().path().to_string();
            if req.headers().contains_key("origin") {
                let mut e = ErrorResponse::new(Some("Forbidden".into()));
                *e.status_mut() = StatusCode::FORBIDDEN;
                return Err(e);
            }
            Ok(resp)
        };
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_MESSAGE);
        config.max_frame_size = Some(MAX_MESSAGE);
        let Ok(ws) = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config)).await else {
            return;
        };
        let (mut sink, mut source) = ws.split();
        let close = |reason: &str| {
            Message::Close(Some(CloseFrame { code: CloseCode::Policy, reason: reason.to_string().into() }))
        };
        if *path.borrow() != "/v1/session" {
            let _ = sink.send(close("expected /v1/session")).await;
            return;
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::task::spawn_local(async move {
            while let Some(m) = rx.recv().await {
                let closing = matches!(m, Message::Close(_));
                if sink.send(m).await.is_err() || closing {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let s = Session::new(self.cfg.clone(), Some(tx.clone()));
        let first = tokio::time::timeout(Duration::from_secs(10), source.next()).await;
        let created = match first {
            Ok(Some(Ok(Message::Text(raw)))) => match serde_json::from_str::<Value>(&raw) {
                Ok(v) => match (v.get("data").and_then(Value::as_object), v.get("type")) {
                    (Some(d), Some(t)) if t == "session.create" => s.create(d).is_ok(),
                    _ => false,
                },
                Err(_) => false,
            },
            Ok(None) | Ok(Some(Err(_))) => {
                s.close().await;
                drop(tx);
                let _ = writer.await;
                return;
            }
            _ => false,
        };
        if !created {
            let _ = tx.send(close("invalid session.create or missing consent"));
            s.close().await;
            drop(tx);
            let _ = writer.await;
            return;
        }
        self.sessions.borrow_mut().push(s.clone());
        while let Some(msg) = source.next().await {
            let Ok(msg) = msg else { break };
            if matches!(msg, Message::Close(_)) {
                break;
            }
            if matches!(msg, Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) {
                continue;
            }
            match s.receive(msg).await {
                Ok(()) => {}
                Err(Fault::DryRunOnly) => {
                    s.emit("error", json!({"code": "dry_run_only", "message": Fault::DryRunOnly.message()}))
                }
                Err(Fault::MissingKey(m)) => s.emit("error", json!({"code": "missing_key", "message": m})),
                Err(Fault::Bad(_)) => {
                    s.emit("error", json!({"code": "bad_event", "message": "Invalid event or busy session"}))
                }
            }
            // Let tasks this event woke (a command reply, a confirm) run
            // before the next message is read, as asyncio does: a frame sent
            // right after a reply must count as after the dispatch.
            tokio::task::yield_now().await;
        }
        self.sessions.borrow_mut().retain(|x| !Rc::ptr_eq(x, &s));
        s.close().await;
        drop(tx);
        drop(s);
        writer.abort();
    }

    /// One control request: a JSON line in, a JSON line out.
    pub async fn control<S>(self: Rc<Self>, stream: S)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let (r, mut w) = tokio::io::split(stream);
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        let result = async {
            match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await {
                Ok(Ok(_)) => {}
                _ => return json!({"error": "control request failed"}),
            }
            let req: Map<String, Value> = match serde_json::from_str::<Value>(&line) {
                Ok(Value::Object(m)) => m,
                Ok(_) => return json!({"error": "control request failed"}),
                Err(e) => return json!({"error": e.to_string()}),
            };
            let one = {
                let sessions = self.sessions.borrow();
                match sessions.len() {
                    0 => return json!({"offline": true}),
                    1 => sessions[0].clone(),
                    _ => return json!({"error": "connect only one app for MCP control"}),
                }
            };
            match one.call(&req).await {
                Ok(v) => json!({"value": v}),
                Err(e) => json!({"error": e.message()}),
            }
        }
        .await;
        let mut out = result.to_string();
        out.push('\n');
        let _ = w.write_all(out.as_bytes()).await;
        let _ = w.shutdown().await;
    }
}

/// ~/.freefall/control-<port>.sock, with the directory kept private.
pub fn socket_path(port: u16) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("HOME is not set")?;
    let dir = home.join(".freefall");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
        let meta = std::fs::metadata(&dir).map_err(|e| e.to_string())?;
        let uid = unsafe_getuid();
        let mut mode = meta.mode();
        if meta.uid() == uid && mode & 0o077 != 0 && mode & 0o022 == 0 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
            mode = std::fs::metadata(&dir).map_err(|e| e.to_string())?.mode();
        }
        if meta.uid() != uid || mode & 0o077 != 0 {
            return Err("~/.freefall must be private (0700)".into());
        }
        Ok(dir.join(format!("control-{port}.sock")))
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(&dir);
        Ok(dir.join(format!("control-{port}.json")))
    }
}

#[cfg(unix)]
fn unsafe_getuid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Accept WebSocket clients forever.
pub async fn accept_ws(hub: Rc<Hub>, listener: TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        tokio::task::spawn_local(hub.clone().websocket(stream));
    }
}

#[cfg(unix)]
pub async fn accept_control(hub: Rc<Hub>, listener: tokio::net::UnixListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        tokio::task::spawn_local(hub.clone().control(stream));
    }
}

/// `freefall serve`: the hub plus its control socket until killed.
pub async fn serve(listener: TcpListener, port: u16, cfg: Config) -> Result<(), String> {
    let hub = Hub::new(cfg);
    #[cfg(unix)]
    {
        let path = socket_path(port)?;
        let _ = std::fs::remove_file(&path);
        let control = tokio::net::UnixListener::bind(&path).map_err(|e| e.to_string())?;
        tokio::task::spawn_local(accept_control(hub.clone(), control));
        let guard = RemoveOnDrop(path);
        accept_ws(hub, listener).await;
        drop(guard);
    }
    #[cfg(not(unix))]
    {
        let _ = port;
        accept_ws(hub, listener).await;
    }
    Ok(())
}

struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Send one request over the control socket (the MCP bridge).
#[cfg(unix)]
pub async fn control_call(port: u16, req: &Value) -> Result<Value, String> {
    let path = socket_path(port)?;
    let Ok(stream) = tokio::net::UnixStream::connect(&path).await else {
        return Ok(json!({"offline": true}));
    };
    let (r, mut w) = stream.into_split();
    let mut line = req.to_string();
    line.push('\n');
    w.write_all(line.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(r);
    let mut out = String::new();
    reader.read_line(&mut out).await.map_err(|e| e.to_string())?;
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

#[cfg(not(unix))]
pub async fn control_call(_port: u16, _req: &Value) -> Result<Value, String> {
    Ok(json!({"offline": true}))
}
