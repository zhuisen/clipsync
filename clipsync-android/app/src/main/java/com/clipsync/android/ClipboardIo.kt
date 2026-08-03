package com.clipsync.android

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.os.PersistableBundle
import android.util.Log
import androidx.core.content.FileProvider
import java.io.File
import java.io.FileOutputStream

/**
 * Every touch of the Android clipboard lives here, so the platform's rules are stated once rather
 * than rediscovered at each call site.
 *
 * Three rules shape all of it:
 *  1. **Reads need window focus.** Since API 29 `getPrimaryClip()` returns null for a background
 *     app. A failed read is reported as `readOk = false`, never as empty content — empty would
 *     look like the user cleared the clipboard and would propagate that to every other device.
 *  2. **Our own writes must be recognisable.** Each write carries an app-private marker in the
 *     clip's extras; when that clip is later observed the marker goes back to the engine, which
 *     recognises the echo instead of broadcasting it round the loop.
 *  3. **Images travel as URIs, never bytes.** Android will not accept image bytes in a clip, so
 *     incoming images are spilled to a file and published through a FileProvider, and outgoing
 *     ones are read back through the content resolver.
 */
object ClipboardIo {
    private const val TAG = "clipsync"
    private const val EXTRA_MARKER = "com.clipsync.marker"
    private const val AUTHORITY = "com.clipsync.android.fileprovider"

    private fun cm(ctx: Context) =
        ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager

    private fun cacheDir(ctx: Context) = File(ctx.cacheDir, "clipcache").apply { mkdirs() }

    /**
     * Read the clipboard and hand the result to the engine. Only call from a moment where we
     * plausibly hold focus (window focused, tile click, notification action).
     *
     * @return true if the read succeeded, whatever the content; false if Android denied it.
     */
    fun readAndPush(ctx: Context): Boolean {
        val clip = try {
            cm(ctx).primaryClip
        } catch (e: SecurityException) {
            // Explicit denial — same as no focus: tell the engine we could not read.
            Log.i(TAG, "clipboard read denied: ${e.message}")
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        if (clip == null) {
            // The background case. Not an empty clipboard — an unreadable one.
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        // A password manager (or any app flagging its clip) must never leave this device.
        if (Build.VERSION.SDK_INT >= 33 &&
            clip.description?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE) == true
        ) {
            Log.i(TAG, "clip flagged sensitive — not synced")
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        val marker = clip.description?.extras?.getString(EXTRA_MARKER)
        val item = clip.getItemAt(0)
        val mime = clip.description?.getMimeType(0) ?: ""
        val uri = item?.uri

        if (uri != null && mime.startsWith("image/")) {
            val png = cacheImageFromUri(ctx, uri)
            if (png != null) {
                // A path, not a byte array: a screenshot is several MB and this runs on every read.
                NativeBridge.nativePushClipboardImage(png.absolutePath, marker)
                return true
            }
            // Undecodable: report "could not read" rather than an empty clipboard, which other
            // devices would apply as a deletion.
            NativeBridge.nativePushClipboard(null, null, false)
            return false
        }

        NativeBridge.nativePushClipboard(item?.coerceToText(ctx)?.toString(), marker, true)
        return true
    }

    /**
     * Copy a shared image into app storage **while the sharing activity is still alive**.
     *
     * The read grant that comes with a share intent is scoped to that activity: once it finishes,
     * the URI stops being readable. Handing the URI to a service that reads it a moment later
     * therefore fails with "no access" — so the bytes are taken here, up front, and everything
     * downstream deals in a plain path.
     */
    fun cacheSharedImage(ctx: Context, uri: Uri): String? =
        cacheImageFromUri(ctx, uri, "shared.png")?.absolutePath

    /** Decode a clipboard image URI into a PNG in app cache. Null if it cannot be read. */
    private fun cacheImageFromUri(ctx: Context, uri: Uri, name: String = "outgoing.png"): File? = try {
        val out = File(cacheDir(ctx), name)
        ctx.contentResolver.openInputStream(uri).use { input ->
            val bmp = BitmapFactory.decodeStream(input)
            if (bmp == null) {
                null
            } else {
                // PNG because that is the wire format. The engine fingerprints DECODED pixels,
                // so re-encoding here cannot break the loop guard.
                FileOutputStream(out).use { bmp.compress(Bitmap.CompressFormat.PNG, 100, it) }
                out
            }
        }
    } catch (e: Exception) {
        Log.w(TAG, "reading clipboard image failed: ${e.message}")
        null
    }

    /**
     * Put text the user shared onto the real clipboard, then report it.
     *
     * Shared text must become the actual clipboard content, not just a value handed to the
     * engine: the app re-reads the OS clipboard while open, so anything living only inside the
     * engine is overwritten by the next read a second later and the share silently loses.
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
     * Ship an image the user picked in the share sheet, already decoded to a file by
     * [cacheSharedImage].
     *
     * Pushed to the engine FIRST and put on the local clipboard second: pushing marks it as this
     * device's current content, so when the app next reads the clipboard and sees the same image
     * the pixel fingerprint already matches and nothing is re-broadcast. Reversing the order would
     * race that read.
     */
    fun shareImage(ctx: Context, path: String): Boolean {
        val png = File(path)
        if (!png.exists()) {
            Log.w(TAG, "shared image vanished before it could be sent: $path")
            return false
        }
        NativeBridge.nativePushClipboardImage(png.absolutePath, null)
        try {
            // Owning the local clipboard too, for the same reason shareText does: the app re-reads
            // it on focus, and stale text there would immediately overwrite the image we just sent.
            val shared = FileProvider.getUriForFile(ctx, AUTHORITY, png)
            cm(ctx).setPrimaryClip(ClipData.newUri(ctx.contentResolver, "clipsync", shared))
            ctx.grantUriPermission("android", shared, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        } catch (e: Exception) {
            // Non-fatal: it is already on its way to the other devices.
            Log.w(TAG, "local clipboard not updated for shared image: ${e.message}")
        }
        return true
    }

    /**
     * Drain one queued write from the engine onto the real clipboard.
     *
     * Whether a background app may write at all is measured on-device rather than assumed, so
     * [onResult] reports the outcome. On failure nothing is confirmed to the engine, which
     * therefore does not record the content as current and will re-apply it later.
     *
     * @return true if something was written.
     */
    fun drainPendingWrite(
        ctx: Context,
        onResult: (ok: Boolean, detail: String) -> Unit = { _, _ -> }
    ): Boolean {
        val json = NativeBridge.nativeTakePendingWrite() ?: return false
        val obj = try {
            org.json.JSONObject(json)
        } catch (e: Exception) {
            Log.w(TAG, "bad pending write: $json")
            return false
        }
        val marker = obj.optString("marker")
        if (obj.optString("kind", "text") == "image") {
            return writeImageClip(ctx, obj.optString("path"), marker, onResult)
        }

        val text = obj.optString("text")
        val sensitive = obj.optBoolean("sensitive")
        return try {
            val clip = ClipData.newPlainText("clipsync", text)
            clip.description.extras = PersistableBundle().apply {
                putString(EXTRA_MARKER, marker)
                // The pair code carries the E2EE group_key: flag it so neither clipboard history
                // nor another clipboard manager keeps a copy.
                if (sensitive && Build.VERSION.SDK_INT >= 33) {
                    putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                }
            }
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

    /**
     * Put an image on the clipboard. Android takes a content:// URI, never bytes, so the engine's
     * spilled PNG is published through the FileProvider and the clip carries a read grant.
     */
    private fun writeImageClip(
        ctx: Context,
        path: String,
        marker: String,
        onResult: (Boolean, String) -> Unit
    ): Boolean = try {
        val file = File(path)
        val uri = FileProvider.getUriForFile(ctx, AUTHORITY, file)
        val clip = ClipData.newUri(ctx.contentResolver, "clipsync", uri)
        clip.description.extras = PersistableBundle().apply { putString(EXTRA_MARKER, marker) }
        cm(ctx).setPrimaryClip(clip)
        // The grant must be explicit, or the pasting app receives a URI it cannot open — which
        // presents as a corrupt image rather than as a permissions problem.
        ctx.grantUriPermission("android", uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        // Confirm with empty text: the engine only needs to know the write landed and under which
        // marker, so the echo it observes next is recognised as ours.
        NativeBridge.nativeConfirmWrite("", marker)
        onResult(true, "image ${file.length()} bytes")
        true
    } catch (e: Exception) {
        Log.w(TAG, "clipboard image write failed: ${e.message}")
        onResult(false, e.message ?: e.javaClass.simpleName)
        false
    }
}
