//! Sharing a workspace through Nostr relays, addressed by its UUID only.
//!
//! The UUID is the capability: a Nostr key pair is derived from it, the
//! workspace JSON is NIP-44 encrypted to that key and kept as one NIP-78
//! addressable event (kind 30078, d = "teleportty/workspace"). Every machine
//! that knows the UUID derives the same key.
//!
//! Relays: TELEPORTTY_RELAYS (comma separated) or the built-in list.

use std::time::Duration;

use hkdf::Hkdf;
use nostr::nips::nip44;
use nostr_sdk::prelude::*;
use sha2::Sha256;
use tauri::AppHandle;
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

const D_TAG: &str = "teleportty/workspace";
const DEBOUNCE: Duration = Duration::from_secs(2);
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_RELAYS: &[&str] = &[
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://nostr.mom",
    "wss://relay.snort.social",
    "wss://offchain.pub",
    "wss://relay.nostr.net",
];

fn relays() -> Vec<String> {
    match std::env::var("TELEPORTTY_RELAYS") {
        Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| s.trim().to_string()).collect(),
        _ => DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
    }
}

/// UUID -> Nostr keys (HKDF-SHA256; retried with a counter in the
/// astronomically unlikely case the output is not a valid secp256k1 scalar).
fn keys_from_uuid(uuid: &Uuid) -> Option<Keys> {
    let hk = Hkdf::<Sha256>::new(Some(b"teleportty/v1"), uuid.as_bytes());
    (0u8..=255).find_map(|counter| {
        let mut okm = [0u8; 32];
        hk.expand(&[b"nostr-secret-key".as_slice(), &[counter]].concat(), &mut okm).ok()?;
        SecretKey::from_slice(&okm).ok().map(Keys::new)
    })
}

fn filter(keys: &Keys) -> Filter {
    Filter::new().author(keys.public_key()).kind(Kind::ApplicationSpecificData).identifier(D_TAG)
}

async fn connect() -> Client {
    let client = Client::default();
    for r in relays() {
        let _ = client.add_relay(r.as_str()).await;
    }
    client.connect().await;
    client
}

fn decrypt(keys: &Keys, event: &Event) -> Option<String> {
    if event.pubkey != keys.public_key() || event.verify().is_err() {
        return None;
    }
    nip44::decrypt(keys.secret_key(), &keys.public_key(), &event.content).ok()
}

/// Every copy the relays hold, decrypted (they may hold different versions).
async fn fetch_all(client: &Client, keys: &Keys) -> Vec<String> {
    match client.fetch_events(filter(keys)).timeout(FETCH_TIMEOUT).await {
        Ok(events) => events.into_iter().filter_map(|e| decrypt(keys, &e)).collect(),
        Err(e) => {
            eprintln!("teleportty: fetch failed: {e}");
            Vec::new()
        }
    }
}

/// One-shot fetch for `--open UUID` (before the app runs).
pub async fn fetch(uuid: Uuid) -> Vec<String> {
    let Some(keys) = keys_from_uuid(&uuid) else { return Vec::new() };
    let client = connect().await;
    let found = fetch_all(&client, &keys).await;
    client.shutdown().await;
    found
}

async fn publish(client: &Client, keys: &Keys, app: &AppHandle) {
    let Some((json, revision, updated_at)) = crate::shared_payload(app) else { return };
    let event = nip44::encrypt(keys.secret_key(), &keys.public_key(), &json, nip44::Version::V2)
        .map_err(|e| e.to_string())
        .and_then(|content| {
            EventBuilder::new(Kind::ApplicationSpecificData, content)
                .tag(Tag::identifier(D_TAG))
                .custom_created_at(Timestamp::from(updated_at))
                .finalize(keys)
                .map_err(|e| e.to_string())
        });
    match event {
        Ok(event) => match client.send_event(&event).await {
            Ok(out) => eprintln!(
                "teleportty: published revision {revision} to {}/{} relays",
                out.success.len(),
                out.success.len() + out.failed.len()
            ),
            Err(e) => eprintln!("teleportty: publish failed: {e}"),
        },
        Err(e) => eprintln!("teleportty: publish failed: {e}"),
    }
}

/// Keep a shared workspace in step with the relays: take newer remote
/// versions, publish local changes (`changes` gets a message per change).
pub async fn run(app: AppHandle, uuid: Uuid, mut changes: UnboundedReceiver<()>) {
    let Some(keys) = keys_from_uuid(&uuid) else { return };
    let client = connect().await;
    let mut notes = client.notifications();

    // Start from the newest version: take theirs if newer; publish ours if
    // the relays have nothing or only older ones.
    let found = fetch_all(&client, &keys).await;
    let mut ours_is_newer = true;
    for json in &found {
        ours_is_newer &= crate::apply_remote(&app, json) == std::cmp::Ordering::Less;
    }
    eprintln!("teleportty: sharing {uuid}; {} versions on the relays", found.len());
    if ours_is_newer {
        publish(&client, &keys, &app).await;
    }
    if let Err(e) = client.subscribe(filter(&keys)).await {
        eprintln!("teleportty: subscribe failed: {e}");
    }

    loop {
        tokio::select! {
            note = notes.next() => match note {
                Some(ClientNotification::Event { event, .. }) => {
                    if let Some(json) = decrypt(&keys, &event) {
                        crate::apply_remote(&app, &json);
                    }
                }
                Some(_) => {}
                None => break,
            },
            change = changes.recv() => {
                if change.is_none() {
                    break;
                }
                tokio::time::sleep(DEBOUNCE).await;
                while changes.try_recv().is_ok() {}
                publish(&client, &keys, &app).await;
            }
        }
    }
}
