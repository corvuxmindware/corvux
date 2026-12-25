// Backend-only plugin: Rust drives registration directly (`IosBonjourExt`).
// No command is reachable from the webview, so there is nothing for Tauri's
// ACL to grant — `permissions/default.toml` is an empty set on purpose. A
// webview-callable `register` would let page script advertise any TXT record.
const COMMANDS: &[&str] = &[];

fn main() {
    let result = tauri_plugin::Builder::new(COMMANDS)
        .ios_path("ios")
        .try_build();

    // Same defensive pattern as the iOS picker / SAF plugins: on non-iOS
    // targets the iOS project is still laid out, but the Swift package is
    // only built for iOS.
    if !(cfg!(docsrs) && std::env::var("TARGET").unwrap_or_default().contains("ios")) {
        result.unwrap();
    }
}
