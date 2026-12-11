//! In-call UI: Element Call running as a Matrix widget.
//!
//! The widget API is driven by matrix-sdk's `WidgetDriver` (the same code
//! Element X uses). Element Call itself is shown in a Chromium app window:
//! a tiny local page embeds it in an iframe and relays the widget
//! postMessage traffic to this process over a WebSocket.

use std::{process::Stdio, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{
        Path, State as AxState, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use matrix_sdk::{
    Room,
    ruma::OwnedRoomId,
    widget::{
        Capabilities, CapabilitiesProvider, ClientProperties, EncryptionSystem, Intent,
        VirtualElementCallWidgetConfig, VirtualElementCallWidgetProperties, WidgetDriver,
        WidgetDriverHandle, WidgetSettings,
    },
};
use rand::distributions::{Alphanumeric, DistString};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc},
};

use crate::config::{Config, data_dir};

const BRIDGE_HTML: &str = include_str!("bridge.html");
const BRIDGE_PORT: u16 = 47391;

pub enum CallCtl {
    Hangup,
    SetMute(bool),
}

pub enum CallEvent {
    Ended(OwnedRoomId),
    Muted(bool),
}

pub struct CallHandle {
    pub room_id: OwnedRoomId,
    ctl: mpsc::UnboundedSender<CallCtl>,
}

impl CallHandle {
    pub fn hangup(&self) {
        let _ = self.ctl.send(CallCtl::Hangup);
    }
    pub fn set_mute(&self, muted: bool) {
        let _ = self.ctl.send(CallCtl::SetMute(muted));
    }
}

/// Element Call is our own trusted widget: grant what it asks for.
struct GrantAll;

impl CapabilitiesProvider for GrantAll {
    async fn acquire_capabilities(&self, requested: Capabilities) -> Capabilities {
        requested
    }
}

struct Bridge {
    token: String,
    page: String,
    handle: Arc<WidgetDriverHandle>,
    widget_id: String,
    ctl_rx: Mutex<Option<mpsc::UnboundedReceiver<CallCtl>>>,
    events: mpsc::UnboundedSender<CallEvent>,
    room_id: OwnedRoomId,
    /// Fired when the page's WebSocket session ends.
    done: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

pub async fn start(
    room: Room,
    cfg: &Config,
    events: mpsc::UnboundedSender<CallEvent>,
) -> Result<CallHandle> {
    let is_dm = room.is_direct().await.unwrap_or(false);
    let ongoing = room.has_active_room_call();
    let intent = match (is_dm, ongoing) {
        (true, true) => Intent::JoinExistingDm,
        (true, false) => Intent::StartCallDm,
        (false, true) => Intent::JoinExisting,
        (false, false) => Intent::StartCall,
    };

    // A fixed port keeps the page origin stable, so the browser remembers the
    // microphone/camera permission after the first call.
    let listener = match TcpListener::bind(("127.0.0.1", BRIDGE_PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind("127.0.0.1:0").await?,
    };
    let port = listener.local_addr()?.port();
    let parent = format!("http://127.0.0.1:{port}");
    let token = Alphanumeric.sample_string(&mut rand::thread_rng(), 24);
    let widget_id = format!("squadcall-{}", Alphanumeric.sample_string(&mut rand::thread_rng(), 8));

    let settings = WidgetSettings::new_virtual_element_call_widget(
        VirtualElementCallWidgetProperties {
            element_call_url: cfg.element_call_url.clone(),
            widget_id: widget_id.clone(),
            parent_url: Some(parent.clone()),
            encryption: EncryptionSystem::PerParticipantKeys,
            ..Default::default()
        },
        VirtualElementCallWidgetConfig { intent: Some(intent), ..Default::default() },
    )?;
    let url = settings
        .generate_webview_url(&room, ClientProperties::new("io.github.squadcall", None, Some("dark".into())))
        .await?;

    let ec_origin = url.origin().ascii_serialization();
    let page = BRIDGE_HTML
        .replace("__WIDGET_URL__", &serde_json::to_string(url.as_str())?)
        .replace("__EC_ORIGIN__", &serde_json::to_string(&ec_origin)?)
        .replace("__TOKEN__", &serde_json::to_string(&token)?);

    let (driver, handle) = WidgetDriver::new(settings);
    let driver_room = room.clone();
    let driver_task = tokio::spawn(async move {
        if driver.run(driver_room, GrantAll).await.is_err() {
            tracing::warn!("widget driver stopped with an error");
        }
    });

    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let room_id = room.room_id().to_owned();
    let bridge = Arc::new(Bridge {
        token: token.clone(),
        page,
        handle: Arc::new(handle),
        widget_id,
        ctl_rx: Mutex::new(Some(ctl_rx)),
        events: events.clone(),
        room_id: room_id.clone(),
        done: Mutex::new(Some(done_tx)),
    });

    let app = Router::new()
        .route("/{token}/", get(serve_page))
        .route("/{token}/ws", get(serve_ws))
        .with_state(bridge.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cmd = tokio::process::Command::new(&cfg.browser);
    cmd.arg(format!("--app={parent}/{token}/"));
    if cfg.separate_profile {
        cmd.arg(format!("--user-data-dir={}", data_dir().join("browser").display()))
            .args(["--no-first-run", "--no-default-browser-check", "--class=squadcall"]);
    }
    // With a shared profile the launcher just hands the URL to the running
    // browser and exits, so the call's lifetime follows the page's WebSocket.
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting call window with `{}`", cfg.browser))?;

    tokio::spawn(async move {
        // Ends when the page disconnects (window closed or hung up), or if the
        // window never connects.
        let connected = tokio::time::timeout(std::time::Duration::from_secs(90), async {
            loop {
                if bridge.ctl_rx.lock().await.is_none() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        })
        .await;
        if connected.is_ok() {
            let _ = done_rx.await;
        }
        driver_task.abort();
        server.abort();
        let _ = events.send(CallEvent::Ended(bridge.room_id.clone()));
    });

    Ok(CallHandle { room_id, ctl: ctl_tx })
}

/// Opens the call window for `room_id`.
pub async fn start_in(
    client: &matrix_sdk::Client,
    cfg: &Config,
    room_id: &OwnedRoomId,
    events: mpsc::UnboundedSender<CallEvent>,
) -> Result<CallHandle> {
    let room = client.get_room(room_id).with_context(|| format!("unknown room {room_id}"))?;
    start(room, cfg, events).await
}

async fn serve_page(Path(token): Path<String>, AxState(b): AxState<Arc<Bridge>>) -> Response {
    if token != b.token {
        return StatusCode::NOT_FOUND.into_response();
    }
    Html(b.page.clone()).into_response()
}

async fn serve_ws(
    Path(token): Path<String>,
    AxState(b): AxState<Arc<Bridge>>,
    ws: WebSocketUpgrade,
) -> Response {
    if token != b.token {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Only the first page load may attach to the widget.
    let Some(ctl_rx) = b.ctl_rx.lock().await.take() else {
        return StatusCode::CONFLICT.into_response();
    };
    ws.on_upgrade(move |socket| pump(socket, b, ctl_rx))
}

/// Relays widget API messages between the call window and the widget driver.
async fn pump(mut socket: WebSocket, b: Arc<Bridge>, mut ctl_rx: mpsc::UnboundedReceiver<CallCtl>) {
    let mut next_id = 0u64;
    let mut to_widget = |action: &str, data: Value| {
        next_id += 1;
        json!({
            "api": "toWidget",
            "widgetId": b.widget_id,
            "requestId": format!("squadcall-{next_id}"),
            "action": action,
            "data": data,
        })
        .to_string()
    };

    loop {
        tokio::select! {
            from_window = socket.recv() => {
                let Some(Ok(Message::Text(text))) = from_window else {
                    if matches!(from_window, Some(Ok(_))) { continue; }
                    break;
                };
                let msg: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                trace("widget->host", &msg);
                let request_id = msg["requestId"].as_str().unwrap_or_default();
                if request_id.starts_with("squadcall-") {
                    // Element Call answering one of our own requests.
                    if let Some(audio) = msg["response"]["audio_enabled"].as_bool() {
                        let _ = b.events.send(CallEvent::Muted(!audio));
                    }
                    continue;
                }
                let is_request = msg["api"] == "fromWidget" && msg.get("response").is_none();
                let action = msg["action"].as_str().unwrap_or_default().to_owned();
                b.handle.send(text.to_string());
                if is_request && action == "io.element.close" {
                    break;
                }
            }
            from_driver = b.handle.recv() => {
                let Some(text) = from_driver else { break };
                trace("host->widget", &serde_json::from_str(&text).unwrap_or(Value::Null));
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            ctl = ctl_rx.recv() => match ctl {
                Some(CallCtl::SetMute(muted)) => {
                    let msg = to_widget("io.element.device_mute", json!({ "audio_enabled": !muted }));
                    let _ = socket.send(Message::Text(msg.into())).await;
                }
                Some(CallCtl::Hangup) | None => {
                    let msg = to_widget("im.vector.hangup", json!({}));
                    let _ = socket.send(Message::Text(msg.into())).await;
                    // Give Element Call a moment to leave the call cleanly.
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        while let Some(Ok(m)) = socket.recv().await {
                            if let Message::Text(t) = m {
                                b.handle.send(t.to_string());
                            }
                        }
                    }).await;
                    break;
                }
            }
        }
    }
    // Closing the socket makes the page close its window.
    let _ = socket.send(Message::Close(None)).await;
    if let Some(done) = b.done.lock().await.take() {
        let _ = done.send(());
    }
}

/// Protocol trace for developing the native call engine: set
/// `SQUADCALL_TRACE=/path/file.jsonl` to append every widget API message,
/// with secrets (keys, tokens) redacted.
fn trace(dir: &str, msg: &Value) {
    let Some(path) = std::env::var_os("SQUADCALL_TRACE") else { return };
    fn redact(v: &mut Value) {
        match v {
            Value::Object(map) => {
                for (k, val) in map.iter_mut() {
                    let secret = matches!(
                        k.as_str(),
                        "key" | "jwt" | "access_token" | "token" | "refresh_token" | "ciphertext"
                    );
                    if secret && val.is_string() {
                        *val = Value::String("<redacted>".into());
                    } else {
                        redact(val);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(redact),
            _ => {}
        }
    }
    let mut msg = msg.clone();
    redact(&mut msg);
    let line = json!({ "t": chrono_ms(), "dir": dir, "msg": msg }).to_string() + "\n";
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn chrono_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}
