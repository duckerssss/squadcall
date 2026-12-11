//! Login (OAuth 2.0 / MAS, browser based) and session persistence.

use std::{os::unix::fs::PermissionsExt, path::PathBuf};

use anyhow::{Context, Result, bail};
use matrix_sdk::{
    Client, SessionChange,
    authentication::oauth::{
        ClientId, OAuthSession, UserSession,
        registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
    },
    ruma::serde::Raw,
    store::RoomLoadSettings,
    utils::local_server::{LocalServerBuilder, LocalServerIpAddress, LocalServerResponse},
};
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::data_dir;

#[derive(Serialize, Deserialize)]
struct StoredSession {
    homeserver: String,
    client_id: String,
    db_passphrase: String,
    user: UserSession,
}

fn session_path() -> PathBuf {
    data_dir().join("session.json")
}

fn store_path() -> PathBuf {
    data_dir().join("store")
}

fn write_private(path: &PathBuf, contents: &str) -> Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

async fn build_client(server: &str, passphrase: &str) -> Result<Client> {
    Ok(Client::builder()
        .server_name_or_homeserver_url(server)
        .sqlite_store(store_path(), Some(passphrase))
        .handle_refresh_tokens()
        .build()
        .await?)
}

fn client_metadata(redirect: &Url) -> Raw<ClientMetadata> {
    let mut meta = ClientMetadata::new(
        ApplicationType::Native,
        vec![OAuthGrantType::AuthorizationCode { redirect_uris: vec![redirect.clone()] }],
        Localized::new(Url::parse("https://example.org/squadcall").unwrap(), []),
    );
    meta.client_name = Some(Localized::new("Squadcall".to_owned(), []));
    Raw::new(&meta).expect("client metadata serializes")
}

/// Interactive login: opens the homeserver's login page in the browser.
pub async fn login(server: &str) -> Result<()> {
    if session_path().exists() {
        bail!("already logged in (delete {} to log in again)", session_path().display());
    }
    // Start from a clean store so the device keys belong to this session.
    let _ = std::fs::remove_dir_all(store_path());

    let passphrase = Alphanumeric.sample_string(&mut rand::thread_rng(), 32);
    let client = build_client(server, &passphrase).await?;

    let (redirect, redirect_handle) = LocalServerBuilder::new()
        .ip_address(LocalServerIpAddress::Localhostv4)
        .response(LocalServerResponse::Html(
            "<h2>Squadcall is logged in. You can close this tab.</h2>".to_owned(),
        ))
        .spawn()
        .await?;

    let oauth = client.oauth();
    let auth = oauth
        .login(redirect.clone(), None, Some(client_metadata(&redirect).into()), None)
        .build()
        .await
        .context("starting OAuth login (does the server support MAS/OAuth?)")?;

    println!("Opening the login page in your browser:\n{}", auth.url);
    let _ = std::process::Command::new("xdg-open").arg(auth.url.as_str()).spawn();

    let Some(query) = redirect_handle.await else { bail!("login was cancelled") };
    oauth.finish_login(matrix_sdk::utils::UrlOrQuery::Query(query.0)).await?;

    let session = oauth.full_session().context("no session after login")?;
    save(&client, &session, &passphrase)?;
    println!("Logged in as {}", session.user.meta.user_id);
    println!("Run `squadcall` and verify this session from Element X (or with your recovery key).");
    Ok(())
}

fn save(client: &Client, session: &OAuthSession, passphrase: &str) -> Result<()> {
    let stored = StoredSession {
        homeserver: client.homeserver().to_string(),
        client_id: session.client_id.as_str().to_owned(),
        db_passphrase: passphrase.to_owned(),
        user: session.user.clone(),
    };
    write_private(&session_path(), &serde_json::to_string(&stored)?)
}

/// Restore the saved session and keep the session file up to date when the
/// access token is refreshed (otherwise the next start would be logged out).
pub async fn restore() -> Result<Client> {
    let raw = std::fs::read_to_string(session_path())
        .context("not logged in, run `squadcall login <server>` first")?;
    let stored: StoredSession = serde_json::from_str(&raw)?;
    let client = build_client(&stored.homeserver, &stored.db_passphrase).await?;
    client
        .oauth()
        .restore_session(
            OAuthSession { client_id: ClientId::new(stored.client_id.clone()), user: stored.user },
            RoomLoadSettings::default(),
        )
        .await?;

    let mut changes = client.subscribe_to_session_changes();
    let c = client.clone();
    let passphrase = stored.db_passphrase;
    tokio::spawn(async move {
        while let Ok(change) = changes.recv().await {
            match change {
                SessionChange::TokensRefreshed => {
                    if let Some(session) = c.oauth().full_session()
                        && let Err(e) = save(&c, &session, &passphrase)
                    {
                        tracing::error!("saving refreshed session failed: {e:#}");
                    }
                }
                SessionChange::UnknownToken(_) => {
                    tracing::error!("session was logged out by the server");
                }
            }
        }
    });
    Ok(client)
}
