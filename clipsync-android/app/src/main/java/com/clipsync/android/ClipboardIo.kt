package com.clipsync.android

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.PersistableBundle
import android.util.Log

/**
 * Every touch of the Android clipboard lives here, so the platform's rules are stated in one place
 * instead of being rediscovered at each call site.
 *
 * Two rules drive the whole design:
 *  1. **Reads only work with focus.** Since API 29 `getPrimaryClip()` returns null for a
 *     background app. We never pretend otherwise: a failed read is reported as `readOk = false`
 *     so the engine retries, rather than as empty content which would look like the user cleared
 *     the clipboard and would propagate that to every other device.
 *  2. **Our own writes must be recognisable.** Each write carries an app-private marker in the
 *     clip's extras; when we later observe that same clip we hand the marker back to the engine,
 *     which recognises the echo instead of broadcasting it round the loop again.
 */
object ClipboardIo {
    private const val TAG = "clipsync"
    private const val EXTRA_MARKER = "com.clipsync.marker"

    private fun cm(ctx: Context) =
        ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager

    /**
     * Read the clipboard and hand the result to the engine. Call only from a moment where we
     * plausibly have focus (activity resumed, tile click, notification action).
     *
     * @return true if the read succeeded (whatever the content), false if Android denied it.
     */
    fun readAndPush(ctx: Context): Boolean {
        val clip = try {
            cm(ctx).primaryClip
        } catch (e: SecurityException) {
            // Explicit denial — treat exactly like "no focus": tell the engine we could not read.
            Log.i(TAG, "clipboard read denied: ${e.message}")
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        if (clip == null) {
            // The background case. Not an empty clipboard — an unreadable one.
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        // A password manager (or any app that flags its clip) must never leave this device.
        if (Build.VERSION.SDK_INT >= 33 &&
            clip.description?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE) == true
        ) {
            Log.i(TAG, "clip flagged sensitive — not synced")
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        val text = clip.getItemAt(0)?.coerceToText(ctx)?.toString()
        val marker = clip.description?.extras?.getString(EXTRA_MARKER)
        NativeBridge.nativePushClipboard(text, marker, true)
        return true
    }

    /**
     * Put text the user shared onto the real clipboard, then report it.
     *
     * Shared text must become the actual clipboard content, not just a value handed to the
     * engine: the app re-reads the OS clipboard while it is open, so anything that exists only
     * inside the engine gets overwritten by the next read a second later — the share would
     * appear to send and then silently lose to the clipboard's real contents.
     */
    fun shareText(ctx: Context, text: String): Boolean = try {
        cm(ctx).setPrimaryClip(ClipData.newPlainText("clipsync", text))
        NativeBridge.nativePushClipboard(text, null, true)
        true
    } catch (e: Exception) {
        Log.w(TAG, "share write failed: ${e.message}")
        // Still tell the engine: shipping it matters more than owning the local clipboard.
        NativeBridge.nativePushClipboard(text, null, true)
        false
    }

    /**
     * Drain one queued write from the engine onto the real clipboard.
     *
     * Whether this is allowed from a background service is exactly one of the things this app
     * measures on-device; [onResult] reports it so the caller can log the answer instead of
     * assuming one. On failure nothing is confirmed to the engine, so it does not record the
     * content as current and a later retry still applies it.
     *
     * @return true if something was written.
     */
    fun drainPendingWrite(ctx: Context, onResult: (ok: Boolean, detail: String) -> Unit = { _, _ -> }): Boolean {
        val json = NativeBridge.nativeTakePendingWrite() ?: return false
        val obj = try {
            org.json.JSONObject(json)
        } catch (e: Exception) {
            Log.w(TAG, "bad pending write: $json")
            return false
        }
        val text = obj.optString("text")
        val marker = obj.optString("marker")
        val sensitive = obj.optBoolean("sensitive")

        return try {
            val clip = ClipData.newPlainText("clipsync", text)
            val extras = PersistableBundle().apply {
                putString(EXTRA_MARKER, marker)
                // The pair code carries the E2EE group_key: flag it so neither clipboard history
                // nor another clipboard manager keeps a copy.
                if (sensitive && Build.VERSION.SDK_INT >= 33) {
                    putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                }
            }
            clip.description.extras = extras
            cm(ctx).setPrimaryClip(clip)
            NativeBridge.nativeConfirmWrite(text, marker)
            onResult(true, "wrote ${text.length} chars")
            true
        } catch (e: Exception) {
            // Do NOT confirm: the engine must not believe this content is on the clipboard.
            Log.w(TAG, "clipboard write failed: ${e.message}")
            onResult(false, e.message ?: e.javaClass.simpleName)
            false
        }
    }
}
