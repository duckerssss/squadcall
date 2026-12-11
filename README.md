# Squadcall

Tray app for Matrix calls on Linux. Works with Element / Element X calls.

Alpha. Only tested on Arch + Wayland.

## What works

- login, verification (emoji or recovery key)
- tray icon, shows who is in the call
- ringing, answer, decline
- call window (Element Call in Chromium)
- call panel and game overlay

## What doesn't

- native calls: you can't hear the other person yet (their encryption key never arrives)
- native calls: you show up twice in the panel
- native camera, screen share and app audio: barely tested
- X11, GNOME, KDE: not tested

For now set `"native_voice": false` in the config to always use the Chromium window.

## Build

```sh
cargo build --release
```

Needs GTK4, gtk4-layer-shell, GStreamer, PipeWire, a tray, and Chromium.
Without gtk4-layer-shell: `cargo build --release --no-default-features`.

## Use

```sh
squadcall login      # matrix.org by default
squadcall verify     # or: squadcall recover
squadcall            # start the tray app
```

Right click the tray icon to pick your room.

Hotkeys: `squadcall ctl toggle|mute|deafen|leave|answer|decline|panel|overlay`.
Example binds in `contrib/`.

## Config

`~/.config/squadcall/config.json`:

```json
{
  "squad_room": "!roomid:example.org",
  "native_voice": true,
  "browser": "chromium",
  "overlay": { "corner": "top_right", "mode": "while_speaking" }
}
```

Overlay options are in `src/ui/overlay_config.rs`.

## Docs

How MatrixRTC works: [docs/MATRIXRTC.md](docs/MATRIXRTC.md)

## License

GPL-3.0. The call code in `src/rtc/`, `src/client/` and `src/net_guard.rs` is from
[Tesseract](https://github.com/surakin/tesseract) by Marco Antonio Alvarez.
