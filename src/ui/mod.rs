//! Native call UI: a floating panel (lobby / call view with participant
//! avatars, video stage, self preview and controls) and an optional
//! always-on-top "who is speaking" overlay.
//!
//! GTK runs on one dedicated, process-lifetime std::thread (GTK may only be
//! initialized once, on one thread). The tokio side sends `UiMsg`s through a
//! std mpsc channel that the GTK thread drains every ~30 ms with
//! `glib::timeout_add_local`; only the newest video frame per source survives
//! a tick, so a busy UI drops frames instead of lagging. User actions go back
//! as `UiAction`s on a tokio unbounded channel.
//!
//! With the `layer-shell` cargo feature and a compositor that speaks
//! wlr-layer-shell, both windows are layer surfaces (panel anchored top-right,
//! overlay top-left on the OVERLAY layer). Otherwise they fall back to plain
//! undecorated windows that the window manager places.
#![allow(dead_code)]

pub mod game_overlay;
mod model;
pub mod overlay_config;
mod panel;

pub use model::{Participant, UiAction, UiMsg};

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use gtk::prelude::*;
use gtk::{gdk, glib};
use tokio::sync::mpsc::UnboundedSender;

const POLL: Duration = Duration::from_millis(30);
const CSS: &str = include_str!("style.css");

static STARTED: AtomicBool = AtomicBool::new(false);

/// Handle to the UI thread. Dropping it shuts the UI down.
pub struct Ui {
    tx: mpsc::Sender<UiMsg>,
}

impl Ui {
    pub fn send(&self, msg: UiMsg) {
        let _ = self.tx.send(msg);
    }
}

/// Spawn the GTK thread (once per process). The panel starts hidden.
pub fn start(actions: UnboundedSender<UiAction>) -> anyhow::Result<Ui> {
    if STARTED.swap(true, Ordering::SeqCst) {
        return Err(anyhow!("call UI already started"));
    }
    let (tx, rx) = mpsc::channel::<UiMsg>();
    let (ack_tx, ack_rx) = mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("squadcall-ui".into())
        .spawn(move || gtk_main(rx, actions, ack_tx))
        .context("spawning UI thread")?;
    match ack_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => Ok(Ui { tx }),
        Ok(Err(e)) => {
            STARTED.store(false, Ordering::SeqCst);
            Err(anyhow!("call UI: {e}"))
        }
        Err(_) => Err(anyhow!("call UI thread did not respond")),
    }
}

fn gtk_main(
    rx: mpsc::Receiver<UiMsg>,
    actions: UnboundedSender<UiAction>,
    ack: mpsc::Sender<Result<(), String>>,
) {
    if let Err(e) = gtk::init() {
        let _ = ack.send(Err(format!("GTK init failed: {e}")));
        return;
    }
    install_css();

    let layer = layer_shell_supported();
    if !layer {
        tracing::warn!(
            "wlr-layer-shell unavailable (feature off, missing library or unsupported \
             compositor): call panel and overlay use normal undecorated windows"
        );
    }

    let panel = panel::Panel::new(actions.clone(), layer);
    let _ = layer;
    let overlay = std::rc::Rc::new(RefCell::new(game_overlay::GameOverlay::new(
        &overlay_config::OverlayConfig::default(),
    )));
    let _ = ack.send(Ok(()));

    let main_loop = glib::MainLoop::new(None, false);
    {
        let main_loop = main_loop.clone();
        glib::timeout_add_local(POLL, move || {
            let mut frames: HashMap<(String, bool), RawFrame> = HashMap::new();
            let mut preview: Option<RawFrame> = None;
            loop {
                match rx.try_recv() {
                    Ok(UiMsg::Frame {
                        participant_id,
                        screen,
                        width,
                        height,
                        rgba,
                    }) => {
                        frames.insert(
                            (participant_id, screen),
                            RawFrame {
                                width,
                                height,
                                rgba,
                            },
                        );
                    }
                    Ok(UiMsg::SelfPreview {
                        width,
                        height,
                        rgba,
                    }) => {
                        preview = Some(RawFrame {
                            width,
                            height,
                            rgba,
                        });
                    }
                    Ok(msg) => dispatch(&panel, &overlay, msg),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        panel.borrow_mut().hide(false);
                        overlay.borrow_mut().set_visible(false);
                        main_loop.quit();
                        return glib::ControlFlow::Break;
                    }
                }
            }
            if !frames.is_empty() || preview.is_some() {
                let mut p = panel.borrow_mut();
                for (key, f) in frames {
                    if let Some(tex) = f.texture(false) {
                        p.frame(key, tex);
                    }
                }
                if let Some(f) = preview {
                    if let Some(tex) = f.texture(true) {
                        p.self_preview(tex);
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }
    main_loop.run();
}

type Shared<T> = std::rc::Rc<RefCell<T>>;

fn dispatch(panel: &Shared<panel::Panel>, overlay: &Shared<game_overlay::GameOverlay>, msg: UiMsg) {
    let mut p = panel.borrow_mut();
    match msg {
        UiMsg::Lobby { room_name, people } => {
            p.lobby(&room_name, &people);
            overlay.borrow_mut().set_roster(&[]);
        }
        UiMsg::Roster { room_name, people } => {
            p.roster(&room_name, &people);
            overlay.borrow_mut().set_roster(&people);
        }
        UiMsg::Speaking(ids) => {
            overlay.borrow_mut().set_speaking(&ids);
            let set: HashSet<String> = ids.into_iter().collect();
            p.speaking(&set);
        }
        UiMsg::SetMuted(v) => p.set_muted(v),
        UiMsg::SetDeafened(v) => p.set_deafened(v),
        UiMsg::SetCamera(v) => p.set_camera(v),
        UiMsg::SetSharing(v) => p.set_sharing(v),
        UiMsg::SetSharingAudio(v) => p.set_sharing_audio(v),
        UiMsg::AudioApps(apps) => p.audio_apps(&apps),
        UiMsg::ShowPanel => p.show(),
        UiMsg::HidePanel => p.hide(false),
        UiMsg::TogglePanel => p.toggle(),
        UiMsg::SetOverlay(on) => {
            p.set_overlay(on);
            overlay.borrow_mut().set_visible(on);
        }
        UiMsg::SetOverlayConfig(cfg) => overlay.borrow_mut().set_config(&cfg),
        // Coalesced in the poll loop; never reaches here.
        UiMsg::Frame { .. } | UiMsg::SelfPreview { .. } => {}
    }
}

struct RawFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl RawFrame {
    fn texture(mut self, mirror: bool) -> Option<gdk::Texture> {
        let (w, h) = (self.width as usize, self.height as usize);
        if w == 0 || h == 0 || self.rgba.len() < w * h * 4 {
            tracing::debug!(
                "ui: dropping malformed frame {}x{} ({} bytes)",
                self.width,
                self.height,
                self.rgba.len()
            );
            return None;
        }
        self.rgba.truncate(w * h * 4);
        if mirror {
            for row in self.rgba.chunks_exact_mut(w * 4) {
                let (mut a, mut b) = (0usize, w - 1);
                while a < b {
                    for c in 0..4 {
                        row.swap(a * 4 + c, b * 4 + c);
                    }
                    a += 1;
                    b -= 1;
                }
            }
        }
        let bytes = glib::Bytes::from_owned(self.rgba);
        Some(
            gdk::MemoryTexture::new(
                self.width as i32,
                self.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                w * 4,
            )
            .upcast(),
        )
    }
}

fn install_css() {
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(true);
    }
    let css = gtk::CssProvider::new();
    css.load_from_string(CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[cfg(feature = "layer-shell")]
fn layer_shell_supported() -> bool {
    gtk4_layer_shell::is_supported()
}

#[cfg(not(feature = "layer-shell"))]
fn layer_shell_supported() -> bool {
    false
}

// ---------------------------------------------------------------------------
// Shared avatar widget
// ---------------------------------------------------------------------------

thread_local! {
    /// Decoded avatar textures keyed by a hash of the encoded bytes, so
    /// repeated rosters do not re-decode images.
    static AVATARS: RefCell<HashMap<u64, Option<gdk::Texture>>> = RefCell::new(HashMap::new());
}

fn avatar_texture(bytes: &[u8]) -> Option<gdk::Texture> {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    let key = h.finish();
    AVATARS.with(|cache| {
        cache
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| {
                gdk::Texture::from_bytes(&glib::Bytes::from(bytes))
                    .map_err(|e| tracing::debug!("ui: undecodable avatar: {e}"))
                    .ok()
            })
            .clone()
    })
}

fn color_class(seed: &str) -> String {
    let mut h = DefaultHasher::new();
    seed.hash(&mut h);
    format!("c{}", h.finish() % 8)
}

fn initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".into())
}

/// Round avatar: the Matrix picture, or a colored circle with the initial.
/// The `speaking` CSS class animates a green ring in and out.
///
/// The picture is an overlay child so its texture size never leaks into the
/// layout; the letter label is the sizing main child.
struct Avatar {
    root: gtk::Overlay,
    picture: gtk::Picture,
    letter: gtk::Label,
    color: RefCell<String>,
    /// What is currently shown, to skip redundant updates.
    shown: RefCell<Option<(String, String, Option<usize>)>>,
}

impl Avatar {
    fn new(size: i32) -> Avatar {
        let root = gtk::Overlay::new();
        root.add_css_class("sc-avatar");
        root.add_css_class(&format!("s{size}"));
        root.set_halign(gtk::Align::Center);
        root.set_valign(gtk::Align::Center);
        root.set_overflow(gtk::Overflow::Hidden);
        // Room for the ring (box-shadow spread) inside clipping parents.
        root.set_margin_top(4);
        root.set_margin_bottom(4);
        root.set_margin_start(4);
        root.set_margin_end(4);

        let letter = gtk::Label::new(None);
        letter.set_size_request(size, size);
        letter.set_halign(gtk::Align::Center);
        letter.set_valign(gtk::Align::Center);
        root.set_child(Some(&letter));

        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::Cover);
        picture.set_can_shrink(true);
        picture.set_halign(gtk::Align::Fill);
        picture.set_valign(gtk::Align::Fill);
        picture.set_visible(false);
        root.add_overlay(&picture);
        root.set_clip_overlay(&picture, true);

        Avatar {
            root,
            picture,
            letter,
            color: RefCell::new(String::new()),
            shown: RefCell::new(None),
        }
    }

    fn set(&self, p: &Participant) {
        let ident = (
            p.user_id.clone(),
            p.name.clone(),
            p.avatar.as_ref().map(|a| a.len()),
        );
        if self.shown.borrow().as_ref() == Some(&ident) {
            return;
        }
        *self.shown.borrow_mut() = Some(ident);

        let tex = p.avatar.as_deref().and_then(avatar_texture);
        let old = self.color.replace(String::new());
        if !old.is_empty() {
            self.root.remove_css_class(&old);
        }
        let class = match tex {
            Some(t) => {
                self.picture.set_paintable(Some(&t));
                self.picture.set_visible(true);
                self.letter.set_text("");
                "img".to_string()
            }
            None => {
                self.picture.set_paintable(gdk::Paintable::NONE);
                self.picture.set_visible(false);
                self.letter.set_text(&initial(&p.name));
                color_class(&p.user_id)
            }
        };
        self.root.add_css_class(&class);
        *self.color.borrow_mut() = class;
    }

    fn set_speaking(&self, on: bool) {
        set_class(&self.root, "speaking", on);
    }
}

fn set_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        w.add_css_class(class);
    } else {
        w.remove_css_class(class);
    }
}
