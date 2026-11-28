//! Cross-platform secret storage. On desktop this round-trips through the
//! OS keychain (macOS Keychain, Windows Credential Manager, Linux
//! Secret-Service). On mobile (Android/iOS) we encrypt values with
//! AES-256-GCM under a key derived via HKDF-SHA-256 from a 32-byte random
//! seed stored at `.corvux/.enc-seed` in app-private storage. Encrypted
//! values live in `.corvux/encrypted-secrets.json` instead of the
//! plaintext `settings.json`.
//!
//! ### Threat model — be honest about what this buys
//!
//! **Defends against:**
//! - Casual filesystem dumps (`adb backup`, cloud-backup extraction,
//!   accidental sync of the data dir to an external drive).
//! - Other apps on the device. Android/iOS app sandboxing already isolates
//!   per-app storage, but the encryption ensures keys aren't trivially
//!   readable if that boundary is bypassed in a future OS bug.
//! - Logs / crash dumps that incidentally capture the data dir.
//!
//! **Does NOT defend against:**
//! - Root / jailbreak. The seed is plaintext in app storage; root reads
//!   the seed, runs the same HKDF, decrypts the roost. True root-resistant
//!   storage requires a Kotlin/Swift plugin into the platform Keystore /
//!   Secure Enclave, which we've deferred.
//! - Malicious code running inside the app process — same key material is
//!   already in memory.
//!
//! ### Implementation note
//!
//! Pure-Rust intentionally so we don't add a Kotlin JNI plugin per
//! platform target. When/if hardware-backed keystores become a hard
//! requirement we'll revisit.
//!
//! Errors are best-effort: we never let a keychain failure block the app
//! from launching. Callers fall back to in-memory state when this returns
//! `Err`.

// Unused in test builds too: they use the in-memory `test_store`.
#[cfg_attr(any(target_os = "android", target_os = "ios", test), allow(dead_code))]
const SERVICE: &str = "com.corvuxmindware.corvux";

// The real OS keychain. NOT compiled into test binaries: tests that build a
// `SyncEngine` (or anything else that reaches the secret store) used to write
// real Windows Credential Manager entries and never delete them — ~430 piled
// up on the dev PC until Windows refused new writes (error code 8). Tests get
// the in-memory `test_store` below instead.
#[cfg(all(not(any(target_os = "android", target_os = "ios")), not(test)))]
mod imp {
    use super::SERVICE;
    // Error wording (incl. the "Credential Manager is full" advice) lives in
    // `keychain_message` so non-store callers can use it too.
    use crate::keychain_message::keychain_error;

    pub fn get(key: &str) -> Result<Option<crate::sensitive::SecretString>, String> {
        match keyring::Entry::new(SERVICE, key)
            .map_err(|e| keychain_error("open", &e.to_string()))?
            .get_password()
        {
            Ok(s) => Ok(Some(s.into())),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keychain_error("get", &e.to_string())),
        }
    }

    pub fn set(key: &str, value: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, key)
            .map_err(|e| keychain_error("open", &e.to_string()))?
            .set_password(value)
            .map_err(|e| keychain_error("set", &e.to_string()))
    }

    pub fn delete(key: &str) -> Result<(), String> {
        match keyring::Entry::new(SERVICE, key)
            .map_err(|e| keychain_error("open", &e.to_string()))?
            .delete_credential()
        {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keychain_error("delete", &e.to_string())),
        }
    }
}

#[cfg(all(not(any(target_os = "android", target_os = "ios")), test))]
use test_store as imp;

/// Process-wide in-memory secret store for test builds on desktop. Same
/// get/set/delete contract as the keychain (a missing key is `Ok(None)`;
/// deleting a missing key is `Ok`), shared by every test in the process the
/// way the real keychain was, but gone when the process exits.
#[cfg(all(not(any(target_os = "android", target_os = "ios")), test))]
mod test_store {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    /// Compile-time marker: `tests::test_builds_never_touch_the_os_keychain`
    /// names it, so routing test builds back to the real keychain fails to
    /// compile instead of silently refilling Credential Manager.
    pub const IN_MEMORY: bool = true;

    fn map() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
        static STORE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
        STORE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn get(key: &str) -> Result<Option<crate::sensitive::SecretString>, String> {
        Ok(map().get(key).map(|v| v.as_str().into()))
    }

    pub fn set(key: &str, value: &str) -> Result<(), String> {
        map().insert(key.to_string(), value.to_string());
        Ok(())
    }

    pub fn delete(key: &str) -> Result<(), String> {
        map().remove(key);
        Ok(())
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
use mobile as imp;

#[cfg(any(target_os = "android", target_os = "ios", test))]
#[cfg_attr(test, allow(dead_code))]
mod mobile {
    use aes_gcm::aead::{Aead, KeyInit, OsRng};
    use aes_gcm::{AeadCore, Aes256Gcm, Nonce};
    use hkdf::Hkdf;
    use sha2::Sha256;
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use zeroize::Zeroizing;

    const SEED_FILE: &str = ".corvux/.enc-seed";
    const SECRETS_FILE: &str = ".corvux/encrypted-secrets.json";
    const HKDF_INFO: &[u8] = b"corvux-mobile-secret-store-v1";

    #[derive(serde::Serialize, serde::Deserialize, Default)]
    struct SecretsFile {
        entries: HashMap<String, String>,
    }

    fn roost_data_dir() -> Result<PathBuf, String> {
        // AUDIT-043c: route through the canonical Tauri-managed
        // `app_data_dir` so the OS cleans up encrypted secrets on
        // uninstall. The previous `directories::ProjectDirs(...)`
        // fallback isn't officially supported on iOS/Android by the
        // `directories` crate; the new path is the platform-correct
        // app-private sandbox both OSes manage. Migration of legacy
        // files (`.corvux/.enc-seed`, `.corvux/encrypted-secrets.json`)
        // runs eagerly at boot from `crate::paths::run_legacy_migrations`.
        crate::paths::mobile_secret_store_dir()
    }

    fn seed_path() -> Result<PathBuf, String> {
        Ok(roost_data_dir()?.join(SEED_FILE))
    }

    fn secrets_path() -> Result<PathBuf, String> {
        Ok(roost_data_dir()?.join(SECRETS_FILE))
    }

    fn get_or_create_seed() -> Result<Zeroizing<Vec<u8>>, String> {
        get_or_create_seed_at(&seed_path()?, &secrets_path()?)
    }

    fn get_or_create_seed_at(
        path: &std::path::Path,
        secrets: &std::path::Path,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        if path.exists() {
            let seed = Zeroizing::new(fs::read(path).map_err(|e| format!("read seed: {e}"))?);
            if seed.len() == 32 {
                return Ok(seed);
            }
            tracing::warn!(
                "seed file wrong size ({} bytes), regenerating; existing encrypted secrets are unrecoverable and will be wiped",
                seed.len()
            );
            // Without the matching seed every entry in the secrets file
            // is a permanent decrypt failure. Wipe it so the next read
            // returns "no entry" instead of a confusing crypto error,
            // and downstream callers prompt the user to re-enter keys.
            match fs::remove_file(secrets) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("remove unrecoverable secrets: {e}")),
            }
        }
        let seed = Zeroizing::new(rand::random::<[u8; 32]>().to_vec());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create seed dir: {e}"))?;
        }
        write_atomic(path, &seed)?;
        Ok(seed)
    }

    /// Write `data` to `path` atomically AND durably: write to `path.tmp`,
    /// fsync it, rename it over `path`, then fsync the parent directory so the
    /// rename itself survives a power cut. A power cut mid-write leaves the
    /// destination intact (the old contents or nothing — never a truncated
    /// half), and once this returns `Ok` the new contents are on disk. That
    /// matters: callers (e.g. the hosting-PIN migration) delete their fallback
    /// copy as soon as a secret is stored, so "stored" has to mean durable. Same
    /// discipline as the desktop stores (`peer_store::write_envelope`: file
    /// fsync before rename), plus the directory fsync they lack.
    ///
    /// The temp file may hold a plaintext seed, so it is removed on any failure.
    fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
        let tmp = path.with_extension("tmp");
        let result = write_synced(&tmp, data)
            .and_then(|()| {
                fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
            })
            .and_then(|()| sync_parent_dir(path));
        if result.is_err() {
            // Best effort; after a successful rename the temp is already gone.
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Create/truncate `path`, write `data` and fsync the file.
    fn write_synced(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let mut file =
            fs::File::create(path).map_err(|e| format!("create tmp {}: {e}", path.display()))?;
        file.write_all(data)
            .map_err(|e| format!("write tmp {}: {e}", path.display()))?;
        file.sync_all()
            .map_err(|e| format!("sync tmp {}: {e}", path.display()))
    }

    /// fsync the directory holding `path` so a completed rename is durable.
    /// Android and iOS are unix; the directory handle is not openable on
    /// Windows (only the host test build compiles this module there), where the
    /// rename's durability is the OS's job. A filesystem that cannot fsync a
    /// directory at all (`Unsupported` / `InvalidInput`) is not an error: there
    /// is nothing more to do on it.
    #[cfg(unix)]
    fn sync_parent_dir(path: &std::path::Path) -> Result<(), String> {
        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Ok(());
        };
        let dir =
            fs::File::open(parent).map_err(|e| format!("open dir {}: {e}", parent.display()))?;
        match dir.sync_all() {
            Ok(()) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(format!("sync dir {}: {e}", parent.display())),
        }
    }

    #[cfg(not(unix))]
    fn sync_parent_dir(_path: &std::path::Path) -> Result<(), String> {
        Ok(())
    }

    fn derive_key(seed: &[u8]) -> Result<Zeroizing<[u8; 32]>, String> {
        let hkdf = Hkdf::<Sha256>::new(None, seed);
        let mut key = Zeroizing::new([0u8; 32]);
        hkdf.expand(HKDF_INFO, &mut *key)
            .map_err(|e| format!("HKDF expand: {e}"))?;
        Ok(key)
    }

    fn encrypt(plaintext: &str, key: &[u8; 32]) -> Result<String, String> {
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| format!("cipher init: {e}"))?;
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|e| format!("encrypt: {e}"))?;
        let mut combined = nonce.to_vec();
        combined.extend_from_slice(&ciphertext);
        Ok(base64_encode(&combined))
    }

    fn decrypt(encoded: &str, key: &[u8; 32]) -> Result<crate::sensitive::SecretString, String> {
        let combined = base64_decode(encoded)?;
        if combined.len() < 12 {
            return Err("ciphertext too short".into());
        }
        let (nonce_bytes, ciphertext) = combined.split_at(12);
        let nonce = Nonce::from_slice(nonce_bytes);
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| format!("cipher init: {e}"))?;
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(nonce, ciphertext)
                .map_err(|e| format!("decrypt: {e}"))?,
        );
        let text =
            std::str::from_utf8(&plaintext).map_err(|_| "secret is not UTF-8".to_string())?;
        Ok(text.into())
    }

    fn load_secrets() -> Result<SecretsFile, String> {
        let path = secrets_path()?;
        if !path.exists() {
            return Ok(SecretsFile::default());
        }
        let text = fs::read_to_string(&path).map_err(|e| format!("read secrets: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("parse secrets: {e}"))
    }

    fn save_secrets(sf: &SecretsFile) -> Result<(), String> {
        let path = secrets_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create secrets dir: {e}"))?;
        }
        let text = serde_json::to_string(sf).map_err(|e| format!("serialize secrets: {e}"))?;
        write_atomic(&path, text.as_bytes())?;
        Ok(())
    }

    pub fn get(key: &str) -> Result<Option<crate::sensitive::SecretString>, String> {
        let seed = get_or_create_seed()?;
        let sf = load_secrets()?;
        let encrypted = match sf.entries.get(key) {
            Some(v) => v,
            None => return Ok(None),
        };
        let derived_key = derive_key(&seed)?;
        let plaintext = decrypt(encrypted, &derived_key)?;
        Ok(Some(plaintext))
    }

    pub fn set(key: &str, value: &str) -> Result<(), String> {
        let seed = get_or_create_seed()?;
        let derived_key = derive_key(&seed)?;
        let encrypted = encrypt(value, &derived_key)?;
        let mut sf = load_secrets()?;
        sf.entries.insert(key.to_string(), encrypted);
        save_secrets(&sf)
    }

    pub fn delete(key: &str) -> Result<(), String> {
        let mut sf = load_secrets()?;
        sf.entries.remove(key);
        save_secrets(&sf)
    }

    fn base64_encode(data: &[u8]) -> String {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        STANDARD.encode(data)
    }

    fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        STANDARD
            .decode(s)
            .map_err(|e| format!("base64 decode: {e}"))
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn failed_recovery_cleanup_preserves_old_seed() {
            let dir = tempfile::tempdir().unwrap();
            let seed = dir.path().join("seed");
            let secrets = dir.path().join("secrets");
            fs::write(&seed, b"corrupt").unwrap();
            fs::create_dir(&secrets).unwrap();
            assert!(get_or_create_seed_at(&seed, &secrets).is_err());
            assert_eq!(fs::read(&seed).unwrap(), b"corrupt");
        }
        #[test]
        fn corrupt_seed_recovery_removes_unrecoverable_secrets() {
            let dir = tempfile::tempdir().unwrap();
            let seed = dir.path().join("seed");
            let secrets = dir.path().join("secrets");
            fs::write(&seed, b"corrupt").unwrap();
            fs::write(&secrets, b"unrecoverable ciphertext").unwrap();
            let fresh = get_or_create_seed_at(&seed, &secrets).unwrap();
            assert_eq!(fresh.len(), 32);
            assert!(!secrets.exists());
            assert_eq!(&*get_or_create_seed_at(&seed, &secrets).unwrap(), &*fresh);
        }
        /// SY-5a: the durable write replaces the destination, leaves no temp
        /// behind and returns Ok only after file + directory were synced. (The
        /// fsyncs themselves are not observable from a test; this pins the
        /// observable contract and that the unix directory-sync step succeeds on
        /// a real directory instead of erroring.)
        #[test]
        fn write_atomic_creates_replaces_and_leaves_no_temp() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("secret.bin");
            write_atomic(&target, b"first").unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"first");
            write_atomic(&target, b"second, longer").unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"second, longer");
            assert!(!target.with_extension("tmp").exists());
            let names: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names.len(), 1, "only the target remains: {names:?}");
        }

        #[test]
        fn write_atomic_failure_removes_the_temp_and_keeps_the_old_file() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("secret.bin");
            write_atomic(&target, b"keep me").unwrap();
            // A directory squatting on the destination makes the rename fail
            // after the temp was written and synced.
            let blocked = dir.path().join("blocked.bin");
            fs::create_dir(&blocked).unwrap();
            fs::write(blocked.join("child"), b"x").unwrap();
            assert!(write_atomic(&blocked, b"never lands").is_err());
            assert!(
                !blocked.with_extension("tmp").exists(),
                "a failed write must not leave the (possibly plaintext) temp behind"
            );
            assert_eq!(fs::read(&target).unwrap(), b"keep me");
        }

        #[test]
        fn write_atomic_into_a_missing_directory_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("no-such-dir").join("secret.bin");
            assert!(write_atomic(&target, b"x").is_err());
        }

        #[cfg(unix)]
        #[test]
        fn sync_parent_dir_works_on_a_real_directory() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("f");
            fs::write(&target, b"x").unwrap();
            sync_parent_dir(&target).unwrap();
            // A bare file name has no usable parent: nothing to sync, not an error.
            sync_parent_dir(std::path::Path::new("f")).unwrap();
        }

        #[test]
        fn mobile_secret_round_trip_and_authentication_failure() {
            let seed = Zeroizing::new([17u8; 32]);
            let key = derive_key(&*seed).unwrap();
            let encoded = encrypt("credential-sentinel", &key).unwrap();
            assert_eq!(&*decrypt(&encoded, &key).unwrap(), "credential-sentinel");
            let other = derive_key(&[18; 32]).unwrap();
            assert!(decrypt(&encoded, &other).is_err());
        }
    }
}

pub fn get(key: &str) -> Result<Option<crate::sensitive::SecretString>, String> {
    imp::get(key)
}

pub fn set(key: &str, value: &str) -> Result<(), String> {
    imp::set(key, value)
}

pub fn delete(key: &str) -> Result<(), String> {
    imp::delete(key)
}

/// True if this platform has a backed keychain. Now returns true on all
/// platforms — mobile uses AES-256-GCM with a device-specific key.
pub fn is_supported() -> bool {
    true
}

pub mod keys {
    pub const GEMINI_API_KEY: &str = "gemini_api_key";
    pub const OPENROUTER_API_KEY: &str = "openrouter_api_key";
    /// S-03: Ollama bearer token (only used when the user fronts their
    /// Ollama server with an auth proxy). Mirrors the strip-on-save +
    /// hydrate-on-start pattern of the Gemini / OpenRouter keys so
    /// Locked Decision #10 (API keys live in the OS keychain, not in
    /// settings.json) actually covers all three providers.
    pub const OLLAMA_API_KEY: &str = "ollama_api_key";
    /// OpenAI direct-provider key. Same strip-on-save + hydrate-on-start
    /// pattern as the other provider keys (Locked Decision #10).
    pub const OPENAI_API_KEY: &str = "openai_api_key";
    /// Anthropic (Claude) direct-provider key. Same pattern.
    pub const ANTHROPIC_API_KEY: &str = "anthropic_api_key";

    // Per-paired-peer sync secrets (reconnect PIN, queue pair key, SEC-2
    // resumption token, AUDIT-015 pinned peer vault id) are deliberately NOT
    // built here. Their keys are built only by `PeerSecret` in
    // `sync/store/peer_store.rs`, scoped to one roost's peer registry
    // (`<kind>:<scope>:<device>`, SYN-I11). The old device-id-only builders
    // that lived here let the same device paired in two roosts overwrite
    // (and on unpair, delete) the other roost's credentials.
}

#[cfg(test)]
mod tests {
    /// Test builds must never write the real OS keychain (see `test_store`).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn test_builds_never_touch_the_os_keychain() {
        // Names `imp`, not `test_store`: fails to compile if `imp` is ever the
        // keyring module in a test build.
        const { assert!(super::imp::IN_MEMORY) };
        let key = "test_builds_never_touch_the_os_keychain:probe";
        assert!(super::get(key).unwrap().is_none());
        super::set(key, "v1").unwrap();
        assert_eq!(super::get(key).unwrap().as_deref(), Some("v1"));
        super::set(key, "v2").unwrap();
        assert_eq!(super::get(key).unwrap().as_deref(), Some("v2"));
        super::delete(key).unwrap();
        assert!(super::get(key).unwrap().is_none());
        super::delete(key).unwrap(); // deleting a missing key is fine
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    #[test]
    fn encrypt_decrypt_roundtrip() {
        let seed = Zeroizing::new(rand::random::<[u8; 32]>().to_vec());
        let key = super::imp::derive_key(&seed).unwrap();
        let plaintext = "AIza-super-secret-key-12345";
        let encrypted = super::imp::encrypt(plaintext, &key).unwrap();
        assert_ne!(encrypted, plaintext);
        let decrypted = super::imp::decrypt(&encrypted, &key).unwrap();
        assert_eq!(decrypted, plaintext);
    }
}
