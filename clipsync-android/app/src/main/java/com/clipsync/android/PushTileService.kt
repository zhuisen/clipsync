package com.clipsync.android

import android.app.PendingIntent
import android.content.Intent
import android.os.Build
import android.service.quicksettings.TileService
import androidx.annotation.RequiresApi

/**
 * Quick-settings tile: the fastest "send what I just copied" gesture on Android.
 *
 * ★ The tile does NOT read the clipboard itself. A TileService is a Service — it never holds
 * window focus — and Android 10+ allows a clipboard read only from the default IME or the app that
 * currently has focus. Reading here returned null every single time; measured on a Pixel 10a:
 * `tile push: readOk=false`. That made the tile look like it worked while shipping nothing, which
 * is the same defect that hit the widget's push tile and the notification action.
 *
 * So the tile launches [PushActivity], which exists purely to own a focused window for the instant
 * a read takes. Everything that wants the clipboard from outside the app goes through it.
 */
@RequiresApi(Build.VERSION_CODES.N)
class PushTileService : TileService() {

    override fun onClick() {
        super.onClick()
        android.util.Log.i("clipsync", "tile clicked (locked=$isLocked)")
        val pi = PendingIntent.getActivity(
            this, 0,
            Intent(this, PushActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        // A tile cannot start an activity over the lock screen; unlockAndRun defers until it can.
        if (isLocked) unlockAndRun { collapseTo(pi) } else collapseTo(pi)
    }

    /**
     * Android 14 removed the Intent overload of startActivityAndCollapse — it throws
     * UnsupportedOperationException rather than being merely deprecated, so this is a hard split,
     * not a style preference.
     */
    private fun collapseTo(pi: PendingIntent) {
        try {
            if (Build.VERSION.SDK_INT >= 34) {
                startActivityAndCollapse(pi)
            } else {
                @Suppress("DEPRECATION")
                startActivityAndCollapse(
                    Intent(this, PushActivity::class.java)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
                )
            }
        } catch (e: Exception) {
            // Collapsing needs a shade to collapse. Falling back keeps the tile working when it is
            // triggered some other way (adb, an assistant action) instead of failing in silence —
            // silence is how the previous version of this tile hid a total failure for weeks.
            android.util.Log.w("clipsync", "collapse failed (${e.javaClass.simpleName}), starting directly")
            try {
                pi.send()
            } catch (e2: Exception) {
                android.util.Log.e("clipsync", "tile could not start PushActivity: ${e2.message}")
            }
        }
    }
}
