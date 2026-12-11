//! Floating call panel: lobby view (who is in the call + Join) and call
//! view (participant cards with speaking rings, video stage + tiles, self
//! camera preview, control bar).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gdk, glib};
use tokio::sync::mpsc::UnboundedSender;

use super::{Avatar, Participant, UiAction, set_class};

const WIDTH: i32 = 360;
const STAGE_HEIGHT: i32 = 188;
const TILE_W: i32 = 112;
const TILE_H: i32 = 63;
/// A TogglePanel this soon after a focus-loss hide is the same click that
/// caused the focus loss (tray icon), so it must not re-open the panel.
const TOGGLE_DEBOUNCE: Duration = Duration::from_millis(400);

/// Video source key: (participant id, is screen share).
type VKey = (String, bool);

struct Card {
    root: gtk::Box,
    avatar: Avatar,
    name: gtk::Label,
    you: gtk::Label,
    mic: gtk::Image,
    cam: gtk::Image,
    scr: gtk::Image,
}

struct Tile {
    root: gtk::Overlay,
    picture: gtk::Picture,
    tag: gtk::Label,
}

pub(super) struct Panel {
    me: Weak<RefCell<Panel>>,
    actions: UnboundedSender<UiAction>,
    window: gtk::Window,
    stack: gtk::Stack,

    lobby_title: gtk::Label,
    lobby_sub: gtk::Label,
    lobby_avatars: gtk::FlowBox,
    lobby_empty: gtk::Label,

    call_title: gtk::Label,
    call_sub: gtk::Label,
    overlay_btn: gtk::Button,
    stage: gtk::Overlay,
    stage_pic: gtk::Picture,
    stage_tag: gtk::Label,
    tiles_scroll: gtk::ScrolledWindow,
    tiles_box: gtk::Box,
    self_tile: Tile,
    list: gtk::Box,

    mute_btn: gtk::Button,
    deafen_btn: gtk::Button,
    cam_btn: gtk::Button,
    share_btn: gtk::Button,
    audio_btn: gtk::Button,
    audio_pop: gtk::Popover,
    audio_list: gtk::Box,

    people: Vec<Participant>,
    cards: HashMap<String, Card>,
    order: Vec<String>,
    speaking: HashSet<String>,
    textures: HashMap<VKey, gdk::Texture>,
    tiles: HashMap<VKey, Tile>,
    stage_key: Option<VKey>,
    pinned: bool,

    in_call: bool,
    muted: bool,
    deafened: bool,
    camera: bool,
    sharing: bool,
    sharing_audio: Option<String>,
    audio_apps: Option<Vec<(u32, String)>>,
    overlay_on: bool,
    last_focus_hide: Option<Instant>,
}

fn label(class: &str) -> gtk::Label {
    let l = gtk::Label::new(None);
    l.add_css_class(class);
    l.set_xalign(0.0);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l
}

fn round_button(icon: &str, tooltip: &str, class: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.add_css_class(class);
    b.set_tooltip_text(Some(tooltip));
    b.set_focus_on_click(false);
    b.set_valign(gtk::Align::Center);
    b
}

/// A picture that fills `base` without its texture size leaking into the
/// layout: GtkOverlay sizes itself from the main child only.
fn video_box(w: i32, h: i32, class: &str) -> (gtk::Overlay, gtk::Picture, gtk::Label) {
    let base = gtk::Box::new(gtk::Orientation::Vertical, 0);
    base.set_size_request(w, h);
    let root = gtk::Overlay::new();
    root.add_css_class(class);
    root.set_overflow(gtk::Overflow::Hidden);
    root.set_child(Some(&base));

    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_can_shrink(true);
    picture.set_halign(gtk::Align::Fill);
    picture.set_valign(gtk::Align::Fill);
    root.add_overlay(&picture);
    root.set_clip_overlay(&picture, true);

    let tag = gtk::Label::new(None);
    tag.add_css_class("sc-tag");
    tag.set_halign(gtk::Align::Start);
    tag.set_valign(gtk::Align::End);
    tag.set_ellipsize(gtk::pango::EllipsizeMode::End);
    tag.set_max_width_chars(14);
    root.add_overlay(&tag);
    (root, picture, tag)
}

impl Panel {
    pub(super) fn new(actions: UnboundedSender<UiAction>, layer: bool) -> Rc<RefCell<Panel>> {
        let window = gtk::Window::new();
        window.set_title(Some("Squadcall"));
        window.add_css_class("sc-panel");
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_default_size(WIDTH, -1);
        if layer {
            init_layer(&window);
        }

        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.add_css_class("sc-root");
        root.set_size_request(WIDTH, -1);

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(150);
        stack.set_vhomogeneous(false);
        stack.set_interpolate_size(true);
        root.append(&stack);
        window.set_child(Some(&root));

        // ---------------- lobby ----------------
        let lobby = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let lobby_title = label("sc-title");
        let lobby_sub = label("sc-sub");
        let lobby_avatars = gtk::FlowBox::new();
        lobby_avatars.set_selection_mode(gtk::SelectionMode::None);
        lobby_avatars.set_max_children_per_line(7);
        lobby_avatars.set_min_children_per_line(1);
        lobby_avatars.set_row_spacing(2);
        lobby_avatars.set_column_spacing(2);
        lobby_avatars.set_can_target(true);
        lobby_avatars.set_halign(gtk::Align::Start);
        let lobby_empty = label("sc-empty");
        lobby_empty.set_text("Nobody is in the call");
        let join = gtk::Button::with_label("Join");
        join.add_css_class("sc-join");
        join.set_tooltip_text(Some("Join the call"));
        {
            let actions = actions.clone();
            join.connect_clicked(move |_| {
                let _ = actions.send(UiAction::Join);
            });
        }
        let lobby_head = gtk::Box::new(gtk::Orientation::Vertical, 2);
        lobby_head.append(&lobby_title);
        lobby_head.append(&lobby_sub);
        lobby.append(&lobby_head);
        lobby.append(&lobby_avatars);
        lobby.append(&lobby_empty);
        lobby.append(&join);
        stack.add_named(&lobby, Some("lobby"));

        // ---------------- call ----------------
        let call = gtk::Box::new(gtk::Orientation::Vertical, 10);

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
        titles.set_hexpand(true);
        let call_title = label("sc-title");
        let call_sub = label("sc-sub");
        titles.append(&call_title);
        titles.append(&call_sub);
        let overlay_btn = round_button("view-pin-symbolic", "Show speaking overlay", "sc-icon");
        {
            let actions = actions.clone();
            overlay_btn.connect_clicked(move |_| {
                let _ = actions.send(UiAction::ToggleOverlay);
            });
        }
        head.append(&titles);
        head.append(&overlay_btn);
        call.append(&head);

        let (stage, stage_pic, stage_tag) = video_box(-1, STAGE_HEIGHT, "sc-stage");
        stage.set_hexpand(true);
        stage.set_visible(false);
        call.append(&stage);

        let tiles_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let tiles_scroll = gtk::ScrolledWindow::new();
        tiles_scroll.add_css_class("sc-scroll");
        tiles_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        tiles_scroll.set_propagate_natural_height(true);
        tiles_scroll.set_child(Some(&tiles_box));
        tiles_scroll.set_visible(false);
        call.append(&tiles_scroll);

        let (self_root, self_pic, self_tag) = video_box(TILE_W, TILE_H, "sc-tile");
        self_root.add_css_class("self");
        self_tag.set_text("You");
        self_root.set_visible(false);
        self_root.set_tooltip_text(Some("Your camera preview"));
        tiles_box.append(&self_root);
        let self_tile = Tile {
            root: self_root,
            picture: self_pic,
            tag: self_tag,
        };

        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let list_scroll = gtk::ScrolledWindow::new();
        list_scroll.add_css_class("sc-scroll");
        list_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        list_scroll.set_propagate_natural_height(true);
        list_scroll.set_max_content_height(280);
        list_scroll.set_child(Some(&list));
        call.append(&list_scroll);

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("sc-bar");
        bar.set_halign(gtk::Align::Center);
        let mute_btn = round_button("audio-input-microphone-symbolic", "Mute", "sc-ctl");
        let deafen_btn = round_button("audio-headphones-symbolic", "Deafen", "sc-ctl");
        let cam_btn = round_button("camera-web-symbolic", "Turn on camera", "sc-ctl");
        let share_btn = round_button("video-display-symbolic", "Share screen", "sc-ctl");
        let audio_btn = round_button("audio-x-generic-symbolic", "Share app audio", "sc-ctl");
        let leave_btn = round_button("call-stop-symbolic", "Leave call", "sc-leave");
        for (btn, action) in [
            (&mute_btn, UiAction::ToggleMute),
            (&deafen_btn, UiAction::ToggleDeafen),
            (&cam_btn, UiAction::ToggleCamera),
            (&share_btn, UiAction::ToggleScreenShare),
            (&leave_btn, UiAction::Leave),
        ] {
            let actions = actions.clone();
            btn.connect_clicked(move |_| {
                let _ = actions.send(action.clone());
            });
        }
        for b in [
            &mute_btn,
            &deafen_btn,
            &cam_btn,
            &share_btn,
            &audio_btn,
            &leave_btn,
        ] {
            bar.append(b);
        }
        call.append(&bar);
        stack.add_named(&call, Some("call"));
        stack.set_visible_child_name("lobby");

        let audio_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let audio_pop = gtk::Popover::new();
        audio_pop.add_css_class("sc-pop");
        audio_pop.set_has_arrow(false);
        audio_pop.set_position(gtk::PositionType::Top);
        audio_pop.set_child(Some(&audio_list));
        audio_pop.set_parent(&audio_btn);

        let panel = Rc::new_cyclic(|me: &Weak<RefCell<Panel>>| {
            RefCell::new(Panel {
                me: me.clone(),
                actions: actions.clone(),
                window: window.clone(),
                stack,
                lobby_title,
                lobby_sub,
                lobby_avatars,
                lobby_empty,
                call_title,
                call_sub,
                overlay_btn,
                stage,
                stage_pic,
                stage_tag,
                tiles_scroll,
                tiles_box,
                self_tile,
                list,
                mute_btn,
                deafen_btn,
                cam_btn,
                share_btn,
                audio_btn: audio_btn.clone(),
                audio_pop,
                audio_list,
                people: Vec::new(),
                cards: HashMap::new(),
                order: Vec::new(),
                speaking: HashSet::new(),
                textures: HashMap::new(),
                tiles: HashMap::new(),
                stage_key: None,
                pinned: false,
                in_call: false,
                muted: false,
                deafened: false,
                camera: false,
                sharing: false,
                sharing_audio: None,
                audio_apps: None,
                overlay_on: false,
                last_focus_hide: None,
            })
        });

        // Share-audio picker.
        {
            let weak = Rc::downgrade(&panel);
            audio_btn.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.borrow_mut().open_audio_picker();
                }
            });
        }

        // Escape hides.
        {
            let weak = Rc::downgrade(&panel);
            let keys = gtk::EventControllerKey::new();
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    if let Some(p) = weak.upgrade() {
                        if let Ok(mut p) = p.try_borrow_mut() {
                            p.hide(true);
                        }
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            window.add_controller(keys);
        }

        // Focus leaving hides (checked after a short delay so popovers and
        // transient focus juggling do not count).
        {
            let weak = Rc::downgrade(&panel);
            window.connect_is_active_notify(move |w| {
                if w.is_active() {
                    return;
                }
                let weak = weak.clone();
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    let Some(p) = weak.upgrade() else { return };
                    let Ok(mut p) = p.try_borrow_mut() else {
                        return;
                    };
                    if p.window.is_visible()
                        && !p.window.is_active()
                        && !p.audio_pop.is_visible()
                    {
                        p.hide(true);
                    }
                });
            });
        }

        // Window-manager close (fallback window): hide, never destroy.
        {
            let weak = Rc::downgrade(&panel);
            window.connect_close_request(move |_| {
                if let Some(p) = weak.upgrade() {
                    if let Ok(mut p) = p.try_borrow_mut() {
                        p.hide(true);
                    }
                }
                glib::Propagation::Stop
            });
        }

        panel.borrow().update_controls();
        panel
    }

    // ------------------------------------------------------------------
    // visibility
    // ------------------------------------------------------------------

    pub(super) fn show(&mut self) {
        self.last_focus_hide = None;
        self.window.present();
    }

    /// `by_user`: hidden by Escape / focus loss / close, reported as
    /// `UiAction::PanelHidden`. Hides requested by the app are not reported.
    pub(super) fn hide(&mut self, by_user: bool) {
        if !self.window.is_visible() {
            return;
        }
        self.audio_pop.popdown();
        self.window.set_visible(false);
        if by_user {
            self.last_focus_hide = Some(Instant::now());
            let _ = self.actions.send(UiAction::PanelHidden);
        }
    }

    pub(super) fn toggle(&mut self) {
        if self.window.is_visible() {
            self.hide(false);
            return;
        }
        if let Some(t) = self.last_focus_hide.take() {
            if t.elapsed() < TOGGLE_DEBOUNCE {
                return;
            }
        }
        self.show();
    }

    // ------------------------------------------------------------------
    // lobby
    // ------------------------------------------------------------------

    pub(super) fn lobby(&mut self, room: &str, people: &[Participant]) {
        if self.in_call {
            self.clear_call();
        }
        self.in_call = false;
        self.lobby_title.set_text(room);
        self.lobby_sub.set_text(&match people.len() {
            0 => "Voice channel".to_string(),
            1 => "1 person in the call".to_string(),
            n => format!("{n} people in the call"),
        });
        while let Some(child) = self.lobby_avatars.first_child() {
            self.lobby_avatars.remove(&child);
        }
        for p in people {
            let av = Avatar::new(40);
            av.set(p);
            av.root.set_tooltip_text(Some(&p.name));
            self.lobby_avatars.append(&av.root);
        }
        self.lobby_avatars.set_visible(!people.is_empty());
        self.lobby_empty.set_visible(people.is_empty());
        self.stack.set_visible_child_name("lobby");
        self.update_controls();
    }

    fn clear_call(&mut self) {
        for (_, card) in self.cards.drain() {
            self.list.remove(&card.root);
        }
        for (_, tile) in self.tiles.drain() {
            self.tiles_box.remove(&tile.root);
        }
        self.order.clear();
        self.people.clear();
        self.textures.clear();
        self.speaking.clear();
        self.stage_key = None;
        self.pinned = false;
        self.camera = false;
        self.sharing = false;
        self.sharing_audio = None;
        self.self_tile.picture.set_paintable(gdk::Paintable::NONE);
        self.refresh_video();
    }

    // ------------------------------------------------------------------
    // call roster
    // ------------------------------------------------------------------

    pub(super) fn roster(&mut self, room: &str, people: &[Participant]) {
        self.in_call = true;
        self.call_title.set_text(room);
        self.call_sub.set_text(&match people.len() {
            1 => "1 connected".to_string(),
            n => format!("{n} connected"),
        });

        // Someone just started sharing: show it on the stage.
        let new_share = people
            .iter()
            .find(|p| {
                !p.is_self
                    && p.sharing
                    && !self
                        .people
                        .iter()
                        .any(|old| old.id == p.id && old.sharing)
            })
            .map(|p| p.id.clone());

        let ids: Vec<String> = people.iter().map(|p| p.id.clone()).collect();
        let gone: Vec<String> = self
            .cards
            .keys()
            .filter(|k| !ids.contains(k))
            .cloned()
            .collect();
        for id in gone {
            if let Some(card) = self.cards.remove(&id) {
                self.list.remove(&card.root);
            }
        }
        for p in people {
            if !self.cards.contains_key(&p.id) {
                let card = self.new_card(&p.id);
                self.list.append(&card.root);
                self.cards.insert(p.id.clone(), card);
            }
            let card = &self.cards[&p.id];
            card.avatar.set(p);
            if card.name.text() != p.name {
                card.name.set_text(&p.name);
            }
            card.you.set_visible(p.is_self);
            card.mic.set_visible(p.muted);
            card.cam.set_visible(p.camera);
            card.scr.set_visible(p.sharing);
            let has_video = !p.is_self && (p.camera || p.sharing);
            set_class(&card.root, "has-video", has_video);
            card.root.set_tooltip_text(if has_video {
                Some("Click to watch")
            } else {
                None
            });
        }
        if ids != self.order {
            for id in ids.iter().rev() {
                if let Some(card) = self.cards.get(id) {
                    self.list
                        .reorder_child_after(&card.root, None::<&gtk::Widget>);
                }
            }
            self.order = ids;
        }
        self.people = people.to_vec();

        if let Some(id) = new_share {
            self.stage_key = Some((id, true));
            self.pinned = false;
        }
        self.refresh_video();
        let speaking = std::mem::take(&mut self.speaking);
        self.speaking(&speaking);
        self.stack.set_visible_child_name("call");
        self.update_controls();
    }

    fn new_card(&self, id: &str) -> Card {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        root.add_css_class("sc-card");

        let avatar = Avatar::new(48);
        let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
        texts.set_hexpand(true);
        texts.set_valign(gtk::Align::Center);
        let name = label("sc-name");
        let you = label("sc-you");
        you.set_text("You");
        texts.append(&name);
        texts.append(&you);

        let flags = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        flags.set_valign(gtk::Align::Center);
        let flag = |icon: &str, tip: &str, extra: &str| {
            let i = gtk::Image::from_icon_name(icon);
            i.add_css_class("sc-flag");
            if !extra.is_empty() {
                i.add_css_class(extra);
            }
            i.set_tooltip_text(Some(tip));
            i.set_visible(false);
            i
        };
        let mic = flag("microphone-sensitivity-muted-symbolic", "Muted", "red");
        let cam = flag("camera-web-symbolic", "Camera on", "");
        let scr = flag("video-display-symbolic", "Sharing screen", "live");
        flags.append(&scr);
        flags.append(&cam);
        flags.append(&mic);

        root.append(&avatar.root);
        root.append(&texts);
        root.append(&flags);

        let click = gtk::GestureClick::new();
        {
            let weak = self.me.clone();
            let id = id.to_owned();
            click.connect_released(move |_, _, _, _| {
                if let Some(p) = weak.upgrade() {
                    if let Ok(mut p) = p.try_borrow_mut() {
                        p.card_clicked(&id);
                    }
                }
            });
        }
        root.add_controller(click);

        Card {
            root,
            avatar,
            name,
            you,
            mic,
            cam,
            scr,
        }
    }

    pub(super) fn speaking(&mut self, ids: &HashSet<String>) {
        self.speaking = ids.clone();
        for (id, card) in &self.cards {
            let on = ids.contains(id);
            card.avatar.set_speaking(on);
            set_class(&card.root, "speaking-card", on);
        }
    }

    // ------------------------------------------------------------------
    // video
    // ------------------------------------------------------------------

    /// Remote video sources currently announced by the roster; screen
    /// shares first so they win the stage by default.
    fn sources(&self) -> Vec<VKey> {
        let mut v: Vec<VKey> = Vec::new();
        for p in self.people.iter().filter(|p| !p.is_self && p.sharing) {
            v.push((p.id.clone(), true));
        }
        for p in self.people.iter().filter(|p| !p.is_self && p.camera) {
            v.push((p.id.clone(), false));
        }
        v
    }

    fn source_label(&self, key: &VKey) -> String {
        let name = self
            .people
            .iter()
            .find(|p| p.id == key.0)
            .map(|p| p.name.as_str())
            .unwrap_or("Unknown");
        if key.1 {
            format!("{name} \u{2022} screen")
        } else {
            name.to_owned()
        }
    }

    fn card_clicked(&mut self, id: &str) {
        let Some(p) = self.people.iter().find(|p| p.id == id) else {
            return;
        };
        if p.is_self {
            return;
        }
        let key = match (p.sharing, p.camera) {
            // Both: clicking again flips between screen and camera.
            (true, true) => {
                let on_screen = self.stage_key.as_ref() == Some(&(id.to_owned(), true));
                (id.to_owned(), !on_screen)
            }
            (true, false) => (id.to_owned(), true),
            (false, true) => (id.to_owned(), false),
            (false, false) => return,
        };
        self.pin(key);
    }

    fn pin(&mut self, key: VKey) {
        self.stage_key = Some(key);
        self.pinned = true;
        self.refresh_video();
    }

    pub(super) fn frame(&mut self, key: VKey, tex: gdk::Texture) {
        if !self.in_call || !self.sources().contains(&key) {
            return;
        }
        if self.stage_key.as_ref() == Some(&key) {
            self.stage_pic.set_paintable(Some(&tex));
        } else if let Some(tile) = self.tiles.get(&key) {
            tile.picture.set_paintable(Some(&tex));
        }
        self.textures.insert(key, tex);
    }

    pub(super) fn self_preview(&mut self, tex: gdk::Texture) {
        if self.camera {
            self.self_tile.picture.set_paintable(Some(&tex));
        }
    }

    fn refresh_video(&mut self) {
        let sources = self.sources();
        self.textures.retain(|k, _| sources.contains(k));
        if let Some(k) = &self.stage_key {
            if !sources.contains(k) {
                self.stage_key = None;
                self.pinned = false;
            }
        }
        if self.stage_key.is_none() {
            self.stage_key = sources.first().cloned();
        }

        match self.stage_key.clone() {
            Some(k) => {
                self.stage_pic.set_paintable(self.textures.get(&k));
                self.stage_tag.set_text(&self.source_label(&k));
                self.stage.set_visible(true);
            }
            None => {
                self.stage_pic.set_paintable(gdk::Paintable::NONE);
                self.stage.set_visible(false);
            }
        }

        let want: Vec<VKey> = sources
            .into_iter()
            .filter(|k| Some(k) != self.stage_key.as_ref())
            .collect();
        let stale: Vec<VKey> = self
            .tiles
            .keys()
            .filter(|k| !want.contains(k))
            .cloned()
            .collect();
        for k in stale {
            if let Some(tile) = self.tiles.remove(&k) {
                self.tiles_box.remove(&tile.root);
            }
        }
        for k in &want {
            if !self.tiles.contains_key(k) {
                let tile = self.new_tile(k.clone());
                self.tiles_box.append(&tile.root);
                self.tiles.insert(k.clone(), tile);
            }
            let tile = &self.tiles[k];
            tile.picture.set_paintable(self.textures.get(k));
            tile.tag.set_text(&self.source_label(k));
        }

        self.self_tile.root.set_visible(self.in_call && self.camera);
        if !self.camera {
            self.self_tile.picture.set_paintable(gdk::Paintable::NONE);
        }
        self.tiles_scroll
            .set_visible(self.in_call && (!want.is_empty() || self.camera));

        let stage_id = self.stage_key.as_ref().map(|k| k.0.clone());
        for (id, card) in &self.cards {
            set_class(&card.root, "selected", stage_id.as_deref() == Some(id));
        }
    }

    fn new_tile(&self, key: VKey) -> Tile {
        let (root, picture, tag) = video_box(TILE_W, TILE_H, "sc-tile");
        root.set_tooltip_text(Some("Show on stage"));
        let click = gtk::GestureClick::new();
        {
            let weak = self.me.clone();
            click.connect_released(move |_, _, _, _| {
                if let Some(p) = weak.upgrade() {
                    if let Ok(mut p) = p.try_borrow_mut() {
                        p.pin(key.clone());
                    }
                }
            });
        }
        root.add_controller(click);
        Tile { root, picture, tag }
    }

    // ------------------------------------------------------------------
    // controls
    // ------------------------------------------------------------------

    pub(super) fn set_muted(&mut self, v: bool) {
        self.muted = v;
        self.update_controls();
    }

    pub(super) fn set_deafened(&mut self, v: bool) {
        self.deafened = v;
        self.update_controls();
    }

    pub(super) fn set_camera(&mut self, v: bool) {
        self.camera = v;
        self.update_controls();
        self.refresh_video();
    }

    pub(super) fn set_sharing(&mut self, v: bool) {
        self.sharing = v;
        self.update_controls();
    }

    pub(super) fn set_sharing_audio(&mut self, v: Option<String>) {
        self.sharing_audio = v;
        self.update_controls();
        if self.audio_pop.is_visible() {
            self.fill_audio_list();
        }
    }

    pub(super) fn set_overlay(&mut self, on: bool) {
        self.overlay_on = on;
        self.update_controls();
    }

    fn update_controls(&self) {
        let b = &self.mute_btn;
        b.set_icon_name(if self.muted {
            "microphone-sensitivity-muted-symbolic"
        } else {
            "audio-input-microphone-symbolic"
        });
        b.set_tooltip_text(Some(if self.muted { "Unmute" } else { "Mute" }));
        set_class(b, "off", self.muted);

        let b = &self.deafen_btn;
        b.set_icon_name(if self.deafened {
            "audio-volume-muted-symbolic"
        } else {
            "audio-headphones-symbolic"
        });
        b.set_tooltip_text(Some(if self.deafened { "Undeafen" } else { "Deafen" }));
        set_class(b, "off", self.deafened);

        let b = &self.cam_btn;
        b.set_tooltip_text(Some(if self.camera {
            "Turn off camera"
        } else {
            "Turn on camera"
        }));
        set_class(b, "on", self.camera);

        let b = &self.share_btn;
        b.set_tooltip_text(Some(if self.sharing {
            "Stop sharing screen"
        } else {
            "Share screen"
        }));
        set_class(b, "on", self.sharing);

        let b = &self.audio_btn;
        let tip = match &self.sharing_audio {
            Some(name) => format!("Sharing audio: {name}"),
            None => "Share app audio".to_string(),
        };
        b.set_tooltip_text(Some(&tip));
        set_class(b, "on", self.sharing_audio.is_some());

        let b = &self.overlay_btn;
        b.set_tooltip_text(Some(if self.overlay_on {
            "Hide speaking overlay"
        } else {
            "Show speaking overlay"
        }));
        set_class(b, "on", self.overlay_on);
    }

    // ------------------------------------------------------------------
    // share-audio picker
    // ------------------------------------------------------------------

    fn open_audio_picker(&mut self) {
        self.audio_apps = None;
        let _ = self.actions.send(UiAction::WantAudioApps);
        self.fill_audio_list();
        self.audio_pop.popup();
    }

    pub(super) fn audio_apps(&mut self, apps: &[(u32, String)]) {
        self.audio_apps = Some(apps.to_vec());
        if self.audio_pop.is_visible() {
            self.fill_audio_list();
        }
    }

    fn fill_audio_list(&self) {
        while let Some(child) = self.audio_list.first_child() {
            self.audio_list.remove(&child);
        }
        let head = |text: &str| {
            let l = label("sc-pop-head");
            l.set_text(text);
            l
        };
        let item = |text: &str, danger: bool, action: UiAction| {
            let b = gtk::Button::with_label(text);
            b.add_css_class("sc-pop-item");
            if danger {
                b.add_css_class("danger");
            }
            if let Some(l) = b.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
                l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                l.set_max_width_chars(28);
            }
            let actions = self.actions.clone();
            let pop = self.audio_pop.clone();
            b.connect_clicked(move |_| {
                let _ = actions.send(action.clone());
                pop.popdown();
            });
            b
        };

        if let Some(name) = &self.sharing_audio {
            self.audio_list
                .append(&head(&format!("SHARING: {}", name.to_uppercase())));
            self.audio_list
                .append(&item("Stop sharing audio", true, UiAction::ShareAudio(None)));
        }
        self.audio_list.append(&head("SHARE APP AUDIO"));
        match &self.audio_apps {
            None => {
                let l = label("sc-sub");
                l.set_text("Looking for apps\u{2026}");
                l.set_margin_start(10);
                l.set_margin_bottom(4);
                self.audio_list.append(&l);
            }
            Some(apps) if apps.is_empty() => {
                let l = label("sc-sub");
                l.set_text("No apps are playing audio");
                l.set_margin_start(10);
                l.set_margin_bottom(4);
                self.audio_list.append(&l);
            }
            Some(apps) => {
                for (idx, name) in apps {
                    self.audio_list
                        .append(&item(name, false, UiAction::ShareAudio(Some(*idx))));
                }
            }
        }
    }
}

#[cfg(feature = "layer-shell")]
fn init_layer(window: &gtk::Window) {
    use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
    window.init_layer_shell();
    if !window.is_layer_window() {
        tracing::warn!("panel: layer-shell init failed, using a normal window");
        return;
    }
    window.set_namespace(Some("squadcall-panel"));
    window.set_layer(Layer::Top);
    window.set_keyboard_mode(KeyboardMode::OnDemand);
    // Exclusive zone 0: stay clear of the bar's exclusive zone, then 8px.
    window.set_exclusive_zone(0);
    window.set_anchor(Edge::Top, true);
    window.set_anchor(Edge::Right, true);
    window.set_margin(Edge::Top, 8);
    window.set_margin(Edge::Right, 8);
}

#[cfg(not(feature = "layer-shell"))]
fn init_layer(_window: &gtk::Window) {}
