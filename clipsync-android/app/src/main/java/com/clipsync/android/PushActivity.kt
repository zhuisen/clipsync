package com.clipsync.android

import android.app.Activity
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.widget.Toast

/**
 * Reads this phone's clipboard while holding focus, then gets out of the way.
 *
 * Necessary, not decorative: since Android 10 `getPrimaryClip()` returns null to anything without
 * window focus, and a widget tap grants none. Measured on a Pixel 10a — routing the widget's
 * 推送剪贴板 tile straight to the service logged `readOk=false` every time, so the button looked
 * like it worked and shipped nothing. A translucent activity is the smallest thing that genuinely
 * holds focus for the moment a read takes.
 *
 * The read happens in [onWindowFocusChanged] rather than `onResume`, because resume does not mean
 * the window has focus yet — that is the whole point of this class.
 *
 * It also carries widget COPY taps, for a different reason with the same shape. With 后台运行 off
 * nothing of ours is running, and a widget tap may NOT start a plain background service — measured:
 * `service start refused: app is in background`. The documented widget exemption covers
 * startForegroundService, which is not what an app with background sync switched off should be
 * doing. Bouncing through an activity sidesteps the question: a service started by a foreground
 * activity is always allowed. No focus needed for this branch, so it finishes immediately.
 */
class PushActivity : Activity() {

    private var handled = false

    companion object {
        const val EXTRA_FP = "fp"
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // No content view: this activity exists only to be foreground for a moment.
        val fp = intent?.getStringExtra(EXTRA_FP)
        if (!fp.isNullOrBlank()) {
            handled = true
            SyncService.copyByFingerprint(this, fp)
            finish()
            overridePendingTransition(0, 0)
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || handled) return
        handled = true
        push()
        finish()
        // No transition animation, so this never reads as a window that flashed open.
        overridePendingTransition(0, 0)
    }

    private fun push() {
        val clip = try {
            (getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager).primaryClip
        } catch (e: SecurityException) {
            Log.i("clipsync", "push: clipboard read denied: ${e.message}")
            null
        }
        if (clip == null || clip.itemCount == 0) {
            toast("读不到剪贴板")
            return
        }
        if (Build.VERSION.SDK_INT >= 33 &&
            clip.description?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE) == true
        ) {
            toast("这条内容被标记为敏感，未发送")
            return
        }

        // Handed to the service rather than pushed straight into the engine: with 后台运行 off there
        // may be no engine yet, and a direct push into a mailbox nobody owns is silently discarded.
        // The service starts one first. (This is also why the widget tap matters — it is what makes
        // starting a service from here legal at all.)
        val item = clip.getItemAt(0)
        val uri = item?.uri
        if (uri != null && clip.description?.getMimeType(0)?.startsWith("image/") == true) {
            val path = ClipboardIo.cacheSharedImage(this, uri)
            if (path == null) {
                toast("这张图片读不出来")
                return
            }
            SyncService.pushImage(this, path)
            toast("已推送图片")
            return
        }
        val text = item?.coerceToText(this)?.toString()
        if (text.isNullOrEmpty()) {
            toast("剪贴板是空的")
            return
        }
        SyncService.pushText(this, text)
        toast("已推送本机剪贴板")
    }

    private fun toast(s: String) = Toast.makeText(this, s, Toast.LENGTH_SHORT).show()
}
