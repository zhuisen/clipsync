package com.clipsync.android

import android.os.Build
import android.service.quicksettings.TileService
import androidx.annotation.RequiresApi

/**
 * Quick-settings tile: the fastest "send what I just copied" gesture on Android.
 *
 * This exists because of the platform rule, not for convenience: a background app cannot read the
 * clipboard, so something has to give the app a legitimate moment of focus. A tile click is one,
 * and unlike opening the app it does not interrupt what the user was doing.
 */
@RequiresApi(Build.VERSION_CODES.N)
class PushTileService : TileService() {
    override fun onClick() {
        super.onClick()
        // Read on the click itself — TileService is briefly foreground here.
        val ok = ClipboardIo.readAndPush(this)
        android.util.Log.i("clipsync", "tile push: readOk=$ok")
        // Make sure the engine is alive to actually ship it.
        SyncService.start(this)
    }
}
