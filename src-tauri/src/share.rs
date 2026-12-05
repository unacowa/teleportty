//! Sharing a workspace through Nostr relays, addressed by its UUID only.
//!
//! The UUID is the capability: a Nostr key pair is derived from it, and
//! what is shared is NIP-44 encrypted to that key and kept as NIP-78
//! addressable events (kind 30078). Every machine that knows the UUID
//! derives the same key.
//!
//!   d = "teleportty/v2/index"         the index: workspace name, hosts, the
//!                                     windows in order (id and name)
//!   d = "teleportty/v2/window/<id>"   one per window: its name, tabs and
//!                                     splits
//!
//! Each event carries its own `revision` and `updated_at` and is replaced
//! on its own (the higher pair wins): a change to one window on one machine
//! and to another window on another machine both survive. The windows'
//! events say which windows exist; the index gives their order. A deleted
//! window leaves the index, and its event is replaced by a deletion mark
//! (`{"deleted": true}`), which is final: a relay cannot be made to forget
//! an addressable event reliably, a replacement reaches everybody.
//!
//! What belongs to one machine (which windows are open, the current tab,
//! sizes) is not in these events (see `index_payload` / `window_payload`).
//!
//! (The d-tag of the format before windows, "teleportty/workspace", is not
//! read or written.)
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

pub const D_INDEX: &str = "teleportty/v2/index";
/// followed by the window id
pub const D_WINDOW: &str = "teleportty/v2/window/";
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
    // everything this key has published: the index and every window
    Filter::new().author(keys.public_key()).kind(Kind::ApplicationSpecificData)
}

async fn connect() -> Client {
    let client = Client::default();
    for r in relays() {
        let _ = client.add_relay(r.as_str()).await;
    }
    client.connect().await;
    client
}

/// (d-tag, JSON) of one of our events.
fn decrypt(keys: &Keys, event: &Event) -> Option<(String, String)> {
    if event.pubkey != keys.public_key() || event.verify().is_err() {
        return None;
    }
    let d = event.tags.identifier()?.to_string();
    if d != D_INDEX && !d.starts_with(D_WINDOW) {
        return None;
    }
    let json = nip44::decrypt(keys.secret_key(), &keys.public_key(), &event.content).ok()?;
    Some((d, json))
}

/// Every copy the relays hold, decrypted (they may hold different versions).
async fn fetch_all(client: &Client, keys: &Keys) -> Vec<(String, String)> {
    match client.fetch_events(filter(keys)).timeout(FETCH_TIMEOUT).await {
        Ok(events) => events.into_iter().filter_map(|e| decrypt(keys, &e)).collect(),
        Err(e) => {
            eprintln!("teleportty: fetch failed: {e}");
            Vec::new()
        }
    }
}

/// One-shot fetch for `--open UUID` (before the app runs): the index and
/// every window, as (d-tag, JSON).
pub async fn fetch(uuid: Uuid) -> Vec<(String, String)> {
    let Some(keys) = keys_from_uuid(&uuid) else { return Vec::new() };
    let client = connect().await;
    let found = fetch_all(&client, &keys).await;
    client.shutdown().await;
    found
}

/// Send what changed here since the last time: one event per changed
/// window (or its deletion mark), and the index if it changed.
async fn publish(client: &Client, keys: &Keys, app: &AppHandle) {
    for (d, json, at, what) in crate::share_payloads(app) {
        // (never 0: a relay would take that for a very old event)
        let at = if at == 0 { Timestamp::now() } else { Timestamp::from(at) };
        let event = nip44::encrypt(keys.secret_key(), &keys.public_key(), &json, nip44::Version::V2)
            .map_err(|e| e.to_string())
            .and_then(|content| {
                EventBuilder::new(Kind::ApplicationSpecificData, content)
                    .tag(Tag::identifier(d))
                    .custom_created_at(at)
                    .finalize(keys)
                    .map_err(|e| e.to_string())
            });
        match event {
            Ok(event) => match client.send_event(&event).await {
                Ok(out) => eprintln!(
                    "teleportty: published {what} to {}/{} relays",
                    out.success.len(),
                    out.success.len() + out.failed.len()
                ),
                Err(e) => eprintln!("teleportty: publish of {what} failed: {e}"),
            },
            Err(e) => eprintln!("teleportty: publish of {what} failed: {e}"),
        }
    }
}

/// Keep a shared workspace in step with the relays: take newer remote
/// versions, publish local changes (`changes` gets a message per change).
pub async fn run(app: AppHandle, uuid: Uuid, mut changes: UnboundedReceiver<()>) {
    let Some(keys) = keys_from_uuid(&uuid) else { return };
    let client = connect().await;
    let mut notes = client.notifications();

    // Start from the newest versions: take theirs where newer; publish ours
    // where the relays have nothing or only older ones.
    let found = fetch_all(&client, &keys).await;
    eprintln!("teleportty: sharing {uuid}; {} events on the relays", found.len());
    crate::share_begin(&app, &found);
    publish(&client, &keys, &app).await;
    if let Err(e) = client.subscribe(filter(&keys)).await {
        eprintln!("teleportty: subscribe failed: {e}");
    }

    loop {
        tokio::select! {
            note = notes.next() => match note {
                Some(ClientNotification::Event { event, .. }) => {
                    if let Some((d, json)) = decrypt(&keys, &event) {
                        crate::apply_remote(&app, &d, &json);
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
