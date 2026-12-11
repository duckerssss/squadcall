//! Capture one application's audio for screen-share audio.
//!
//! The app's PipeWire stream (seen through PipeWire's `pactl`) is moved to a
//! private null sink; a loopback plays that sink's monitor on the default
//! sink so the user still hears the app, and `parec` records the monitor as
//! interleaved S16 stereo 48 kHz. Dropping the capture undoes all of it.

use std::{
    io::Read,
    process::{Child, Command, Stdio},
    thread::JoinHandle,
};

use anyhow::{Context, bail};
use tracing::{info, warn};

/// Name of the private null sink the shared app plays into.
const SINK_NAME: &str = "squadcall_share";
/// 10 ms of S16 stereo at 48 kHz: 480 frames x 2 channels x 2 bytes.
const CHUNK_BYTES: usize = 1920;

/// An application playing audio (a PipeWire/Pulse sink input).
#[derive(Debug, Clone)]
pub struct AppStream {
    pub index: u32,
    pub name: String,
}

/// The sink inputs other than our own streams, for the user to pick from.
pub fn list_apps() -> anyhow::Result<Vec<AppStream>> {
    let inputs = sink_inputs()?;
    let mut apps = Vec::new();
    for input in &inputs {
        let Some(index) = input.get("index").and_then(|v| v.as_u64()) else {
            continue;
        };
        let props = input.get("properties").and_then(|v| v.as_object());
        let prop = |k: &str| {
            props
                .and_then(|p| p.get(k))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned()
        };
        if is_own_stream(props) {
            continue;
        }
        let name = [
            prop("application.name"),
            prop("media.name"),
            prop("application.process.binary"),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Stream {index}"));
        apps.push(AppStream {
            index: index as u32,
            name,
        });
    }
    Ok(apps)
}

/// Our own playback (pw-cat ringtones/call audio) and the share loopback.
fn is_own_stream(props: Option<&serde_json::Map<String, serde_json::Value>>) -> bool {
    let Some(props) = props else { return false };
    let get = |k: &str| props.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let app = get("application.name");
    if app == "pw-cat" {
        return true;
    }
    if get("media.role") == "Communication" && get("application.process.binary") == "pw-cat" {
        return true;
    }
    props.values().any(|v| {
        v.as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("squadcall"))
    })
}

fn sink_inputs() -> anyhow::Result<Vec<serde_json::Value>> {
    let out = Command::new("pactl")
        .args(["--format=json", "list", "sink-inputs"])
        .stderr(Stdio::null())
        .output()
        .context("could not run pactl")?;
    if !out.status.success() {
        bail!("pactl list sink-inputs failed ({})", out.status);
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("pactl gave invalid JSON")?;
    Ok(v.as_array().cloned().unwrap_or_default())
}

/// The sink index the sink input `app` plays to right now.
fn current_sink(app: u32) -> anyhow::Result<u64> {
    sink_inputs()?
        .iter()
        .find(|i| i.get("index").and_then(|v| v.as_u64()) == Some(app as u64))
        .and_then(|i| i.get("sink").and_then(|v| v.as_u64()))
        .with_context(|| format!("audio stream {app} not found"))
}

fn pactl(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .context("could not run pactl")?;
    if !out.status.success() {
        bail!(
            "pactl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn load_module(args: &[&str]) -> anyhow::Result<u32> {
    let mut all = vec!["load-module"];
    all.extend_from_slice(args);
    let id = pactl(&all)?;
    id.parse()
        .with_context(|| format!("pactl load-module gave no module id: {id:?}"))
}

fn unload_module(id: u32) {
    if let Err(e) = pactl(&["unload-module", &id.to_string()]) {
        warn!("screen audio: {e}");
    }
}

/// Unload null-sink/loopback modules a crashed run left behind.
fn unload_stale_modules() {
    let Ok(list) = pactl(&["list", "modules", "short"]) else {
        return;
    };
    let monitor = format!("source={SINK_NAME}.monitor");
    let sink = format!("sink_name={SINK_NAME}");
    for line in list.lines() {
        let mut cols = line.split('\t');
        let (Some(id), Some(name)) = (cols.next(), cols.next()) else {
            continue;
        };
        let args = cols.next().unwrap_or("");
        let stale = (name == "module-null-sink" && args.contains(&sink))
            || (name == "module-loopback" && args.contains(&monitor));
        if stale && let Ok(id) = id.trim().parse::<u32>() {
            info!("screen audio: unloading stale module {id} ({name})");
            unload_module(id);
        }
    }
}

/// A running capture of one app's audio. Drop restores the app's routing and
/// removes the modules.
pub struct AppAudioCapture {
    app: u32,
    original_sink: u64,
    null_sink_module: u32,
    loopback_module: Option<u32>,
    parec: Option<Child>,
    reader: Option<JoinHandle<()>>,
}

/// Start capturing sink input `app`; `on_pcm` receives interleaved S16 stereo
/// 48 kHz samples in 10 ms chunks (960 samples) on a dedicated thread.
pub fn start(app: u32, on_pcm: impl Fn(&[i16]) + Send + 'static) -> anyhow::Result<AppAudioCapture> {
    unload_stale_modules();
    let original_sink = current_sink(app)?;

    let null_sink_module = load_module(&[
        "module-null-sink",
        &format!("sink_name={SINK_NAME}"),
        "sink_properties=device.description=Squadcall-share",
    ])?;
    // From here on, Drop undoes whatever has been set up.
    let mut cap = AppAudioCapture {
        app,
        original_sink,
        null_sink_module,
        loopback_module: None,
        parec: None,
        reader: None,
    };

    cap.loopback_module = Some(load_module(&[
        "module-loopback",
        &format!("source={SINK_NAME}.monitor"),
        "sink=@DEFAULT_SINK@",
        "latency_msec=30",
    ])?);

    pactl(&["move-sink-input", &app.to_string(), SINK_NAME])?;

    let mut child = Command::new("parec")
        .args([
            "-d",
            &format!("{SINK_NAME}.monitor"),
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--raw",
            "--latency-msec=20",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run parec")?;
    let mut stdout = child.stdout.take().context("parec has no stdout")?;
    cap.parec = Some(child);

    cap.reader = Some(
        std::thread::Builder::new()
            .name("screen-audio".into())
            .spawn(move || {
                let mut buf = [0u8; CHUNK_BYTES];
                let mut samples = [0i16; CHUNK_BYTES / 2];
                // read_exact ends with an error at EOF (parec killed or gone).
                while stdout.read_exact(&mut buf).is_ok() {
                    for (s, b) in samples.iter_mut().zip(buf.chunks_exact(2)) {
                        *s = i16::from_le_bytes([b[0], b[1]]);
                    }
                    on_pcm(&samples);
                }
            })
            .context("could not spawn the screen audio thread")?,
    );
    info!("screen audio: capturing stream {app} (was on sink {original_sink})");
    Ok(cap)
}

impl Drop for AppAudioCapture {
    fn drop(&mut self) {
        if let Some(mut child) = self.parec.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        // The app may have exited by now: then there is nothing to move back.
        let _ = pactl(&[
            "move-sink-input",
            &self.app.to_string(),
            &self.original_sink.to_string(),
        ]);
        if let Some(id) = self.loopback_module.take() {
            unload_module(id);
        }
        unload_module(self.null_sink_module);
    }
}
