//! teleportty trial 2: workspace store on Nostr, addressed by a UUID only.
//!
//! The UUID is the capability: a Nostr key pair is derived from it, the
//! workspace JSON is NIP-44 encrypted to that key and published as a NIP-78
//! addressable event (kind 30078, d = "teleportty/workspace"). Any machine that
//! knows the UUID derives the same key, fetches the event and decrypts it.
//!
//!   teleportty-store new                 print a fresh workspace UUID
//!   teleportty-store put UUID FILE.json  encrypt + publish; per-relay result
//!   teleportty-store get UUID            fetch from each relay; newest wins
//!
//! Relays: TELEPORTTY_RELAYS (comma separated) or the built-in list.

use std::time::Duration;

use hkdf::Hkdf;
use nostr::nips::nip44;
use nostr_sdk::prelude::*;
use sha2::Sha256;
use uuid::Uuid;

const D_TAG: &str = "teleportty/workspace";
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

async fn put(uuid: &Uuid, json: &str) -> Res<()> {
    serde_json::from_str::<serde_json::Value>(json)?; // must be JSON
    let keys = keys_from_uuid(uuid)?;
    let content = nip44::encrypt(keys.secret_key(), &keys.public_key(), json, nip44::Version::V2)?;
    let event = EventBuilder::new(Kind::ApplicationSpecificData, content)
        .tag(Tag::identifier(D_TAG))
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
    let filter = Filter::new()
        .author(keys.public_key())
        .kind(Kind::ApplicationSpecificData)
        .identifier(D_TAG);
    let mut newest: Option<Event> = None;
    let mut found = 0;
    let all = relays();
    for r in &all {
        let client = Client::default();
        client.add_relay(r.as_str()).await?;
        client.connect().await;
        let res = client.fetch_events(filter.clone()).timeout(Duration::from_secs(8)).await;
        match res {
            Ok(events) => match events.into_iter().max_by_key(|e| e.created_at) {
                Some(e) => {
                    found += 1;
                    println!("  found   {r}  created_at {}", e.created_at);
                    if newest.as_ref().map_or(true, |n| e.created_at > n.created_at) {
                        newest = Some(e);
                    }
                }
                None => println!("  absent  {r}"),
            },
            Err(e) => println!("  ERROR   {r}  {e}"),
        }
        client.shutdown().await;
    }
    println!("found on {found}/{} relays", all.len());
    match newest {
        Some(e) => {
            e.verify()?;
            let json = nip44::decrypt(keys.secret_key(), &keys.public_key(), &e.content)?;
            println!("--- newest (created_at {}) ---\n{json}", e.created_at);
            Ok(())
        }
        None => Err("workspace not found on any relay".into()),
    }
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["new"] => println!("{}", Uuid::new_v4()),
        ["put", uuid, file] => put(&Uuid::parse_str(uuid)?, &std::fs::read_to_string(file)?).await?,
        ["get", uuid] => get(&Uuid::parse_str(uuid)?).await?,
        _ => {
            eprintln!("usage: teleportty-store new | put UUID FILE.json | get UUID");
            std::process::exit(2);
        }
    }
    Ok(())
}
