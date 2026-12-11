//! MSC4153 "exclude insecure devices" mode plus the per-room identity-change
//! (pinning) warnings it depends on.
//!
//! The mode is a process-wide flag read when a matrix-sdk `Client` is built
//! (`oauth::build_configured_client`), so toggling it takes effect on the
//! next account start. The identity watcher runs regardless of the flag:
//! warning about a changed identity is useful in either mode, and in strict
//! mode a verified user's identity change blocks sending until it is resolved.

// Trimmed copy for Squadcall: only the device-trust helpers the call code needs.
use matrix_sdk_base::crypto::{CollectStrategy, DecryptionSettings, TrustRequirement};
use std::sync::atomic::{AtomicBool, Ordering};


static EXCLUDE_INSECURE_DEVICES: AtomicBool = AtomicBool::new(false);

/// Set the process-wide MSC4153 mode. Called by the C++ layer at launch (from
/// the persisted setting) and before each in-place client reload; only
/// clients built afterwards see the new value.
pub fn set_exclude_insecure_devices(enabled: bool) {
    EXCLUDE_INSECURE_DEVICES.store(enabled, Ordering::Relaxed);
}

pub(crate) fn exclude_insecure_devices() -> bool {
    EXCLUDE_INSECURE_DEVICES.load(Ordering::Relaxed)
}

static BLOCK_SENDS_ON_UNVERIFIED_DEVICES: AtomicBool = AtomicBool::new(true);

/// Set whether a send is refused when a verified member's identity changed or
/// they have a device their owner did not cross-sign. Same lifecycle as
/// [`set_exclude_insecure_devices`]: read when a client is built.
pub fn set_block_sends_on_unverified_devices(enabled: bool) {
    BLOCK_SENDS_ON_UNVERIFIED_DEVICES.store(enabled, Ordering::Relaxed);
}

pub(crate) fn block_sends_on_unverified_devices() -> bool {
    BLOCK_SENDS_ON_UNVERIFIED_DEVICES.load(Ordering::Relaxed)
}

/// Who receives room keys (and other Olm-encrypted to-device payloads).
/// `IdentityBasedStrategy` shares only with devices their owner cross-signed
/// and refuses to send while a verified user's identity has changed.
pub(crate) fn room_key_recipient_strategy(
    exclude_insecure: bool,
    block_sends: bool,
) -> CollectStrategy {
    if exclude_insecure {
        CollectStrategy::IdentityBasedStrategy
    } else if block_sends {
        // Every device of a member gets the key, but a send is refused when a
        // verified member's identity has changed or they have an unsigned
        // device, rather than sending on past a warning the user may not read
        // (Element X's default).
        CollectStrategy::ErrorOnVerifiedUserProblem
    } else {
        CollectStrategy::AllDevices
    }
}

/// Which senders' messages decrypt. `CrossSignedOrLegacy` still decrypts
/// Megolm sessions received before matrix-sdk recorded sender trust, so old
/// history doesn't turn into UTDs.
pub(crate) fn decryption_settings(exclude_insecure: bool) -> DecryptionSettings {
    DecryptionSettings {
        sender_device_trust_requirement: if exclude_insecure {
            TrustRequirement::CrossSignedOrLegacy
        } else {
            TrustRequirement::Untrusted
        },
    }
}

