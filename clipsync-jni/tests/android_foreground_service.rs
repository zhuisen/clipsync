//! Source gates on the Android app's foreground service (the app has no JVM test setup; these run
//! in `cargo test --workspace`, which is in the release gate).

const MANIFEST: &str = include_str!("../../clipsync-android/app/src/main/AndroidManifest.xml");
const SERVICE: &str = include_str!("../../clipsync-android/app/src/main/java/com/clipsync/android/SyncService.kt");

/// The `<service …SyncService…>` element, up to its end.
fn sync_service_decl() -> &'static str {
    let start = MANIFEST.find("android:name=\".SyncService\"").expect("SyncService declaration moved");
    let start = MANIFEST[..start].rfind("<service").expect("<service before SyncService");
    let rest = &MANIFEST[start..];
    let end = rest.find("</service>").or_else(|| rest.find("/>")).expect("end of SyncService declaration");
    &rest[..end]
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

/// Every startForeground goes through goForeground, which turns a refusal into a stop, not a crash.
#[test]
fn start_foreground_refusal_does_not_crash() {
    let calls = SERVICE.matches("startForeground(NOTE_ID").count();
    assert_eq!(calls, 1, "startForeground must be called only inside goForeground");
    let f = &SERVICE[SERVICE.find("private fun goForeground(").expect("goForeground missing")..];
    let f = &f[..f.find("private fun stopEngine").expect("goForeground end")];
    assert!(f.contains("startForeground(NOTE_ID") && f.contains("catch (e: Exception)") && f.contains("stopSelf()"));
}
