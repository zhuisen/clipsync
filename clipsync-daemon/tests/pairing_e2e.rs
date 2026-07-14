//! End-to-end pairing test against a REAL running relay (host ↔ /pair mailbox ↔ guest).
//! Skipped unless CLIPSYNC_TEST_PAIR_URL points at a relay's /pair endpoint — run via
//! `scripts/test-pairing.sh`, which builds + starts a throwaway relay and sets the env.

use clipsync_daemon::pairing::PairBundle;
use clipsync_daemon::pairing_ws;

/// Connectivity probe: guest_link against a dummy code. A reachable /pair returns the relay's
/// "invalid code" error; a connection failure returns a transport error — telling them apart.
#[tokio::test]
async fn pairing_probe_reachability() {
    let url = match std::env::var("CLIPSYNC_TEST_PAIR_URL") {
        Ok(u) => u,
        Err(_) => return,
    };
    let r = pairing_ws::guest_link(&url, "ZZZZZ-ZZZZZZ").await;
    eprintln!("PROBE guest_link(dummy) => {r:?}");
}

#[tokio::test]
async fn pairing_e2e_host_transfers_config_to_guest() {
    let url = match std::env::var("CLIPSYNC_TEST_PAIR_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("skip pairing_e2e: set CLIPSYNC_TEST_PAIR_URL=ws://127.0.0.1:PORT/pair");
            return;
        }
    };

    let bundle = PairBundle {
        relay: "ws://relay.example/ws".into(),
        account: "team".into(),
        token: "the-real-token-xyz".into(),
        group_key: "cd".repeat(32),
        epoch: 3,
    };

    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let url_host = url.clone();
    let bundle_host = bundle.clone();
    let host = tokio::spawn(async move {
        let on_code = move |code: String| {
            let _ = tx.send(code);
        };
        pairing_ws::host_link(&url_host, bundle_host, on_code).await
    });

    // host emits the short code; feed it to the guest.
    let code = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .expect("host produced a code in time")
        .expect("code channel");
    assert!(code.contains('-'), "code should be nameplate-secret, got {code}");

    let got = pairing_ws::guest_link(&url, &code)
        .await
        .expect("guest links and decrypts the config");
    assert_eq!(got, bundle, "guest receives exactly the host's config bundle");

    host.await.expect("host task").expect("host_link ok");
}
