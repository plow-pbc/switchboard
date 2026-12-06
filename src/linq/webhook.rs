//! Inbound messages through a real Linq webhook: Linq posts each event to a
//! public URL that reaches a local port, signed with the subscription's
//! secret (Standard Webhooks). Only verified events are passed on.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::message::{Received, parse_received};

/// How far a delivery's timestamp may be from now, in seconds, so a
/// recorded delivery can't be replayed later.
const TOLERANCE: u64 = 5 * 60;

/// A local server taking Linq's deliveries on any path. Dropping it stops
/// the server.
pub struct Receiver {
    server: JoinHandle<()>,
    messages: mpsc::UnboundedReceiver<Received>,
}

type Shared = (mpsc::UnboundedSender<Received>, Arc<[u8]>);

impl Receiver {
    /// Serve on `socket`, passing on events signed with `key`.
    pub fn serve(socket: TcpListener, key: Arc<[u8]>) -> Receiver {
        let (sender, messages) = mpsc::unbounded_channel();
        let app = Router::new().fallback_service(post(receive).with_state((sender, key)));
        let server = tokio::spawn(async move {
            let _ = axum::serve(socket, app).await;
        });
        Receiver { server, messages }
    }

    /// The next message received, or `None` if the server has stopped.
    pub async fn next(&mut self) -> Option<Received> {
        self.messages.recv().await
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The HMAC key in a `whsec_…` signing secret: 24 to 64 bytes, as Standard
/// Webhooks has it, so a short or empty key can't make forgery easy.
pub fn signing_key(secret: &str) -> Option<Arc<[u8]>> {
    let key = STANDARD.decode(secret.strip_prefix("whsec_")?).ok()?;
    (24..=64).contains(&key.len()).then(|| Arc::from(key))
}

/// An unverified event gets 401, which Linq doesn't retry. A verified one
/// gets 200 even if it is skipped: a 5xx would make Linq retry it.
async fn receive(
    State((sender, key)): State<Shared>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.expect("the clock is after 1970").as_secs();
    if !verified(&key, &headers, &body, now) {
        return StatusCode::UNAUTHORIZED;
    }
    if let Some(received) = parse_received(&body) {
        let _ = sender.send(received);
    }
    StatusCode::OK
}

/// Whether one of the `v1` signatures in `webhook-signature` is the HMAC of
/// `{webhook-id}.{webhook-timestamp}.{body}` under `key`, and the timestamp
/// is within `TOLERANCE` of `now` (Unix seconds).
fn verified(key: &[u8], headers: &HeaderMap, body: &[u8], now: u64) -> bool {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (Some(id), Some(timestamp), Some(signatures)) = (
        header("webhook-id"),
        header("webhook-timestamp"),
        header("webhook-signature"),
    ) else {
        return false;
    };
    let Ok(sent) = timestamp.parse::<u64>() else {
        return false;
    };
    if sent.abs_diff(now) > TOLERANCE {
        return false;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(body);
    signatures
        .split(' ')
        .filter_map(|signature| signature.strip_prefix("v1,"))
        .filter_map(|signature| STANDARD.decode(signature).ok())
        // `verify_slice` compares in constant time.
        .any(|signature| mac.clone().verify_slice(&signature).is_ok())
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::http::HeaderValue;

    use super::*;

    /// A 32-byte signing key, built at run time so no key sits in the source.
    pub(crate) fn key() -> Vec<u8> {
        (1..=32).collect()
    }

    /// A key of the same length that isn't `key()`.
    pub(crate) fn wrong_key() -> Vec<u8> {
        key().into_iter().rev().collect()
    }

    /// `key()` as the `whsec_…` signing secret Linq hands out.
    pub(crate) fn signing_secret() -> String {
        format!("whsec_{}", STANDARD.encode(key()))
    }
    const NOW: u64 = 1_796_000_000;

    /// Standard Webhooks headers signing `body` under `key` at `timestamp`.
    pub(crate) fn signed(key: &[u8], body: &str, timestamp: u64) -> HeaderMap {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(format!("evt-1.{timestamp}.{body}").as_bytes());
        let signature = STANDARD.encode(mac.finalize().into_bytes());
        let mut headers = HeaderMap::new();
        let mut set = |name, value: String| {
            headers.insert(name, HeaderValue::from_str(&value).unwrap());
        };
        set("webhook-id", "evt-1".into());
        set("webhook-timestamp", timestamp.to_string());
        set("webhook-signature", format!("v1,{signature}"));
        headers
    }

    #[test]
    fn the_signing_key_is_the_secret_decoded() {
        let secret = |key: &[u8]| format!("whsec_{}", STANDARD.encode(key));
        assert_eq!(*signing_key(&signing_secret()).unwrap(), key());
        let refused = [
            STANDARD.encode(key()),
            secret(b""),
            secret(&[7; 23]),
            secret(&[7; 65]),
            "whsec_not base64".into(),
        ];
        for (case, secret) in refused.iter().enumerate() {
            assert!(signing_key(secret).is_none(), "refused case {case}");
        }
    }

    #[test]
    fn only_a_fresh_event_signed_with_the_key_is_verified() {
        let body = r#"{"event_type": "message.received"}"#;
        let key = key();
        let good = signed(&key, body, NOW);
        assert!(verified(&key, &good, body.as_bytes(), NOW));
        assert!(verified(&key, &good, body.as_bytes(), NOW + TOLERANCE));

        // Any one of several signatures may match.
        let mut rotated = good.clone();
        let list = format!(
            "v1,b3RoZXI= {}",
            good["webhook-signature"].to_str().unwrap()
        );
        rotated.insert("webhook-signature", HeaderValue::from_str(&list).unwrap());
        assert!(verified(&key, &rotated, body.as_bytes(), NOW));

        let mut unsigned = good.clone();
        unsigned.remove("webhook-signature");
        let rejected = [
            ("wrong key", signed(&wrong_key(), body, NOW), body, NOW),
            ("other body", good.clone(), r#"{"event_type": "x"}"#, NOW),
            ("unsigned", unsigned, body, NOW),
            ("stale", good.clone(), body, NOW + TOLERANCE + 1),
            ("from the future", good, body, NOW - TOLERANCE - 1),
        ];
        for (case, headers, body, now) in rejected {
            assert!(!verified(&key, &headers, body.as_bytes(), now), "{case}");
        }
    }
}
