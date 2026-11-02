//! Source gates on the Android app's foreground service (the app has no JVM test setup; these run
//! in `cargo test --workspace`, which is in the release gate).

const MANIFEST: &str = include_str!("../../clipsync-android/app/src/main/AndroidManifest.xml");
const SERVICE: &str = include_str!("../../clipsync-android/app/src/main/java/com/clipsync/android/SyncService.kt");

/// The `<service …SyncService…>` element, up to its end.
fn sync_service_decl() -> &'static str {
    let start = MANIFEST.find("android:name=\".SyncService\"").expect("SyncService declaration moved");
    let start = MANIFEST[..start].rfind("<service").expect("<service before SyncService");
    let rest = &MANIFEST[start..];
    let open_end = rest.find('>').expect("end of the <service> tag");
    if rest[..open_end].ends_with('/') {
        return &rest[..open_end]; // self-closing: the element is the tag itself
    }
    &rest[..rest.find("</service>").expect("</service> for SyncService")]
}

/// ★ SyncService runs for days. A type with a time limit (dataSync, mediaProcessing: 6 h per 24 h on
/// Android 15+; shortService: ~3 min) makes Android crash the app when the limit runs out, and
/// every restart crash again. Measured on the Pixel 10a: 3 crashes in a row about once a day.
#[test]
fn sync_service_uses_a_type_without_a_time_limit() {
    let decl = sync_service_decl();
    let ty = decl
        .split("android:foregroundServiceType=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("SyncService must declare a foregroundServiceType");
    for limited in ["dataSync", "mediaProcessing", "shortService"] {
        assert!(!ty.contains(limited), "SyncService type {ty:?} includes time-limited {limited}");
    }
    assert_eq!(ty, "specialUse");
    assert!(decl.contains("android.app.PROPERTY_SPECIAL_USE_FGS_SUBTYPE"), "specialUse needs its subtype property");
    assert!(MANIFEST.contains("android.permission.FOREGROUND_SERVICE_SPECIAL_USE"), "specialUse permission missing");
}

/// Every startForeground call (any form) is the one inside goForeground, which catches the
/// refusal, stops the service and tells the user. Whether a refusal then crashes is a platform
/// question this cannot answer; it was checked on a device (see CLAUDE.md).
#[test]
fn start_foreground_is_wrapped() {
    // code lines only: the docs mention `startForeground()` too
    let mut calls = Vec::new();
    let mut off = 0;
    for line in SERVICE.split_inclusive('\n') {
        let t = line.trim_start();
        if !(t.starts_with("//") || t.starts_with('*') || t.starts_with("/*")) {
            calls.extend(line.match_indices("startForeground(").map(|(i, _)| off + i));
        }
        off += line.len();
    }
    let g = SERVICE.find("private fun goForeground(").expect("goForeground missing");
    let g_end = g + SERVICE[g..].find("\n    }\n").expect("goForeground end");
    assert_eq!(calls.len(), 1, "exactly one startForeground call: {calls:?}");
    assert!(calls[0] > g && calls[0] < g_end, "the call must be inside goForeground");
    let f = &SERVICE[g..g_end];
    assert!(f.contains("catch (e: IllegalStateException)"), "catch the refusal (ForegroundServiceStartNotAllowedException)");
    assert!(!f.contains("catch (e: Exception)"), "do not swallow configuration errors (SecurityException)");
    assert!(f.contains("stopSelf()") && f.contains("fg_refused"), "stop and record the refusal");
}

/// A refused start must not be retried by the trailing fallback or restarted by START_STICKY.
#[test]
fn refused_start_is_not_sticky() {
    let f = &SERVICE[SERVICE.find("override fun onStartCommand(").expect("onStartCommand moved")..];
    let f = &f[..f.find("\n    }\n").unwrap()];
    assert_eq!(f.matches("startEngine(").count(), 1, "one engine start per command");
    let line = f.lines().find(|l| l.contains("Start.Refused")).expect("refusal branch missing");
    assert!(line.contains("return START_NOT_STICKY"), "a refusal returns START_NOT_STICKY: {line}");
}

/// The foreground decision travels with the intent: launch() and startEngine() must not read the
/// setting twice (a toggle in between breaks the startForegroundService promise).
#[test]
fn foreground_decision_is_sampled_once() {
    let launch = &SERVICE[SERVICE.find("private fun launch(").expect("launch moved")..];
    let launch = &launch[..launch.find("\n        }\n").unwrap()];
    assert!(launch.contains("putExtra(EXTRA_FG"), "launch() must pass its decision");
    let eng = &SERVICE[SERVICE.find("private fun startEngine(").expect("startEngine moved")..];
    let eng = &eng[..eng.find("\n    }\n").unwrap()];
    assert!(!eng.contains("backgroundRun("), "startEngine must use the passed decision");
}
