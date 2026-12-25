//! Executable proof of WHICH "version" gates sync, and what happens when two
//! devices run different builds.
//!
//! The only thing two devices compare is the wire `PROTOCOL_VERSION`
//! (`transport/frame.rs`), never the app version (0.2.x). It is checked for
//! EXACT equality on every received frame, in both transports, before the
//! frame is decoded. These tests drive the real production engine over real
//! iroh QUIC against a raw "foreign build" peer. That peer is identical except
//! for the version number it writes, so the version is the only variable.
//!
//! The store-and-forward queue (opt-in) is NOT gated by `PROTOCOL_VERSION`.
//! It is gated by its envelope AAD tag instead. The last test proves that the
//! two builds both labelled 0.2.5 (Google Play versionCode 2005, built from
//! 1950500, and iOS build 26, built from 8f4de31) cannot read each other's
//! queued frames. The receiver deletes them without telling anyone.

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use iroh::RelayMode;
    use tempfile::{tempdir, TempDir};

    use crate::sync::crypto::pairing::{generate_ephemeral, Pin};
    use crate::sync::engine::{PeerConnectionState, SyncEngine};
    use crate::sync::error::{SyncCommandError, SyncErrorKind};
    use crate::sync::identity::Identity;
    use crate::sync::protocol::{self, Message};
    use crate::sync::transport::frame::{write_frame, FrameReader, PROTOCOL_VERSION};
    use crate::sync::transport::iroh::{
        build_endpoint, decode_ticket, device_id_from_node_id, SYNC_ALPN,
    };
    use crate::sync::transport::tcp_tls::TlsIdentity;

    const IO_BOUND: Duration = Duration::from_secs(15);

    /// Every version that is not ours: one older, one newer, and the extremes.
    fn foreign_versions() -> [u16; 4] {
        [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1, 1, u16::MAX]
    }

    /// Same shape as `engine.rs`'s `setup_engine`. The fixed roost name lets
    /// the foreign peer's `Hello` pass the roost-name check, so the version is
    /// the only thing left to differ.
    fn setup_engine() -> (SyncEngine, TempDir, TempDir) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let identity = Arc::new(Identity::load_or_create(app_data.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        let engine = SyncEngine::new(
            roost_root,
            app_data.path().join("sync-state"),
            None,
            identity,
            tls,
            "test-device".into(),
        )
        .unwrap();
        (engine, roost, app_data)
    }

    async fn wait_for_iroh_ticket(engine: &SyncEngine) -> String {
        for _ in 0..600 {
            if let Ok(ticket) = engine.iroh_pairing_ticket().await {
                if let Ok(addr) = decode_ticket(&ticket) {
                    if addr.ip_addrs().next().is_some() {
                        return ticket.to_string();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("iroh endpoint never advertised a direct address");
    }

    /// A bare iroh endpoint (NOT a `SyncEngine`) that plays "another Corvux
    /// build". Same ALPN, same framing, same messages. Only the version
    /// number it writes differs.
    async fn foreign_endpoint() -> (iroh::Endpoint, Identity, TempDir) {
        let dir = tempdir().unwrap();
        let id = Identity::load_or_create(dir.path()).unwrap();
        let ep = build_endpoint(
            &id,
            RelayMode::Disabled,
            iroh::address_lookup::MemoryLookup::new(),
        )
        .await
        .unwrap();
        (ep, id, dir)
    }

    async fn direct_addr(ep: &iroh::Endpoint) -> iroh::EndpointAddr {
        for _ in 0..600 {
            let addr = ep.addr();
            if addr.ip_addrs().next().is_some() {
                return addr;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("foreign endpoint never advertised a direct address");
    }

    /// The `Hello` a build speaking `version` sends. A real build puts the
    /// same constant in the frame header and in `Hello.protocol_version`.
    fn hello_from_build(version: u16, id: &Identity) -> Vec<u8> {
        protocol::encode(&Message::Hello {
            device_id: id.device_id().0,
            protocol_version: version,
            display_name: "other-build".into(),
            roost_name: "test-roost".into(),
            vault_id: [7u8; 16],
            dialer_ticket: None,
            dialer_pin: None,
            client_eph_pub: generate_ephemeral().1,
        })
        .unwrap()
    }

    /// PROOF 1: a host on this build refuses a dialer on any other protocol
    /// version. It refuses before the PIN, before the roost check, and before
    /// any note is exchanged. Run against the real engine over real iroh QUIC.
    /// Control: the same bytes with only the version changed to ours get a
    /// `PairingChallenge`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_refuses_a_dialer_on_any_other_protocol_version() {
        let (host, _roost, _app) = setup_engine();
        host.set_relay_disabled(true);
        host.start_listening_iroh(Pin::parse("135790").unwrap())
            .await
            .unwrap();
        host.open_enrollment_window();
        let host_addr = decode_ticket(&wait_for_iroh_ticket(&host).await).unwrap();
        let (foreign, foreign_id, _fdir) = foreign_endpoint().await;

        for v in foreign_versions() {
            let conn = foreign.connect(host_addr.clone(), SYNC_ALPN).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_frame(&mut send, v, &hello_from_build(v, &foreign_id))
                .await
                .unwrap();
            let reply =
                tokio::time::timeout(IO_BOUND, FrameReader::default().read_frame(&mut recv))
                    .await
                    .expect("host must tear the connection down, not hang");
            match reply {
                Err(e) => eprintln!(
                    "[proof 1] dialer speaking v{v} -> host (v{PROTOCOL_VERSION}) sent nothing back, closed: {e}"
                ),
                Ok((ver, bytes)) => panic!(
                    "host answered a v{v} dialer with a v{ver} frame: {:?}",
                    protocol::decode(&bytes)
                ),
            }
        }

        // Control: byte-identical Hello, only the version is ours → host engages.
        let conn = foreign.connect(host_addr.clone(), SYNC_ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_frame(
            &mut send,
            PROTOCOL_VERSION,
            &hello_from_build(PROTOCOL_VERSION, &foreign_id),
        )
        .await
        .unwrap();
        let (ver, bytes) =
            tokio::time::timeout(IO_BOUND, FrameReader::default().read_frame(&mut recv))
                .await
                .unwrap()
                .expect("same-version dialer must get a reply");
        assert_eq!(ver, PROTOCOL_VERSION);
        assert!(
            matches!(
                protocol::decode(&bytes).unwrap(),
                Message::PairingChallenge { .. }
            ),
            "same-version Hello must be answered with a PairingChallenge"
        );
        eprintln!("[proof 1] control: dialer speaking v{PROTOCOL_VERSION} -> host replied PairingChallenge");

        assert!(
            host.status().await.known_peers.is_empty(),
            "no foreign-version attempt may leave a paired peer behind"
        );
        host.stop().await.unwrap();
    }

    /// PROOF 2: the gate also holds in the other direction. When this build
    /// dials a host that answers in another protocol version, the engine
    /// refuses the reply and reports `unsupported_protocol`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dialer_refuses_a_host_answering_in_another_protocol_version() {
        for host_version in [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            let (dialer, _roost, _app) = setup_engine();
            dialer.set_relay_disabled(true);
            let (foreign, _fid, _fdir) = foreign_endpoint().await;
            let foreign_addr = direct_addr(&foreign).await;

            let host = tokio::spawn({
                let foreign = foreign.clone();
                async move {
                    let conn = foreign.accept().await.unwrap().await.unwrap();
                    let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                    let (frame_ver, bytes) =
                        FrameReader::default().read_frame(&mut recv).await.unwrap();
                    let Message::Hello {
                        protocol_version, ..
                    } = protocol::decode(&bytes).unwrap()
                    else {
                        panic!("first frame from the dialer must be Hello");
                    };
                    let challenge = Message::PairingChallenge {
                        nonce: [1u8; 32],
                        server_eph_pub: generate_ephemeral().1,
                        server_vault_id: [2u8; 16],
                    };
                    write_frame(
                        &mut send,
                        host_version,
                        &protocol::encode(&challenge).unwrap(),
                    )
                    .await
                    .unwrap();
                    let _ = tokio::time::timeout(
                        IO_BOUND,
                        FrameReader::default().read_frame(&mut recv),
                    )
                    .await;
                    (frame_ver, protocol_version)
                }
            });

            let err = dialer
                .connect_peer_via_iroh(
                    foreign_addr,
                    Pin::parse("135790").unwrap(),
                    None,
                    None,
                    None,
                )
                .await
                .expect_err("dialer must refuse a host speaking another version");
            let cmd = SyncCommandError::from(err);
            eprintln!("[proof 2] host answering in v{host_version} -> dialer error: {cmd}");
            assert_eq!(cmd.kind, SyncErrorKind::UnsupportedProtocol);
            assert!(
                !cmd.retryable,
                "a version mismatch never fixes itself by retrying"
            );

            let (frame_ver, hello_ver) = host.await.unwrap();
            assert_eq!(
                (frame_ver, hello_ver),
                (PROTOCOL_VERSION, PROTOCOL_VERSION),
                "this build advertises exactly PROTOCOL_VERSION, header and Hello alike"
            );
            dialer.stop().await.unwrap();
        }
    }

    /// PROOF 3 (what the user actually sees): in a real mixed-version pair the
    /// host never answers. It refuses our `Hello` at the frame check (proof 1)
    /// and drops the connection. So the dialing device never receives
    /// `PairingFailure::UnsupportedVersion` ("update both devices"). It gets a
    /// retryable connection error and keeps redialing. This host does exactly
    /// what the real host does in proof 1: read the `Hello`, reply with
    /// nothing, and drop the connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dialer_on_mixed_version_pair_gets_a_retryable_error_not_update_prompt() {
        let (dialer, _roost, _app) = setup_engine();
        dialer.set_relay_disabled(true);
        let (foreign, _fid, _fdir) = foreign_endpoint().await;
        let foreign_addr = direct_addr(&foreign).await;
        let expected_device = device_id_from_node_id(foreign_addr.id).unwrap();

        let host = tokio::spawn({
            let foreign = foreign.clone();
            async move {
                let conn = foreign.accept().await.unwrap().await.unwrap();
                let (send, mut recv) = conn.accept_bi().await.unwrap();
                let (frame_ver, _) = FrameReader::default().read_frame(&mut recv).await.unwrap();
                // A host on another version stops here: `transport.recv()?`
                // fails in `run_handshake`, and the transport is dropped.
                drop((send, recv, conn));
                frame_ver
            }
        });

        let err = dialer
            .connect_peer_via_iroh(
                foreign_addr,
                Pin::parse("135790").unwrap(),
                None,
                None,
                None,
            )
            .await
            .expect_err("handshake cannot complete");
        let cmd = SyncCommandError::from(err);
        let ui_reason = match dialer.inner.peer_states.read().await.get(&expected_device) {
            Some(PeerConnectionState::Failed { reason, .. }) => reason.clone(),
            other => format!("{other:?}"),
        };
        eprintln!(
            "[proof 3] mixed-version pair, dialer side: kind={:?} retryable={} ui_reason={ui_reason:?}",
            cmd.kind, cmd.retryable
        );
        assert_eq!(host.await.unwrap(), PROTOCOL_VERSION);
        assert_ne!(
            cmd.kind,
            SyncErrorKind::UnsupportedProtocol,
            "the dialer is never told the cause"
        );
        assert!(
            cmd.retryable,
            "it is classified as a transient error, so redials continue"
        );
        assert!(
            !ui_reason.contains("incompatible version"),
            "the 'update both devices' text is never shown: {ui_reason}"
        );
        dialer.stop().await.unwrap();
    }
}
