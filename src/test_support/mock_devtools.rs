//! In-process mocks for the Chrome DevTools Protocol HTTP and WebSocket
//! surfaces.
//!
//! These mocks are used by `cdp-browser-lite`'s own integration tests and
//! are re-exported through `cdp_browser_lite::test_support` (gated by the
//! `test-support` cargo feature) so downstream crates can drive the library
//! without spawning a real browser.
//!
//! Two pieces are provided:
//!
//! - [`MockChrome`]: a minimal HTTP peer that responds to the
//!   `/json/version` probe and to `Browser.getVersion` over the page
//!   WebSocket. Configurable via [`MockBehavior`].
//! - [`MockDevTools`]: a richer mock that exposes `/json/version`,
//!   `/json/list`, `/json/new`, and a full WebSocket CDP endpoint that
//!   dispatches `Browser.*` and `Target.*` commands. Configurable via
//!   [`MockWsBehavior`].
//!
//! Both mocks bind ephemeral ports, drop the port on `Drop`, and report
//! connection accounting so tests can assert reconnect behaviour.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockBehavior {
    KeepAlive,
    CloseAfterResponse,
    KeepAliveThenCloseAfter(Duration),
    SilentPeer,
    NotChrome,
    /// Mimics Chrome >= 151: silently closes the connection when the request
    /// line uses HTTP/1.0, and replies normally for HTTP/1.1.
    IgnoresHttp10,
}

pub struct MockChrome {
    pub port: u16,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl MockChrome {
    pub async fn start(behavior: MockBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        if let Ok((mut stream, _)) = accept_res {
                            tokio::spawn(async move {
                                match behavior {
                                    MockBehavior::KeepAlive => {
                                        let mut buf = [0u8; 1024];
                                        let _ = stream.read(&mut buf).await;
                                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"Browser\":\"Chrome\"}";
                                        let _ = stream.write_all(resp).await;
                                        tokio::time::sleep(Duration::from_secs(10)).await;
                                    }
                                    MockBehavior::CloseAfterResponse => {
                                        let mut buf = [0u8; 1024];
                                        let _ = stream.read(&mut buf).await;
                                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"Browser\":\"Chrome\"}";
                                        let _ = stream.write_all(resp).await;
                                    }
                                    MockBehavior::KeepAliveThenCloseAfter(dur) => {
                                        let mut buf = [0u8; 1024];
                                        let _ = stream.read(&mut buf).await;
                                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"Browser\":\"Chrome\"}";
                                        let _ = stream.write_all(resp).await;
                                        tokio::time::sleep(dur).await;
                                    }
                                    MockBehavior::SilentPeer => {
                                        tokio::time::sleep(Duration::from_secs(10)).await;
                                    }
                                    MockBehavior::NotChrome => {
                                        let mut buf = [0u8; 1024];
                                        let _ = stream.read(&mut buf).await;
                                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n{\"Server\":\"Nginx\"}";
                                        let _ = stream.write_all(resp).await;
                                    }
                                    MockBehavior::IgnoresHttp10 => {
                                        let mut buf = [0u8; 1024];
                                        let n = stream.read(&mut buf).await.unwrap_or(0);
                                        let request = String::from_utf8_lossy(&buf[..n]);
                                        // Drop the connection with no response when the client
                                        // uses HTTP/1.0, replicating Chrome >= 151 behaviour.
                                        if request.contains("HTTP/1.0") {
                                            return;
                                        }
                                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"Browser\":\"Chrome\"}";
                                        let _ = stream.write_all(resp).await;
                                    }
                                }
                            });
                        }
                    }
                }
            }
        });

        Self {
            port,
            shutdown_tx: Some(shutdown_tx),
        }
    }
}

impl Drop for MockChrome {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockWsBehavior {
    StayOpen,
    CloseAfterOneCommand,
}

type ResponderFn = Arc<dyn Fn(&Value) -> Value + Send + Sync>;
type OutboundSender = mpsc::UnboundedSender<Message>;
type ConnectionMap = Arc<Mutex<HashMap<u64, OutboundSender>>>;
type RespondersMap = Arc<Mutex<HashMap<String, ResponderFn>>>;
type CommandsList = Arc<Mutex<Vec<RecordedCommand>>>;

pub struct MockDevTools {
    pub http_port: u16,
    pub ws_port: u16,
    connection_count: Arc<AtomicU64>,
    drop_new_tx: Option<broadcast::Sender<()>>,
    shutdown_tx: Option<watch::Sender<bool>>,
    commands: CommandsList,
    command_tx: broadcast::Sender<RecordedCommand>,
    active_connections: ConnectionMap,
    responders: RespondersMap,
}

/// A command received by [`MockDevTools`] on a WebSocket connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCommand {
    /// The CDP method name, e.g. `"Page.enable"` or `"Target.createTarget"`.
    pub method: String,
    /// Parameters passed to the method, or [`Value::Null`] if none were supplied.
    pub params: Value,
    /// Flat-session identifier attached to the command, if session-scoped.
    pub session_id: Option<String>,
    /// Unique identifier of the WebSocket connection that received the command.
    pub connection: u64,
}

#[derive(Debug, Clone)]
struct MockTarget {
    target_id: String,
    ty: String,
    title: String,
    url: String,
}

struct TargetRegistry {
    targets: Vec<MockTarget>,
    sessions: HashMap<String, String>,
    next_target: u64,
    next_session: u64,
}

impl TargetRegistry {
    fn seeded() -> Self {
        Self {
            targets: vec![
                MockTarget {
                    target_id: "T-page-1".to_string(),
                    ty: "page".to_string(),
                    title: "about:blank".to_string(),
                    url: "about:blank".to_string(),
                },
                MockTarget {
                    target_id: "T-devtools".to_string(),
                    ty: "page".to_string(),
                    title: "DevTools".to_string(),
                    url: "devtools://devtools/bundled/devtools_app.html".to_string(),
                },
                MockTarget {
                    target_id: "T-worker".to_string(),
                    ty: "service_worker".to_string(),
                    title: "sw.js".to_string(),
                    url: "https://example.test/sw.js".to_string(),
                },
            ],
            sessions: HashMap::new(),
            next_target: 2,
            next_session: 1,
        }
    }

    /// Seeds for a mock bound to a fixed port: adds a `T-new` marker target so
    /// the generation can be distinguished from an earlier one in tests.
    fn seeded_for_port(http_port: Option<u16>) -> Self {
        let mut registry = Self::seeded();
        if http_port.is_some() {
            registry.targets.push(MockTarget {
                target_id: "T-new".to_string(),
                ty: "page".to_string(),
                title: "about:blank".to_string(),
                url: "about:blank".to_string(),
            });
        }
        registry
    }
}

fn target_infos_json(registry: &TargetRegistry) -> Value {
    let infos: Vec<Value> = registry
        .targets
        .iter()
        .map(|target| {
            json!({
                "targetId": target.target_id,
                "type": target.ty,
                "title": target.title,
                "url": target.url,
                "attached": registry.sessions.values().any(|id| id == &target.target_id),
            })
        })
        .collect();
    Value::Array(infos)
}

fn dispatch_command(registry: &mut TargetRegistry, method: &str, params: &Value) -> Value {
    match method {
        "Browser.getVersion" => json!({
            "product": "MockChrome/1.0",
            "userAgent": "MockChrome/1.0",
            "protocolVersion": "1.3"
        }),
        "Target.getTargets" => json!({ "targetInfos": target_infos_json(registry) }),
        "Target.createTarget" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("about:blank");
            let target_id = format!("T-{}", registry.next_target);
            registry.next_target += 1;
            registry.targets.push(MockTarget {
                target_id: target_id.clone(),
                ty: "page".to_string(),
                title: url.to_string(),
                url: url.to_string(),
            });
            json!({ "targetId": target_id })
        }
        "Target.attachToTarget" => {
            let target_id = params
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let session_id = format!("S-{}", registry.next_session);
            registry.next_session += 1;
            registry
                .sessions
                .insert(session_id.clone(), target_id.to_string());
            json!({ "sessionId": session_id })
        }
        "Target.closeTarget" => {
            let target_id = params
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            registry.targets.retain(|t| t.target_id != target_id);
            registry.sessions.retain(|_, tid| tid != target_id);
            json!({ "success": true })
        }
        "Target.detachFromTarget" => {
            if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
                registry.sessions.remove(session_id);
            }
            json!({})
        }
        "Target.activateTarget" | "Target.setDiscoverTargets" => json!({}),
        "Runtime.evaluate" => {
            if let Some(expr) = params.get("expression").and_then(Value::as_str) {
                if expr == "document.documentElement.outerHTML" {
                    json!({
                        "result": {
                            "type": "string",
                            "value": "<html><body><h1>Hello World</h1><div id='test'>This is a test</div><input id='test-input' value='' /></body></html>"
                        }
                    })
                } else if expr.contains("getBoundingClientRect") {
                    json!({
                        "result": {
                            "type": "object",
                            "value": {
                                "x": 100.5,
                                "y": 200.5
                            }
                        }
                    })
                } else if expr.contains("focus()") {
                    json!({
                        "result": {
                            "type": "boolean",
                            "value": true
                        }
                    })
                } else {
                    json!({})
                }
            } else {
                json!({})
            }
        }
        "Page.captureScreenshot" => json!({
            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII="
        }),
        "Page.getLayoutMetrics" => json!({
            "contentSize": {
                "x": 0,
                "y": 0,
                "width": 1920,
                "height": 1080
            }
        }),
        _ => json!({}),
    }
}

fn build_event_message(method: &str, params: Value, session_id: Option<&str>) -> Message {
    let mut event = json!({
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        event["sessionId"] = json!(sid);
    }
    Message::Text(event.to_string().into())
}

impl MockDevTools {
    pub async fn start(ws_behavior: MockWsBehavior) -> Self {
        Self::start_inner(ws_behavior, None).await
    }

    /// Starts the mock bound to a fixed HTTP port, for tests that need two
    /// consecutive mock "processes" on the same port. Seeds an extra target
    /// `T-new` so the second generation is distinguishable.
    pub async fn start_on(port: u16) -> Self {
        Self::start_inner(MockWsBehavior::StayOpen, Some(port)).await
    }

    async fn start_inner(ws_behavior: MockWsBehavior, http_port: Option<u16>) -> Self {
        let connection_count = Arc::new(AtomicU64::new(0));
        let next_connection_id = Arc::new(AtomicU64::new(1));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let (command_tx, _) = broadcast::channel::<RecordedCommand>(256);
        let active_connections = Arc::new(Mutex::new(HashMap::new()));
        let responders: Arc<Mutex<HashMap<String, ResponderFn>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (drop_new_tx, _) = broadcast::channel::<()>(16);

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();

        let registry = Arc::new(Mutex::new(TargetRegistry::seeded_for_port(http_port)));

        let http_listener = bind_http_listener(http_port).await;
        let http_port = http_listener.local_addr().unwrap().port();

        let ws_port_for_json = ws_port;

        let http_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut rx = http_shutdown;
            loop {
                if *rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                    accept_res = http_listener.accept() => {
                        if let Ok((stream, _)) = accept_res {
                            tokio::spawn(handle_http(stream, ws_port_for_json));
                        }
                    }
                }
            }
        });

        let ws_shutdown = shutdown_rx.clone();
        let cnt = Arc::clone(&connection_count);
        let drop_new = drop_new_tx.clone();
        let ws_next_conn = Arc::clone(&next_connection_id);
        let ws_registry = Arc::clone(&registry);
        let ws_commands = Arc::clone(&commands);
        let ws_command_tx = command_tx.clone();
        let ws_active_connections = Arc::clone(&active_connections);
        let ws_responders = Arc::clone(&responders);
        tokio::spawn(async move {
            let mut rx = ws_shutdown;
            loop {
                if *rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                    accept_res = ws_listener.accept() => {
                        if let Ok((stream, _)) = accept_res {
                            let cnt = Arc::clone(&cnt);
                            let conn_id = ws_next_conn.fetch_add(1, Ordering::SeqCst);
                            let registry = Arc::clone(&ws_registry);
                            let commands = Arc::clone(&ws_commands);
                            let command_tx = ws_command_tx.clone();
                            let active_connections = Arc::clone(&ws_active_connections);
                            let responders = Arc::clone(&ws_responders);
                            let drop_new = drop_new.subscribe();
                            let beh = ws_behavior;
                            tokio::spawn(async move {
                                cnt.fetch_add(1, Ordering::SeqCst);
                                let session = WsSession {
                                    conn_id,
                                    registry,
                                    active_connections,
                                    commands,
                                    command_tx,
                                    responders,
                                    behavior: beh,
                                };
                                handle_ws(stream, session, drop_new).await;
                                cnt.fetch_sub(1, Ordering::SeqCst);
                            });
                        }
                    }
                }
            }
        });

        Self {
            http_port,
            ws_port,
            connection_count,
            drop_new_tx: Some(drop_new_tx),
            shutdown_tx: Some(shutdown_tx),
            commands,
            command_tx,
            active_connections,
            responders,
        }
    }

    pub fn connection_count(&self) -> u64 {
        self.connection_count.load(Ordering::SeqCst)
    }

    pub fn drop_new_connections(&mut self) {
        if let Some(ref tx) = self.drop_new_tx {
            let _ = tx.send(());
        }
    }

    /// Returns all commands received so far in arrival order.
    pub fn commands(&self) -> Vec<RecordedCommand> {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns all commands matching `method` received so far in arrival order.
    pub fn commands_named(&self, method: &str) -> Vec<RecordedCommand> {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|c| c.method == method)
            .cloned()
            .collect()
    }

    /// Clears the recorded command history.
    pub fn clear_commands(&self) {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Waits asynchronously until a command with `method` arrives on any WebSocket
    /// connection, or returns `None` if `timeout` elapses.
    pub async fn wait_for_command(
        &self,
        method: &str,
        timeout: Duration,
    ) -> Option<RecordedCommand> {
        let mut rx = self.command_tx.subscribe();
        tokio::time::timeout(timeout, async {
            loop {
                match rx.recv().await {
                    Ok(cmd) if cmd.method == method => return Some(cmd),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    fn send_to_connection(&self, connection: Option<u64>, msg: Message) -> bool {
        let conns = self
            .active_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(conn_id) = connection {
            if let Some(sender) = conns.get(&conn_id) {
                sender.send(msg).is_ok()
            } else {
                false
            }
        } else {
            for sender in conns.values() {
                let _ = sender.send(msg.clone());
            }
            true
        }
    }

    /// Emits a CDP event to every open WebSocket connection.
    pub fn emit(&self, method: &str, params: Value, session_id: Option<&str>) {
        let msg = build_event_message(method, params, session_id);
        self.send_to_connection(None, msg);
    }

    /// Emits a CDP event to a specific WebSocket connection by its connection ID.
    ///
    /// Returns `true` if the connection was active and the event was queued, `false` otherwise.
    pub fn emit_on(&self, connection: u64, method: &str, params: Value) -> bool {
        let msg = build_event_message(method, params, None);
        self.send_to_connection(Some(connection), msg)
    }

    /// Overrides the reply of a specific CDP method.
    ///
    /// The handler receives a reference to the incoming params `Value` and returns
    /// a `Value`. If the returned `Value` already contains a `"result"` or `"error"` field,
    /// it is sent as-is with `"id"` and `"sessionId"` populated. Otherwise, the returned value
    /// is wrapped as the `"result"` field.
    pub fn respond_with<F>(&self, method: impl Into<String>, handler: F)
    where
        F: Fn(&Value) -> Value + Send + Sync + 'static,
    {
        self.responders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(method.into(), Arc::new(handler));
    }

    /// Clears any registered method reply overrides.
    pub fn clear_responders(&self) {
        self.responders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

async fn bind_http_listener(http_port: Option<u16>) -> TcpListener {
    match http_port {
        None => TcpListener::bind("127.0.0.1:0").await.unwrap(),
        Some(port) => {
            // The previous owner of the port may have just dropped its
            // listener; give the OS a moment to release it before giving up.
            for _ in 0..100 {
                if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
                    return listener;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("could not bind fixed HTTP port {port} for the mock");
        }
    }
}

impl Drop for MockDevTools {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

async fn handle_http(mut stream: TcpStream, ws_port: u16) {
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf).await {
        Ok(0) => return,
        Ok(n) => n,
        Err(_) => return,
    };

    let request = String::from_utf8_lossy(&buf[..n]);

    let (status, body) = if request.contains("/json/version") {
        (
            "HTTP/1.1 200 OK",
            json!({
                "Browser": "Chrome/Mock",
                "Protocol-Version": "1.3",
                "User-Agent": "MockChrome/1.0",
                "V8-Version": "12.0.0",
                "WebKit-Version": "537.36",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/browser/mock", ws_port)
            })
            .to_string(),
        )
    } else if request.contains("/json/list") {
        (
            "HTTP/1.1 200 OK",
            json!([{
                "title": "about:blank",
                "type": "page",
                "url": "about:blank",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/mock-1", ws_port)
            }])
            .to_string(),
        )
    } else if request.contains("/json/new") {
        (
            "HTTP/1.1 200 OK",
            json!({
                "title": "about:blank",
                "type": "page",
                "url": "about:blank",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/mock-1", ws_port)
            })
            .to_string(),
        )
    } else {
        ("HTTP/1.1 404 Not Found", "{}".to_string())
    };

    let resp = format!(
        "{}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

struct WsSession {
    conn_id: u64,
    registry: Arc<Mutex<TargetRegistry>>,
    active_connections: ConnectionMap,
    commands: CommandsList,
    command_tx: broadcast::Sender<RecordedCommand>,
    responders: RespondersMap,
    behavior: MockWsBehavior,
}

struct ConnectionGuard {
    conn_id: u64,
    connections: ConnectionMap,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut conns = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conns.remove(&self.conn_id);
    }
}

fn generate_response(session: &WsSession, method: &str, params: &Value, id: Option<u64>) -> Value {
    let responder = {
        let resp = session
            .responders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        resp.get(method).cloned()
    };
    if let Some(responder) = responder {
        let ret = responder(params);
        if ret.get("result").is_some() || ret.get("error").is_some() {
            let mut val = ret;
            if let Some(id) = id {
                val["id"] = json!(id);
            }
            val
        } else {
            json!({
                "id": id,
                "result": ret,
            })
        }
    } else {
        let mut registry = session
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        json!({
            "id": id,
            "result": dispatch_command(&mut registry, method, params),
        })
    }
}

fn process_incoming_text(session: &WsSession, text: &str) -> Option<Value> {
    let request: Value = serde_json::from_str(text).ok()?;
    let id = request.get("id").and_then(Value::as_u64);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let session_id = request
        .get("sessionId")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let recorded = RecordedCommand {
        method: method.to_string(),
        params: params.clone(),
        session_id: session_id.clone(),
        connection: session.conn_id,
    };
    {
        let mut cmds = session
            .commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cmds.push(recorded.clone());
    }
    let _ = session.command_tx.send(recorded);

    let mut response = generate_response(session, method, &params, id);
    if let Some(sid) = session_id
        && response.get("sessionId").is_none()
    {
        response["sessionId"] = json!(sid);
    }
    Some(response)
}

async fn handle_ws(stream: TcpStream, session: WsSession, mut drop_new: broadcast::Receiver<()>) {
    let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };

    let (mut ws_sink, mut ws_stream) = ws_stream.split();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<Message>();
    {
        let mut conns = session
            .active_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conns.insert(session.conn_id, outbound_tx);
    }
    let _guard = ConnectionGuard {
        conn_id: session.conn_id,
        connections: Arc::clone(&session.active_connections),
    };

    loop {
        tokio::select! {
            biased;
            _ = drop_new.recv() => {
                let _ = ws_sink.close().await;
                break;
            }
            Some(msg) = outbound_rx.recv() => {
                if ws_sink.send(msg).await.is_err() {
                    break;
                }
            }
            msg = ws_stream.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let Some(response) = process_incoming_text(&session, &text) else {
                            continue;
                        };

                        let _ = ws_sink
                            .send(Message::Text(response.to_string().into()))
                            .await;

                        if session.behavior == MockWsBehavior::CloseAfterOneCommand {
                            let _ = ws_sink.close().await;
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }
}
