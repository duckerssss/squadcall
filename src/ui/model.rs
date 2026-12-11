//! Messages between the app (tokio side) and the GTK UI thread.
//! This file is the contract: the UI renders `UiMsg`s and reports `UiAction`s.

/// One person in the squad call (or in the lobby view before joining).
#[derive(Debug, Clone, PartialEq)]
pub struct Participant {
    /// Stable key: LiveKit participant identity ("@user:server:DEVICE") in a
    /// native call, or the Matrix user id in the lobby view.
    pub id: String,
    pub user_id: String,
    pub name: String,
    /// Encoded image (PNG/JPEG/WebP) of the Matrix avatar, if any.
    pub avatar: Option<Vec<u8>>,
    pub muted: bool,
    pub camera: bool,
    pub sharing: bool,
    pub is_self: bool,
}

#[derive(Debug, Clone)]
pub enum UiMsg {
    /// Not in a call: show the squad room and who is in its call.
    Lobby { room_name: String, people: Vec<Participant> },
    /// In a call: full participant list (replaces the previous one).
    Roster { room_name: String, people: Vec<Participant> },
    /// Ids of participants currently speaking (may include our own id).
    Speaking(Vec<String>),
    /// Remote camera (`screen == false`) or screen share (`screen == true`) frame, RGBA8.
    Frame { participant_id: String, screen: bool, width: u32, height: u32, rgba: Vec<u8> },
    /// Our own camera preview, RGBA8.
    SelfPreview { width: u32, height: u32, rgba: Vec<u8> },
    SetMuted(bool),
    SetDeafened(bool),
    SetCamera(bool),
    SetSharing(bool),
    /// Name of the app whose audio we share, or None.
    SetSharingAudio(Option<String>),
    /// Apps playing audio, for the "share audio" picker: (pactl index, name).
    AudioApps(Vec<(u32, String)>),
    /// Show / hide / toggle the floating panel.
    ShowPanel,
    HidePanel,
    TogglePanel,
    /// Enable or disable the always-on-top speaking overlay.
    SetOverlay(bool),
    /// Overlay appearance/behaviour (from config.json "overlay").
    SetOverlayConfig(super::overlay_config::OverlayConfig),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    /// Lobby "Join" button.
    Join,
    ToggleMute,
    ToggleDeafen,
    ToggleCamera,
    ToggleScreenShare,
    /// The user opened the audio-app picker: please send `UiMsg::AudioApps`.
    WantAudioApps,
    /// Share one app's audio (pactl index), or stop with None.
    ShareAudio(Option<u32>),
    Leave,
    ToggleOverlay,
    /// The panel was hidden by the user (focus lost / Escape / close).
    PanelHidden,
}
