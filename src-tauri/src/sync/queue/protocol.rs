// Default queue limits (MAX_MESSAGE_BYTES, DEFAULT_RECIPIENT_PENDING_CAP_BYTES,
// DEFAULT_SENDER_DAILY_UPLOAD_CAP_BYTES, DEFAULT_MESSAGE_TTL_SECS) are part of
// the wire protocol's public contract — consumed by the queue service, which
// is not part of this repository, so some constants look dead here. They're not.
#![allow(dead_code)]

//! Wire protocol for the store-and-forward queue.
//!
//! All request / response bodies cross the HTTP boundary as
//! `application/postcard` (compact binary, same encoding family the sync
//! protocol already uses). JSON would have been a defensible alternative
//! for HTTP introspectability, but consistent encoding across both pipes
//! minimises the number of moving parts a future deploy has to harden.
//!
//! # Authentication
//!
//! Stateless challenge-response, NodeId-bound:
//!
//! 1. Client → `POST /v1/auth/challenge` with their NodeId hex. Server
//!    returns a [`AuthChallenge`] containing a 32-byte nonce and a short
//!    expiry timestamp.
//! 2. Client signs `nonce || expiry_unix_secs` with their Ed25519 secret
//!    key. Sends the signature in `POST /v1/auth/verify`.
//! 3. Server verifies the signature against the NodeId's pubkey and
//!    returns an [`AuthToken`] (32-byte opaque bearer token) valid for a
//!    short window (default 1h).
//! 4. Subsequent requests carry `Authorization: Bearer <token-hex>`.
//!
//! All operations after `/auth/verify` are scoped to the authenticated
//! NodeId — push uses it as the *sender*, pull/manifest use it as the
//! *recipient*. The server never trusts a NodeId in the request body
//! over the one bound to the bearer.

use serde::{Deserialize, Serialize};
use serde_big_array::BigArray;

/// Wire-format version. Bumped on incompatible changes; both sides reject
/// anything they don't speak.
pub const QUEUE_PROTOCOL_VERSION: u16 = 1;

/// 32-byte Ed25519 NodeId — same wire form as iroh's `NodeId`. Kept as a
/// raw byte array so this crate doesn't need to depend on iroh.
pub type NodeIdBytes = [u8; 32];

/// 16-byte opaque message ID assigned by the server on push. Hex-encoded
/// in URL path components (`GET /v1/pull/:id` → 32 hex chars).
pub type MessageIdBytes = [u8; 16];

/// Single message size limit. Matches the existing transport frame cap so
/// a CRDT save that would have fit on the wire also fits in the queue.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Per-recipient pending storage cap. When exceeded, the server drops the
/// **oldest** pending message rather than refusing the new one — the
/// freshest data is what the recipient actually needs.
pub const DEFAULT_RECIPIENT_PENDING_CAP_BYTES: u64 = 50 * 1024 * 1024;

/// Fixed per-entry storage overhead charged against the byte cap on top of the
/// ciphertext length. Each pending message also persists a 48-byte redb key
/// plus a `MessageMeta` row (~90 B) plus B-tree overhead; if the cap counted
/// ciphertext only, an attacker pushing 1-byte ciphertexts with distinct dedup
/// keys could create tens of millions of rows and balloon the DB to multiple
/// GB while staying "under cap." Charging a flat overhead bounds that. See C-3.
pub const QUEUE_ENTRY_OVERHEAD_BYTES: u64 = 256;

/// Per-recipient pending **count** cap, enforced alongside the byte cap.
/// Defence-in-depth against the storage-amplification vector: even if every
/// ciphertext is tiny, no recipient can accumulate more than this many pending
/// entries (oldest evicted first). See C-3.
pub const DEFAULT_RECIPIENT_PENDING_CAP_COUNT: usize = 20_000;

/// Maximum entries returned by a single `/v1/manifest` response. The server
/// returns the oldest N pending entries (FIFO drain); the client pulls +
/// deletes them and the next manifest returns the next batch. Bounds the CPU /
/// serialization cost of a manifest under a full queue and the client's
/// head-of-line pull loop. Truncation is logged, never silent. See M-8.
pub const MAX_MANIFEST_ENTRIES: usize = 512;

/// Per-sender daily upload cap. Soft abuse cap; resets at UTC midnight.
pub const DEFAULT_SENDER_DAILY_UPLOAD_CAP_BYTES: u64 = 100 * 1024 * 1024;

/// Default TTL on every queued message — 30 days per the strategy doc.
/// Server enforces by walking the store on a GC tick and dropping
/// entries whose `expires_at_unix_secs` is in the past.
pub const DEFAULT_MESSAGE_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// GLOBAL durable-storage ceiling across ALL senders and recipients (B3).
/// Every other cap is keyed on an attacker-controlled principal — the
/// per-sender daily cap on the authenticated NodeId, the pending cap on the
/// recipient — so a Sybil attacker who mints unlimited free NodeIds and
/// rotates recipient ids can force `N × per-principal-cap` of durable storage
/// with no code-level bound. This is the only cap that bounds the SUM. When a
/// push would carry total buffered storage past this ceiling it is REJECTED
/// (429) rather than triggering global eviction — dropping a legitimate
/// recipient's messages to make room for a flood would let the attacker
/// weaponise eviction. The 30-day TTL + pulls free space, so the condition is
/// self-healing. Operator-tunable via `QueueLimits`; size the service disk to
/// comfortably exceed it. NOTE: this bounds the SERVER (disk exhaustion /
/// crash) but does not by itself defeat Sybil availability abuse — a
/// determined attacker can still occupy the ceiling and starve legitimate
/// pushes until TTL. Closing THAT requires a front-of-server per-source rate
/// limit or an entitlement/allowlist layer, which is an ops/product decision
/// (and must not become an account-login flow — Locked Decision #6).
pub const DEFAULT_MAX_TOTAL_STORAGE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

// ── /v1/auth/challenge ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthChallengeRequest {
    pub protocol_version: u16,
    pub node_id: NodeIdBytes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthChallenge {
    /// Random 32-byte challenge. Client must sign `nonce || expiry_le`.
    pub nonce: [u8; 32],
    /// Wall-clock UNIX seconds after which the server will refuse to
    /// honour a verify against this challenge. Bound into the signed
    /// payload so a stolen challenge can't be replayed indefinitely.
    pub expires_at_unix_secs: u64,
}

// ── /v1/auth/verify ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthVerifyRequest {
    pub protocol_version: u16,
    pub node_id: NodeIdBytes,
    /// Echo of the challenge nonce — server pairs it back to the
    /// stored expiry without keeping per-NodeId state.
    pub nonce: [u8; 32],
    /// Echoed expiry (same value the server returned).
    pub expires_at_unix_secs: u64,
    /// Ed25519 signature over `nonce || expires_at_unix_secs.to_le_bytes()`.
    #[serde(with = "BigArray")]
    pub signature: [u8; 64],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthToken {
    /// Opaque 32-byte bearer. Hex-encoded in the `Authorization: Bearer`
    /// header. Random — not derivable from NodeId so logs don't leak.
    pub token: crate::sensitive::SecretBytes,
    /// Token expiry as the **server's** absolute wall clock. Retained for
    /// server-side introspection/logging; clients must NOT convert this to
    /// their own clock (see `expires_in_secs`).
    pub expires_at_unix_secs: u64,
    /// Token lifetime as a **duration** from the moment the server issued it.
    /// Clients anchor this to a local monotonic `Instant` (`Instant::now() +
    /// expires_in_secs`) so token refresh is immune to client/server wall-clock
    /// skew — deriving a deadline from `expires_at_unix_secs − client_now`
    /// mixes two clocks and a slow client over-holds the token → spurious 401s.
    /// See L-9.
    pub expires_in_secs: u64,
}

// ── /v1/push ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushRequest {
    pub protocol_version: u16,
    /// Recipient's NodeId. Server stores under this key.
    pub recipient: NodeIdBytes,
    /// Opaque message-class tag — used for de-duplication on the
    /// server side. Same `(recipient, dedup_key)` from the same sender
    /// replaces any prior pending message. Empty = no de-dup; every
    /// push appends.
    ///
    /// The live client computes this as a 16-byte HMAC over the note
    /// path under the per-pair queue key (see `sync::queue::dedup_tag`).
    /// The server only sees the opaque tag — it never learns the
    /// plaintext path, even though it can still collapse rapid edits
    /// to the same note into a single pending entry (because the same
    /// path under the same pair key produces the same tag). See
    /// AUDIT-001 in `docs/audit-2026-05-22-tasks.md`.
    pub dedup_key: Vec<u8>,
    /// Encrypted CRDT payload. The queue server never decrypts —
    /// content key lives only on the two endpoints.
    pub ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushResponse {
    pub message_id: MessageIdBytes,
    pub expires_at_unix_secs: u64,
}

// ── Optional per-push extras (HTTP headers) ─────────────────────────

/// Request header carrying [`PushExt::revision`] (decimal `u64`).
pub const HEADER_REVISION: &str = "x-corvux-rev";

/// Request header carrying [`PushExt::mailbox`] (32 hex chars).
pub const HEADER_MAILBOX: &str = "x-corvux-mailbox";

/// Request header a RECIPIENT sends on manifest / pull / ack (and a SENDER on
/// revoke): the mailbox tags of the one roost it is acting for, comma
/// separated 32-hex values. See [`MailboxFilter`].
pub const HEADER_MAILBOXES: &str = "x-corvux-mailboxes";

/// Response header a queue server that supports revision ordering (`rev`) and
/// per-roost mailbox scoping (`mailbox`) attaches to its responses. Absent on
/// older servers (and ignored by older clients), so the client can detect an
/// older server without changing any postcard body.
pub const HEADER_SERVER_CAPS: &str = "x-corvux-caps";

/// Capabilities advertised by this server build in [`HEADER_SERVER_CAPS`].
pub const SERVER_CAPS_VALUE: &str = "rev,mailbox";

/// Capabilities observed from a queue server's [`HEADER_SERVER_CAPS`] response
/// header. Unknown/absent header means an older server that enforces neither
/// `x-corvux-rev` nor `x-corvux-mailboxes` (fail-closed: the client activates
/// safe fallbacks instead of assuming server enforcement).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerCaps {
    /// True once at least one HTTP response was received from this server.
    pub observed: bool,
    /// Server enforces `x-corvux-rev` (`StaleRevision` on older uploads).
    pub revisions: bool,
    /// Server enforces `x-corvux-mailbox` / `x-corvux-mailboxes` (scoped
    /// manifest, pull, ack, and revoke).
    pub mailboxes: bool,
}

impl ServerCaps {
    pub fn from_header(value: Option<&str>) -> Self {
        let mut caps = Self {
            observed: true,
            revisions: false,
            mailboxes: false,
        };
        if let Some(raw) = value {
            for token in raw.split(',').map(str::trim) {
                match token {
                    "rev" => caps.revisions = true,
                    "mailbox" => caps.mailboxes = true,
                    _ => {}
                }
            }
        }
        caps
    }
}

/// F6: 16-byte opaque tag of ONE roost pairing in ONE direction (see
/// `crate::sync::queue::mailbox_tag`). Routing metadata only: it is NOT a
/// security boundary (the envelope AAD still binds both roosts).
pub type MailboxTag = [u8; 16];

/// Most tags one [`MailboxFilter`] carries (one per paired device of one
/// roost). More than this is never sent: the client falls back to "no filter"
/// (the pre-F6 view) and its own skip rule protects the other roosts' frames.
pub const MAX_MAILBOX_FILTER_TAGS: usize = 64;

/// Strict parse of one 32-hex tag.
fn parse_mailbox_tag(text: &str) -> Option<MailboxTag> {
    let bytes = hex::decode(text).ok()?;
    MailboxTag::try_from(bytes.as_slice()).ok()
}

/// Optional extras a push can carry, sent as HTTP REQUEST HEADERS beside the
/// unchanged postcard [`PushRequest`] body.
///
/// # Why headers, never body fields (wire compatibility)
///
/// `PushRequest` is a postcard struct: postcard is not self-describing, so a
/// field added to it makes a NEW server reject every OLD client's body (and an
/// old server reject a new client's), and a field added to the stored
/// `MessageMeta` makes old rows stop decoding. An HTTP header has neither
/// problem. An old server never looks at an unknown header; a new server reads
/// an ABSENT or malformed header as "the field is not set", which for every
/// field here means the previous behaviour (SYN-I10). Old client + new server
/// and new client + old server therefore both keep working.
///
/// # Adding the next optional field (the F6 mailbox tag is the worked example)
///
/// 1. add the field here (`Option<_>`, `None` = previous behaviour);
/// 2. add its header name beside [`HEADER_REVISION`], one line in
///    [`Self::header_pairs`] and one in [`Self::from_lookup`];
/// 3. teach the queue service (not part of this repository) to store it.
///
/// Nothing in the body, the manifest or the `QueueErrorCode` numbering moves.
///
/// # Trust
///
/// The headers are covered by TLS (https is mandatory off loopback) but not
/// individually signed, like the body. A party that can rewrite them can
/// already drop or replace the whole request, and the receiver authenticates
/// the ciphertext itself, so a forged header cannot do worse than a dropped
/// message. A server compares extras only within one `(sender, dedup_key)`,
/// so one sender can never influence another's rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushExt {
    /// Per-sender, strictly increasing push order for the same dedup key.
    /// The server replaces a pending row with the same `(sender, dedup_key)`
    /// only if this is `>=` the stored row's revision, so an older upload that
    /// reaches the server late (a timed-out request is still on the wire) can
    /// never replace a newer one. `None` = "always replace" (old clients).
    pub revision: Option<u64>,
    /// F6: the per-roost mailbox of this pairing (sender roost -> recipient
    /// roost). One device can sync several roosts with the same peer device,
    /// and the queue addresses a DEVICE, so without this a recipient cannot
    /// tell whose frame is whose without downloading and trying to open it.
    /// A server that understands it lets a recipient ask for ONE roost's
    /// frames ([`MailboxFilter`]); `None` = an untagged (legacy) frame, which
    /// every recipient still sees. Routing metadata only: the envelope AAD
    /// still binds both roosts, so a wrong tag can hide or misroute a frame
    /// but never make a roost accept one that is not its own.
    pub mailbox: Option<MailboxTag>,
}

impl PushExt {
    /// True when no extra is set (nothing to send / store).
    pub fn is_empty(&self) -> bool {
        self.revision.is_none() && self.mailbox.is_none()
    }

    /// Header `(name, value)` pairs a client attaches to its push.
    pub fn header_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(revision) = self.revision {
            pairs.push((HEADER_REVISION, revision.to_string()));
        }
        if let Some(mailbox) = self.mailbox {
            pairs.push((HEADER_MAILBOX, hex::encode(mailbox)));
        }
        pairs
    }

    /// Read the extras from a header lookup (`name -> value`). An absent or
    /// malformed value leaves that field unset.
    pub fn from_lookup<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Self {
        Self {
            revision: get(HEADER_REVISION).and_then(|v| v.trim().parse::<u64>().ok()),
            mailbox: get(HEADER_MAILBOX).and_then(|v| parse_mailbox_tag(v.trim())),
        }
    }
}

/// F6: which mailboxes one recipient-side (manifest / pull / ack) or
/// sender-side (revoke) request is acting for. Sent in [`HEADER_MAILBOXES`],
/// so the postcard bodies never change and an OLD server, which never looks at
/// the header, behaves exactly as before (everything is visible).
///
/// - [`MailboxFilter::all`] — no header: an old client, or a roost with more
///   paired devices than [`MAX_MAILBOX_FILTER_TAGS`]. Every row is visible and
///   a revoke purges everything the caller sent to that recipient.
/// - [`MailboxFilter::only`] — reads see the rows tagged with one of these
///   PLUS every untagged legacy row (an old client's push cannot be told apart
///   from this roost's, so it stays visible to all; the recipient's own rule
///   decides what to do with it). A revoke purges ONLY rows tagged with one of
///   these, so it can never reach another roost's frames.
///
/// A header that is malformed in any way reads as `all()`: this is the
/// authenticated recipient's own inbox, so seeing more can leak nothing, and
/// "absent or malformed = the previous behaviour" is the compatibility rule
/// (SYN-I10).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailboxFilter(Option<Vec<MailboxTag>>);

impl MailboxFilter {
    /// No filter (the pre-F6 view).
    pub fn all() -> Self {
        Self(None)
    }

    /// Only these mailboxes. A set larger than [`MAX_MAILBOX_FILTER_TAGS`]
    /// cannot be sent, so it degrades to [`MailboxFilter::all`].
    pub fn only(tags: impl IntoIterator<Item = MailboxTag>) -> Self {
        let mut tags: Vec<MailboxTag> = tags.into_iter().collect();
        tags.sort_unstable();
        tags.dedup();
        if tags.len() > MAX_MAILBOX_FILTER_TAGS {
            Self(None)
        } else {
            Self(Some(tags))
        }
    }

    /// True when no filter applies.
    pub fn is_all(&self) -> bool {
        self.0.is_none()
    }

    /// The header value to send, or `None` for [`MailboxFilter::all`].
    pub fn header_value(&self) -> Option<String> {
        self.0
            .as_ref()
            .map(|tags| tags.iter().map(hex::encode).collect::<Vec<_>>().join(","))
    }

    /// Read the filter from a header lookup. Absent or malformed = `all()`.
    pub fn from_lookup<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Self {
        let Some(raw) = get(HEADER_MAILBOXES) else {
            return Self::all();
        };
        if raw.trim().is_empty() {
            return Self(Some(Vec::new()));
        }
        let mut tags = Vec::new();
        for part in raw.split(',') {
            match parse_mailbox_tag(part.trim()) {
                Some(tag) if tags.len() < MAX_MAILBOX_FILTER_TAGS => tags.push(tag),
                _ => return Self::all(),
            }
        }
        Self::only(tags)
    }

    /// Read side: may a request with this filter see a row carrying `row`?
    pub fn admits(&self, row: Option<&MailboxTag>) -> bool {
        match (&self.0, row) {
            (None, _) | (Some(_), None) => true,
            (Some(tags), Some(tag)) => tags.contains(tag),
        }
    }

    /// Revoke side: does a revoke with this filter purge a row carrying `row`?
    /// An untagged row is never purged by a scoped revoke (it cannot be
    /// attributed to one roost).
    pub fn purges(&self, row: Option<&MailboxTag>) -> bool {
        match (&self.0, row) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(tags), Some(tag)) => tags.contains(tag),
        }
    }
}

// ── /v1/revoke ───────────────────────────────────────────────────────

/// Purge every message the *authenticated caller* (as sender) has pending for
/// `recipient`. Sent when a device unpairs a peer (H-3): the caller can no
/// longer talk to that peer, so any ciphertext it already pushed for them
/// should not sit on the server for up to the 30-day TTL waiting to be pulled
/// by a device the caller has revoked.
///
/// Authorization is by the bearer token, which is bound to the *sender*
/// NodeId — so a caller can only ever purge messages **it itself sent**, never
/// another sender's. `recipient` is the only body field; the sender is never
/// trusted from the body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeRequest {
    pub protocol_version: u16,
    /// The peer being unpaired — whose inbox we clear of our own messages.
    pub recipient: NodeIdBytes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeResponse {
    pub protocol_version: u16,
    /// How many pending messages were purged. Advisory (for logs); the client
    /// treats revoke as best-effort.
    pub purged: u64,
}

// ── /v1/manifest ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub message_id: MessageIdBytes,
    pub sender: NodeIdBytes,
    pub size_bytes: u64,
    pub queued_at_unix_secs: u64,
    pub expires_at_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestResponse {
    pub protocol_version: u16,
    pub entries: Vec<ManifestEntry>,
}

// ── Plaintext payload (sender → recipient, never seen by server) ─────

/// What's inside the encrypted blob each push carries. Sender postcard-
/// encodes this, encrypts with the per-pair queue key, and sends the
/// resulting ciphertext over to the queue. Recipient does the inverse.
///
/// `doc_save` is `automerge::AutoCommit::save()` output for the note —
/// the same wire shape `Message::FullDoc` carries on the live transport.
/// We send full saves rather than incremental sync messages because
/// computing a sync message offline requires per-peer Automerge state
/// the engine doesn't currently persist; sending the whole save is
/// O(doc-size) per push but convergence-correct.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuePayload {
    /// Roost-relative forward-slash path. `String` rather than the
    /// `NotePath` newtype so this module doesn't depend on the sync
    /// protocol layer.
    pub path: String,
    /// Full Automerge save. Receiver merges into local doc.
    pub doc_save: Vec<u8>,
}

// ── Errors ───────────────────────────────────────────────────────────

/// Server-side failure surface. Maps onto HTTP status codes in the axum
/// handler; clients reify back into a typed error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum QueueErrorCode {
    /// Wire-format version mismatch. Bumping the constant would force
    /// this on every prior client, so the server treats it as a hard
    /// "go home and update" signal.
    UnsupportedVersion,
    /// Body postcard-decode failed.
    MalformedRequest,
    /// `Authorization` header missing, malformed, or expired.
    Unauthorized,
    /// Auth verify failed (signature mismatch or replayed/expired nonce).
    InvalidCredentials,
    /// Push payload exceeds the per-message cap.
    PayloadTooLarge,
    /// Sender hit the daily upload cap.
    SenderQuotaExhausted,
    /// Requested message ID doesn't exist (or already deleted).
    NotFound,
    /// Internal error — server is misbehaving. Client should retry
    /// after backoff; persistent failures are an ops issue, not the
    /// client's problem.
    Internal,
    /// The server's GLOBAL storage ceiling is reached (B3). Not the client's
    /// fault; retryable after backoff — space frees as messages are pulled or
    /// hit their TTL. The client's durable outbox keeps the change and retries.
    /// Appended LAST to keep postcard variant indices of the codes above stable
    /// (a mid-enum insert would renumber `NotFound`/`Internal` on the wire).
    StorageFull,
    /// The push carried a [`PushExt::revision`] older than the pending row it
    /// would replace (`(sender, dedup_key)` match), so it was NOT stored. The
    /// value is the revision already held. Only ever sent to a client that sent
    /// the revision header (a new client), never to an old one. Appended LAST,
    /// like `StorageFull`, to keep the variant numbers above unchanged.
    StaleRevision(u64),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueErrorBody {
    pub code: QueueErrorCode,
    pub message: String,
}

// ── Encoding helpers ─────────────────────────────────────────────────

/// `application/postcard` MIME-style content type. Used in the HTTP
/// `Content-Type` header so middleware can branch on body shape.
pub const POSTCARD_MIME: &str = "application/postcard";

/// Encode any serializable into postcard bytes.
pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    postcard::to_allocvec(value).map_err(|e| e.to_string())
}

/// Decode postcard bytes into the target type.
pub fn decode<T: for<'a> Deserialize<'a>>(bytes: &[u8]) -> Result<T, String> {
    postcard::from_bytes(bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_request_roundtrip() {
        let req = PushRequest {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            recipient: [9u8; 32],
            dedup_key: b"notes/foo.md".to_vec(),
            ciphertext: vec![1, 2, 3, 4],
        };
        let bytes = encode(&req).unwrap();
        let back: PushRequest = decode(&bytes).unwrap();
        assert_eq!(back.recipient, [9u8; 32]);
        assert_eq!(back.dedup_key, b"notes/foo.md");
        assert_eq!(back.ciphertext, vec![1, 2, 3, 4]);
    }

    #[test]
    fn manifest_response_roundtrip() {
        let resp = ManifestResponse {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            entries: vec![ManifestEntry {
                message_id: [7u8; 16],
                sender: [3u8; 32],
                size_bytes: 1234,
                queued_at_unix_secs: 1_700_000_000,
                expires_at_unix_secs: 1_700_000_000 + DEFAULT_MESSAGE_TTL_SECS,
            }],
        };
        let bytes = encode(&resp).unwrap();
        let back: ManifestResponse = decode(&bytes).unwrap();
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.entries[0].size_bytes, 1234);
    }

    #[test]
    fn error_body_roundtrip() {
        let err = QueueErrorBody {
            code: QueueErrorCode::Unauthorized,
            message: "missing bearer".into(),
        };
        let bytes = encode(&err).unwrap();
        let back: QueueErrorBody = decode(&bytes).unwrap();
        assert_eq!(back, err);
    }

    /// F5: the push body is byte-for-byte what it was before the revision
    /// existed. An old client's body must decode on a new server and vice
    /// versa, so the extras travel as headers and `PushRequest` never grows.
    #[test]
    fn f5_push_request_body_is_unchanged() {
        let req = PushRequest {
            protocol_version: QUEUE_PROTOCOL_VERSION,
            recipient: [9u8; 32],
            dedup_key: vec![5, 6],
            ciphertext: vec![1, 2, 3],
        };
        // version(1) ++ recipient(32) ++ len(1)+dedup(2) ++ len(1)+cipher(3)
        let mut expected = vec![QUEUE_PROTOCOL_VERSION as u8];
        expected.extend_from_slice(&[9u8; 32]);
        expected.extend_from_slice(&[2, 5, 6]);
        expected.extend_from_slice(&[3, 1, 2, 3]);
        assert_eq!(encode(&req).unwrap(), expected);
    }

    /// F5: existing error codes keep their wire numbers; the new one is last.
    #[test]
    fn f5_error_code_numbers_are_stable() {
        for (code, number) in [
            (QueueErrorCode::UnsupportedVersion, 0u8),
            (QueueErrorCode::MalformedRequest, 1),
            (QueueErrorCode::Unauthorized, 2),
            (QueueErrorCode::InvalidCredentials, 3),
            (QueueErrorCode::PayloadTooLarge, 4),
            (QueueErrorCode::SenderQuotaExhausted, 5),
            (QueueErrorCode::NotFound, 6),
            (QueueErrorCode::Internal, 7),
            (QueueErrorCode::StorageFull, 8),
        ] {
            assert_eq!(encode(&code).unwrap(), vec![number], "{code:?}");
        }
        let stale = QueueErrorCode::StaleRevision(1_234_567);
        assert_eq!(encode(&stale).unwrap()[0], 9);
        let back: QueueErrorCode = decode(&encode(&stale).unwrap()).unwrap();
        assert_eq!(back, stale);
    }

    #[test]
    fn f5_push_ext_headers_roundtrip_and_absent_means_none() {
        let ext = PushExt {
            revision: Some(1_800_000_000_123),
            ..Default::default()
        };
        let pairs = ext.header_pairs();
        assert_eq!(pairs, vec![(HEADER_REVISION, "1800000000123".to_string())]);
        let back = PushExt::from_lookup(|name| {
            pairs
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.as_str())
        });
        assert_eq!(back, ext);
        // An old client sends nothing.
        assert!(PushExt::default().header_pairs().is_empty());
        assert_eq!(PushExt::from_lookup(|_| None), PushExt::default());
    }

    #[test]
    fn f5_malformed_revision_header_is_read_as_unset() {
        for bad in ["", "abc", "-1", "1.5", "18446744073709551616", "0x10"] {
            let got = PushExt::from_lookup(|_| Some(bad));
            assert_eq!(got.revision, None, "{bad:?} must not parse");
        }
        assert_eq!(PushExt::from_lookup(|_| Some(" 42 ")).revision, Some(42));
    }

    /// F6: the mailbox tag rides in a header beside the revision, and the push
    /// body stays byte-for-byte what it was (`f5_push_request_body_is_unchanged`).
    #[test]
    fn f6_push_ext_mailbox_header_roundtrips_and_absent_means_none() {
        let tag: MailboxTag = [0xAB; 16];
        let ext = PushExt {
            revision: Some(7),
            mailbox: Some(tag),
        };
        let pairs = ext.header_pairs();
        assert_eq!(
            pairs,
            vec![
                (HEADER_REVISION, "7".to_string()),
                (HEADER_MAILBOX, "ab".repeat(16)),
            ]
        );
        let back = PushExt::from_lookup(|name| {
            pairs
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.as_str())
        });
        assert_eq!(back, ext);
        // A tag alone is "not empty" (it must be stored), a default is empty.
        assert!(!PushExt {
            mailbox: Some(tag),
            ..Default::default()
        }
        .is_empty());
        assert!(PushExt::default().is_empty());
        assert_eq!(PushExt::from_lookup(|_| None).mailbox, None);
    }

    #[test]
    fn f6_malformed_mailbox_header_is_read_as_unset() {
        let bad_values: Vec<String> = vec![
            String::new(),
            "zz".into(),
            "ab".repeat(15),
            "ab".repeat(17),
            format!("0x{}", "ab".repeat(15)),
            format!("{},{}", "ab".repeat(16), "ab".repeat(16)),
        ];
        for bad in &bad_values {
            let got = PushExt::from_lookup(|name| (name == HEADER_MAILBOX).then_some(bad.as_str()));
            assert_eq!(got.mailbox, None, "{bad:?} must not parse");
        }
        let ok = "AB".repeat(16);
        assert_eq!(
            PushExt::from_lookup(|name| (name == HEADER_MAILBOX).then_some(ok.as_str())).mailbox,
            Some([0xAB; 16]),
            "case is not significant"
        );
    }

    #[test]
    fn f6_mailbox_filter_header_roundtrip_and_old_clients() {
        let (a, b): (MailboxTag, MailboxTag) = ([1; 16], [2; 16]);
        let filter = MailboxFilter::only([b, a, a]);
        let value = filter.header_value().expect("a scoped filter is sent");
        assert_eq!(value, format!("{},{}", hex::encode(a), hex::encode(b)));
        let back = MailboxFilter::from_lookup(|name| (name == HEADER_MAILBOXES).then_some(&*value));
        assert_eq!(back, filter);
        // No header = an old client = everything.
        assert!(MailboxFilter::from_lookup(|_| None).is_all());
        assert!(MailboxFilter::all().header_value().is_none());
        // Present but empty = a roost with no queue peers: untagged rows only.
        let empty = MailboxFilter::from_lookup(|name| (name == HEADER_MAILBOXES).then_some(""));
        assert!(!empty.is_all());
        assert!(empty.admits(None) && !empty.admits(Some(&a)));
    }

    #[test]
    fn f6_mailbox_filter_reads_see_their_tags_plus_legacy_and_revoke_only_their_tags() {
        let (mine, theirs): (MailboxTag, MailboxTag) = ([1; 16], [2; 16]);
        let f = MailboxFilter::only([mine]);
        assert!(f.admits(Some(&mine)));
        assert!(!f.admits(Some(&theirs)));
        assert!(f.admits(None), "an untagged legacy row stays visible");
        assert!(f.purges(Some(&mine)));
        assert!(!f.purges(Some(&theirs)));
        assert!(
            !f.purges(None),
            "a scoped revoke never takes an untagged row"
        );
        let all = MailboxFilter::all();
        assert!(all.admits(Some(&theirs)) && all.admits(None));
        assert!(all.purges(Some(&theirs)) && all.purges(None));
    }

    #[test]
    fn f6_malformed_or_oversized_filter_reads_as_no_filter() {
        let good = hex::encode([3u8; 16]);
        for bad in [
            "nothex".to_string(),
            format!("{good},"),
            format!("{good},,{good}"),
            format!("{good},{}", "ab".repeat(15)),
            (0..=MAX_MAILBOX_FILTER_TAGS)
                .map(|i| hex::encode([i as u8; 16]))
                .collect::<Vec<_>>()
                .join(","),
        ] {
            let got =
                MailboxFilter::from_lookup(|name| (name == HEADER_MAILBOXES).then_some(&*bad));
            assert!(got.is_all(), "{bad:?} must read as no filter");
        }
        // A client never sends more than the cap: it degrades to no filter.
        let too_many = (0..=MAX_MAILBOX_FILTER_TAGS as u8).map(|i| [i; 16]);
        assert!(MailboxFilter::only(too_many).is_all());
        let at_cap = (0..MAX_MAILBOX_FILTER_TAGS as u8).map(|i| [i; 16]);
        assert!(!MailboxFilter::only(at_cap).is_all());
    }

    #[test]
    fn f5_server_caps_parsing_fails_closed_for_old_servers() {
        assert_eq!(
            ServerCaps::from_header(None),
            ServerCaps {
                observed: true,
                revisions: false,
                mailboxes: false,
            }
        );
        assert_eq!(
            ServerCaps::from_header(Some(SERVER_CAPS_VALUE)),
            ServerCaps {
                observed: true,
                revisions: true,
                mailboxes: true,
            }
        );
        assert_eq!(
            ServerCaps::from_header(Some("rev, future_cap")),
            ServerCaps {
                observed: true,
                revisions: true,
                mailboxes: false,
            }
        );
    }
}
