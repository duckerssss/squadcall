//! Avatar and display-name lookup for the call UI.
//!
//! `avatar_bytes` returns a 96x96 cropped thumbnail of a user's avatar
//! (room member avatar first, global profile avatar as fallback). Results are
//! kept in memory keyed by mxc URI, so repeated calls cost nothing. The SDK's
//! media cache is used too, so thumbnails survive restarts.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use matrix_sdk::media::{MediaFormat, MediaRequestParameters, MediaThumbnailSettings};
use matrix_sdk::ruma::api::client::media::get_content_thumbnail::v3::Method;
use matrix_sdk::ruma::api::client::profile::AvatarUrl;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{OwnedMxcUri, OwnedUserId, UInt, UserId};
use matrix_sdk::{Client, Room};

const THUMB_SIZE: u32 = 96;

/// Thumbnail bytes by mxc URI. `None` records an empty response so it is
/// not retried on every roster update; errors are not cached.
fn thumbs() -> &'static Mutex<HashMap<OwnedMxcUri, Option<Vec<u8>>>> {
    static C: OnceLock<Mutex<HashMap<OwnedMxcUri, Option<Vec<u8>>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Global-profile avatar URI by user, for users without a room avatar.
/// Avoids one profile request per call.
fn profile_avatars() -> &'static Mutex<HashMap<OwnedUserId, Option<OwnedMxcUri>>> {
    static C: OnceLock<Mutex<HashMap<OwnedUserId, Option<OwnedMxcUri>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn avatar_uri(client: &Client, room: &Room, user_id: &UserId) -> Option<OwnedMxcUri> {
    if let Ok(Some(member)) = room.get_member_no_sync(user_id).await {
        if let Some(uri) = member.avatar_url() {
            return Some(uri.to_owned());
        }
    }
    if let Some(cached) = profile_avatars()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(user_id)
    {
        return cached.clone();
    }
    let uri = match client
        .account()
        .fetch_profile_field_of_static::<AvatarUrl>(user_id.to_owned())
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!("avatars: profile lookup for {user_id} failed: {e}");
            None
        }
    };
    profile_avatars()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(user_id.to_owned(), uri.clone());
    uri
}

/// A 96x96 cropped thumbnail (encoded PNG/JPEG/WebP) of `user_id`'s avatar
/// in `room`, falling back to their global profile avatar. None when the
/// user has no avatar or anything fails.
pub async fn avatar_bytes(client: &Client, room: &Room, user_id: &UserId) -> Option<Vec<u8>> {
    let uri = avatar_uri(client, room, user_id).await?;
    if let Some(cached) = thumbs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&uri)
    {
        return cached.clone();
    }
    let size = UInt::from(THUMB_SIZE);
    let request = MediaRequestParameters {
        source: MediaSource::Plain(uri.clone()),
        format: MediaFormat::Thumbnail(MediaThumbnailSettings::with_method(
            Method::Crop,
            size,
            size,
        )),
    };
    let bytes = match client.media().get_media_content(&request, true).await {
        Ok(b) if !b.is_empty() => Some(b),
        Ok(_) => None,
        Err(e) => {
            // Not cached: a network error may be transient.
            tracing::debug!("avatars: thumbnail {uri} failed: {e}");
            return None;
        }
    };
    thumbs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(uri, bytes.clone());
    bytes
}

/// `user_id`'s display name in `room`, falling back to the localpart.
pub async fn display_name(room: &Room, user_id: &UserId) -> String {
    if let Ok(Some(member)) = room.get_member_no_sync(user_id).await {
        if let Some(name) = member.display_name() {
            if !name.trim().is_empty() {
                return name.to_owned();
            }
        }
    }
    user_id.localpart().to_owned()
}
