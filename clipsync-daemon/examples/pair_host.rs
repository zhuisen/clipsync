//! Host side of SPAKE2 pairing, on the command line.
//!
//! The desktop app owns this flow behind a button, which makes the guest side (Android, a new
//! desktop) impossible to test without a human clicking. This example runs the same
//! `pairing_ws::host_link` and prints the short code, so pairing can be exercised end to end
//! from a script.
//!
//! Usage: cargo run -p clipsync-daemon --example pair_host -- <relay> <account> <token> <group_key>
//! Prints `CODE <short-code>` on stdout, then blocks until a guest completes the handshake.

use clipsync_daemon::pairing::PairBundle;
use clipsync_daemon::pairing_ws;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 4 {
        eprintln!("usage: pair_host <relay> <account> <token> <group_key-64hex>");
        std::process::exit(2);
    }
    let bundle = PairBundle {
        relay: a[0].clone(),
        account: a[1].clone(),
        token: a[2].clone(),
        group_key: a[3].clone(),
        epoch: 1,
    };
    let pair_url = std::env::var("CLIPSYNC_PAIR_URL")
        // Keep in step with PAIR_URL / DEFAULT_PAIR_URL in the shipped clients — a host on a
        // different rendezvous than the guest simply never meets it.
        .unwrap_or_else(|_| "wss://clip.doushutangmu.com/pair".to_string());

    match pairing_ws::host_link(&pair_url, bundle, |code| {
        // Flush immediately: the caller reads this line to drive the guest, and the code only
        // lives two minutes.
        println!("CODE {code}");
        use std::io::Write;
        let _ = std::io::stdout().flush();
    })
    .await
    {
        Ok(()) => println!("PAIRED"),
        Err(e) => {
            eprintln!("FAILED {e}");
            std::process::exit(1);
        }
    }
}
