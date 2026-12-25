// forget_token + IdentitySign trait for future server-rotation support
#![allow(dead_code)]

//! HTTP client for the store-and-forward queue.
//!
//! Built on `reqwest` (already in the deps tree). Holds a long-lived
//! `Identity` reference for signing the auth challenge; keeps a cached
//! bearer token until expiry and re-authenticates lazily.
//!
//! # Threading model
//!
//! Cheap to clone (`Arc` internally). Spawn one per peer? No — spawn one
//! per *queue endpoint*. The auth scope is the local NodeId, not the
//! per-pair session, so a single client can push to many recipients on
//! behalf of this device.

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::Client as HttpClient;
use thiserror::Error;
use tokio::sync::Mutex;

use crate::sync::identity::Identity;

use super::protocol::*;

/// Default per-request timeout. Pushed to the conservative end because
/// every queue call already has a TTL gate behind it; if the network is
/// flaky we'd rather give up and retry on the next event than block the
/// engine for a minute.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// SY-Q: bound the TCP+TLS connect separately from the whole-request deadline,
/// so a black-holed queue host fails fast instead of eating the full request
/// budget on the handshake alone.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// SY-Q: drop idle pooled connections after this long. The client is long-lived
/// (one per queue endpoint) and the queue is polled on a timer, so a stale
/// kept-alive socket to a server that went away is retired rather than reused.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

// The connect budget must fit inside the request budget, or it is meaningless.
const _: () = assert!(CONNECT_TIMEOUT.as_secs() < REQUEST_TIMEOUT.as_secs());

/// Build the one HTTP client every queue call goes through.
///
/// SY-Q: redirects are NEVER followed (`Policy::none()`). The default policy
/// follows up to 10 hops, and on a 307/308 resends the request body: a queue
/// server (or anything between us and it) that answered `Location: https://
/// elsewhere` would receive our signed auth proof, our bearer token (for a
/// same-host hop) and the ciphertext we push. The queue protocol has no
/// redirects, so a 3xx is just an error, surfaced as `UnknownServerError`.
fn build_http_client() -> Result<HttpClient, reqwest::Error> {
    HttpClient::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .build()
}

/// SYN-M3/M6 (audit follow-up) / SYN-I6: per-ENDPOINT response ceilings, not one
/// blanket cap. A single 64 MiB limit for every response closed "unbounded" but
/// let a compromised/buggy queue server make the client buffer up to 64 MiB for
/// what should be a sub-KB auth ack — the invariant calls for endpoint-specific,
/// mobile-sized bounds. Three tiers, each matching the protocol's OWN
/// server-side limit for that response shape:
///
/// - Tiny typed acks (auth challenge/token, push/delete/revoke acks — all a
///   handful of fixed-size fields): generous 4 KiB margin over an actual
///   payload of well under 100 bytes.
/// - Manifest (`ManifestResponse`, bounded server-side by `MAX_MANIFEST_ENTRIES`
///   = 512 entries × ~90 bytes/entry ≈ 46 KiB worst case): 128 KiB gives ~2.5x
///   margin without reopening the "why is this 64 MiB" question.
/// - Pull (raw ciphertext, bounded server-side by `MAX_MESSAGE_BYTES` = 16 MiB):
///   the one endpoint that legitimately needs a large cap. Mirrors the
///   queue service's own push-request headroom pattern rather than
///   inventing a new margin.
const TINY_RESPONSE_MAX_BYTES: usize = 4 * 1024;
const MANIFEST_RESPONSE_MAX_BYTES: usize = 128 * 1024;
const MESSAGE_RESPONSE_MAX_BYTES: usize = MAX_MESSAGE_BYTES + 4096;

#[derive(Debug, Error)]
pub enum QueueClientError {
    #[error("queue endpoint URL invalid: {0}")]
    InvalidUrl(String),

    #[error("http: {0}")]
    Http(#[from] reqwest::Error),

    #[error("server returned {0:?}: {1}")]
    Server(QueueErrorCode, String),

    #[error("server returned http status {0} without a typed error body: {1}")]
    UnknownServerError(u16, String),

    #[error("response body decode: {0}")]
    Decode(String),

    #[error("response body encode: {0}")]
    Encode(String),

    #[error("queue protocol version mismatch — server speaks v{server}, we speak v{client}")]
    UnsupportedVersion { server: u16, client: u16 },

    #[error("response body exceeded the {max}-byte ceiling (got at least {got})")]
    ResponseTooLarge { got: usize, max: usize },
}

pub type QueueResult<T> = Result<T, QueueClientError>;

#[derive(Clone)]
pub struct QueueClient {
    inner: Arc<QueueClientInner>,
}

struct QueueClientInner {
    /// Base URL like `https://queue.meetcorvux.com` (no trailing slash).
    base_url: String,
    http: HttpClient,
    /// The local device's identity. Used to sign the auth challenge.
    identity: Arc<Identity>,
    /// Cached bearer token; cleared on expiry or auth failure.
    token: Mutex<Option<CachedToken>>,
    /// Bitmask of observed server capabilities (`HEADER_SERVER_CAPS`):
    /// bit 0 = observed, bit 1 = revisions (`rev`), bit 2 = mailboxes (`mailbox`).
    /// Starts at 0 (unobserved, fail-closed: neither capability assumed).
    server_caps: std::sync::atomic::AtomicU8,
}

const CAP_OBSERVED: u8 = 1 << 0;
const CAP_REVISIONS: u8 = 1 << 1;
const CAP_MAILBOXES: u8 = 1 << 2;

struct CachedToken {
    bearer_hex: crate::sensitive::SecretString,
    /// Monotonic expiry deadline. Derived at issue from the token's remaining
    /// lifetime (server expiry minus client-now — both use the client clock so
    /// a constant skew cancels) and then tracked via `Instant`, which is immune
    /// to wall-clock changes. Fixes the L-9 skew that let a slow client clock
    /// keep serving a server-expired token and 401.
    expires_at: std::time::Instant,
}

/// True if the URL's host is loopback (or `localhost`). Plain http is only
/// permitted for such hosts, where there is no network path to sniff. See L-7.
fn is_loopback_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl QueueClient {
    pub fn new(base_url: impl Into<String>, identity: Arc<Identity>) -> QueueResult<Self> {
        let mut base_url = base_url.into();
        while base_url.ends_with('/') {
            base_url.pop();
        }
        // S-02 defense-in-depth: the IPC-layer validator
        // (`commands::sync::validate_queue_endpoint`) is the primary
        // gate, but anything passing a URL into the queue client at
        // runtime (tests, future code paths) should also refuse the
        // userinfo bypass. Parse with `url::Url` and reject any URL
        // that carries credentials.
        let parsed = url::Url::parse(&base_url)
            .map_err(|_| QueueClientError::InvalidUrl(base_url.clone()))?;
        // L-7: require https for any real endpoint. Cleartext http would leak
        // the `Authorization: Bearer` token to a network sniffer (a ~15-minute
        // impersonation window). Plain http is allowed ONLY for a loopback host
        // (local dev / tests), where there is no network path to sniff.
        match parsed.scheme() {
            "https" => {}
            "http" if is_loopback_host(&parsed) => {}
            _ => return Err(QueueClientError::InvalidUrl(base_url)),
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(QueueClientError::InvalidUrl(base_url));
        }
        let http = build_http_client().map_err(QueueClientError::Http)?;
        Ok(Self {
            inner: Arc::new(QueueClientInner {
                base_url,
                http,
                identity,
                token: Mutex::new(None),
                server_caps: std::sync::atomic::AtomicU8::new(0),
            }),
        })
    }

    /// Server capabilities observed from the most recent HTTP response
    /// (`HEADER_SERVER_CAPS`). Before any response arrives, both flags are
    /// `false` (fail-closed).
    pub fn observed_caps(&self) -> ServerCaps {
        let bits = self
            .inner
            .server_caps
            .load(std::sync::atomic::Ordering::Acquire);
        ServerCaps {
            observed: bits & CAP_OBSERVED != 0,
            revisions: bits & CAP_REVISIONS != 0,
            mailboxes: bits & CAP_MAILBOXES != 0,
        }
    }

    /// Ensure server capabilities have been observed at least once (reusing the
    /// normal bearer-token auth handshake if no response has been seen yet, so
    /// a cold unpair pays zero extra round-trips on the happy path).
    pub async fn ensure_server_caps(&self) -> QueueResult<ServerCaps> {
        let caps = self.observed_caps();
        if caps.observed {
            return Ok(caps);
        }
        let _ = self.token().await?;
        Ok(self.observed_caps())
    }

    fn record_caps_from_headers(&self, headers: &reqwest::header::HeaderMap) {
        let raw = headers
            .get(HEADER_SERVER_CAPS)
            .and_then(|v| v.to_str().ok());
        let caps = ServerCaps::from_header(raw);
        let mut bits = CAP_OBSERVED;
        if caps.revisions {
            bits |= CAP_REVISIONS;
        }
        if caps.mailboxes {
            bits |= CAP_MAILBOXES;
        }
        self.inner
            .server_caps
            .store(bits, std::sync::atomic::Ordering::Release);
    }

    // F5/F6 (audit F6-3): the UNSCOPED calls below (`push`, `manifest`, `pull`,
    // `delete`, `revoke`) exist for tests only. Production has exactly one way
    // to talk to the queue — `push_with` (a revised, mailbox-tagged push) and the
    // roost-scoped `manifest_in` / `pull_in` / `delete_in` / `revoke_in` — so the
    // COMPILER, not a text search, refuses a production call that would list,
    // pull, ack or revoke another roost's frames or push without a revision.
    // `sync_invariants::f6_*` pins that these stay `#[cfg(test)]`.

    /// Push an encrypted payload to the queue for `recipient`.
    /// `dedup_key` lets the server collapse rapid-fire pushes from this
    /// sender into a single pending entry — typically the note path.
    #[cfg(test)]
    pub async fn push(
        &self,
        recipient: NodeIdBytes,
        dedup_key: Vec<u8>,
        ciphertext: Vec<u8>,
    ) -> QueueResult<PushResponse> {
        self.push_with(recipient, dedup_key, ciphertext, PushExt::default())
            .await
    }

    /// `push` (tests only) with optional extras (see [`PushExt`]) sent as request
    /// headers. An old server ignores them; a server that understands the push
    /// revision answers [`QueueErrorCode::StaleRevision`] when a newer upload
    /// for the same `(sender, dedup_key)` is already pending.
    pub async fn push_with(
        &self,
        recipient: NodeIdBytes,
        dedup_key: Vec<u8>,
        ciphertext: Vec<u8>,
        ext: PushExt,
    ) -> QueueResult<PushResponse> {
        let body = encode(&PushRequest {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            recipient,
            dedup_key,
            ciphertext,
        })
        .map_err(QueueClientError::Encode)?;
        // PushResponse is a tiny fixed-shape ack (message_id + expiry) — the
        // large ciphertext rides the REQUEST, already bounded server-side.
        let resp_bytes = self
            .authed_post_ext(
                "/v1/push",
                body,
                TINY_RESPONSE_MAX_BYTES,
                &ext,
                &MailboxFilter::all(),
            )
            .await?;
        decode::<PushResponse>(&resp_bytes).map_err(QueueClientError::Decode)
    }

    /// List messages pending delivery to *us* (this device's NodeId), with no
    /// roost filter: everything addressed to the device (an old client's view;
    /// the engine uses [`Self::manifest_in`]).
    #[cfg(test)]
    pub async fn manifest(&self) -> QueueResult<Vec<ManifestEntry>> {
        self.manifest_in(&MailboxFilter::all()).await
    }

    /// `manifest` (tests only) for ONE roost: a server that understands mailboxes
    /// lists only the frames tagged for `filter` plus untagged legacy frames; an
    /// old server ignores the header and lists everything (the engine's own skip
    /// rule then protects the other roosts' frames).
    pub async fn manifest_in(&self, filter: &MailboxFilter) -> QueueResult<Vec<ManifestEntry>> {
        let bytes = self
            .authed_get("/v1/manifest", MANIFEST_RESPONSE_MAX_BYTES, filter)
            .await?;
        let resp: ManifestResponse = decode(&bytes).map_err(QueueClientError::Decode)?;
        if resp.protocol_version != QUEUE_PROTOCOL_VERSION {
            return Err(QueueClientError::UnsupportedVersion {
                server: resp.protocol_version,
                client: QUEUE_PROTOCOL_VERSION,
            });
        }
        Ok(resp.entries)
    }

    /// Stream the ciphertext for a specific message id. Caller is
    /// responsible for decrypting via the per-pair queue key — this
    /// client never touches plaintext.
    #[cfg(test)]
    pub async fn pull(&self, message_id: MessageIdBytes) -> QueueResult<Vec<u8>> {
        self.pull_in(message_id, &MailboxFilter::all()).await
    }

    /// `pull` (tests only) scoped to one roost's mailboxes (a frame of another
    /// roost reads as `NotFound` on a server that understands mailboxes).
    pub async fn pull_in(
        &self,
        message_id: MessageIdBytes,
        filter: &MailboxFilter,
    ) -> QueueResult<Vec<u8>> {
        let path = format!("/v1/pull/{}", hex::encode(message_id));
        // The one endpoint that legitimately returns up to MAX_MESSAGE_BYTES
        // of raw ciphertext — every other endpoint is a small typed ack.
        self.authed_get(&path, MESSAGE_RESPONSE_MAX_BYTES, filter)
            .await
    }

    /// Acknowledge processing of a message; server drops it from storage.
    #[cfg(test)]
    pub async fn delete(&self, message_id: MessageIdBytes) -> QueueResult<()> {
        self.delete_in(message_id, &MailboxFilter::all()).await
    }

    /// `delete` (tests only) scoped to one roost's mailboxes: a frame of another
    /// roost is left alone (`NotFound`) on a server that understands mailboxes.
    pub async fn delete_in(
        &self,
        message_id: MessageIdBytes,
        filter: &MailboxFilter,
    ) -> QueueResult<()> {
        let url = format!(
            "{}/v1/pull/{}",
            self.inner.base_url,
            hex::encode(message_id)
        );
        let scope = filter.header_value();
        // SYN-M2 twin: DELETE was the one authed verb not routed through the
        // re-auth path (authed_post/authed_get only cover POST/GET), so a 401
        // on delete wedged the outbox drain's ACK. Route it through the shared
        // helper — it gets the 401 re-auth retry AND the SYN-M3 bounded body.
        self.send_with_reauth(
            |token| {
                let mut request = self.inner.http.delete(&url).header(AUTHORIZATION, token);
                if let Some(scope) = &scope {
                    request = request.header(HEADER_MAILBOXES, scope.as_str());
                }
                request
            },
            TINY_RESPONSE_MAX_BYTES,
        )
        .await
        .map(|_| ())
    }

    /// Purge every message this device (as sender) has pending for `recipient`
    /// on the server — called when unpairing that peer (H-3). Best-effort from
    /// the caller's side: a removed peer can still decrypt anything it already
    /// pulled, but this stops the server delivering ciphertext we queued for a
    /// device we've revoked. Returns the server's purged count (advisory).
    #[cfg(test)]
    pub async fn revoke(&self, recipient: NodeIdBytes) -> QueueResult<u64> {
        self.revoke_in(recipient, &MailboxFilter::all()).await
    }

    /// `revoke` (tests only) scoped to the mailboxes of the roost that unpaired: a
    /// server that understands them purges only the frames tagged with one of
    /// them, so another roost's pending frames for the same device survive. An
    /// old server ignores the header and purges everything (the pre-F6 rule).
    pub async fn revoke_in(
        &self,
        recipient: NodeIdBytes,
        filter: &MailboxFilter,
    ) -> QueueResult<u64> {
        let body = encode(&RevokeRequest {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            recipient,
        })
        .map_err(QueueClientError::Encode)?;
        let resp_bytes = self
            .authed_post_ext(
                "/v1/revoke",
                body,
                TINY_RESPONSE_MAX_BYTES,
                &PushExt::default(),
                filter,
            )
            .await?;
        let resp: RevokeResponse = decode(&resp_bytes).map_err(QueueClientError::Decode)?;
        Ok(resp.purged)
    }

    // ── internals ────────────────────────────────────────────────────

    /// An authenticated POST plus the optional-extras headers (a push's) and
    /// the mailbox scope (a revoke's); each is empty for the other. Both are
    /// re-attached on the 401 re-auth retry too.
    async fn authed_post_ext(
        &self,
        path: &str,
        body: Vec<u8>,
        max: usize,
        ext: &PushExt,
        scope: &MailboxFilter,
    ) -> QueueResult<Vec<u8>> {
        let url = format!("{}{path}", self.inner.base_url);
        let extras = ext.header_pairs();
        let scope = scope.header_value();
        self.send_with_reauth(
            |token| {
                let mut request = self
                    .inner
                    .http
                    .post(&url)
                    .header(AUTHORIZATION, token)
                    .header(CONTENT_TYPE, POSTCARD_MIME)
                    .body(body.clone());
                for (name, value) in &extras {
                    request = request.header(*name, value.as_str());
                }
                if let Some(scope) = &scope {
                    request = request.header(HEADER_MAILBOXES, scope.as_str());
                }
                request
            },
            max,
        )
        .await
    }

    async fn authed_get(
        &self,
        path: &str,
        max: usize,
        filter: &MailboxFilter,
    ) -> QueueResult<Vec<u8>> {
        let url = format!("{}{path}", self.inner.base_url);
        let scope = filter.header_value();
        self.send_with_reauth(
            |token| {
                let mut request = self.inner.http.get(&url).header(AUTHORIZATION, token);
                if let Some(scope) = &scope {
                    request = request.header(HEADER_MAILBOXES, scope.as_str());
                }
                request
            },
            max,
        )
        .await
    }

    /// Send an authenticated request, re-authenticating once on a `401`
    /// (SYN-M2). Our token lifetime is a monotonic *estimate* of the server's,
    /// so a server restart, signing-key rotation, or clock skew we
    /// under-estimated can reject a token we still believe is valid. Without a
    /// retry the whole queue path (push/pull/manifest/delete/revoke) wedges
    /// until the cached token would have expired locally. On a 401 we forget
    /// the token, re-auth from scratch, and retry EXACTLY once — a second 401
    /// is a genuine auth failure (revoked device, wrong endpoint) and is
    /// surfaced. `build` is called fresh per attempt (it re-reads the token and
    /// rebuilds the request, cloning any body), so the retry carries the new
    /// bearer.
    async fn send_with_reauth<F>(&self, build: F, max: usize) -> QueueResult<Vec<u8>>
    where
        F: Fn(reqwest::header::HeaderValue) -> reqwest::RequestBuilder,
    {
        let token = self.token().await?;
        let resp = build(sensitive_bearer(&token)?).send().await?;
        self.record_caps_from_headers(resp.headers());
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.forget_token().await;
            let token = self.token().await?;
            let resp = build(sensitive_bearer(&token)?).send().await?;
            self.record_caps_from_headers(resp.headers());
            return consume(resp, max).await;
        }
        consume(resp, max).await
    }

    /// Returns a fresh bearer token, authenticating if the cache is
    /// empty or expired. Token is held under a mutex so concurrent
    /// callers serialize on a single auth round-trip.
    async fn token(&self) -> QueueResult<crate::sensitive::SecretString> {
        let mut guard = self.inner.token.lock().await;
        if let Some(cached) = guard.as_ref() {
            // Refresh a minute early so we don't race the boundary. Measured
            // monotonically (Instant), so a wrong wall clock can't make us keep
            // an expired token (L-9).
            if cached.expires_at > std::time::Instant::now() + std::time::Duration::from_secs(60) {
                return Ok(cached.bearer_hex.clone());
            }
        }
        let fresh = self.authenticate().await?;
        let bearer = fresh.bearer_hex.clone();
        *guard = Some(fresh);
        Ok(bearer)
    }

    async fn authenticate(&self) -> QueueResult<CachedToken> {
        let node_id = self.inner.identity.verifying_key().to_bytes();

        // Step 1: challenge.
        let chal_body = encode(&AuthChallengeRequest {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            node_id,
        })
        .map_err(QueueClientError::Encode)?;
        let resp = self
            .inner
            .http
            .post(format!("{}/v1/auth/challenge", self.inner.base_url))
            .header(CONTENT_TYPE, POSTCARD_MIME)
            .body(chal_body)
            .send()
            .await?;
        self.record_caps_from_headers(resp.headers());
        let chal_bytes = consume(resp, TINY_RESPONSE_MAX_BYTES).await?;
        let chal: AuthChallenge = decode(&chal_bytes).map_err(QueueClientError::Decode)?;

        // Step 2: sign nonce || expires.
        let mut signed = [0u8; 40];
        signed[..32].copy_from_slice(&chal.nonce);
        signed[32..].copy_from_slice(&chal.expires_at_unix_secs.to_le_bytes());
        // `Identity::sign` returns the raw 64-byte signature.
        let sig = self.inner.identity.sign(&signed);

        let verify_body = encode(&AuthVerifyRequest {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            node_id,
            nonce: chal.nonce,
            expires_at_unix_secs: chal.expires_at_unix_secs,
            signature: sig,
        })
        .map_err(QueueClientError::Encode)?;
        let resp = self
            .inner
            .http
            .post(format!("{}/v1/auth/verify", self.inner.base_url))
            .header(CONTENT_TYPE, POSTCARD_MIME)
            .body(verify_body)
            .send()
            .await?;
        self.record_caps_from_headers(resp.headers());
        let token_bytes = zeroize::Zeroizing::new(consume(resp, TINY_RESPONSE_MAX_BYTES).await?);
        let token: AuthToken = decode(&token_bytes).map_err(QueueClientError::Decode)?;
        // Anchor the server-supplied lifetime *duration* to our own monotonic
        // Instant — no wall clock touches this, so client/server skew can't make
        // us over-hold (spurious 401s) or refresh too eagerly. The absolute
        // `expires_at_unix_secs` is deliberately NOT used here. See L-9.
        Ok(CachedToken {
            bearer_hex: hex::encode(token.token.as_ref()).into(),
            expires_at: std::time::Instant::now()
                + std::time::Duration::from_secs(token.expires_in_secs),
        })
    }

    /// Drop the cached token. Useful when a request returns 401 and we
    /// want the next call to re-authenticate from scratch.
    pub async fn forget_token(&self) {
        *self.inner.token.lock().await = None;
    }

    /// Test-only: plant a bogus but not-yet-locally-expired token so the next
    /// authed request hits a server 401, exercising the SYN-M2 re-auth retry.
    #[cfg(test)]
    async fn poison_token_for_test(&self) {
        *self.inner.token.lock().await = Some(CachedToken {
            bearer_hex: "de".repeat(32).into(), // 64 hex chars, not a token the server issued
            expires_at: std::time::Instant::now() + std::time::Duration::from_secs(3600),
        });
    }
}

/// Identity::sign exposes signature bytes; we wrap that for the client
/// without leaking the secret key.
trait IdentitySign {
    fn sign(&self, msg: &[u8]) -> [u8; 64];
}

impl IdentitySign for Identity {
    fn sign(&self, msg: &[u8]) -> [u8; 64] {
        Identity::sign(self, msg)
    }
}

async fn consume(resp: reqwest::Response, max: usize) -> QueueResult<Vec<u8>> {
    let status = resp.status();
    let bytes = read_body_capped(resp, max).await?;
    if status.is_success() {
        return Ok(bytes);
    }
    Err(decode_server_error(status.as_u16(), &bytes))
}

/// Read a response body into memory with a hard byte ceiling (SYN-M3). Rejects
/// a declared-oversize `Content-Length` up front, then streams chunk-by-chunk
/// so a chunked/absent-length response (or one that lies about its length)
/// can't exceed the cap either — we bail the moment the running total would
/// cross `max`, before buffering the rest.
async fn read_body_capped(mut resp: reqwest::Response, max: usize) -> QueueResult<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max as u64 {
            return Err(QueueClientError::ResponseTooLarge {
                got: len.min(usize::MAX as u64) as usize,
                max,
            });
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max {
            return Err(QueueClientError::ResponseTooLarge {
                got: buf.len().saturating_add(chunk.len()),
                max,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn decode_server_error(status: u16, body: &[u8]) -> QueueClientError {
    if let Ok(err) = decode::<QueueErrorBody>(body) {
        return QueueClientError::Server(err.code, err.message);
    }
    QueueClientError::UnknownServerError(status, String::from_utf8_lossy(body).into_owned())
}

fn now_unix_secs() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sensitive_bearer(token: &str) -> QueueResult<reqwest::header::HeaderValue> {
    let text = zeroize::Zeroizing::new(format!("Bearer {token}"));
    let mut header = reqwest::header::HeaderValue::from_str(&text)
        .map_err(|_| QueueClientError::Decode("invalid bearer header".into()))?;
    header.set_sensitive(true);
    Ok(header)
}
