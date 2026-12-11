//! Verifying this session: with the recovery key, or with emoji from another
//! of your own devices (e.g. Element X).

use std::{io::Write, time::Duration};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use matrix_sdk::{
    Client,
    config::SyncSettings,
    encryption::verification::{
        SasState, SasVerification, Verification, VerificationRequest, VerificationRequestState,
    },
    ruma::events::key::verification::request::ToDeviceKeyVerificationRequestEvent,
};

/// Keeps syncing in the background so to-device verification messages arrive.
async fn start_syncing(client: &Client) -> Result<tokio::task::JoinHandle<()>> {
    client.sync_once(SyncSettings::default()).await.context("initial sync")?;
    let c = client.clone();
    Ok(tokio::spawn(async move {
        let _ = c.sync(SyncSettings::default().timeout(Duration::from_secs(10))).await;
    }))
}

fn read_line_hidden(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    if tty {
        let _ = std::process::Command::new("stty").arg("-echo").status();
    }
    let mut line = String::new();
    let res = std::io::stdin().read_line(&mut line);
    if tty {
        let _ = std::process::Command::new("stty").arg("echo").status();
        println!();
    }
    res?;
    Ok(line.trim().to_owned())
}

/// Waits (up to ~30 s) for this device to show up as signed by our own
/// cross-signing identity; the signature can take a moment to arrive.
async fn report(client: &Client) -> Result<()> {
    for _ in 0..15 {
        let own = client.encryption().get_own_device().await?.context("no own device")?;
        if own.is_cross_signed_by_owner() {
            println!("✅ This session is verified.");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    println!("⚠️  This session is still not verified. Run `squadcall status` for details.");
    Ok(())
}

/// Read-only overview of this session's encryption state.
pub async fn status(client: Client) -> Result<()> {
    client.sync_once(SyncSettings::default()).await.context("sync")?;
    let enc = client.encryption();
    let own = enc.get_own_device().await?.context("no own device")?;
    let cs = enc.cross_signing_status().await;
    println!("user:                 {}", client.user_id().map(|u| u.as_str()).unwrap_or("?"));
    println!("device:               {}", own.device_id());
    println!("session verified:     {}", own.is_cross_signed_by_owner());
    println!(
        "cross-signing keys:   master={} self-signing={} user-signing={}",
        cs.as_ref().is_some_and(|c| c.has_master),
        cs.as_ref().is_some_and(|c| c.has_self_signing),
        cs.as_ref().is_some_and(|c| c.has_user_signing),
    );
    println!("recovery:             {:?}", enc.recovery().state());
    println!("key backup:           {:?}", enc.backups().state());
    Ok(())
}

pub async fn recover(client: Client) -> Result<()> {
    let sync = start_syncing(&client).await?;
    let key = read_line_hidden("Recovery key (input hidden): ")?;
    if key.is_empty() {
        bail!("no key entered");
    }
    client.encryption().recovery().recover(&key).await.context("recovery key was not accepted")?;
    println!("Recovery key accepted.");
    // With the self-signing key now imported, make sure this device is signed.
    let own = client.encryption().get_own_device().await?.context("no own device")?;
    if !own.is_cross_signed_by_owner() {
        own.verify().await.context("signing this device")?;
    }
    report(&client).await?;
    sync.abort();
    Ok(())
}

pub async fn emoji(client: Client) -> Result<()> {
    let me = client.user_id().context("not logged in")?.to_owned();

    // Requests started from another client ("Verify session" in Element,
    // FluffyChat, Fractal, Nheko, ...) arrive as to-device events.
    let (incoming_tx, mut incoming_rx) = tokio::sync::mpsc::unbounded_channel();
    let own = me.clone();
    client.add_event_handler(move |ev: ToDeviceKeyVerificationRequestEvent, client: Client| {
        let tx = incoming_tx.clone();
        let own = own.clone();
        async move {
            if ev.sender != own {
                return;
            }
            if let Some(req) =
                client.encryption().get_verification_request(&ev.sender, &ev.content.transaction_id).await
            {
                let _ = tx.send(req);
            }
        }
    });

    let sync = start_syncing(&client).await?;
    let identity = client
        .encryption()
        .get_user_identity(&me)
        .await?
        .context("your account has no cross-signing identity yet; set up recovery in another client first")?;

    let outgoing = identity.request_verification().await?;
    println!("Verification request sent to your other sessions.");
    println!("Accept it in any Matrix client, or start \"Verify session\" there for this device…");

    let request = tokio::select! {
        r = wait_ready(&outgoing) => { r?; outgoing }
        Some(incoming) = incoming_rx.recv() => {
            let _ = outgoing.cancel().await;
            println!("Got a verification request from another session, accepting…");
            incoming.accept().await?;
            incoming
        }
        _ = tokio::time::sleep(Duration::from_secs(300)) => bail!("timed out waiting for another session"),
    };

    let sas = to_sas(&request).await?;
    if let Some(sas) = sas {
        run_sas(sas).await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    report(&client).await?;
    sync.abort();
    Ok(())
}

/// Waits until the other side accepted our request.
async fn wait_ready(request: &VerificationRequest) -> Result<()> {
    let mut changes = request.changes();
    loop {
        if matches!(
            request.state(),
            VerificationRequestState::Ready { .. } | VerificationRequestState::Transitioned { .. }
        ) {
            return Ok(());
        }
        match changes.next().await {
            Some(VerificationRequestState::Cancelled(info)) => bail!("cancelled: {}", info.reason()),
            Some(_) => {}
            None => bail!("verification request ended"),
        }
    }
}

/// Gets an emoji (SAS) verification going, whichever side starts it.
/// Returns `None` if the request already finished.
async fn to_sas(request: &VerificationRequest) -> Result<Option<SasVerification>> {
    let mut changes = request.changes();
    let mut state = request.state();
    loop {
        match state {
            VerificationRequestState::Ready { .. } => {
                if let Some(sas) = request.start_sas().await? {
                    return Ok(Some(sas));
                }
            }
            VerificationRequestState::Transitioned { verification: Verification::SasV1(sas), .. } => {
                sas.accept().await?;
                return Ok(Some(sas));
            }
            VerificationRequestState::Transitioned { .. } => {
                bail!("the other session picked QR verification; pick emoji verification instead")
            }
            VerificationRequestState::Cancelled(info) => bail!("cancelled: {}", info.reason()),
            VerificationRequestState::Done => return Ok(None),
            _ => {}
        }
        state = tokio::time::timeout(Duration::from_secs(300), changes.next())
            .await
            .context("timed out waiting for the other session")?
            .context("verification request ended")?;
    }
}

async fn run_sas(sas: SasVerification) -> Result<()> {
    let mut changes = sas.changes();
    while let Some(state) = changes.next().await {
        match state {
            SasState::KeysExchanged { .. } => {
                let emojis = sas.emoji().context("the other device does not support emoji")?;
                println!("\nCompare these emoji with your phone:\n");
                for e in &emojis {
                    print!("  {} {:<10}", e.symbol, e.description);
                }
                println!("\n");
                let answer = {
                    print!("Do they match? [y/N] ");
                    std::io::stdout().flush()?;
                    let mut l = String::new();
                    std::io::stdin().read_line(&mut l)?;
                    l.trim().to_lowercase()
                };
                if answer == "y" || answer == "yes" {
                    sas.confirm().await?;
                    println!("Confirmed. Now confirm on your phone too…");
                } else {
                    sas.mismatch().await?;
                    bail!("emoji did not match, verification cancelled");
                }
            }
            SasState::Done { .. } => return Ok(()),
            SasState::Cancelled(info) => bail!("cancelled: {}", info.reason()),
            _ => {}
        }
    }
    bail!("verification ended unexpectedly")
}
