//! teleportty-store: look at (or write) what a shared workspace keeps on
//! the Nostr relays, addressed by its UUID only. A helper for debugging;
//! teleportty itself does not need it.
//!
//! The UUID is the capability: a Nostr key pair is derived from it, and
//! what is shared is NIP-44 encrypted to that key and kept as NIP-78
//! addressable events (kind 30078):
//!
//!   d = "teleportty/v2/index"         workspace name, hosts, the windows in order
//!   d = "teleportty/v2/window/<id>"   one window: name, tabs, splits (or
//!                                     `{"deleted": true}` once it is deleted)
//!
//!   teleportty-store new                   print a fresh workspace UUID
//!   teleportty-store get UUID              fetch every event of the workspace;
//!                                          print the newest of each d-tag, decrypted
//!   teleportty-store put UUID D FILE.json  encrypt + publish FILE as the event
//!                                          with d-tag D; per-relay result
//!
//! Relays: TELEPORTTY_RELAYS (comma separated) or the built-in list.

use std::time::Duration;

use hkdf::Hkdf;
use nostr::nips::nip44;
use nostr_sdk::prelude::*;
use sha2::Sha256;
use uuid::Uuid;

/// the d-tags teleportty uses start with this
const D_PREFIX: &str = "teleportty/v2/";
const DEFAULT_RELAYS: &[&str] = &[
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://nostr.mom",
    "wss://relay.snort.social",
    "wss://offchain.pub",
    "wss://nostr.oxtr.dev",
    "wss://relay.nostr.net",
];

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn relays() -> Vec<String> {
    match std::env::var("TELEPORTTY_RELAYS") {
        Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| s.trim().to_string()).collect(),
        _ => DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
    }
}

/// UUID -> Nostr keys (HKDF-SHA256; retried with a counter in the
/// astronomically unlikely case the output is not a valid secp256k1 scalar).
fn keys_from_uuid(uuid: &Uuid) -> Res<Keys> {
    let hk = Hkdf::<Sha256>::new(Some(b"teleportty/v1"), uuid.as_bytes());
    for counter in 0u8..=255 {
        let mut okm = [0u8; 32];
        hk.expand(&[b"nostr-secret-key".as_slice(), &[counter]].concat(), &mut okm)
            .map_err(|e| e.to_string())?;
        if let Ok(sk) = SecretKey::from_slice(&okm) {
            return Ok(Keys::new(sk));
        }
    }
    Err("key derivation failed".into())
}

async fn put(uuid: &Uuid, d: &str, json: &str) -> Res<()> {
    if !d.starts_with(D_PREFIX) {
        return Err(format!("the d-tag must start with {D_PREFIX}").into());
    }
    serde_json::from_str::<serde_json::Value>(json)?; // must be JSON
    let keys = keys_from_uuid(uuid)?;
    let content = nip44::encrypt(keys.secret_key(), &keys.public_key(), json, nip44::Version::V2)?;
    let event = EventBuilder::new(Kind::ApplicationSpecificData, content)
        .tag(Tag::identifier(d))
        .finalize(&keys)?;
    println!("event {} created_at {} ({} bytes encrypted)",
             event.id, event.created_at, event.content.len());

    let client = Client::default();
    for r in relays() {
        client.add_relay(r.as_str()).await?;
    }
    client.connect().await;
    let out = client.send_event(&event).await?;
    let mut ok: Vec<String> = out.success.keys().map(|u| u.to_string()).collect();
    ok.sort();
    for u in &ok {
        println!("  ok      {u}");
    }
    let mut failed: Vec<(String, String)> =
        out.failed.iter().map(|(u, e)| (u.to_string(), e.to_string())).collect();
    failed.sort();
    for (u, e) in &failed {
        println!("  FAILED  {u}  {e}");
    }
    println!("accepted by {}/{} relays", ok.len(), ok.len() + failed.len());
    client.shutdown().await;
    Ok(())
}

async fn get(uuid: &Uuid) -> Res<()> {
    let keys = keys_from_uuid(uuid)?;
    // everything this key has published: the index and every window
    let filter = Filter::new().author(keys.public_key()).kind(Kind::ApplicationSpecificData);
    let client = Client::default();
    for r in relays() {
        client.add_relay(r.as_str()).await?;
    }
    client.connect().await;
    let events = client.fetch_events(filter).timeout(Duration::from_secs(8)).await?;
    client.shutdown().await;
    // the relays may hold different versions: the newest of each d-tag
    let mut newest: std::collections::BTreeMap<String, Event> = std::collections::BTreeMap::new();
    for e in events {
        let Some(d) = e.tags.identifier().map(|d| d.to_string()) else { continue };
        if !d.starts_with(D_PREFIX) || e.verify().is_err() {
            continue;
        }
        if newest.get(&d).is_none_or(|n| e.created_at > n.created_at) {
            newest.insert(d, e);
        }
    }
    if newest.is_empty() {
        return Err("workspace not found on any relay".into());
    }
    for (d, e) in &newest {
        let json = nip44::decrypt(keys.secret_key(), &keys.public_key(), &e.content)?;
        println!("--- {d} (created_at {}) ---\n{json}", e.created_at);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["new"] => println!("{}", Uuid::new_v4()),
        ["put", uuid, d, file] => put(&Uuid::parse_str(uuid)?, d, &std::fs::read_to_string(file)?).await?,
        ["get", uuid] => get(&Uuid::parse_str(uuid)?).await?,
        _ => {
            eprintln!("usage: teleportty-store new | get UUID | put UUID D-TAG FILE.json");
            std::process::exit(2);
        }
    }
    Ok(())
}
