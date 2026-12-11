//! StatusNotifierItem tray icon and menu.

use ksni::{
    Icon, MenuItem, ToolTip,
    menu::{StandardItem, SubMenu},
};
use tokio::sync::mpsc::UnboundedSender;

use crate::state::{Cmd, State};

pub struct Tray {
    pub state: State,
    pub tx: UnboundedSender<Cmd>,
}

impl Tray {
    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

fn item(label: impl Into<String>, cmd: Option<Cmd>) -> MenuItem<Tray> {
    let enabled = cmd.is_some();
    StandardItem {
        label: label.into(),
        enabled,
        activate: Box::new(move |t: &mut Tray| {
            if let Some(c) = cmd.clone() {
                t.send(c);
            }
        }),
        ..Default::default()
    }
    .into()
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "squadcall".into()
    }

    fn title(&self) -> String {
        "Squadcall".into()
    }

    /// Left click: answer a ringing call, otherwise join/leave the squad call.
    fn activate(&mut self, _x: i32, _y: i32) {
        if self.state.ringing.is_some() {
            self.send(Cmd::Answer);
        } else {
            // The panel has the Join button and the call controls.
            self.send(Cmd::TogglePanel);
        }
    }

    /// Middle click: mute/unmute.
    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        self.send(Cmd::ToggleMute);
    }

    fn status(&self) -> ksni::Status {
        if self.state.ringing.is_some() { ksni::Status::NeedsAttention } else { ksni::Status::Active }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let s = &self.state;
        let (color, count) = if s.ringing.is_some() {
            ([0xff, 0xf0, 0x9a, 0x2a], None)
        } else if s.in_call.is_some() {
            let n = s.calls.iter().find(|c| Some(&c.room_id) == s.in_call.as_ref()).map(|c| c.others.len());
            (if s.muted { [0xff, 0xe0, 0x45, 0x45] } else { [0xff, 0x3d, 0x8b, 0xfd] }, n)
        } else if let Some(c) = s.squad_call() {
            ([0xff, 0x2e, 0xb8, 0x5c], Some(c.others.len()))
        } else {
            ([0xff, 0x8a, 0x8f, 0x98], None)
        };
        vec![draw_icon(32, color, count)]
    }

    fn attention_icon_pixmap(&self) -> Vec<Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ToolTip {
        let s = &self.state;
        let mut lines = Vec::new();
        if let Some(r) = &s.ringing {
            lines.push(format!("📞 {} is calling ({})", r.caller, r.room_name));
        }
        if let Some((_, name)) = &s.squad {
            match s.squad_call() {
                Some(c) if !c.others.is_empty() => {
                    lines.push(format!("{name}: {} in call ({})", c.others.len(), c.others.join(", ")))
                }
                _ => lines.push(format!("{name}: nobody in call")),
            }
        } else {
            lines.push("No squad room set (right click → Squad room)".into());
        }
        if s.in_call.is_some() {
            lines.push(if s.muted { "In call · muted".into() } else { "In call".into() });
        }
        ToolTip { title: "Squadcall".into(), description: lines.join("\n"), ..Default::default() }
    }

    fn menu_about_to_show(&mut self) {
        if self.state.native {
            self.state.audio_apps = crate::screen_audio::list_apps()
                .map(|v| v.into_iter().map(|a| (a.index, a.name)).collect())
                .unwrap_or_default();
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = &self.state;
        let mut menu = Vec::new();

        if let Some(r) = &s.ringing {
            menu.push(item(format!("📞 {} — {}", r.caller, r.room_name), None));
            menu.push(item("Answer", Some(Cmd::Answer)));
            menu.push(item("Decline", Some(Cmd::Decline)));
            menu.push(MenuItem::Separator);
        }

        if s.in_call.is_some() {
            menu.push(item(if s.muted { "Unmute" } else { "Mute" }, Some(Cmd::ToggleMute)));
            if s.native {
                menu.push(item(if s.camera_on { "Turn camera off" } else { "Turn camera on" }, Some(Cmd::ToggleCamera)));
                menu.push(item(if s.sharing { "Stop sharing screen" } else { "Share screen…" }, Some(Cmd::ToggleScreenShare)));
                if let Some(app) = &s.sharing_audio {
                    menu.push(item(format!("Stop sharing {app} audio"), Some(Cmd::ShareAudio(None))));
                } else {
                    let apps: Vec<_> = s.audio_apps.iter()
                        .map(|(idx, name)| item(name.clone(), Some(Cmd::ShareAudio(Some(*idx)))))
                        .collect();
                    menu.push(
                        SubMenu {
                            label: "Share audio from…".into(),
                            enabled: !apps.is_empty(),
                            submenu: apps,
                            ..Default::default()
                        }
                        .into(),
                    );
                }
                menu.push(item("Show call panel", Some(Cmd::ShowVideo)));
            }
            menu.push(item("Leave call", Some(Cmd::Leave)));
        } else if let Some((id, name)) = &s.squad {
            let label = match s.squad_call() {
                Some(c) if !c.others.is_empty() => {
                    format!("Join {name} ({} in call: {})", c.others.len(), c.others.join(", "))
                }
                _ => format!("Start {name} call"),
            };
            menu.push(item(label, Some(Cmd::Join(id.clone()))));
        }

        let others: Vec<_> = s
            .calls
            .iter()
            .filter(|c| Some(&c.room_id) != s.squad.as_ref().map(|(id, _)| id) && !c.others.is_empty())
            .collect();
        if !others.is_empty() {
            menu.push(MenuItem::Separator);
            menu.push(item("Other calls", None));
            for c in others {
                let cmd = if s.in_call.is_none() { Some(Cmd::Join(c.room_id.clone())) } else { None };
                menu.push(item(format!("  {} ({})", c.room_name, c.others.join(", ")), cmd));
            }
        }

        menu.push(MenuItem::Separator);
        menu.push(
            SubMenu {
                label: "Call a room…".into(),
                enabled: s.in_call.is_none(),
                submenu: s.rooms.iter().map(|(id, name)| item(name.clone(), Some(Cmd::Join(id.clone())))).collect(),
                ..Default::default()
            }
            .into(),
        );
        menu.push(
            SubMenu {
                label: "Squad room".into(),
                submenu: s
                    .rooms
                    .iter()
                    .map(|(id, name)| {
                        let mark = if s.squad.as_ref().map(|(sid, _)| sid) == Some(id) { "● " } else { "" };
                        item(format!("{mark}{name}"), Some(Cmd::SetSquad(id.clone())))
                    })
                    .collect(),
                ..Default::default()
            }
            .into(),
        );
        menu.push(MenuItem::Separator);
        menu.push(item(format!("Logged in as {}", s.user), None));
        menu.push(item("Quit", Some(Cmd::Quit)));
        menu
    }
}

/// Draws a round "phone" badge, optionally with a participant count.
fn draw_icon(size: usize, argb: [u8; 4], count: Option<usize>) -> Icon {
    let mut data = vec![0u8; size * size * 4];
    let c = (size as f32 - 1.0) / 2.0;
    let r = size as f32 / 2.0 - 1.0;
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let a = (r - d + 0.5).clamp(0.0, 1.0);
            if a > 0.0 {
                let i = (y * size + x) * 4;
                data[i] = (a * 255.0) as u8;
                data[i + 1..i + 4].copy_from_slice(&argb[1..4]);
            }
        }
    }
    let white = |data: &mut Vec<u8>, x: usize, y: usize| {
        if x < size && y < size {
            let i = (y * size + x) * 4;
            data[i..i + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        }
    };
    match count.filter(|n| *n > 0) {
        Some(n) => {
            // 3x5 digit font, scaled x4.
            const DIGITS: [[u8; 5]; 10] = [
                [7, 5, 5, 5, 7], [2, 6, 2, 2, 7], [7, 1, 7, 4, 7], [7, 1, 7, 1, 7], [5, 5, 7, 1, 1],
                [7, 4, 7, 1, 7], [7, 4, 7, 5, 7], [7, 1, 1, 1, 1], [7, 5, 7, 5, 7], [7, 5, 7, 1, 7],
            ];
            let text = if n > 9 { "9".to_string() } else { n.to_string() };
            let d = DIGITS[text.parse::<usize>().unwrap()];
            let (scale, ox, oy) = (4, size / 2 - 6, size / 2 - 10);
            for (row, bits) in d.iter().enumerate() {
                for col in 0..3 {
                    if bits & (4 >> col) != 0 {
                        for dy in 0..scale {
                            for dx in 0..scale {
                                white(&mut data, ox + col * scale + dx, oy + row * scale + dy);
                            }
                        }
                    }
                }
            }
        }
        None => {
            // Simple handset: two thick dots joined by an arc.
            for t in 0..=40 {
                let ang = std::f32::consts::PI * (0.75 + 0.5 * t as f32 / 40.0);
                for w in 0..3 {
                    let rr = 8.0 + w as f32;
                    let x = c + 2.0 + rr * ang.cos();
                    let y = c - 2.0 - rr * ang.sin();
                    white(&mut data, x as usize, (2.0 * c - y) as usize);
                }
            }
        }
    }
    Icon { width: size as i32, height: size as i32, data }
}
