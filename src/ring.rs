//! Ringtone playback and desktop notifications.

use std::{f32::consts::PI, path::PathBuf, process::Child};

use anyhow::Result;
use notify_rust::{Notification, Timeout, Urgency};
use tokio::sync::mpsc::UnboundedSender;

use crate::{config::cache_dir, state::Cmd};

/// Writes a ~30 s two-tone ring (1.2 s ring, 1.8 s pause) as a WAV file once.
fn ringtone() -> Result<PathBuf> {
    let path = cache_dir().join("ring.wav");
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(cache_dir())?;
    let rate = 22_050u32;
    let mut samples: Vec<i16> = Vec::new();
    for _ in 0..10 {
        for i in 0..(rate as f32 * 1.2) as usize {
            let t = i as f32 / rate as f32;
            let env = (t * 20.0).min(1.0) * ((1.2 - t) * 20.0).min(1.0);
            let v = ((2.0 * PI * 440.0 * t).sin() + (2.0 * PI * 480.0 * t).sin()) * 0.25 * env;
            samples.push((v * i16::MAX as f32) as i16);
        }
        samples.extend(std::iter::repeat_n(0, (rate as f32 * 1.8) as usize));
    }
    let data_len = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(&path, wav)?;
    Ok(path)
}

#[derive(Default)]
pub struct Ringer {
    player: Option<Child>,
}

impl Ringer {
    pub fn start(&mut self) {
        self.stop();
        match ringtone() {
            Ok(path) => {
                self.player = std::process::Command::new("pw-play")
                    .arg("--media-role=Notification")
                    .arg(path)
                    .spawn()
                    .ok();
            }
            Err(e) => tracing::warn!("ringtone: {e:#}"),
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut p) = self.player.take() {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

impl Drop for Ringer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Incoming call notification with Answer / Decline buttons.
pub fn notify_incoming(caller: String, room: String, tx: UnboundedSender<Cmd>) {
    std::thread::spawn(move || {
        let shown = Notification::new()
            .appname("Squadcall")
            .summary(&format!("📞 {caller} is calling"))
            .body(&room)
            .icon("call-start")
            .urgency(Urgency::Critical)
            .action("answer", "Answer")
            .action("decline", "Decline")
            .timeout(Timeout::Milliseconds(30_000))
            .show();
        if let Ok(handle) = shown {
            handle.wait_for_action(|action| match action {
                "answer" | "default" => {
                    let _ = tx.send(Cmd::Answer);
                }
                "decline" => {
                    let _ = tx.send(Cmd::Decline);
                }
                _ => {}
            });
        }
    });
}

/// "Your friends are in the squad call" notification with a Join button.
pub fn notify_join(title: String, body: String, cmd: Cmd, tx: UnboundedSender<Cmd>) {
    std::thread::spawn(move || {
        let shown = Notification::new()
            .appname("Squadcall")
            .summary(&title)
            .body(&body)
            .icon("call-start")
            .action("join", "Join")
            .timeout(Timeout::Milliseconds(20_000))
            .show();
        if let Ok(handle) = shown {
            handle.wait_for_action(|action| {
                if action == "join" || action == "default" {
                    let _ = tx.send(cmd.clone());
                }
            });
        }
    });
}

pub fn notify_plain(title: &str, body: &str) {
    tracing::info!("notify: {title}: {body}");
    // notify-rust blocks on D-Bus; never do that on a tokio worker thread.
    let (title, body) = (title.to_owned(), body.to_owned());
    std::thread::spawn(move || {
        let _ = Notification::new().appname("Squadcall").summary(&title).body(&body).show();
    });
}
