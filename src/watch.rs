//! Matrix side: sync, call detection and incoming-call notifications.

use std::time::Duration;

use matrix_sdk::{
    Client, Room, RoomState,
    config::SyncSettings,
    ruma::{
        MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, events::AnySyncTimelineEvent,
        serde::Raw,
    },
};
use serde::Deserialize;
use tokio::sync::mpsc::UnboundedSender;

use crate::state::ActiveCall;

/// Event types used to ring other devices for a MatrixRTC call (MSC4075),
/// including the older `call.notify` variant some clients still send.
const NOTIFY_TYPES: &[&str] = &[
    "m.rtc.notification",
    "org.matrix.msc4075.rtc.notification",
    "m.call.notify",
    "org.matrix.msc4075.call.notify",
];

#[derive(Debug)]
pub struct Incoming {
    pub room_id: OwnedRoomId,
    pub room_name: String,
    pub caller: String,
    pub event_id: OwnedEventId,
    pub ring: bool,
    pub expires: MilliSecondsSinceUnixEpoch,
}

#[derive(Deserialize)]
struct NotifyEvent {
    #[serde(rename = "type")]
    kind: String,
    event_id: OwnedEventId,
    sender: matrix_sdk::ruma::OwnedUserId,
    origin_server_ts: MilliSecondsSinceUnixEpoch,
    content: NotifyContent,
}

#[derive(Deserialize)]
struct NotifyContent {
    #[serde(default)]
    notification_type: Option<String>,
    /// MSC4075 `m.rtc.notification`.
    #[serde(default)]
    lifetime: Option<u64>,
    #[serde(rename = "m.mentions", default)]
    mentions: Option<serde_json::Value>,
}

pub async fn room_name(room: &Room) -> String {
    room.display_name().await.map(|n| n.to_string()).unwrap_or_else(|_| room.room_id().to_string())
}

pub fn spawn(client: Client, incoming: UnboundedSender<Incoming>) {
    client.add_event_handler(move |raw: Raw<AnySyncTimelineEvent>, room: Room, client: Client| {
        let incoming = incoming.clone();
        async move {
            let Ok(ev) = raw.deserialize_as_unchecked::<NotifyEvent>() else { return };
            if !NOTIFY_TYPES.contains(&ev.kind.as_str()) || Some(&*ev.sender) == client.user_id() {
                return;
            }
            let lifetime = ev.content.lifetime.unwrap_or(30_000);
            let now = MilliSecondsSinceUnixEpoch::now().get();
            let expires = ev.origin_server_ts.get() + matrix_sdk::ruma::UInt::try_from(lifetime).unwrap_or_default();
            if expires <= now {
                return; // Old notification from history.
            }
            let me = client.user_id().map(|u| u.to_string()).unwrap_or_default();
            let mentions = ev.content.mentions.unwrap_or_default();
            let mentioned = mentions["room"].as_bool().unwrap_or(false)
                || mentions["user_ids"].as_array().is_some_and(|a| a.iter().any(|u| u == &me[..]));
            let is_dm = room.is_direct().await.unwrap_or(false);
            if !(mentioned || is_dm) {
                return;
            }
            let caller = match room.get_member_no_sync(&ev.sender).await {
                Ok(Some(m)) => m.display_name().unwrap_or(ev.sender.localpart()).to_owned(),
                _ => ev.sender.to_string(),
            };
            let _ = incoming.send(Incoming {
                room_id: room.room_id().to_owned(),
                room_name: room_name(&room).await,
                caller,
                event_id: ev.event_id,
                ring: ev.content.notification_type.as_deref() == Some("ring") || is_dm,
                expires: MilliSecondsSinceUnixEpoch(expires),
            });
        }
    });

    tokio::spawn(async move {
        loop {
            if let Err(e) = client.sync(SyncSettings::default().timeout(Duration::from_secs(30))).await {
                tracing::warn!("sync failed, retrying: {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    });
}

/// All joined rooms (sorted by name) and the rooms with an active call.
pub async fn snapshot(client: &Client) -> (Vec<(OwnedRoomId, String)>, Vec<ActiveCall>) {
    let me = client.user_id().map(ToOwned::to_owned);
    let mut rooms = Vec::new();
    let mut calls = Vec::new();
    for room in client.joined_rooms() {
        if room.state() != RoomState::Joined {
            continue;
        }
        let name = room_name(&room).await;
        if room.has_active_room_call() {
            let mut others = Vec::new();
            let mut me_in_call = false;
            for uid in room.active_room_call_participants() {
                if Some(&uid) == me.as_ref() {
                    me_in_call = true;
                    continue;
                }
                let display = match room.get_member_no_sync(&uid).await {
                    Ok(Some(m)) => m.display_name().unwrap_or(uid.localpart()).to_owned(),
                    _ => uid.localpart().to_owned(),
                };
                if !others.contains(&display) {
                    others.push(display);
                }
            }
            calls.push(ActiveCall { room_id: room.room_id().to_owned(), room_name: name.clone(), others, me_in_call });
        }
        rooms.push((room.room_id().to_owned(), name));
    }
    rooms.sort_by_key(|(_, n)| n.to_lowercase());
    (rooms, calls)
}
