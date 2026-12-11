//! Shared app state and the command type every UI surface sends.

use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId};

#[derive(Debug, Clone)]
pub enum Cmd {
    /// Join the squad call, or leave it if already in it.
    ToggleSquad,
    Join(OwnedRoomId),
    Leave,
    ToggleMute,
    ToggleCamera,
    ToggleScreenShare,
    ShowVideo,
    /// Tray icon click: show/hide the call panel.
    TogglePanel,
    ToggleDeafen,
    ToggleOverlay,
    /// Share one app's audio (pactl sink-input index), or stop with `None`.
    ShareAudio(Option<u32>),
    Answer,
    Decline,
    SetSquad(OwnedRoomId),
    Quit,
}

#[derive(Debug, Clone)]
pub struct ActiveCall {
    pub room_id: OwnedRoomId,
    pub room_name: String,
    /// Display names of the other people in the call.
    pub others: Vec<String>,
    pub me_in_call: bool,
}

#[derive(Debug, Clone)]
pub struct Ringing {
    pub room_id: OwnedRoomId,
    pub room_name: String,
    pub caller: String,
    pub notification_event: OwnedEventId,
}

#[derive(Debug, Clone, Default)]
pub struct State {
    pub user: String,
    pub squad: Option<(OwnedRoomId, String)>,
    pub rooms: Vec<(OwnedRoomId, String)>,
    pub calls: Vec<ActiveCall>,
    /// Room of the call this app is connected to.
    pub in_call: Option<OwnedRoomId>,
    pub muted: bool,
    /// Native call only: own camera / screen share on.
    pub camera_on: bool,
    pub sharing: bool,
    /// Name of the app whose audio is being shared.
    pub sharing_audio: Option<String>,
    /// Apps currently playing audio (refreshed when the menu opens).
    pub audio_apps: Vec<(u32, String)>,
    /// Whether the current call is native (camera/share controls available).
    pub native: bool,
    pub ringing: Option<Ringing>,
}

impl State {
    pub fn squad_call(&self) -> Option<&ActiveCall> {
        let (id, _) = self.squad.as_ref()?;
        self.calls.iter().find(|c| &c.room_id == id)
    }
}
