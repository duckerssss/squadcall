//! Camera and screen capture producing I420 frames, using GStreamer.
//!
//! Camera: PipeWire (`pipewiresrc`) with a `v4l2src` fallback.
//! Screen: xdg-desktop-portal ScreenCast (via ashpd) feeding `pipewiresrc`.
//!
//! The portal + pipewiresrc wiring follows ashpd's `screen_cast_gstreamer`
//! example and the capture approach of Tesseract (GPL-3.0,
//! github.com/surakin/tesseract); this file is GPL-3.0 like the rest of the
//! vendored engine.
#![allow(dead_code)]

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

/// One I420 frame borrowed from a mapped GStreamer buffer.
pub struct I420<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: u32,
    pub stride_u: u32,
    pub stride_v: u32,
}

/// A running capture. Dropping it stops the pipeline and closes any portal
/// session.
pub struct Capture {
    pipeline: gst::Pipeline,
    stop: Arc<AtomicBool>,
    portal: Option<(Screencast, Session<Screencast>)>,
    // PipeWire remote fd from the portal; must outlive the pipeline.
    fd: Option<OwnedFd>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.pipeline.set_state(gst::State::Null);
        // Pipeline is in Null now, so pipewiresrc no longer uses the fd.
        self.fd.take();
        if let Some((proxy, session)) = self.portal.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(h) => {
                    h.spawn(async move {
                        if let Err(e) = session.close().await {
                            tracing::debug!("closing screencast session: {e}");
                        }
                        drop(proxy);
                    });
                }
                Err(_) => {
                    // No runtime: the portal closes the session when our
                    // D-Bus connection goes away.
                    drop(session);
                    drop(proxy);
                }
            }
        }
    }
}

fn init() -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| anyhow!("GStreamer init failed: {e}"))
}

fn make(name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(name)
        .build()
        .with_context(|| format!("GStreamer element '{name}' missing (install gst-plugins)"))
}

/// Builds `src ! videoconvert ! videoscale ! videorate ! caps ! appsink`.
fn build_pipeline<F>(src: gst::Element, caps: gst::Caps, on_frame: Arc<F>) -> Result<gst::Pipeline>
where
    F: Fn(I420<'_>) + Send + Sync + 'static,
{
    let pipeline = gst::Pipeline::default();
    let convert = make("videoconvert")?;
    let scale = make("videoscale")?;
    let rate = make("videorate")?;
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", &caps)
        .build()
        .context("GStreamer element 'capsfilter' missing")?;
    let sink = gst_app::AppSink::builder()
        .max_buffers(1)
        .drop(true)
        .sync(false)
        .build();

    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let Ok(info) = gst_video::VideoInfo::from_caps(caps) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                if info.format() != gst_video::VideoFormat::I420 {
                    return Ok(gst::FlowSuccess::Ok);
                }
                let Ok(frame) = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
                else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let strides = frame.plane_stride();
                let (Ok(y), Ok(u), Ok(v)) =
                    (frame.plane_data(0), frame.plane_data(1), frame.plane_data(2))
                else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                on_frame(I420 {
                    width: frame.width(),
                    height: frame.height(),
                    y,
                    u,
                    v,
                    stride_y: strides[0] as u32,
                    stride_u: strides[1] as u32,
                    stride_v: strides[2] as u32,
                });
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    let sink_el: &gst::Element = sink.upcast_ref();
    pipeline.add_many([&src, &convert, &scale, &rate, &filter, sink_el])?;
    gst::Element::link_many([&src, &convert, &scale, &rate, &filter, sink_el])
        .context("linking capture pipeline")?;
    Ok(pipeline)
}

/// Sets the pipeline to PLAYING and waits until it gets there, an error is
/// posted, or the timeout expires. Leaves the pipeline in Null on failure.
fn play_and_wait(pipeline: &gst::Pipeline, timeout: Duration) -> Result<()> {
    let fail = |e: anyhow::Error| {
        let _ = pipeline.set_state(gst::State::Null);
        Err(e)
    };
    if pipeline.set_state(gst::State::Playing).is_err() {
        return fail(anyhow!("pipeline refused to start"));
    }
    let Some(bus) = pipeline.bus() else {
        return fail(anyhow!("pipeline has no bus"));
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return fail(anyhow!("timed out waiting for video source"));
        }
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(left.as_millis() as u64))
        else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Error(e) => {
                return fail(anyhow!("{} ({:?})", e.error(), e.debug()));
            }
            gst::MessageView::Eos(_) => return fail(anyhow!("video source ended")),
            gst::MessageView::StateChanged(s)
                if msg.src() == Some(pipeline.upcast_ref::<gst::Object>())
                    && s.current() == gst::State::Playing =>
            {
                return Ok(());
            }
            _ => {}
        }
    }
}

/// Logs runtime bus errors until `stop` is set.
fn spawn_bus_logger(pipeline: &gst::Pipeline, stop: Arc<AtomicBool>, what: &'static str) {
    let Some(bus) = pipeline.bus() else { return };
    std::thread::Builder::new()
        .name(format!("{what}-bus"))
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(250)) else {
                    continue;
                };
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        tracing::warn!("{what} capture error: {} ({:?})", e.error(), e.debug());
                    }
                    gst::MessageView::Eos(_) => {
                        tracing::info!("{what} capture ended");
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

/// Starts the camera (PipeWire, falling back to V4L2) at 640x360@24 I420.
pub fn start_camera(on_frame: impl Fn(I420<'_>) + Send + Sync + 'static) -> Result<Capture> {
    init()?;
    let on_frame = Arc::new(on_frame);
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("width", 640i32)
        .field("height", 360i32)
        .field("framerate", gst::Fraction::new(24, 1))
        .build();

    let mut errors = Vec::new();
    for src_name in ["pipewiresrc", "v4l2src"] {
        let attempt = (|| -> Result<gst::Pipeline> {
            let src = make(src_name)?;
            let pipeline = build_pipeline(src, caps.clone(), on_frame.clone())?;
            play_and_wait(&pipeline, Duration::from_secs(4))?;
            Ok(pipeline)
        })();
        match attempt {
            Ok(pipeline) => {
                tracing::info!("camera capture started via {src_name}");
                let stop = Arc::new(AtomicBool::new(false));
                spawn_bus_logger(&pipeline, stop.clone(), "camera");
                return Ok(Capture { pipeline, stop, portal: None, fd: None });
            }
            Err(e) => {
                tracing::debug!("camera via {src_name} failed: {e:#}");
                errors.push(format!("{src_name}: {e:#}"));
            }
        }
    }
    bail!("no usable camera found ({})", errors.join("; "))
}

fn portal_err(e: ashpd::Error) -> anyhow::Error {
    use ashpd::desktop::ResponseError;
    match e {
        ashpd::Error::Response(ResponseError::Cancelled) => {
            anyhow!("screen sharing was cancelled")
        }
        ashpd::Error::PortalNotFound(_) => anyhow!(
            "screen sharing needs xdg-desktop-portal with a ScreenCast backend \
             (e.g. xdg-desktop-portal-wlr)"
        ),
        other => anyhow!("screen cast portal failed: {other}"),
    }
}

/// Fits (w, h) into max width 1920 keeping aspect; even dimensions.
fn fit(w: i32, h: i32) -> (i32, i32) {
    let (w, h) = (w.max(2), h.max(2));
    let (w, h) = if w > 1920 { (1920, (h as i64 * 1920 / w as i64) as i32) } else { (w, h) };
    ((w & !1).max(2), (h & !1).max(2))
}

/// Asks the user (via xdg-desktop-portal) for a monitor or window and starts
/// capturing it at 15 fps I420, max width 1920.
pub async fn start_screen(on_frame: impl Fn(I420<'_>) + Send + Sync + 'static) -> Result<Capture> {
    init()?;
    let proxy = Screencast::new().await.map_err(portal_err)?;
    let session = proxy.create_session(Default::default()).await.map_err(portal_err)?;

    // Everything after session creation closes the session on failure.
    let res = async {
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::EMBEDDED)
                    .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await
            .map_err(portal_err)?
            .response()
            .map_err(portal_err)?;
        let streams = proxy
            .start(&session, None, Default::default())
            .await
            .map_err(portal_err)?
            .response()
            .map_err(portal_err)?;
        let stream = streams
            .streams()
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("no screen or window was selected"))?;
        let fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(portal_err)?;
        Ok::<_, anyhow::Error>((stream, fd))
    }
    .await;
    let (stream, fd) = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = session.close().await;
            return Err(e);
        }
    };

    let node_id = stream.pipe_wire_node_id();
    let mut caps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("framerate", gst::Fraction::new(15, 1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1));
    caps = match stream.size() {
        Some((w, h)) if w > 0 && h > 0 => {
            let (w, h) = fit(w, h);
            caps.field("width", w).field("height", h)
        }
        _ => caps.field("width", gst::IntRange::new(2, 1920)),
    };
    let caps = caps.build();

    let raw_fd = fd.as_raw_fd();
    let on_frame = Arc::new(on_frame);
    let built = (|| -> Result<gst::Pipeline> {
        let src = gst::ElementFactory::make("pipewiresrc")
            .property("fd", raw_fd)
            .property("path", node_id.to_string())
            .property("do-timestamp", true)
            .property("keepalive-time", 1000i32)
            .build()
            .context("GStreamer element 'pipewiresrc' missing (install gst-plugin-pipewire)")?;
        build_pipeline(src, caps, on_frame)
    })();
    let pipeline = match built {
        Ok(p) => p,
        Err(e) => {
            let _ = session.close().await;
            return Err(e);
        }
    };

    // Waiting for PLAYING blocks; keep it off the async executor.
    let p2 = pipeline.clone();
    let played = tokio::task::spawn_blocking(move || play_and_wait(&p2, Duration::from_secs(10)))
        .await
        .map_err(|e| anyhow!("screen capture task failed: {e}"))
        .and_then(|r| r);
    if let Err(e) = played {
        let _ = session.close().await;
        return Err(e.context("screen capture did not start"));
    }

    tracing::info!("screen capture started (node {node_id})");
    let stop = Arc::new(AtomicBool::new(false));
    spawn_bus_logger(&pipeline, stop.clone(), "screen");
    Ok(Capture { pipeline, stop, portal: Some((proxy, session)), fd: Some(fd) })
}

/// Converts an I420 frame to RGBA8 for a small on-screen preview.
/// BT.601 limited range; alpha is 255. When `width > max_width` (and
/// `max_width > 0`) the frame is halved in both directions by sampling
/// every second pixel. Returns `(width, height, rgba)`; on malformed
/// planes it returns `(0, 0, vec![])` rather than panicking.
pub fn i420_to_rgba(f: &I420<'_>, max_width: u32) -> (u32, u32, Vec<u8>) {
    let (w, h) = (f.width as usize, f.height as usize);
    let (sy, su, sv) = (f.stride_y as usize, f.stride_u as usize, f.stride_v as usize);
    if w == 0 || h == 0 || sy < w || su < (w + 1) / 2 || sv < (w + 1) / 2 {
        return (0, 0, Vec::new());
    }
    let ch = (h + 1) / 2;
    let cw = (w + 1) / 2;
    if f.y.len() < sy * (h - 1) + w
        || f.u.len() < su * (ch - 1) + cw
        || f.v.len() < sv * (ch - 1) + cw
    {
        return (0, 0, Vec::new());
    }
    let step = if max_width > 0 && f.width > max_width { 2 } else { 1 };
    let ow = w.div_ceil(step);
    let oh = h.div_ceil(step);
    let mut out = vec![0u8; ow * oh * 4];
    for oy in 0..oh {
        let y = oy * step;
        let yrow = &f.y[y * sy..];
        let urow = &f.u[(y / 2) * su..];
        let vrow = &f.v[(y / 2) * sv..];
        let dst = &mut out[oy * ow * 4..(oy + 1) * ow * 4];
        for ox in 0..ow {
            let x = ox * step;
            // Fixed-point BT.601 limited range (coefficients * 256).
            let c = (yrow[x] as i32 - 16).max(0) * 298;
            let d = urow[x / 2] as i32 - 128;
            let e = vrow[x / 2] as i32 - 128;
            let r = (c + 409 * e + 128) >> 8;
            let g = (c - 100 * d - 208 * e + 128) >> 8;
            let b = (c + 516 * d + 128) >> 8;
            let px = &mut dst[ox * 4..ox * 4 + 4];
            px[0] = r.clamp(0, 255) as u8;
            px[1] = g.clamp(0, 255) as u8;
            px[2] = b.clamp(0, 255) as u8;
            px[3] = 255;
        }
    }
    (ow as u32, oh as u32, out)
}
