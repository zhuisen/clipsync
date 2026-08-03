package com.clipsync.android

import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Log
import java.io.File

/**
 * Staging for files on their way into the stash.
 *
 * Separate from [ClipboardIo] because the two want opposite things from a URI: the clipboard path
 * DECODES images (it needs pixels to fingerprint), while a file must be copied BYTE FOR BYTE — a
 * PDF put through a bitmap decoder is simply gone.
 *
 * Everything is copied out of the content provider up front, for the same reason the share sheet
 * path does it: the read grant on a picked or shared URI is scoped to the activity that received
 * it, so a service reading it later gets "no access".
 */
object StashIo {
    private const val TAG = "clipsync"

    /** Refuse before staging what the engine would refuse after. Mirrors MAX_STASH_BYTES. */
    const val MAX_BYTES = 100L * 1024 * 1024

    data class Staged(val path: String, val name: String, val mime: String, val size: Long)

    private fun dir(ctx: Context) = File(ctx.cacheDir, "outgoing").apply { mkdirs() }

    /**
     * Copy a content URI into app cache and describe it.
     *
     * @return null if it cannot be read or is over the size limit — the caller reports why.
     */
    fun stage(ctx: Context, uri: Uri): Staged? {
        val (name, size) = describe(ctx, uri)
        if (size > MAX_BYTES) {
            Log.w(TAG, "stash add refused: $name is $size bytes")
            return null
        }
        val mime = ctx.contentResolver.getType(uri) ?: "application/octet-stream"
        val out = File(dir(ctx), name.replace('/', '_'))
        return try {
            ctx.contentResolver.openInputStream(uri).use { input ->
                if (input == null) return null
                out.outputStream().use { input.copyTo(it) }
            }
            Staged(out.absolutePath, name, mime, out.length())
        } catch (e: Exception) {
            Log.w(TAG, "staging $name failed: ${e.message}")
            null
        }
    }

    /** Display name and size, falling back to the URI's last path segment. */
    private fun describe(ctx: Context, uri: Uri): Pair<String, Long> {
        var name: String? = null
        var size = -1L
        try {
            ctx.contentResolver.query(uri, null, null, null, null)?.use { c: Cursor ->
                if (c.moveToFirst()) {
                    c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                        .takeIf { it >= 0 }?.let { name = c.getString(it) }
                    c.getColumnIndex(OpenableColumns.SIZE)
                        .takeIf { it >= 0 && !c.isNull(it) }?.let { size = c.getLong(it) }
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "cannot describe $uri: ${e.message}")
        }
        return (name ?: uri.lastPathSegment ?: "file") to size
    }
}
