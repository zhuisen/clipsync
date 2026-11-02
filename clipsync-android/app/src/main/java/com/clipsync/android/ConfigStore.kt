package com.clipsync.android

import android.content.Context
import java.io.File

/**
 * The device's sync config, produced once from a pair code and then owned by this phone.
 *
 * Kept in app-private storage (not SharedPreferences) because it holds the E2EE `group_key` and
 * the relay token: private files are the narrowest place Android offers without adding a keystore
 * dependency, and the file never leaves the app sandbox. Parsing and validation live in Rust
 * (NativeBridge.nativeImportPairCode) so this class only stores bytes it was handed.
 */
object ConfigStore {
    private const val NAME = "config.json"

    private fun file(ctx: Context) = File(ctx.filesDir, NAME)

    fun load(ctx: Context): String? =
        file(ctx).takeIf { it.exists() }?.readText()?.takeIf { it.isNotBlank() }

    fun isConfigured(ctx: Context) = load(ctx) != null

    fun save(ctx: Context, json: String) {
        val f = file(ctx)
        f.writeText(json)
        // Owner-only: the group_key must not be readable by anything else that shares the uid.
        f.setReadable(false, false)
        f.setReadable(true, true)
        f.setWritable(false, false)
        f.setWritable(true, true)
    }

    fun clear(ctx: Context) {
        file(ctx).delete()
        File(ctx.filesDir, HIDDEN).delete()
    }

    /**
     * Keep the engine alive when the app is closed. Off = no foreground service, no persistent
     * connection, no battery cost while you are not using it — sync happens only while the app
     * is open. On by default because "the clip is already there when I reach for it" is the
     * product; off is the honest answer for anyone who cares more about battery.
     */
    fun backgroundRun(ctx: Context): Boolean = flag(ctx, "bg_run", true)

    /**
     * Write incoming clips to the system clipboard automatically. Off = they only land in the
     * history list and the clipboard is untouched until you tap one.
     */
    fun autoApply(ctx: Context): Boolean = flag(ctx, "auto_apply", true)

    /**
     * Send screenshots as they are taken. Default OFF: forwarding every screenshot to every other
     * device is the user's call, and it is the only feature needing the images permission.
     */
    fun syncScreenshots(ctx: Context): Boolean = flag(ctx, "sync_screenshots", false)

    /** Android refused to keep background sync in the foreground; cleared when the app opens. */
    fun fgRefused(ctx: Context): Boolean = flag(ctx, "fg_refused", false)

    private fun flag(ctx: Context, key: String, def: Boolean): Boolean = try {
        load(ctx)?.let { org.json.JSONObject(it).optBoolean(key, def) } ?: def
    } catch (e: Exception) {
        def
    }

    /**
     * Persist a settings toggle into config.json as well as applying it to the running engine.
     *
     * Without this the 设置 switches only reach the live engine and are lost on restart — the
     * user flips 同步图片 on, restarts, and images silently stop arriving again with nothing to
     * indicate why.
     */
    fun setFlag(ctx: Context, key: String, value: Any) {
        val cur = load(ctx) ?: return
        val obj = try {
            org.json.JSONObject(cur)
        } catch (e: Exception) {
            return
        }
        obj.put(key, value)
        save(ctx, obj.toString())
    }

    // ---- locally hidden devices -------------------------------------------------------
    //
    // The relay's roster accumulates every device id that ever connected and only forgets on a
    // relay restart, so re-pairing a phone (which mints a fresh identity each time) leaves stale
    // duplicates behind. The desktop solves this by hiding them locally rather than by a
    // relay-level forget; same choice here, and same consequence: a hidden device that comes back
    // online reappears, because the roster — not this file — is the source of truth.
    private const val HIDDEN = "hidden_devices.txt"

    fun hiddenDevices(ctx: Context): Set<String> =
        File(ctx.filesDir, HIDDEN).takeIf { it.exists() }
            ?.readLines()?.map { it.trim() }?.filter { it.isNotEmpty() }?.toSet() ?: emptySet()

    fun hideDevice(ctx: Context, id: String) {
        val f = File(ctx.filesDir, HIDDEN)
        val set = hiddenDevices(ctx).toMutableSet()
        set.add(id)
        f.writeText(set.joinToString("\n"))
    }

    fun unhideAll(ctx: Context) {
        File(ctx.filesDir, HIDDEN).delete()
    }

    /**
     * Turn a `clipsync1:` pair code into a stored config. Returns null when the code is bad —
     * the reason is in logcat under the `clipsync` tag, since the failure modes (wrong prefix,
     * bad base64, malformed group_key) are all "retype it", not something the UI can fix.
     */
    fun importPairCode(ctx: Context, code: String, deviceLabel: String): Boolean {
        val cfg = NativeBridge.nativeImportPairCode(code, deviceLabel) ?: return false
        save(ctx, cfg)
        return true
    }

    /**
     * Pair with the desktop's short code via SPAKE2. **Blocking** — call off the main thread.
     *
     * Tries the short code first because that is what the desktop's pairing dialog actually
     * shows; the `clipsync1:` blob is its "advanced / offline" fallback, hidden behind a
     * disclosure and carrying the key in plaintext. Getting this order wrong is what made the
     * app reject a perfectly valid code.
     */
    fun pair(ctx: Context, code: String, deviceLabel: String): Boolean {
        val trimmed = code.trim()
        val cfg = if (trimmed.startsWith("clipsync1:")) {
            NativeBridge.nativeImportPairCode(trimmed, deviceLabel)
        } else {
            NativeBridge.nativePairJoin(trimmed, deviceLabel)
        } ?: return false
        save(ctx, cfg)
        return true
    }
}
