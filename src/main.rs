#![recursion_limit = "256"]
//! Squadcall: a small tray app for Matrix (MatrixRTC / Element Call) calls.

mod avatars;
mod call;
mod capture;
mod client;
mod native;
mod net_guard;
mod rtc;
mod config;
mod ring;
mod screen_audio;
mod session;
mod state;
mod tray;
mod ui;
mod verify;
mod watch;

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use ksni::TrayMethods;
use matrix_sdk::ruma::{MilliSecondsSinceUnixEpoch, OwnedRoomId};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

use crate::{
    call::{CallEvent, CallHandle},
    native::{NativeCall, NativeEvent},
    rtc::RtcParticipantInfo,
    ui::{Participant, Ui, UiAction, UiMsg},
    config::{Config, control_socket},
    ring::Ringer,
    state::{Cmd, Ringing, State},
    tray::Tray,
    watch::Incoming,
};

const USAGE: &str = "\
usage:
  squadcall                 run the tray app
  squadcall login [server]  log in (default server: matrix.org)
  squadcall verify          verify this session with emoji from Element X
  squadcall recover         verify this session with your recovery key
  squadcall status          show this session's verification state
  squadcall ctl <command>   control the running app; commands:
                            toggle  join/leave the squad call (answers if ringing)
                            mute    mute/unmute
                            leave   leave the current call
                            answer | decline
                            panel   show/hide the call panel
                            overlay show/hide the game overlay (reloads its config)
                            deafen  deafen/undeafen";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "squadcall=info,matrix_sdk=warn,matrix_sdk::http_client=off".into()),
        )
        .init();

    // Both rustls backends end up in the dependency tree (LiveKit, reqwest,
    // matrix-sdk); pick one explicitly or the first TLS connection panics.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] | ["run"] => run().await,
        ["login"] => session::login("matrix.org").await,
        ["login", server] => session::login(server).await,
        ["ctl", cmd] => ctl(cmd).await,
        ["recover"] => verify::recover(session::restore().await?).await,
        ["verify"] => verify::emoji(session::restore().await?).await,
        ["status"] => verify::status(session::restore().await?).await,
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// Sends a command to the running instance over the control socket.
async fn ctl(cmd: &str) -> Result<()> {
    if !matches!(cmd, "toggle" | "mute" | "leave" | "answer" | "decline" | "panel" | "overlay" | "deafen") {
        bail!("unknown command `{cmd}`\n{USAGE}");
    }
    let mut s = UnixStream::connect(control_socket()).await.map_err(|_| anyhow::anyhow!("squadcall is not running"))?;
    s.write_all(format!("{cmd}\n").as_bytes()).await?;
    Ok(())
}

async fn listen_control(tx: mpsc::UnboundedSender<Cmd>) -> Result<()> {
    let path = control_socket();
    if UnixStream::connect(&path).await.is_ok() {
        bail!("squadcall is already running");
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let cmd = match line.trim() {
                    "toggle" => Cmd::ToggleSquad,
                    "mute" => Cmd::ToggleMute,
                    "leave" => Cmd::Leave,
                    "answer" => Cmd::Answer,
                    "decline" => Cmd::Decline,
                    "panel" => Cmd::TogglePanel,
                    "overlay" => Cmd::ToggleOverlay,
                    "deafen" => Cmd::ToggleDeafen,
                    _ => continue,
                };
                let _ = tx.send(cmd);
            }
        }
    });
    Ok(())
}

async fn run() -> Result<()> {
    let mut cfg = Config::load()?;
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    listen_control(cmd_tx.clone()).await?;

    let client = session::restore().await?;
    let (inc_tx, mut inc_rx) = mpsc::unbounded_channel::<Incoming>();
    watch::spawn(client.clone(), inc_tx);

    let mut state = State { user: client.user_id().map(|u| u.to_string()).unwrap_or_default(), ..Default::default() };
    let tray = Tray { state: state.clone(), tx: cmd_tx.clone() }
        .spawn()
        .await
        .map_err(|e| anyhow::anyhow!("tray: {e} (is a StatusNotifier tray running?)"))?;

    let (call_tx, mut call_rx) = mpsc::unbounded_channel::<CallEvent>();
    let (native_tx, mut native_rx) = mpsc::unbounded_channel::<NativeEvent>();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiAction>();
    let ui = Arc::new(ui::start(ui_tx).context("starting the call UI")?);
    let mut overlay_on = true;
    ui.send(UiMsg::SetOverlayConfig(cfg.overlay.clone()));
    ui.send(UiMsg::SetOverlay(overlay_on));
    // Remote participants of the native call, for rebuilding the UI roster.
    let mut remote: Vec<RtcParticipantInfo> = Vec::new();
    let mut current: Option<Active> = None;
    let mut ringer = Ringer::default();
    let mut ring_until: Option<MilliSecondsSinceUnixEpoch> = None;
    let mut squad_was_busy = false;
    let mut tick = tokio::time::interval(Duration::from_secs(3));

    loop {
        tokio::select! {
            _ = tick.tick() => {
                let (rooms, calls) = watch::snapshot(&client).await;
                state.rooms = rooms;
                state.calls = calls;
                state.squad = cfg.squad_room.as_deref()
                    .and_then(|id| state.rooms.iter().find(|(r, _)| r.as_str() == id).cloned());

                // Stop ringing when it expires, the call ends, or we joined elsewhere.
                if let Some(r) = &state.ringing {
                    let call = state.calls.iter().find(|c| c.room_id == r.room_id);
                    let expired = ring_until.is_some_and(|t| t <= MilliSecondsSinceUnixEpoch::now());
                    if expired || call.is_none() || call.is_some_and(|c| c.me_in_call) {
                        state.ringing = None;
                        ringer.stop();
                    }
                }

                // "Your friends are on": notify once when the squad call fills up.
                let busy = state.squad_call()
                    .is_some_and(|c| !c.me_in_call && c.others.len() >= cfg.notify_threshold.max(1));
                if busy && !squad_was_busy && state.in_call.is_none() && state.ringing.is_none()
                    && let (Some((id, name)), Some(c)) = (state.squad.clone(), state.squad_call())
                {
                    ring::notify_join(
                        format!("{} people in {name}", c.others.len()),
                        c.others.join(", "),
                        Cmd::Join(id),
                        cmd_tx.clone(),
                    );
                }
                squad_was_busy = busy;

                if current.is_none() && let Some((id, name)) = &state.squad
                    && let Some(room) = client.get_room(id)
                {
                    let mut people = Vec::new();
                    for uid in room.active_room_call_participants() {
                        people.push(ui_person(&client, &room, &uid, uid.to_string(), Default::default()).await);
                    }
                    ui.send(UiMsg::Lobby { room_name: name.clone(), people });
                }
            }

            Some(inc) = inc_rx.recv() => {
                if state.in_call.as_ref() == Some(&inc.room_id) {
                    continue;
                }
                if inc.ring {
                    ringer.start();
                }
                ring::notify_incoming(inc.caller.clone(), inc.room_name.clone(), cmd_tx.clone());
                ring_until = Some(inc.expires);
                state.ringing = Some(Ringing {
                    room_id: inc.room_id,
                    room_name: inc.room_name,
                    caller: inc.caller,
                    notification_event: inc.event_id,
                });
            }

            Some(ev) = native_rx.recv() => match ev {
                NativeEvent::VideoStarted(room_id) => {
                    if current.as_ref().is_some_and(|c| c.room_id() == &room_id) {
                        ui.send(UiMsg::ShowPanel);
                    }
                }
                NativeEvent::Roster(room_id, people) => {
                    if current.as_ref().is_some_and(|c| c.room_id() == &room_id) {
                        remote = people;
                        send_roster(&client, &ui, &state, &room_id, &remote).await;
                    }
                }
                NativeEvent::Ended(room_id, reason) => {
                    if current.as_ref().is_some_and(|c| c.is_native() && c.room_id() == &room_id) {
                        tracing::info!("native call ended: {reason}");
                        current = None;
                        state.in_call = None;
                        state.muted = false;
                    }
                }
            },

            Some(action) = ui_rx.recv() => {
                let cmd = match action {
                    UiAction::Join => Some(Cmd::ToggleSquad),
                    UiAction::ToggleMute => Some(Cmd::ToggleMute),
                    UiAction::ToggleDeafen => Some(Cmd::ToggleDeafen),
                    UiAction::ToggleCamera => Some(Cmd::ToggleCamera),
                    UiAction::ToggleScreenShare => Some(Cmd::ToggleScreenShare),
                    UiAction::ShareAudio(app) => Some(Cmd::ShareAudio(app)),
                    UiAction::Leave => Some(Cmd::Leave),
                    UiAction::WantAudioApps => {
                        let apps = tokio::task::spawn_blocking(screen_audio::list_apps).await
                            .ok().and_then(Result::ok).unwrap_or_default();
                        ui.send(UiMsg::AudioApps(apps.into_iter().map(|a| (a.index, a.name)).collect()));
                        None
                    }
                    UiAction::ToggleOverlay => Some(Cmd::ToggleOverlay),
                    UiAction::PanelHidden => None,
                };
                if let Some(c) = cmd { let _ = cmd_tx.send(c); }
            }

            Some(ev) = call_rx.recv() => match ev {
                CallEvent::Ended(room_id) => {
                    if current.as_ref().is_some_and(|c| !c.is_native() && c.room_id() == &room_id) {
                        current = None;
                        state.in_call = None;
                        state.muted = false;
                    }
                }
                CallEvent::Muted(m) => state.muted = m,
            },

            Some(cmd) = cmd_rx.recv() => {
                let join = match cmd {
                    Cmd::ToggleSquad => {
                        if state.ringing.is_some() {
                            state.ringing.as_ref().map(|r| r.room_id.clone())
                        } else if let Some(c) = current.take() {
                            c.hangup().await;
                            state.in_call = None;
                            None
                        } else if let Some((id, _)) = &state.squad {
                            Some(id.clone())
                        } else {
                            ring::notify_plain("Squadcall", "Pick a squad room first: right click the tray icon → Squad room");
                            None
                        }
                    }
                    Cmd::Join(id) => Some(id),
                    Cmd::Answer => state.ringing.as_ref().map(|r| r.room_id.clone()),
                    Cmd::Decline => {
                        if let Some(r) = state.ringing.take() {
                            ringer.stop();
                            decline(&client, &r).await;
                        }
                        None
                    }
                    Cmd::Leave => {
                        if let Some(c) = current.take() {
                            c.hangup().await;
                            state.in_call = None;
                        }
                        None
                    }
                    Cmd::ToggleCamera => {
                        if let Some(Active::Native(n)) = &mut current {
                            if let Err(e) = tokio::task::block_in_place(|| n.toggle_camera()) {
                                ring::notify_plain("Squadcall: camera", &format!("{e:#}"));
                            }
                            state.camera_on = n.camera_on();
                            if state.camera_on {
                                ui.send(UiMsg::ShowPanel);
                            }
                        }
                        None
                    }
                    Cmd::ToggleScreenShare => {
                        if let Some(Active::Native(n)) = &mut current {
                            if let Err(e) = n.toggle_screen_share().await {
                                ring::notify_plain("Squadcall: screen share", &format!("{e:#}"));
                            }
                            state.sharing = n.sharing();
                        }
                        None
                    }
                    Cmd::ShareAudio(app) => {
                        if let Some(Active::Native(n)) = &mut current {
                            if let Err(e) = n.share_app_audio(app).await {
                                ring::notify_plain("Squadcall: share audio", &format!("{e:#}"));
                            }
                            state.sharing_audio = n.sharing_audio();
                        }
                        None
                    }
                    Cmd::ShowVideo | Cmd::TogglePanel => {
                        ui.send(UiMsg::TogglePanel);
                        None
                    }
                    Cmd::ToggleOverlay => {
                        overlay_on = !overlay_on;
                        ui.send(UiMsg::SetOverlay(overlay_on));
                        // Pick up overlay edits in config.json without a restart.
                        if let Ok(new) = Config::load() {
                            cfg.overlay = new.overlay;
                            ui.send(UiMsg::SetOverlayConfig(cfg.overlay.clone()));
                        }
                        None
                    }
                    Cmd::ToggleDeafen => {
                        if let Some(Active::Native(n)) = &mut current {
                            let on = !n.deafened();
                            n.set_deafened(on);
                            state.muted = n.muted();
                        }
                        None
                    }
                    Cmd::ToggleMute => {
                        if let Some(c) = &mut current {
                            state.muted = !state.muted;
                            c.set_mute(state.muted);
                        }
                        None
                    }
                    Cmd::SetSquad(id) => {
                        cfg.squad_room = Some(id.to_string());
                        if let Err(e) = cfg.save() { tracing::error!("saving config: {e:#}"); }
                        state.squad = state.rooms.iter().find(|(r, _)| *r == id).cloned();
                        None
                    }
                    Cmd::Quit => {
                        if let Some(c) = current.take() { c.hangup().await; }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        break;
                    }
                };

                if let Some(room_id) = join {
                    if state.ringing.as_ref().is_some_and(|r| r.room_id == room_id) {
                        state.ringing = None;
                        ringer.stop();
                    }
                    if current.is_some() {
                        ring::notify_plain("Squadcall", "Leave the current call first");
                    } else {
                        match join_call(&client, &cfg, &room_id, ui.clone(), call_tx.clone(), native_tx.clone()).await {
                            Ok(active) => {
                                current = Some(active);
                                remote.clear();
                                state.in_call = Some(room_id.clone());
                                state.muted = false;
                                send_roster(&client, &ui, &state, &room_id, &remote).await;
                                ui.send(UiMsg::SetMuted(false));
                                ui.send(UiMsg::SetDeafened(false));
                                ui.send(UiMsg::SetCamera(false));
                                ui.send(UiMsg::SetSharing(false));
                                ui.send(UiMsg::SetSharingAudio(None));
                            }
                            Err(e) => {
                                tracing::error!("joining call: {e:#}");
                                ring::notify_plain("Squadcall: could not join call", &format!("{e:#}"));
                            }
                        }
                    }
                }
            }
        }

        let was_native = state.native;
        state.native = current.as_ref().is_some_and(Active::is_native);
        if !state.native {
            state.camera_on = false;
            state.sharing = false;
            state.sharing_audio = None;
            if was_native {
                remote.clear();
                ui.send(UiMsg::HidePanel);
            }
        }
        let snapshot = state.clone();
        tray.update(move |t| {
            // The app list is filled by the tray itself when its menu opens.
            let apps = std::mem::take(&mut t.state.audio_apps);
            t.state = snapshot;
            t.state.audio_apps = apps;
        })
        .await;
    }

    let _ = std::fs::remove_file(control_socket());
    Ok(())
}

/// The call this app is in: native voice, or the Element Call window.
enum Active {
    Native(NativeCall),
    Window(CallHandle),
}

impl Active {
    fn room_id(&self) -> &OwnedRoomId {
        match self {
            Active::Native(n) => &n.room_id,
            Active::Window(w) => &w.room_id,
        }
    }
    fn is_native(&self) -> bool {
        matches!(self, Active::Native(_))
    }
    fn set_mute(&mut self, muted: bool) {
        match self {
            Active::Native(n) => n.set_mute(muted),
            Active::Window(w) => w.set_mute(muted),
        }
    }
    async fn hangup(self) {
        match self {
            Active::Native(n) => n.hangup().await,
            Active::Window(w) => w.hangup(),
        }
    }
}

/// Voice calls go native; falls back to the call window if that fails.
async fn join_call(
    client: &matrix_sdk::Client,
    cfg: &Config,
    room_id: &OwnedRoomId,
    ui: Arc<Ui>,
    window_events: mpsc::UnboundedSender<CallEvent>,
    native_events: mpsc::UnboundedSender<NativeEvent>,
) -> Result<Active> {
    if cfg.native_voice {
        match native::start(client, room_id.clone(), ui, native_events).await {
            Ok(n) => return Ok(Active::Native(n)),
            Err(e) => {
                tracing::warn!("native call failed, using the call window: {e:#}");
                ring::notify_plain("Squadcall", "Native voice failed, opening the call window instead");
            }
        }
    }
    Ok(Active::Window(call::start_in(client, cfg, room_id, window_events).await?))
}

/// One UI roster entry for a Matrix user (avatar and name from the room).
async fn ui_person(
    client: &matrix_sdk::Client,
    room: &matrix_sdk::Room,
    user_id: &matrix_sdk::ruma::UserId,
    id: String,
    flags: (bool, bool, bool),
) -> Participant {
    let (muted, camera, sharing) = flags;
    Participant {
        id,
        user_id: user_id.to_string(),
        name: avatars::display_name(room, user_id).await,
        avatar: avatars::avatar_bytes(client, room, user_id).await,
        muted,
        camera,
        sharing,
        is_self: client.user_id() == Some(user_id),
    }
}

/// Sends the in-call roster: ourselves first, then the remote participants.
async fn send_roster(
    client: &matrix_sdk::Client,
    ui: &Ui,
    state: &State,
    room_id: &OwnedRoomId,
    remote: &[RtcParticipantInfo],
) {
    let Some(room) = client.get_room(room_id) else { return };
    let mut people = Vec::new();
    if let Some(me) = client.user_id() {
        let flags = (state.muted, state.camera_on, state.sharing);
        people.push(ui_person(client, &room, me, native::SELF_ID.to_owned(), flags).await);
    }
    for p in remote {
        let Ok(uid) = matrix_sdk::ruma::UserId::parse(&p.user_id) else { continue };
        let flags = (p.is_audio_muted, !p.is_video_muted, p.is_screen_sharing);
        people.push(ui_person(client, &room, &uid, p.participant_id.clone(), flags).await);
    }
    let room_name = state.rooms.iter().find(|(r, _)| r == room_id).map(|(_, n)| n.clone()).unwrap_or_default();
    ui.send(UiMsg::Roster { room_name, people });
}

/// Tell the caller's clients we declined (MSC4310), so they stop ringing us.
async fn decline(client: &matrix_sdk::Client, r: &Ringing) {
    let Some(room) = client.get_room(&r.room_id) else { return };
    let content = json!({
        "m.relates_to": { "rel_type": "m.reference", "event_id": r.notification_event },
    });
    if let Err(e) = room.send_raw("org.matrix.msc4310.rtc.decline", content).await {
        tracing::warn!("sending decline failed: {e}");
    }
}
