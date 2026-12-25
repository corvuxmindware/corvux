// swift-tools-version:5.5
import PackageDescription

let package = Package(
  name: "tauri-plugin-ios-bonjour",
  platforms: [
    // The app's deployment target. `kDNSServiceErr_PolicyDenied` (the Local
    // Network denial code this plugin reports to Rust) is iOS 14.5+, so the
    // picker's `.v14` floor would not do here; `.v15` needs tools-version 5.5.
    .iOS(.v15)
  ],
  products: [
    .library(
      name: "tauri-plugin-ios-bonjour",
      type: .static,
      targets: ["tauri-plugin-ios-bonjour"])
  ],
  dependencies: [
    .package(name: "Tauri", path: "../.tauri/tauri-api")
  ],
  targets: [
    .target(
      name: "tauri-plugin-ios-bonjour",
      dependencies: [
        .byName(name: "Tauri")
      ],
      path: "Sources")
  ]
)
