//! Settings of the in-game voice overlay, stored by the app in
//! `~/.config/squadcall/config.json` under the key `"overlay"`.
//!
//! Every field has a default (`#[serde(default)]`), so a partial or empty
//! object is valid. Out-of-range numbers are not rejected on load; the
//! overlay applies [`OverlayConfig::sanitized`] before using them.

use serde::{Deserialize, Serialize};

/// Screen corner the overlay is anchored to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Corner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub fn is_top(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::TopRight)
    }

    pub fn is_left(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::BottomLeft)
    }
}

/// When the overlay surface is shown at all (while in a call).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayMode {
    /// Shown for the whole call.
    #[default]
    Always,
    /// Shown only while at least one listed participant speaks.
    WhileSpeaking,
    /// Never shown.
    Off,
}

/// Which participants get an entry while the overlay is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayWho {
    /// Everyone in the call; speakers get a ring.
    #[default]
    Everyone,
    /// Only people who are speaking right now.
    SpeakingOnly,
}

/// Direction the entries are stacked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// One row per person: avatar + name side by side.
    #[default]
    Vertical,
    /// People side by side: name under the avatar.
    Horizontal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub mode: OverlayMode,
    pub who: OverlayWho,
    pub corner: Corner,
    /// Distance from the left/right screen edge, in logical pixels.
    pub margin_x: i32,
    /// Distance from the top/bottom screen edge, in logical pixels.
    pub margin_y: i32,
    /// Avatar diameter in logical pixels (clamped to 16..=96).
    pub avatar_size: i32,
    pub show_names: bool,
    pub show_mute_icons: bool,
    /// Whole-overlay opacity (clamped to 0.2..=1.0).
    pub opacity: f64,
    pub orientation: Orientation,
    /// Output connector name such as "DP-1"; None lets the compositor pick.
    pub monitor: Option<String>,
    /// CSS color of the speaking ring (e.g. "#23a55a", "rgb(35,165,90)").
    pub speaking_color: String,
    /// Duration of the speaking ring / entry fade animations.
    pub fade_ms: u32,
    /// Leave our own entry out.
    pub hide_self: bool,
}

pub const AVATAR_MIN: i32 = 16;
pub const AVATAR_MAX: i32 = 96;
pub const OPACITY_MIN: f64 = 0.2;
pub const OPACITY_MAX: f64 = 1.0;
pub const FADE_MAX_MS: u32 = 2000;
pub const DEFAULT_SPEAKING_COLOR: &str = "#23a55a";

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            mode: OverlayMode::Always,
            who: OverlayWho::Everyone,
            corner: Corner::TopLeft,
            margin_x: 16,
            margin_y: 48,
            avatar_size: 32,
            show_names: true,
            show_mute_icons: true,
            opacity: 0.85,
            orientation: Orientation::Vertical,
            monitor: None,
            speaking_color: DEFAULT_SPEAKING_COLOR.to_owned(),
            fade_ms: 150,
            hide_self: false,
        }
    }
}

impl OverlayConfig {
    /// A copy with every number in its valid range. An empty monitor name
    /// becomes None. The speaking color is validated by the overlay (it
    /// needs GDK's CSS color parser).
    pub fn sanitized(&self) -> Self {
        let mut c = self.clone();
        c.avatar_size = c.avatar_size.clamp(AVATAR_MIN, AVATAR_MAX);
        c.opacity = if c.opacity.is_finite() {
            c.opacity.clamp(OPACITY_MIN, OPACITY_MAX)
        } else {
            Self::default().opacity
        };
        c.margin_x = c.margin_x.clamp(0, 10_000);
        c.margin_y = c.margin_y.clamp(0, 10_000);
        c.fade_ms = c.fade_ms.min(FADE_MAX_MS);
        if c.monitor.as_deref().is_some_and(|m| m.trim().is_empty()) {
            c.monitor = None;
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_object_is_default() {
        let c: OverlayConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, OverlayConfig::default());
    }

    #[test]
    fn snake_case_enums_and_clamping() {
        let c: OverlayConfig = serde_json::from_str(
            r#"{"mode":"while_speaking","who":"speaking_only","corner":"bottom_right",
                "orientation":"horizontal","avatar_size":500,"opacity":0.01,"monitor":""}"#,
        )
        .unwrap();
        assert_eq!(c.mode, OverlayMode::WhileSpeaking);
        assert_eq!(c.who, OverlayWho::SpeakingOnly);
        assert_eq!(c.corner, Corner::BottomRight);
        assert_eq!(c.orientation, Orientation::Horizontal);
        let s = c.sanitized();
        assert_eq!(s.avatar_size, AVATAR_MAX);
        assert_eq!(s.opacity, OPACITY_MIN);
        assert_eq!(s.monitor, None);
    }
}
