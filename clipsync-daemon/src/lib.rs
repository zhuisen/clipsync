pub mod config;
pub mod control;
pub mod crypto;
pub mod filters;
pub mod history_db;
pub mod model;
pub mod pairing;
pub mod pairing_ws;
pub mod membership;
pub mod platform;
pub mod secrets;
pub mod sync;

/// Ensure the process-wide rustls CryptoProvider is `ring` before any wss connect. rustls 0.23
/// auto-installs the sole compiled-in provider (ring, since aws-lc-rs is off — see Cargo.toml),
/// so this is normally REDUNDANT. It stays as a cheap guard: if a future dependency ever enables
/// the aws_lc_rs feature via unification, the compiled-in provider becomes ambiguous, auto-install
/// yields None, and the first connect would panic "no process-level CryptoProvider" — this
/// explicit install prevents that. Idempotent (a second call returns Err, ignored), so every wss
/// entry point (sync AND pairing) can call it defensively without ordering constraints.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
