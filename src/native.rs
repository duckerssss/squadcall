//! Native calls: Tesseract's MatrixRTC + LiveKit engine (see `rtc/`).
//!
//! - Voice: microphone through libwebrtc's audio device (with echo
//!   cancellation), remote audio played through PipeWire (`pw-cat`).
//! - Video and screen share: shown in the call panel (`ui/`), which pops up
//!   when anyone turns on a camera or screen share; camera and portal screen
//!   capture live in `capture.rs`.

use std::{
    collections::HashMap,
    io::Write,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use matrix_sdk::{Client, ruma::OwnedRoomId};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    capture::{self, Capture, I420},
    rtc::{self, RtcEventSink, RtcParticipantInfo, RtcSession},
    screen_audio::{self, AppAudioCapture},
    ui::{Ui, UiMsg},
};

pub enum NativeEvent {
    /// Someone turned on a camera or screen share for the first time.
    VideoStarted(OwnedRoomId),
    /// Remote participants changed (mute, camera, share, join, leave).
    Roster(OwnedRoomId, Vec<RtcParticipantInfo>),
    Ended(OwnedRoomId, String),
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Plays S16LE 48 kHz mono PCM through `pw-cat`.
struct Player {
    child: Child,
    stdin: ChildStdin,
}

impl Player {
    fn spawn() -> Option<Self> {
        let mut child = Command::new("pw-cat")
            .args(["--playback", "--format", "s16", "--rate", "48000", "--channels", "1"])
            .args(["--latency", "40ms", "--media-role", "Communication", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some(Self { child, stdin })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Id used for our own entry in the UI roster.
pub const SELF_ID: &str = "self";

struct Sink {
    session_id: u64,
    room_id: OwnedRoomId,
    events: UnboundedSender<NativeEvent>,
    ui: Arc<Ui>,
    player: Mutex<Option<Player>>,
    deafened: Arc<AtomicBool>,
    video_announced: AtomicBool,
    /// Remote participants by participant id.
    people: Mutex<HashMap<String, RtcParticipantInfo>>,
    /// Our own user and device, to keep ourselves out of the remote list.
    own_user: String,
    own_device: String,
    heard_audio: AtomicBool,
}

impl Sink {
    fn mine(&self, session_id: u64) -> bool {
        session_id == self.session_id
    }

    /// The engine also reports our own LiveKit participant; that one is not
    /// remote (another of our devices, e.g. a phone, still is).
    fn is_self(&self, info: &RtcParticipantInfo) -> bool {
        info.participant_id == format!("{}:{}", self.own_user, self.own_device)
            || (info.user_id == self.own_user && info.device_id == self.own_device)
    }

    fn roster_changed(&self) {
        let people: Vec<_> = self.people.lock().unwrap().values().cloned().collect();
        if people.iter().any(|p| !p.is_video_muted || p.is_screen_sharing)
            && !self.video_announced.swap(true, Ordering::SeqCst)
        {
            let _ = self.events.send(NativeEvent::VideoStarted(self.room_id.clone()));
        }
        let _ = self.events.send(NativeEvent::Roster(self.room_id.clone(), people));
    }
}

impl RtcEventSink for Sink {
    fn on_invitation(&self, _: &str, _: &str, _: &str, _: &str, _: u64, _: &str) {
        // Ringing is handled by `watch.rs`.
    }

    fn on_participant_joined(&self, session_id: u64, info: RtcParticipantInfo) {
        if self.mine(session_id) {
            tracing::info!("joined: {} ({})", info.user_id, info.participant_id);
            if self.is_self(&info) {
                return;
            }
            self.people.lock().unwrap().insert(info.participant_id.clone(), info);
            self.roster_changed();
        }
    }

    fn on_participant_left(&self, session_id: u64, participant_id: &str) {
        if self.mine(session_id) {
            tracing::info!("left: {participant_id}");
            self.people.lock().unwrap().remove(participant_id);
            self.roster_changed();
        }
    }

    fn on_participant_updated(&self, session_id: u64, info: RtcParticipantInfo) {
        if self.mine(session_id) && !self.is_self(&info) {
            self.people.lock().unwrap().insert(info.participant_id.clone(), info);
            self.roster_changed();
        }
    }

    fn on_active_speakers(&self, session_id: u64, ids: &[String]) {
        if !self.mine(session_id) {
            return;
        }
        // Our own LiveKit identity is not in `people`: report it as SELF_ID.
        let people = self.people.lock().unwrap();
        let ids = ids
            .iter()
            .map(|id| if people.contains_key(id) { id.clone() } else { SELF_ID.to_owned() })
            .collect();
        self.ui.send(UiMsg::Speaking(ids));
    }

    fn on_session_ended(&self, session_id: u64, reason: &str) {
        if self.mine(session_id) {
            let _ = self.events.send(NativeEvent::Ended(self.room_id.clone(), reason.to_owned()));
        }
    }

    fn on_video_frame(&self, session_id: u64, participant_id: &str, w: u32, h: u32, rgba: Vec<u8>) {
        if self.mine(session_id) {
            self.ui.send(UiMsg::Frame { participant_id: participant_id.to_owned(), screen: false, width: w, height: h, rgba });
        }
    }

    fn on_screen_frame(&self, session_id: u64, participant_id: &str, w: u32, h: u32, rgba: Vec<u8>) {
        if self.mine(session_id) {
            self.ui.send(UiMsg::Frame { participant_id: participant_id.to_owned(), screen: true, width: w, height: h, rgba });
        }
    }

    fn on_audio_frame(&self, session_id: u64, _: &str, samples: &[i16], rate: u32, channels: u32) {
        if !self.mine(session_id) || rate != 48_000 || channels != 1 {
            return;
        }
        let mut player = self.player.lock().unwrap();
        if self.deafened.load(Ordering::Relaxed) {
            *player = None;
            return;
        }
        if !self.heard_audio.swap(true, Ordering::Relaxed) {
            let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            tracing::info!("first remote audio frame ({} samples, peak {peak})", samples.len());
        }
        if player.is_none() {
            *player = Player::spawn();
            tracing::info!("audio playback via pw-cat: {}", if player.is_some() { "started" } else { "FAILED to start" });
        }
        if let Some(p) = player.as_mut() {
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            if p.stdin.write_all(&bytes).is_err() {
                *player = None; // pw-cat died; respawn on the next frame
            }
        }
    }
}

pub struct NativeCall {
    pub room_id: OwnedRoomId,
    session: Arc<RtcSession>,
    user_id: String,
    ui: Arc<Ui>,
    deafened: Arc<AtomicBool>,
    camera: Option<Capture>,
    screen: Option<Capture>,
    app_audio: Option<(String, AppAudioCapture)>,
    muted: bool,
}

fn push(session: &RtcSession, screen: bool, f: I420<'_>) {
    if screen {
        session.push_screen_frame_i420(f.y, f.u, f.v, f.width, f.height, f.stride_y, f.stride_u, f.stride_v);
    } else {
        session.push_video_frame_i420(f.y, f.u, f.v, f.width, f.height, f.stride_y, f.stride_u, f.stride_v);
    }
}

impl NativeCall {
    pub fn set_mute(&mut self, muted: bool) {
        self.muted = muted;
        self.session.mute_audio(muted);
        self.ui.send(UiMsg::SetMuted(muted));
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    /// Deafen: stop playing the call; like Discord, also mutes the mic.
    pub fn set_deafened(&mut self, on: bool) {
        self.deafened.store(on, Ordering::Relaxed);
        self.ui.send(UiMsg::SetDeafened(on));
        self.set_mute(on);
    }

    pub fn deafened(&self) -> bool {
        self.deafened.load(Ordering::Relaxed)
    }

    pub fn camera_on(&self) -> bool {
        self.camera.is_some()
    }

    pub fn sharing(&self) -> bool {
        self.screen.is_some()
    }

    pub fn toggle_camera(&mut self) -> Result<()> {
        if self.camera.take().is_some() {
            self.session.mute_video(true);
        } else {
            let s = self.session.clone();
            let ui = self.ui.clone();
            let n = AtomicU64::new(0);
            self.camera = Some(capture::start_camera(move |f| {
                // Preview at half rate and reduced size to keep it cheap.
                if n.fetch_add(1, Ordering::Relaxed) % 2 == 0 {
                    let (width, height, rgba) = capture::i420_to_rgba(&f, 320);
                    ui.send(UiMsg::SelfPreview { width, height, rgba });
                }
                push(&s, false, f);
            })?);
        }
        self.ui.send(UiMsg::SetCamera(self.camera.is_some()));
        Ok(())
    }

    pub async fn toggle_screen_share(&mut self) -> Result<()> {
        if self.screen.take().is_some() {
            self.session.stop_screen_share();
        } else {
            // Ask the portal first, so a cancelled dialog publishes nothing.
            let s = self.session.clone();
            let capture = capture::start_screen(move |f| push(&s, true, f)).await?;
            let s = self.session.clone();
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || s.start_screen_share(handle))
                .await
                .context("screen share task")??;
            self.screen = Some(capture);
        }
        self.ui.send(UiMsg::SetSharing(self.screen.is_some()));
        Ok(())
    }

    pub fn sharing_audio(&self) -> Option<String> {
        self.app_audio.as_ref().map(|(name, _)| name.clone())
    }

    /// Share one app's audio into the call (`None` stops it).
    pub async fn share_app_audio(&mut self, app: Option<u32>) -> Result<()> {
        if self.app_audio.take().is_some() {
            self.session.stop_screen_audio();
        }
        let Some(index) = app else { return Ok(()) };
        let name = screen_audio::list_apps()?
            .into_iter()
            .find(|a| a.index == index)
            .map(|a| a.name)
            .context("that app is no longer playing audio")?;
        let s = self.session.clone();
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || s.start_screen_audio(handle))
            .await
            .context("screen audio task")??;
        let s = self.session.clone();
        match screen_audio::start(index, move |pcm| s.push_screen_audio(pcm)) {
            Ok(cap) => {
                self.app_audio = Some((name, cap));
                Ok(())
            }
            Err(e) => {
                self.session.stop_screen_audio();
                Err(e)
            }
        }
    }

    pub async fn hangup(mut self) {
        if self.app_audio.take().is_some() {
            self.session.stop_screen_audio();
        }
        self.camera.take();
        if self.screen.take().is_some() {
            self.session.stop_screen_share();
        }
        rtc::session::end_call(&self.session).await;
        rtc::unregister_sink(&self.user_id);
    }
}

pub async fn start(
    client: &Client,
    room_id: OwnedRoomId,
    ui: Arc<Ui>,
    events: UnboundedSender<NativeEvent>,
) -> Result<NativeCall> {
    let user_id = client.user_id().context("not logged in")?.to_string();
    let session_id = NEXT_SESSION.fetch_add(1, Ordering::SeqCst);
    let deafened = Arc::new(AtomicBool::new(false));
    let sink = Arc::new(Sink {
        session_id,
        room_id: room_id.clone(),
        events,
        ui: ui.clone(),
        player: Mutex::new(None),
        deafened: deafened.clone(),
        video_announced: AtomicBool::new(false),
        people: Mutex::new(HashMap::new()),
        own_user: user_id.clone(),
        own_device: client.device_id().map(|d| d.to_string()).unwrap_or_default(),
        heard_audio: AtomicBool::new(false),
    });
    rtc::register_sink(&user_id, sink);

    let http = crate::net_guard::guarded_client(Duration::from_secs(30))
        .context("building HTTP client for the call service")?;
    let session = rtc::start_call(client, &http, room_id.as_str(), "", true, session_id, &|| false)
        .await
        .inspect_err(|_| rtc::unregister_sink(&user_id))?;
    Ok(NativeCall {
        room_id,
        session: Arc::new(session),
        user_id,
        ui,
        deafened,
        camera: None,
        screen: None,
        app_audio: None,
        muted: false,
    })
}
