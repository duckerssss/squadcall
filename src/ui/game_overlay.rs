//! Customizable, Discord-like in-game voice overlay.
//!
//! A transparent, click-through surface in a screen corner that lists the
//! call participants (round avatar, optional name pill, optional muted
//! badge) and rings whoever is speaking. Layout, colors and visibility rules
//! come from [`OverlayConfig`] and can change live via
//! [`GameOverlay::set_config`].
//!
//! With the `layer-shell` cargo feature and a compositor that speaks
//! wlr-layer-shell, the window is a layer surface on the OVERLAY layer with
//! an empty input region and no keyboard interactivity, so it never takes
//! focus or clicks from the game. Without it, it falls back to an
//! undecorated window that the compositor places wherever it likes.
//!
//! Everything here runs on the GTK thread; the caller guarantees that.

use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{cairo, gdk, glib};

use super::Participant;
use super::overlay_config::{
    Corner, DEFAULT_SPEAKING_COLOR, Orientation, OverlayConfig, OverlayMode, OverlayWho,
};

/// Background colors for avatars without a picture (picked by user id hash).
const PALETTE: [&str; 8] = [
    "#5865f2", "#eb459e", "#ed4245", "#f0b232", "#3ba55c", "#1abc9c", "#9b59b6", "#e67e22",
];

/// Icon names tried, in order, for the muted badge.
const MUTE_ICONS: [&str; 4] = [
    "microphone-disabled-symbolic",
    "audio-input-microphone-muted-symbolic",
    "microphone-sensitivity-muted-symbolic",
    "action-unavailable-symbolic",
];

/// Extra time after the fade before the surface is unmapped, so the last
/// frame of the fade-out is actually shown.
const HIDE_SLACK_MS: u64 = 80;

struct Entry {
    revealer: gtk::Revealer,
    root: gtk::Box,
    /// Avatar plus mute badge (badge is an overlay child so it is not clipped).
    outer: gtk::Overlay,
    /// Round, clipped avatar; carries the speaking ring (box-shadow).
    inner: gtk::Overlay,
    initial: gtk::Label,
    picture: gtk::Picture,
    mute: gtk::Image,
    name: gtk::Label,
    color_class: &'static str,
    /// Hash of the avatar bytes currently shown (None: initial shown).
    avatar_hash: Option<u64>,
    user_id: String,
}

pub struct GameOverlay {
    window: gtk::Window,
    list: gtk::Box,
    provider: gtk::CssProvider,
    display: Option<gdk::Display>,
    config: OverlayConfig,
    /// The window is a working layer surface.
    layer: bool,
    /// Connector the layer surface is currently placed on (None: default).
    applied_monitor: Option<String>,
    mute_icon: &'static str,
    roster: Vec<Participant>,
    speaking: HashSet<String>,
    entries: HashMap<String, Entry>,
    order: Vec<String>,
    master: bool,
    /// Bumped on every visibility decision; a pending delayed hide only acts
    /// if no newer decision was made.
    generation: Rc<Cell<u64>>,
}

impl GameOverlay {
    /// Create the overlay surface, hidden.
    pub fn new(config: &OverlayConfig) -> GameOverlay {
        let config = config.sanitized();

        let window = gtk::Window::new();
        window.set_title(Some("Squadcall overlay"));
        window.add_css_class("sqo-window");
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_focusable(false);
        window.set_can_focus(false);
        window.set_focus_on_click(false);
        window.set_can_target(false);
        window.set_size_request(1, 1);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        list.add_css_class("sqo-list");
        list.set_can_target(false);
        list.set_can_focus(false);
        window.set_child(Some(&list));

        let layer = init_layer(&window);
        if !layer {
            tracing::warn!(
                "game overlay: wlr-layer-shell unavailable (feature off, missing library or \
                 unsupported compositor); using a normal undecorated window that cannot be \
                 positioned, kept on top or made click-through reliably"
            );
        }

        // Click-through: an empty input region on the surface. Set again on
        // every map in case the surface was recreated.
        window.connect_realize(clear_input_region);
        window.connect_map(clear_input_region);

        let display = gdk::Display::default();
        let provider = gtk::CssProvider::new();
        let mut mute_icon = MUTE_ICONS[0];
        if let Some(display) = &display {
            gtk::style_context_add_provider_for_display(
                display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            let theme = gtk::IconTheme::for_display(display);
            if let Some(name) = MUTE_ICONS.iter().find(|n| theme.has_icon(n)) {
                mute_icon = name;
            }
        } else {
            tracing::warn!("game overlay: no default GDK display; styles not applied");
        }

        let mut overlay = GameOverlay {
            window,
            list,
            provider,
            display,
            config,
            layer,
            applied_monitor: None,
            mute_icon,
            roster: Vec::new(),
            speaking: HashSet::new(),
            entries: HashMap::new(),
            order: Vec::new(),
            master: true,
            generation: Rc::new(Cell::new(0)),
        };
        overlay.apply_config();
        overlay
    }

    /// Apply a new configuration live (position, monitor, sizes, opacity,
    /// orientation, colors, visibility rules).
    pub fn set_config(&mut self, config: &OverlayConfig) {
        let config = config.sanitized();
        if config == self.config {
            return;
        }
        self.config = config;
        self.apply_config();
    }

    /// Call participants; an empty list means "not in a call" and hides the
    /// overlay.
    pub fn set_roster(&mut self, people: &[Participant]) {
        self.roster = people.to_vec();
        self.sync_entries();
    }

    /// Ids (`Participant::id`) of the people speaking right now.
    pub fn set_speaking(&mut self, ids: &[String]) {
        let set: HashSet<String> = ids.iter().cloned().collect();
        if set == self.speaking {
            return;
        }
        self.speaking = set;
        self.refresh();
    }

    /// Master switch (e.g. a hotkey toggle). Combined with the configured
    /// mode: the overlay only shows when this is on AND the mode allows it.
    pub fn set_visible(&mut self, on: bool) {
        self.master = on;
        self.refresh();
    }

    fn apply_config(&mut self) {
        self.provider.load_from_string(&build_css(&self.config));
        self.window.set_opacity(self.config.opacity);

        let c = &self.config;
        let (h, v) = corner_align(c.corner);
        self.list.set_orientation(match c.orientation {
            Orientation::Vertical => gtk::Orientation::Vertical,
            Orientation::Horizontal => gtk::Orientation::Horizontal,
        });
        self.list.set_spacing(match c.orientation {
            Orientation::Vertical => 2,
            Orientation::Horizontal => 4,
        });
        self.list.set_halign(h);
        self.list.set_valign(v);

        if self.layer {
            self.apply_layer();
        }
        // Rebuild entries: hide_self, sizes and layout may have changed.
        self.sync_entries();
    }

    #[cfg(feature = "layer-shell")]
    fn apply_layer(&mut self) {
        use gtk4_layer_shell::{Edge, LayerShell};
        let c = &self.config;
        let top = c.corner.is_top();
        let left = c.corner.is_left();
        let w = &self.window;
        w.set_anchor(Edge::Top, top);
        w.set_anchor(Edge::Bottom, !top);
        w.set_anchor(Edge::Left, left);
        w.set_anchor(Edge::Right, !left);
        w.set_margin(Edge::Top, if top { c.margin_y } else { 0 });
        w.set_margin(Edge::Bottom, if top { 0 } else { c.margin_y });
        w.set_margin(Edge::Left, if left { c.margin_x } else { 0 });
        w.set_margin(Edge::Right, if left { 0 } else { c.margin_x });

        // Monitor: only touch it when the resolved choice changes, because
        // set_monitor remaps a mapped surface.
        let wanted = c.monitor.clone();
        let monitor = wanted.as_deref().and_then(|name| {
            let found = self.display.as_ref().and_then(|d| find_monitor(d, name));
            if found.is_none() {
                tracing::warn!("game overlay: monitor {name:?} not found; using the default");
            }
            found
        });
        let resolved = monitor
            .as_ref()
            .and_then(|m| m.connector().map(|s| s.to_string()));
        if resolved != self.applied_monitor {
            w.set_monitor(monitor.as_ref());
            self.applied_monitor = resolved;
        }
    }

    #[cfg(not(feature = "layer-shell"))]
    fn apply_layer(&mut self) {}

    /// Create / update / remove / reorder entries to match roster + config.
    fn sync_entries(&mut self) {
        let c = &self.config;
        let mut people: Vec<&Participant> = self
            .roster
            .iter()
            .filter(|p| !(c.hide_self && p.is_self))
            .collect();
        people.sort_by(|a, b| {
            b.is_self
                .cmp(&a.is_self)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        // Duplicate ids would map to one entry; keep the first.
        let mut seen = HashSet::new();
        people.retain(|p| seen.insert(p.id.as_str()));
        let ids: Vec<String> = people.iter().map(|p| p.id.clone()).collect();

        let gone: Vec<String> = self
            .entries
            .keys()
            .filter(|k| !seen.contains(k.as_str()))
            .cloned()
            .collect();
        for id in gone {
            if let Some(e) = self.entries.remove(&id) {
                self.list.remove(&e.revealer);
            }
        }

        for p in &people {
            let entry = self.entries.entry(p.id.clone()).or_insert_with(|| {
                let e = new_entry(p, self.mute_icon);
                self.list.append(&e.revealer);
                e
            });
            update_entry(entry, p, c);
            layout_entry(entry, c);
        }

        if ids != self.order {
            let mut prev: Option<gtk::Widget> = None;
            for id in &ids {
                if let Some(e) = self.entries.get(id) {
                    self.list
                        .reorder_child_after(&e.revealer, prev.as_ref());
                    prev = Some(e.revealer.clone().upcast());
                }
            }
            self.order = ids;
        }

        self.refresh();
    }

    /// Speaking rings, which entries are revealed, and whether the surface
    /// is mapped.
    fn refresh(&mut self) {
        let c = &self.config;
        let mut any_speaking = false;
        let mut any_shown = false;
        for (id, e) in &self.entries {
            let speaking = self.speaking.contains(id);
            set_class(&e.inner, "sqo-speaking", speaking);
            set_class(&e.name, "sqo-speaking", speaking);
            let shown = match c.who {
                OverlayWho::Everyone => true,
                OverlayWho::SpeakingOnly => speaking,
            };
            if e.revealer.reveals_child() != shown {
                e.revealer.set_reveal_child(shown);
            }
            any_speaking |= speaking;
            any_shown |= shown;
        }

        let in_call = !self.roster.is_empty();
        let active = self.master && in_call && c.mode != OverlayMode::Off;
        let want = active
            && match c.mode {
                OverlayMode::Always => any_shown,
                OverlayMode::WhileSpeaking => any_speaking,
                OverlayMode::Off => false,
            };

        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);

        if want {
            if !self.window.is_visible() {
                self.window.set_visible(true);
            }
            return;
        }
        if !self.window.is_visible() {
            return;
        }
        if !active || c.fade_ms == 0 {
            self.window.set_visible(false);
            return;
        }
        // Still in a call but nothing to show: let the entries fade out,
        // then unmap (a layer surface must not shrink to nothing).
        let window = self.window.clone();
        let gen_cell = self.generation.clone();
        glib::timeout_add_local_once(
            Duration::from_millis(c.fade_ms as u64 + HIDE_SLACK_MS),
            move || {
                if gen_cell.get() == generation {
                    window.set_visible(false);
                }
            },
        );
    }
}

impl Drop for GameOverlay {
    fn drop(&mut self) {
        // Cancel any pending delayed hide and tear the surface down.
        self.generation.set(self.generation.get().wrapping_add(1));
        self.window.destroy();
        if let Some(display) = &self.display {
            gtk::style_context_remove_provider_for_display(display, &self.provider);
        }
    }
}

#[cfg(feature = "layer-shell")]
fn init_layer(window: &gtk::Window) -> bool {
    use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};
    if !gtk4_layer_shell::is_supported() {
        return false;
    }
    window.init_layer_shell();
    if !window.is_layer_window() {
        return false;
    }
    window.set_namespace(Some("squadcall-overlay"));
    window.set_layer(Layer::Overlay);
    window.set_keyboard_mode(KeyboardMode::None);
    window.set_exclusive_zone(-1);
    true
}

#[cfg(not(feature = "layer-shell"))]
fn init_layer(_window: &gtk::Window) -> bool {
    false
}

#[cfg(feature = "layer-shell")]
fn find_monitor(display: &gdk::Display, connector: &str) -> Option<gdk::Monitor> {
    let monitors = display.monitors();
    (0..monitors.n_items())
        .filter_map(|i| monitors.item(i).and_downcast::<gdk::Monitor>())
        .find(|m| m.connector().is_some_and(|c| c.as_str() == connector))
}

fn clear_input_region(window: &gtk::Window) {
    if let Some(surface) = window.surface() {
        surface.set_input_region(Some(&cairo::Region::create()));
    }
}

fn set_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if w.has_css_class(class) != on {
        if on {
            w.add_css_class(class);
        } else {
            w.remove_css_class(class);
        }
    }
}

fn corner_align(corner: Corner) -> (gtk::Align, gtk::Align) {
    let h = if corner.is_left() {
        gtk::Align::Start
    } else {
        gtk::Align::End
    };
    let v = if corner.is_top() {
        gtk::Align::Start
    } else {
        gtk::Align::End
    };
    (h, v)
}

fn hash_of<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

fn color_class(user_id: &str) -> &'static str {
    const CLASSES: [&str; 8] = [
        "sqo-c0", "sqo-c1", "sqo-c2", "sqo-c3", "sqo-c4", "sqo-c5", "sqo-c6", "sqo-c7",
    ];
    CLASSES[(hash_of(user_id) % CLASSES.len() as u64) as usize]
}

/// First letter of the display name, else of the user id's localpart.
fn initial_of(p: &Participant) -> String {
    let local = p.user_id.trim_start_matches('@');
    p.name
        .chars()
        .chain(local.chars())
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".to_owned())
}

fn new_entry(p: &Participant, mute_icon: &str) -> Entry {
    let initial = gtk::Label::new(None);
    initial.add_css_class("sqo-initial");
    initial.set_xalign(0.5);
    initial.set_yalign(0.5);

    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_visible(false);

    // The picture is an overlay child, so its texture size never leaks into
    // the avatar size; the initial label (with a size request) sets it.
    let inner = gtk::Overlay::new();
    inner.add_css_class("sqo-avatar");
    let color_class = color_class(&p.user_id);
    inner.add_css_class(color_class);
    inner.set_overflow(gtk::Overflow::Hidden);
    inner.set_child(Some(&initial));
    inner.add_overlay(&picture);
    inner.set_clip_overlay(&picture, true);
    inner.set_halign(gtk::Align::Center);
    inner.set_valign(gtk::Align::Center);

    let mute = gtk::Image::from_icon_name(mute_icon);
    mute.add_css_class("sqo-mute");
    mute.set_halign(gtk::Align::End);
    mute.set_valign(gtk::Align::End);
    mute.set_visible(false);

    let outer = gtk::Overlay::new();
    outer.add_css_class("sqo-avatar-wrap");
    outer.set_child(Some(&inner));
    outer.add_overlay(&mute);
    outer.set_valign(gtk::Align::Center);
    outer.set_halign(gtk::Align::Center);

    let name = gtk::Label::new(None);
    name.add_css_class("sqo-name");
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_single_line_mode(true);
    name.set_valign(gtk::Align::Center);

    let root = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    root.add_css_class("sqo-entry");
    root.append(&outer);
    root.append(&name);

    let revealer = gtk::Revealer::new();
    revealer.add_css_class("sqo-revealer");
    revealer.set_transition_type(gtk::RevealerTransitionType::Crossfade);
    revealer.set_reveal_child(false);
    revealer.set_child(Some(&root));

    for w in [
        revealer.upcast_ref::<gtk::Widget>(),
        root.upcast_ref(),
        outer.upcast_ref(),
        inner.upcast_ref(),
        name.upcast_ref(),
    ] {
        w.set_can_target(false);
        w.set_can_focus(false);
    }

    Entry {
        revealer,
        root,
        outer,
        inner,
        initial,
        picture,
        mute,
        name,
        color_class,
        avatar_hash: None,
        user_id: p.user_id.clone(),
    }
}

/// Participant data: name, initial, avatar picture, mute badge.
fn update_entry(e: &mut Entry, p: &Participant, c: &OverlayConfig) {
    if e.user_id != p.user_id {
        e.user_id = p.user_id.clone();
        let class = color_class(&p.user_id);
        if class != e.color_class {
            e.inner.remove_css_class(e.color_class);
            e.inner.add_css_class(class);
            e.color_class = class;
        }
    }
    if e.name.text() != p.name {
        e.name.set_text(&p.name);
    }
    let initial = initial_of(p);
    if e.initial.text() != initial {
        e.initial.set_text(&initial);
    }

    let hash = p.avatar.as_deref().map(hash_of);
    if hash != e.avatar_hash {
        let texture = p.avatar.as_deref().and_then(|bytes| {
            gdk::Texture::from_bytes(&glib::Bytes::from(bytes))
                .map_err(|err| {
                    tracing::debug!("game overlay: avatar of {} not decodable: {err}", p.user_id)
                })
                .ok()
        });
        e.picture.set_paintable(texture.as_ref());
        e.picture.set_visible(texture.is_some());
        e.initial.set_opacity(if texture.is_some() { 0.0 } else { 1.0 });
        e.avatar_hash = hash;
    }

    e.mute.set_visible(c.show_mute_icons && p.muted);
    let tip = if p.muted {
        format!("{} (muted)", p.name)
    } else {
        p.name.clone()
    };
    e.root.set_tooltip_text(Some(&tip));
}

/// Config-driven layout: sizes, orientation, alignment, name visibility.
fn layout_entry(e: &Entry, c: &OverlayConfig) {
    let size = c.avatar_size;
    e.initial.set_size_request(size, size);
    e.revealer.set_transition_duration(c.fade_ms);
    e.name.set_visible(c.show_names);

    let left = c.corner.is_left();
    let (h, v) = corner_align(c.corner);
    match c.orientation {
        Orientation::Vertical => {
            e.root.set_orientation(gtk::Orientation::Horizontal);
            e.revealer.set_halign(h);
            e.revealer.set_valign(gtk::Align::Fill);
            e.name.set_max_width_chars(20);
            e.name.set_xalign(if left { 0.0 } else { 1.0 });
            e.name.set_halign(gtk::Align::Fill);
            // Avatar on the screen-edge side.
            if left {
                e.root.reorder_child_after(&e.name, Some(&e.outer));
            } else {
                e.root.reorder_child_after(&e.outer, Some(&e.name));
            }
        }
        Orientation::Horizontal => {
            e.root.set_orientation(gtk::Orientation::Vertical);
            e.revealer.set_halign(gtk::Align::Fill);
            e.revealer.set_valign(v);
            e.name.set_max_width_chars(10);
            e.name.set_xalign(0.5);
            e.name.set_halign(gtk::Align::Center);
            // Names toward the screen center.
            if c.corner.is_top() {
                e.root.reorder_child_after(&e.name, Some(&e.outer));
            } else {
                e.root.reorder_child_after(&e.outer, Some(&e.name));
            }
        }
    }
}

/// A GDK-parsed color as `(r, g, b)` in 0..=255, falling back to the
/// default speaking color for anything GDK cannot parse.
fn parse_color(s: &str) -> (u8, u8, u8) {
    let rgba = gdk::RGBA::parse(s.trim())
        .or_else(|_| {
            tracing::warn!("game overlay: invalid speaking_color {s:?}; using default");
            gdk::RGBA::parse(DEFAULT_SPEAKING_COLOR)
        })
        .unwrap_or(gdk::RGBA::GREEN);
    let to = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u8;
    (to(rgba.red()), to(rgba.green()), to(rgba.blue()))
}

fn build_css(c: &OverlayConfig) -> String {
    let size = c.avatar_size;
    let ring = ((size + 6) / 12).max(2);
    let glow = ring * 2;
    let pad = ring + glow / 2;
    let initial_px = (size * 45 / 100).max(8);
    let name_px = (size * 2 / 5).clamp(10, 18);
    let mute_px = (size * 3 / 10).clamp(8, 24);
    let fade = c.fade_ms;
    let (r, g, b) = parse_color(&c.speaking_color);

    let mut css = format!(
        "
window.sqo-window,
window.sqo-window.background {{
  background: none;
  background-color: transparent;
  box-shadow: none;
  border: none;
}}
.sqo-list {{ padding: 2px; }}
.sqo-entry {{ background: none; }}
.sqo-avatar {{
  border-radius: 9999px;
  margin: {pad}px;
  box-shadow: 0 0 0 0 rgba({r},{g},{b},0), 0 0 0 0 rgba({r},{g},{b},0);
  transition: box-shadow {fade}ms ease-out;
}}
.sqo-avatar.sqo-speaking {{
  box-shadow: 0 0 0 {ring}px rgba({r},{g},{b},1), 0 0 {glow}px {ring}px rgba({r},{g},{b},0.55);
}}
.sqo-initial {{
  color: #ffffff;
  font-weight: 700;
  font-size: {initial_px}px;
}}
.sqo-name {{
  background-color: rgba(17,18,20,0.72);
  color: #dbdee1;
  border-radius: 9999px;
  padding: 2px 8px;
  font-weight: 600;
  font-size: {name_px}px;
  transition: color {fade}ms ease-out;
}}
.sqo-name.sqo-speaking {{ color: #ffffff; }}
.sqo-mute {{
  background-color: #da373c;
  color: #ffffff;
  border-radius: 9999px;
  padding: 2px;
  -gtk-icon-size: {mute_px}px;
  box-shadow: 0 0 0 2px rgba(17,18,20,0.9);
}}
"
    );
    for (i, color) in PALETTE.iter().enumerate() {
        css.push_str(&format!(".sqo-avatar.sqo-c{i} {{ background-color: {color}; }}\n"));
    }
    css
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_mentions_config_values() {
        let c = OverlayConfig {
            fade_ms: 321,
            avatar_size: 48,
            ..OverlayConfig::default()
        };
        let css = build_css(&c);
        assert!(css.contains("321ms"));
        assert!(css.contains("sqo-c7"));
    }

    #[test]
    fn initials() {
        let p = Participant {
            id: "x".into(),
            user_id: "@steve:example.org".into(),
            name: "".into(),
            avatar: None,
            muted: false,
            camera: false,
            sharing: false,
            is_self: false,
        };
        assert_eq!(initial_of(&p), "S");
        let p = Participant { name: "  émile".into(), ..p };
        assert_eq!(initial_of(&p), "É");
    }
}
