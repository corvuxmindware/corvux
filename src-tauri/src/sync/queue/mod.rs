//! Encrypted store-and-forward queue.
//!
//! This module is the client side of an optional store-and-forward relay:
//! it lets a device hand an encrypted update to a queue service when the
//! other device is offline. The queue service itself is not part of this
//! repository.
//!
//! # Topology
//!
//! ```text
//!   Sender device                    Queue service             Recipient device
//!   ─────────────                    ─────────────             ────────────────
//!   peer dial fails                  durable store, keyed
//!   → encrypt FullDoc with           by recipient NodeId,
//!     per-pair queue key             30-day TTL, ACK+delete
//!   → POST /v1/push  ──────────────▶ buffer ciphertext
//!                                    ◀────────────────────────── GET /v1/manifest
//!                                    list of pending msg_ids
//!                                    ◀────────────────────────── GET /v1/pull/:id
//!                                    ciphertext stream
//!                                    ◀────────────────────────── DELETE /v1/pull/:id
//!                                    drop entry
//! ```
//!
//! # What the queue can / cannot see
//!
//! - **Can:** sender NodeId, recipient NodeId, ciphertext size, timestamps,
//!   and (F6) an opaque per-roost-pairing mailbox tag on each frame — so it can
//!   tell that two roost pairings exist between the same two devices, and
//!   which of a recipient's roosts is asking. Metadata only, no content.
//! - **Cannot:** plaintext note content. The XChaCha20-Poly1305 envelope
//!   used here is keyed off a per-pair secret derived during pairing
//!   (`derive_subkey(SessionSecret, b"corvux-queue-pair-v1")`) and
//!   persisted on both ends in the peer store. The queue server never
//!   sees those bytes.
//!
//! # Module layout
//!
//! - [`protocol`] — wire types shared between client and server.
//!   No tokio / axum / reqwest deps; pure serde structs.
//! - [`client`] — `QueueClient` for the Tauri-side sync engine.
//!   Uses `reqwest`, integrates with the engine's `Identity` for
//!   challenge-response authentication.

pub mod client;
pub mod protocol;

use hmac::{Hmac, Mac};
use sha2::Sha256;

/// Per-pair, per-path opaque dedup tag for queue pushes.
///
/// `HMAC-SHA256(pair_key, "queue-dedup-v1" || path)`, truncated to 16
/// bytes. Deterministic for a given (pair_key, path) so the server can
/// still collapse rapid edits of the same note into a single pending
/// entry — but the server never learns the plaintext path. See
/// AUDIT-001 (2026-05-22 audit) for why we don't send the raw path.
///
/// The label `"queue-dedup-v1"` is a domain separator: if we ever need
/// to compute another tag under the same pair_key (e.g. an integrity
/// tag on the recipient side), it doesn't accidentally collide with
/// this one.
pub fn dedup_tag(pair_key: &[u8; 32], path: &str) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(pair_key)
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(b"queue-dedup-v1");
    mac.update(path.as_bytes());
    mac.finalize().into_bytes()[..16].to_vec()
}

/// F6: the per-roost mailbox tag of one pairing in one direction.
///
/// `HMAC-SHA256(pair_key, "corvux-queue-mailbox-v1" || sender node || sender
/// roost || recipient node || recipient roost)`, truncated to 16 bytes. The
/// sender (when it pushes) and the recipient (when it asks for its frames) are
/// the two ends of ONE roost pairing and hold the same pair key and the same
/// four ids, so they compute the same tag without ever sending it.
///
/// Why the ids are in the message and not just the key: pairings migrated from
/// the old device-scoped keychain can share one pair key across two roosts of
/// the same device pair (SYN-I11), and the tag must still tell the two roosts
/// apart. A different pair, roost or direction gives a different tag. The label
/// differs from `dedup_tag`'s, so the two never collide under the same key.
///
/// The server sees only the opaque tag. It is routing metadata, NOT a security
/// boundary: the envelope AAD still binds both roosts.
pub fn mailbox_tag(
    pair_key: &[u8; 32],
    sender_node: &[u8; 32],
    sender_roost: &[u8; 16],
    recipient_node: &[u8; 32],
    recipient_roost: &[u8; 16],
) -> protocol::MailboxTag {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(pair_key)
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(b"corvux-queue-mailbox-v1");
    mac.update(sender_node);
    mac.update(sender_roost);
    mac.update(recipient_node);
    mac.update(recipient_roost);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&digest[..16]);
    tag
}

#[cfg(test)]
mod tests {
    use super::{dedup_tag, mailbox_tag};

    const NODE_A: [u8; 32] = [0xA1; 32];
    const NODE_B: [u8; 32] = [0xB2; 32];
    const WORK_A: [u8; 16] = [0x11; 16];
    const WORK_B: [u8; 16] = [0x22; 16];
    const PERSONAL_A: [u8; 16] = [0x33; 16];
    const PERSONAL_B: [u8; 16] = [0x44; 16];

    #[test]
    fn tag_is_deterministic_per_pair_and_path() {
        let key = [7u8; 32];
        let a = dedup_tag(&key, "notes/foo.md");
        let b = dedup_tag(&key, "notes/foo.md");
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn tag_differs_per_path_under_same_key() {
        let key = [7u8; 32];
        let a = dedup_tag(&key, "notes/foo.md");
        let b = dedup_tag(&key, "notes/bar.md");
        assert_ne!(a, b);
    }

    #[test]
    fn tag_differs_per_key_under_same_path() {
        let path = "notes/foo.md";
        let a = dedup_tag(&[1u8; 32], path);
        let b = dedup_tag(&[2u8; 32], path);
        assert_ne!(a, b);
    }

    #[test]
    fn tag_contains_no_path_substring() {
        // The whole point: server cannot recover the path from the tag.
        // Sanity: the ASCII path bytes don't appear verbatim in the tag.
        let path = "notes/secret-divorce.md";
        let tag = dedup_tag(&[0xAB; 32], path);
        let path_bytes = path.as_bytes();
        for window in tag.windows(path_bytes.len().min(tag.len())) {
            assert_ne!(window, path_bytes);
        }
        // And no recognizable ASCII run from the path.
        let needle = b"divorce";
        for window in tag.windows(needle.len()) {
            assert_ne!(window, needle);
        }
    }

    /// F6: both ends of one roost pairing derive the same tag; it is stable.
    #[test]
    fn f6_mailbox_tag_is_deterministic_and_16_bytes() {
        let key = [7u8; 32];
        let a = mailbox_tag(&key, &NODE_A, &WORK_A, &NODE_B, &WORK_B);
        let b = mailbox_tag(&key, &NODE_A, &WORK_A, &NODE_B, &WORK_B);
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert_ne!(a, [0u8; 16]);
    }

    /// F6: two roosts of the same device pair get different tags even when
    /// they share one pair key (a pairing migrated from the device-scoped
    /// keychain), and so does each direction.
    #[test]
    fn f6_mailbox_tag_differs_per_roost_even_under_one_shared_key() {
        let key = [7u8; 32];
        let work = mailbox_tag(&key, &NODE_A, &WORK_A, &NODE_B, &WORK_B);
        let personal = mailbox_tag(&key, &NODE_A, &PERSONAL_A, &NODE_B, &PERSONAL_B);
        assert_ne!(work, personal);
        // Either side's roost alone is enough to tell them apart.
        assert_ne!(
            work,
            mailbox_tag(&key, &NODE_A, &WORK_A, &NODE_B, &PERSONAL_B)
        );
        assert_ne!(
            work,
            mailbox_tag(&key, &NODE_A, &PERSONAL_A, &NODE_B, &WORK_B)
        );
        // Direction: A->B is not B->A.
        assert_ne!(work, mailbox_tag(&key, &NODE_B, &WORK_B, &NODE_A, &WORK_A));
    }

    /// F6: different pairs (different pair keys) never share a tag, and the
    /// tag never equals the dedup tag of the same key.
    #[test]
    fn f6_mailbox_tag_differs_per_pair_and_from_the_dedup_tag() {
        let one = mailbox_tag(&[1u8; 32], &NODE_A, &WORK_A, &NODE_B, &WORK_B);
        let two = mailbox_tag(&[2u8; 32], &NODE_A, &WORK_A, &NODE_B, &WORK_B);
        assert_ne!(one, two);
        let dedup = dedup_tag(&[1u8; 32], "");
        assert_ne!(one.to_vec(), dedup);
    }
}
