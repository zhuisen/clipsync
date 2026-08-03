package com.clipsync.android

import android.content.Context
import android.database.ContentObserver
import android.net.Uri
import android.os.Handler
import android.provider.MediaStore
import android.util.Log

/**
 * Sends screenshots to the other devices as they are taken.
 *
 * This is NOT blocked by the rule that stops the rest of "auto send": Android 10's restriction is
 * on reading the *clipboard* from the background, and a screenshot is a *file*. MediaStore will
 * tell any app holding the images permission that a new one appeared, no window focus required.
 *
 * Callback-driven, never polled: the observer costs nothing until the system writes an image.
 *
 * Off by default. Forwarding every screenshot to every other device is a decision about the user's
 * privacy, so it is theirs to make — and it is the one feature here that needs a permission the app
 * otherwise never asks for.
 */
object ScreenshotWatcher {
    private const val TAG = "clipsync"

    /**
     * MediaStore announces a new row while the file is still being written, so the read is
     * deferred rather than done in the callback. Also collapses the several notifications one
     * screenshot produces into a single send.
     */
    private const val SETTLE_MS = 800L

    private var observer: ContentObserver? = null

    /**
     * Highest MediaStore id seen. Seeded from the CURRENT newest screenshot at start, so switching
     * the feature on sends the next screenshot rather than dumping the user's whole history.
     */
    private var lastId = -1L

    fun isWatching(): Boolean = observer != null

    fun start(ctx: Context, handler: Handler) {
        if (observer != null) return
        if (!Permissions.canReadImages(ctx)) {
            Log.i(TAG, "screenshot sync: no images permission, not watching")
            return
        }
        lastId = newestScreenshot(ctx)?.first ?: -1L
        val obs = object : ContentObserver(handler) {
            override fun onChange(selfChange: Boolean, uri: Uri?) {
                handler.removeCallbacks(check)
                handler.postDelayed(check, SETTLE_MS)
            }

            private val check = Runnable { drain(ctx) }
        }
        ctx.contentResolver.registerContentObserver(
            MediaStore.Images.Media.EXTERNAL_CONTENT_URI, true, obs
        )
        observer = obs
        Log.i(TAG, "screenshot sync: watching (from id $lastId)")
    }

    fun stop(ctx: Context) {
        observer?.let { ctx.contentResolver.unregisterContentObserver(it) }
        observer = null
    }

    /** Send the newest screenshot if we have not already sent it. */
    private fun drain(ctx: Context) {
        val (id, uri) = newestScreenshot(ctx) ?: return
        if (id <= lastId) return
        lastId = id

        // Decode-and-push, exactly as a shared image: this makes the screenshot the current clip
        // on every device, including this phone — which also stops the app's next clipboard read
        // from broadcasting stale text over it.
        val path = ClipboardIo.cacheSharedImage(ctx, uri)
        if (path == null) {
            Log.w(TAG, "screenshot $id could not be read")
            return
        }
        val ok = ClipboardIo.shareImage(ctx, path)
        Log.i(TAG, "screenshot $id synced = $ok")
    }

    /** Newest non-pending image under a Screenshots folder, as (id, uri). */
    private fun newestScreenshot(ctx: Context): Pair<Long, Uri>? = try {
        val proj = arrayOf(MediaStore.Images.Media._ID)
        // RELATIVE_PATH is how the platform itself files screenshots (Pictures/Screenshots or
        // DCIM/Screenshots depending on the OEM), so match on that rather than the display name,
        // which is localised on some devices.
        val sel = "${MediaStore.Images.Media.RELATIVE_PATH} LIKE ?" +
            " AND ${MediaStore.Images.Media.IS_PENDING} = 0" +
            " AND ${MediaStore.Images.Media.SIZE} > 0"
        ctx.contentResolver.query(
            MediaStore.Images.Media.EXTERNAL_CONTENT_URI, proj, sel,
            arrayOf("%Screenshots%"), "${MediaStore.Images.Media._ID} DESC"
        )?.use { c ->
            if (!c.moveToFirst()) return null
            val id = c.getLong(0)
            id to Uri.withAppendedPath(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, id.toString())
        }
    } catch (e: Exception) {
        Log.w(TAG, "screenshot query failed: ${e.message}")
        null
    }
}
