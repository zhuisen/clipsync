use clap::Parser;
use clipsync_daemon::platform::{mock::MockClipboard, Clipboard};
use clipsync_daemon::{config, control, model, sync};
use std::sync::Arc;

/// clipsync daemon — E2EE clipboard sync client.
/// Config resolution: CLI arg > config.json > default. Run with no args to use
/// ~/.config/clipsync/config.json (created as a template on first run).
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    #[arg(long)]
    config: Option<String>,
    #[arg(long)]
    account: Option<String>,
    #[arg(long)]
    device: Option<String>,
    #[arg(long)]
    relay: Option<String>,
    #[arg(long)]
    token: Option<String>,
    #[arg(long = "group-key")]
    group_key: Option<String>,
    #[arg(long)]
    clipboard: Option<String>,
    #[arg(long)]
    control: Option<String>,
    #[arg(long)]
    epoch: Option<u32>,
    /// pause all sync (maps to config-panel "同步剪贴板" off)
    #[arg(long, default_value_t = false)]
    paused: bool,
    /// disable image/file clip sync (maps to "同步图片与文件" off)
    #[arg(long = "no-image-sync", default_value_t = false)]
    no_image_sync: bool,
    /// history retention cap
    #[arg(long, default_value_t = 200)]
    retention: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()))
        .init();

    let args = Args::parse();
    let cfg_path = args
        .config
        .clone()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(config::default_path);
    let file = config::load(&cfg_path);
    config::restrict_perms(&cfg_path); // tighten an existing 0644 config (group_key+token) at startup

    let pick = |cli: Option<String>, f: Option<String>| cli.or(f);
    let account = pick(args.account, file.account);
    let relay = pick(args.relay, file.relay);
    let group_key_hex = pick(args.group_key, file.group_key);
    let token = pick(args.token, file.token).unwrap_or_else(|| "testtoken".to_string());
    let device = pick(args.device, file.device).unwrap_or_else(config::hostname);
    let clipboard = pick(args.clipboard, file.clipboard)
        .unwrap_or_else(|| config::default_backend().to_string());
    let control_addr = pick(args.control, file.control);
    let epoch = args.epoch.or(file.epoch).unwrap_or(1);

    let (account, relay, group_key_hex) = match (account, relay, group_key_hex) {
        (Some(a), Some(r), Some(g)) => (a, r, g),
        _ => {
            if !cfg_path.exists() {
                config::write_template(&cfg_path)?;
                eprintln!(
                    "clipsync: wrote a template config to {}\nEdit it (relay/account/token/group_key — same group_key + token on all your devices), then run again.",
                    cfg_path.display()
                );
            } else {
                eprintln!(
                    "clipsync: config {} is missing required fields (relay, account, group_key).",
                    cfg_path.display()
                );
            }
            std::process::exit(2);
        }
    };

    let gk_v = model::from_hex(&group_key_hex).map_err(|e| anyhow::anyhow!(e))?;
    let group_key: [u8; 32] = gk_v
        .try_into()
        .map_err(|_| anyhow::anyhow!("group_key must be 32 bytes (64 hex chars)"))?;

    let cfg = sync::EngineConfig {
        account,
        device_label: device,
        relay_url: relay,
        token,
        group_key,
        epoch,
        device_uuid: config::ensure_device_uuid(&cfg_path)
            .map_err(|e| anyhow::anyhow!("无法持久化设备身份（{e}）——以临时身份启动会导致下次启动身份再次变化，已中止"))?,
        // AFTER ensure_device_uuid: a hardware fork writes the old id on this very launch.
        prev_device_ids: config::load(&cfg_path).prev_device_uuids.unwrap_or_default(),
        watermark_path: cfg_path
            .parent()
            .map(|p| p.join("watermark.json"))
            .unwrap_or_else(|| std::path::PathBuf::from("watermark.json")),
        device_seed: None,
        key_sink: None,
    };
    // The CLI keeps its secrets in config.json (ConfigFileStore); a rotated key is written there.
    let mut cfg = cfg;
    let store = clipsync_daemon::secrets::ConfigFileStore { path: cfg_path.clone() };
    cfg.device_seed = clipsync_daemon::secrets::device_seed(&store, &model::to_hex(&cfg.device_uuid))
        .map_err(|e| tracing::warn!("no device key ({e}); membership disabled"))
        .ok();
    let sink_path = cfg_path.clone();
    cfg.key_sink = Some(Arc::new(move |gk: &[u8; 32], epoch: u32| {
        config::merge_save(&sink_path, &serde_json::json!({ "group_key": model::to_hex(gk), "epoch": epoch }))
            .map_err(|e| e.to_string())
    }));

    let stash: sync::Stash = Arc::new(std::sync::Mutex::new(Vec::new()));
    let devices: sync::Devices = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();

    // Built before the backend so the mock control plane can read roster freshness (DEVS).
    let flags: sync::Flags = std::sync::Arc::new(sync::EngineFlags::new(
        args.paused,
        !args.no_image_sync,
        args.retention,
        false,
    ));
    let clipboard: Arc<dyn Clipboard> = match clipboard.as_str() {
        "mock" => {
            let mock = Arc::new(MockClipboard::new());
            if let Some(addr) = control_addr {
                let c = mock.clone();
                let tx = cmd_tx.clone();
                let st = stash.clone();
                let dv = devices.clone();
                let fl = flags.clone();
                tokio::spawn(async move {
                    if let Err(e) = control::run(addr, c, Some(tx), Some(st), Some(dv), Some(fl)).await {
                        eprintln!("control server error: {e}");
                    }
                });
            }
            mock as Arc<dyn Clipboard>
        }
        "macos" => {
            #[cfg(target_os = "macos")]
            {
                Arc::new(clipsync_daemon::platform::macos::MacosClipboard::new()) as Arc<dyn Clipboard>
            }
            #[cfg(not(target_os = "macos"))]
            {
                anyhow::bail!("macos clipboard backend only available on macOS")
            }
        }
        "windows" => {
            #[cfg(target_os = "windows")]
            {
                Arc::new(clipsync_daemon::platform::windows::WindowsClipboard::new()) as Arc<dyn Clipboard>
            }
            #[cfg(not(target_os = "windows"))]
            {
                anyhow::bail!("windows clipboard backend only available on Windows")
            }
        }
        other => anyhow::bail!("unknown clipboard backend: {other}"),
    };

    sync::run(cfg, clipboard, None, Some(stash), Some(cmd_rx), Some(flags), Some(devices)).await
}
