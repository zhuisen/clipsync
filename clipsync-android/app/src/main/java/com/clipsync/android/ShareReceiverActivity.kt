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
            // Hand the text to the service instead of pushing it here: if the engine has not
            // started yet, a direct push is silently discarded on the Rust side (there is no
            // engine to hold it), and the share just vanishes. The service starts the engine
            // first and pushes once it exists.
            SyncService.pushText(this, text)
            Toast.makeText(this, "已推送到其他设备", Toast.LENGTH_SHORT).show()
        }
        finish()
    }
}
