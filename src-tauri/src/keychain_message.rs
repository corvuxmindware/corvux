//! User-facing text for OS-keychain failures. Pure string functions, kept out
//! of `secret_store` so callers that only need the wording (the pairing panel's
//! PIN errors in `commands/sync.rs`) never name the secret store — the SY-3
//! guard in `tests/sync_invariants.rs` pins every `secret_store::` use there.

/// The error text for a failed keychain operation (`op` = open/get/set/delete,
/// `detail` = the keyring error). Keeps the `keyring <op>: …` shape callers
/// and tests match on, and spells out the one failure users can fix
/// themselves: Windows Credential Manager refusing writes with
/// `ERROR_NOT_ENOUGH_MEMORY` (error code 8) because the store is full — the
/// raw "Platform secure storage failure: Windows error code 8" told a user
/// nothing (field report 2026-11-28: pairing could not start until stale
/// entries were removed). `detail` is the keyring error's Display text, which
/// never includes the secret value.
#[cfg_attr(any(target_os = "android", target_os = "ios", test), allow(dead_code))]
pub fn keychain_error(op: &str, detail: &str) -> String {
    // keyring 3 renders unmapped Win32 codes as "Windows error code {n}".
    let windows_code = detail.split("Windows error code ").nth(1).and_then(|rest| {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    });
    if windows_code == Some(8) {
        format!(
            "keyring {op}: Windows Credential Manager is full. Open Credential Manager > Windows \
             Credentials, remove entries you no longer need, then try again. ({detail})"
        )
    } else {
        format!("keyring {op}: {detail}")
    }
}

/// True when [`keychain_error`] already told the user what to do, so a caller
/// should not append its own generic "unlock or repair" advice.
pub fn has_advice(message: &str) -> bool {
    message.contains("Credential Manager is full")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_windows_credential_store_gets_an_actionable_message() {
        let msg = keychain_error(
            "set",
            "Platform secure storage failure: Windows error code 8",
        );
        assert!(msg.starts_with("keyring set: "), "{msg}");
        assert!(msg.contains("Credential Manager is full"), "{msg}");
        assert!(msg.contains("remove entries"), "{msg}");
        assert!(has_advice(&msg));
    }

    #[test]
    fn other_keychain_failures_keep_the_raw_detail() {
        let msg = keychain_error("get", "Platform secure storage failure: locked");
        assert_eq!(msg, "keyring get: Platform secure storage failure: locked");
        assert!(!has_advice(&msg));
        // Error code 80 is not code 8.
        let msg = keychain_error("set", "Windows error code 80");
        assert!(!has_advice(&msg), "{msg}");
    }
}
