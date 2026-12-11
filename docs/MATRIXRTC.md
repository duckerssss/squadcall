# How MatrixRTC works

Notes collected while building Squadcall (December 2026). They describe what
Element Call, Element Web/Desktop and Element X send on the wire, as seen in
the Tesseract engine (`src/rtc/`), matrix-js-sdk and the MSCs. MatrixRTC is
still moving fast: many parts are unstable MSCs with `org.matrix.mscXXXX`
prefixes. Verify against the current MSCs before relying on any detail.

## The big picture

MatrixRTC splits a call into two layers:

1. **Signalling over Matrix.** Room events say who is in the call, which
   media server they use, and that a call is ringing. To-device messages
   carry the encryption keys.
2. **Media through an SFU.** Audio and video do not go through the
   homeserver or peer to peer. Every participant connects to a
   **LiveKit** SFU (Selective Forwarding Unit), which forwards each
   person's tracks to everyone else.

Media is end-to-end encrypted on top of the SFU (LiveKit frame encryption).
The SFU forwards packets it cannot read. The keys travel over Matrix, in
Olm-encrypted to-device messages.

```
 Matrix homeserver                      LiveKit SFU (e.g. call.matrix.org)
 ┌────────────────────┐                 ┌───────────────────────────┐
 │ room state/events: │                 │ forwards encrypted RTP    │
 │  call membership   │                 │ frames, cannot decrypt    │
 │  slot, ring notify │                 └───────────▲───────────────┘
 │ to-device:         │                             │ WebRTC
 │  E2EE media keys   │      JWT for the SFU        │
 └───────▲────────────┘   ┌──────────────────┐      │
         │ Matrix C-S API │ lk-jwt-service   │      │
         └────────────────┤ (OpenID → JWT)   ├──────┘
            client        └──────────────────┘
```

## The pieces

| Piece | Spec | What it does |
| --- | --- | --- |
| MatrixRTC core | MSC4143 | Membership events, "slots", focus/transport selection |
| LiveKit transport | MSC4195 | How to find the SFU, get a token, derive room names and identities, and encrypt media |
| Legacy call membership | MSC3401 | Older `org.matrix.msc3401.call.member` state events. Still sent for compatibility |
| Sticky events | MSC4354 | New-style membership as short-lived "sticky" room events instead of state |
| Delayed events | MSC4140 | Server sends a "leave" event if the client stops sending heartbeats |
| Ringing | MSC4075 | `rtc.notification` event that makes other clients ring |
| Declining | MSC4310 | `rtc.decline` event |
| Encrypted media keys | MSC4143 / Element Call | `io.element.call.encryption_keys` to-device messages |
| Widget API | MSC2762 and others | How Element Web/Desktop embeds Element Call in an iframe |

## Event types

| Type | Kind | Purpose |
| --- | --- | --- |
| `org.matrix.msc3401.call` | state | Legacy: the call exists in this room |
| `org.matrix.msc3401.call.member` | state | Legacy membership, one state key per device, e.g. `_@alice:example.org_DEVICEID_m.call` |
| `org.matrix.msc4143.rtc.slot` | state | A call "slot" in the room (state key `m.call#ROOM`): opened or closed, with the application type and whether it is encrypted |
| `org.matrix.msc4143.rtc.member` | sticky event | New-style membership: `slot_id`, `member {id, user_id, device_id, membership}`, `application {type: "m.call", …}`, transports, `sticky_key` |
| `org.matrix.msc4075.rtc.notification` | message | "Ring" or "notify" others that a call started |
| `org.matrix.msc4310.rtc.decline` | message | Decline a ring (relates to the notification) |
| `io.element.call.encryption_keys` | to-device | One participant's media key and key index |

### Slots

A room can host several RTC sessions in parallel. Each is a **slot**, named
`<application>#<id>`. A normal room call is `m.call#ROOM`. Element Call's
reference implementation writes upper-case `ROOM`. Some code paths read
`m.call#room`, so match both when parsing, and write the same key the other
clients use. Using the wrong case puts you in a different call from
the others.

### Membership

When a client joins, it sends:

- the legacy `org.matrix.msc3401.call.member` state event (for older
  clients), and
- the new `rtc.member` event, sent as a sticky event (MSC4354) where the
  server supports it.

The membership carries the client's **transport**: the LiveKit service URL
it uses (`livekit_service_url`, type `livekit`). Everyone in a call should
end up on the same SFU. The rule is "use the transport of the oldest
member". A new caller picks its own homeserver's SFU.

Membership must expire if the client dies. Two mechanisms:

- An `expires` time on the membership. Clients refresh it periodically.
- **Delayed events (MSC4140).** On join, the client schedules a "leave"
  event on the server with a timeout, then keeps restarting the timer. If the
  client crashes, the server sends the leave by itself.

**matrix.org disables delayed events** (`403: Sending delayed events is
disabled`, observed December 2026). Clients fall back to expiry, so a crashed
client shows as "in call" until its membership expires.

### Ringing

To ring people, the caller sends `org.matrix.msc4075.rtc.notification`.
There are two content shapes in the wild:

- **Older** (Element clients through 2025): `notification_type` is `ring`
  (DMs and small rooms) or `notification` (silent "call started"), plus
  `m.mentions`, `sender_ts`, `lifetime` (how long to ring, in ms), and an
  `m.reference` relation to the caller's membership event.
- **Newer** (the MSC4075 rewrite, an "invite"): a sticky event with
  `slot_id`, `sender_ts`, `lifetime` and `m.mentions`, and `sticky_key`
  set to the slot:

  ```json
  {
    "slot_id": "m.call#room",
    "sender_ts": 1784493900000,
    "lifetime": 90000,
    "m.mentions": { "user_ids": ["@alice:example.org"] },
    "sticky_key": "m.call#room"
  }
  ```

  Tesseract only accepts this shape. Squadcall also adds `slot_id` when it
  sends, so both kinds of client ring.

The receiving client rings until the lifetime ends, the caller leaves, or
the user answers or declines. Declining sends
`org.matrix.msc4310.rtc.decline` that references the notification.

Older clients sent `org.matrix.msc4075.call.notify`. Accept both when
listening.

## Joining the SFU (MSC4195)

1. **Find the transport.** In order:
   1. `GET /_matrix/client/v1/rtc/transports` (stable),
   2. `rtc_foci` in `/.well-known/matrix/client`,
   3. `GET /_matrix/client/unstable/org.matrix.msc4143/rtc/transports`.

   For matrix.org this gives the LiveKit JWT service
   `https://livekit-jwt.call.matrix.org`.

2. **Get an OpenID token** from the homeserver
   (`POST /_matrix/client/v3/user/{userId}/openid/request_token`). It proves
   to a third party who you are, without giving out your access token.

3. **Exchange it for a LiveKit JWT** at the JWT service (lk-jwt-service):
   - Newer: `POST <service>/sfu/get` with the OpenID token, room, slot,
     member and device.
   - Older deployments: `POST <service>/get_token`.

   The service checks the OpenID token with your homeserver and returns
   `{ url, jwt }`: the SFU WebSocket URL (`wss://…`) and a LiveKit access
   token.

4. **Connect to LiveKit** with that URL and token, and publish microphone,
   camera and screen-share tracks.

### Pseudonymous names

MSC4195 hides Matrix IDs from the SFU:

- LiveKit room name = `Base64Unpadded(SHA256(CanonicalJSON([room_id, slot_id])))`
- Participant identity = `Base64Unpadded(SHA256(CanonicalJSON([user_id, member_id])))`

Older JWT services issue the plain legacy identity `@user:server:DEVICEID`.
Clients have to accept both shapes and map each LiveKit participant back to
a Matrix member. If a client fails to recognise its **own** identity in
either shape, it shows itself twice. This is Squadcall's current
"two of me" bug.

## End-to-end media encryption

LiveKit has frame encryption ("insertable streams" in browsers, a
FrameCryptor in the native SDKs). The SFU only sees encrypted frames.

How MatrixRTC uses it:

- Each participant makes a random 32-byte **media key** and sends it to
  every other member's devices as an Olm-encrypted to-device message:

  ```json
  {
    "type": "io.element.call.encryption_keys",
    "content": {
      "keys": { "index": 0, "key": "<base64>" },
      "room_id": "!room:example.org",
      "member": { "id": "<member id>", "claimed_device_id": "DEVICEID" },
      "session": { "application": "m.call", "call_id": "", "scope": "m.room" },
      "sent_ts": 1765400000000
    }
  }
  ```

  Older clients put the keys in room events (`io.element.call.encryption_keys`
  in the timeline). Newer ones use to-device only.

- Receivers load the key for that participant into LiveKit's key provider.
- Key derivation must match Element Call exactly. Otherwise frames fail to
  decrypt silently: you are connected but hear nothing.
  - **HKDF** (not PBKDF2)
  - ratchet salt `"LKFrameEncryptionKey"` (LiveKit's default)
  - ratchet window size 10, failure tolerance 10, key ring size 256
- **Key rotation.** When someone leaves, everyone rotates to a new key (next
  index) so the person who left cannot decrypt later media. When someone
  joins, they get the current key. Element Call delays using a new key by a
  few seconds, so receivers have it before frames arrive.

### Why "connected but silent" happens

Each of these breaks audio in one direction:

- The key to-device message never arrives: the sender doesn't know your
  device, your device isn't verified or trusted, or Olm session problems.
  Unverified devices may be excluded depending on the sender's settings.
- Different key derivation settings (PBKDF2 vs HKDF, a different salt).
- The key is indexed under the wrong participant identity (hashed vs legacy
  shape).
- Rotation race: frames use key index N before the receiver has key N.

Squadcall's native engine currently shows the first symptom: our key is sent,
but the other side's key never arrives.

## How the clients embed this

- **Element Web/Desktop** runs **Element Call** (a web app) in an iframe as a
  Matrix **widget**. Element Call does no Matrix networking itself: it asks the
  host client over `postMessage` (the widget API) to read and send events and
  to-device messages. The host enforces permissions ("capabilities").
- **Element X** (iOS/Android) embeds Element Call in a WebView the same way,
  with matrix-rust-sdk's `WidgetDriver` as the host.
- **Native implementations** (Tesseract, Squadcall's native engine) speak
  MatrixRTC directly: matrix-rust-sdk for Matrix, the LiveKit Rust SDK for
  media.

Squadcall's browser fallback is the Element X model on the desktop:
matrix-rust-sdk's `WidgetDriver` is the host, and Element Call runs in a
Chromium `--app` window. The two talk through a small local WebSocket bridge
(`src/call.rs`, `src/bridge.html`).

## Desktop WebRTC on Linux

Element Call needs WebRTC in the page (`RTCPeerConnection`).

- Chromium, Firefox and Electron (Element Desktop) have it.
- **WebKitGTK builds by Arch, Ubuntu and Debian do not** (`ENABLE_WEB_RTC` is
  off), and neither does the WebKitGTK bundled in common AppImages. Tauri apps
  use WebKitGTK on Linux, so Tauri Matrix clients (for example Cinny desktop)
  cannot do Element Call calls on these systems. Their web versions in a
  Chromium-based browser work.

## Media server landscape

- **matrix.org / call.element.io**: free LiveKit SFU and JWT service, used
  by default by Element clients on matrix.org accounts.
- Self-hosting: run LiveKit + lk-jwt-service, and advertise them in
  `/.well-known/matrix/client` (`org.matrix.msc4143.rtc_foci`) or through
  `/rtc/transports`.

## Squadcall-specific findings

- `CALL_SLOT_ID` must be `m.call#ROOM`, or you end up in a different call
  from Element users.
- The ring notification needs `slot_id`, or Element X does not ring.
- Rust: with both rustls backends in the dependency tree (LiveKit, reqwest,
  matrix-sdk), install a crypto provider explicitly
  (`rustls::crypto::aws_lc_rs::default_provider().install_default()`).
  Otherwise the first TLS connection panics.
- LiveKit Rust SDK sub-crates must be pinned together. Mixing versions
  breaks the build (e.g. a missing `use_legacy_data_streams`).
- `notify-rust` (zbus) must not run on a tokio worker thread: it panics with
  "Cannot start a runtime from within a runtime". Run it on a plain thread.

## References

- MSC4143 MatrixRTC: https://github.com/matrix-org/matrix-spec-proposals/pull/4143
- MSC4195 MatrixRTC with LiveKit: https://github.com/matrix-org/matrix-spec-proposals/pull/4195
- MSC3401 Native group VoIP (legacy): https://github.com/matrix-org/matrix-spec-proposals/pull/3401
- MSC4354 Sticky events: https://github.com/matrix-org/matrix-spec-proposals/pull/4354
- MSC4140 Delayed events: https://github.com/matrix-org/matrix-spec-proposals/pull/4140
- MSC4075 Call ringing: https://github.com/matrix-org/matrix-spec-proposals/pull/4075
- MSC4310 Decline: https://github.com/matrix-org/matrix-spec-proposals/pull/4310
- Element Call: https://github.com/element-hq/element-call
- lk-jwt-service: https://github.com/element-hq/lk-jwt-service
- matrix-js-sdk MatrixRTC: https://github.com/matrix-org/matrix-js-sdk/tree/develop/src/matrixrtc
- Tesseract: https://github.com/surakin/tesseract
- LiveKit Rust SDK: https://github.com/livekit/rust-sdks
