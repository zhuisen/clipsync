package com.clipsync.android

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.widget.Toast

/**
 * Target for the system share sheet: the other half of "manual send".
 *
 * Sharing text into this activity sidesteps the clipboard read restriction entirely — the content
 * arrives in the intent, so no focus games and no policy to fight. It is also how a user shares
 * from apps that never put anything on the clipboard in the first place.
 */
class ShareReceiverActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val text = when (intent?.action) {
            Intent.ACTION_SEND -> intent.getStringExtra(Intent.EXTRA_TEXT)
            else -> null
        }
        if (text.isNullOrBlank()) {
            Toast.makeText(this, "没有可分享的文本", Toast.LENGTH_SHORT).show()
        } else {
            SyncService.start(this)
            // Feed it as an observed clip: to the engine this is identical to the user copying it.
            NativeBridge.nativePushClipboard(text, null, true)
            Toast.makeText(this, "已推送到其他设备", Toast.LENGTH_SHORT).show()
        }
        finish()
    }
}
