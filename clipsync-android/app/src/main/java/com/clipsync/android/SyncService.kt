package com.clipsync.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject

/**
 * Foreground service that hosts the Rust engine for as long as the user wants syncing.
 *
 * A foreground service is not decoration here: without one, Doze and background limits would kill
 * the relay connection within minutes, and the whole point is that a clip copied on the desktop is
 * already on the phone when you reach for it.
 *
 * The service also owns the clipboard write pump. Whether a background app may call
 * `setPrimaryClip` at all is version-dependent and something this app measures rather than
 * assumes — so every drain reports its outcome to logcat, and the notification always offers a
 * tap-to-apply fallback that runs with real focus if the silent path turns out to be blocked.
 */
class SyncService : Service() {

    private val handler = Handler(Looper.getMainLooper())
    private var running = false
    private var lastWriteOk: Boolean? = null
    private var tick = 0

    companion object {
        private const val TAG = "clipsync"
        private const val CHANNEL = "clipsync.sync"
        private const val NOTE_ID = 1
        const val ACTION_PUSH_TEXT = "com.clipsync.android.PUSH_TEXT"
        const val ACTION_PUSH_IMAGE = "com.clipsync.android.PUSH_IMAGE"
        const val ACTION_PUSH_FILE = "com.clipsync.android.PUSH_FILE"
        const val ACTION_COPY_FP = "com.clipsync.android.COPY_FP"
        const val ACTION_RESTART = "com.clipsync.android.RESTART"
        const val ACTION_STOP = "com.clipsync.android.STOP"
        private const val EXTRA_TEXT = "text"
        private const val EXTRA_IMAGE = "image"
        private const val EXTRA_FILE = "file"
        private const val EXTRA_NAME = "name"
        private const val EXTRA_MIME = "mime"
        private const val EXTRA_FP = "fp"
        /** The foreground decision launch() made, so startEngine honours exactly that promise. */
        private const val EXTRA_FG = "fg"
        private const val REFUSED_NOTE_ID = 2

        /**
         * Set when the user taps a history entry. With 自动写入剪贴板 off the pump leaves queued
         * writes alone — but a copy the user explicitly asked for must still land, or the list
         * would be decorative.
         */
        @Volatile
        var userRequestedCopy = false

        /** How often we look for content the engine wants on the clipboard. */
        private const val PUMP_MS = 400L

        /**
         * Start the service the way [startEngine] will honour.
         *
         * `startForegroundService()` is a PROMISE that `startForeground()` follows within ~5s;
         * break it and Android kills the process. With 后台运行 off we deliberately never call
         * `startForeground`, so we must not make the promise either. The decision is sampled ONCE
         * here and travels in the intent: re-reading the setting in the service could see a
         * toggle in between and break the promise.
         */
        private fun launch(ctx: Context, i: Intent) {
            try {
                val fg = Build.VERSION.SDK_INT >= 26 && ConfigStore.backgroundRun(ctx)
                i.putExtra(EXTRA_FG, fg)
                if (fg) {
                    ctx.startForegroundService(i)
                } else {
                    ctx.startService(i)
                }
            } catch (e: Exception) {
                // A plain startService is refused if the app is not foreground. Only reachable
                // with background run off, where "not syncing right now" is the intended state.
                Log.w(TAG, "service start refused: ${e.message}")
            }
        }

        fun start(ctx: Context) = launch(ctx, Intent(ctx, SyncService::class.java))

        /** The user is back in the app: a past refusal is over (onResume starts sync again). */
        fun clearRefused(ctx: Context) {
            if (!ConfigStore.fgRefused(ctx)) return
            ConfigStore.setFlag(ctx, "fg_refused", false)
            (ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager).cancel(REFUSED_NOTE_ID)
        }

        fun stop(ctx: Context) {
            ctx.startService(Intent(ctx, SyncService::class.java).setAction(ACTION_STOP))
        }

        /**
         * Restart the engine so it picks up a NEW config — this is what pairing needs.
         *
         * [start] deliberately does nothing when the engine is already running, so calling it
         * after pairing left the old engine alive on the old account: the UI said "配对成功",
         * the config on disk was the new one, and the engine happily kept talking to the
         * previous sync group. Nothing synced and nothing looked broken.
         */
        fun restart(ctx: Context) =
            launch(ctx, Intent(ctx, SyncService::class.java).setAction(ACTION_RESTART))

        /**
         * Put a history entry on the clipboard, identified by fingerprint. Used by the widget.
         *
         * A fingerprint, not a list index: an index names a different clip the moment history
         * changes, and the widget's copy of the list is by definition a snapshot.
         */
        fun copyByFingerprint(ctx: Context, fp: String) = launch(
            ctx,
            Intent(ctx, SyncService::class.java).setAction(ACTION_COPY_FP).putExtra(EXTRA_FP, fp)
        )

        /** Ship a piece of text (share sheet) through the engine, starting it first if needed. */
        fun pushText(ctx: Context, text: String) = launch(
            ctx,
            Intent(ctx, SyncService::class.java)
                .setAction(ACTION_PUSH_TEXT)
                .putExtra(EXTRA_TEXT, text)
        )

        /**
         * Put a staged file into the stash.
         *
         * Takes a path for the same reason [pushImage] does — [StashIo.stage] has already copied
         * the bytes out while the grant on the picked URI was still alive.
         */
        fun pushFile(ctx: Context, path: String, name: String, mime: String) = launch(
            ctx,
            Intent(ctx, SyncService::class.java)
                .setAction(ACTION_PUSH_FILE)
                .putExtra(EXTRA_FILE, path)
                .putExtra(EXTRA_NAME, name)
                .putExtra(EXTRA_MIME, mime)
        )

        /**
         * Ship an image the user shared from Photos/Files.
         *
         * Takes a PATH, not the share URI: the grant on that URI dies with the sharing activity,
         * so the caller decodes the bytes first (see [ClipboardIo.cacheSharedImage]).
         */
        fun pushImage(ctx: Context, path: String) = launch(
            ctx,
            Intent(ctx, SyncService::class.java)
                .setAction(ACTION_PUSH_IMAGE)
                .putExtra(EXTRA_IMAGE, path)
        )
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopEngine()
            stopSelf()
            return START_NOT_STICKY
        }
        if (intent?.action == ACTION_RESTART) {
            Log.i(TAG, "restarting engine to pick up a new config")
            stopEngine()
        }
        // A sticky restart has no intent (and so no decision): then the setting decides.
        val fg = intent?.takeIf { it.hasExtra(EXTRA_FG) }?.getBooleanExtra(EXTRA_FG, false)
            ?: ConfigStore.backgroundRun(this)
        // One start per command, before any action needs the engine. A refusal ends here: no
        // retry, and not sticky — Android would only restart us into the same refusal.
        if (!running && startEngine(fg) == Start.Refused) return START_NOT_STICKY
        when (intent?.action) {
            ACTION_PUSH_TEXT -> {
                val text = intent.getStringExtra(EXTRA_TEXT)
                if (!text.isNullOrBlank()) {
                    // The engine is created synchronously by nativeStart, but it needs a moment
                    // to reach the relay. Pushing regardless is correct: the clip is queued in
                    // the engine's own state and broadcast as soon as the link is up — what must
                    // NOT happen is pushing while no engine exists at all, which drops it.
                    if (running) {
                        val onClip = ClipboardIo.shareText(this, text)
                        Log.i(TAG, "share pushed (${text.length} chars, onClipboard=$onClip)")
                    } else {
                        Log.w(TAG, "share dropped: engine not configured")
                    }
                }
            }
            ACTION_PUSH_IMAGE -> {
                val path = intent.getStringExtra(EXTRA_IMAGE)
                if (!path.isNullOrBlank()) {
                    if (running) {
                        val ok = ClipboardIo.shareImage(this, path)
                        Log.i(TAG, "share image pushed = $ok")
                    } else {
                        Log.w(TAG, "share image dropped: engine not configured")
                    }
                }
            }
            ACTION_PUSH_FILE -> {
                val path = intent.getStringExtra(EXTRA_FILE)
                val name = intent.getStringExtra(EXTRA_NAME)
                if (!path.isNullOrBlank() && !name.isNullOrBlank()) {
                    if (running) {
                        val ok = NativeBridge.nativeStashAdd(
                            path, name, intent.getStringExtra(EXTRA_MIME) ?: "application/octet-stream"
                        )
                        Log.i(TAG, "stash add $name = $ok")
                    } else {
                        Log.w(TAG, "stash add dropped: engine not configured")
                    }
                }
            }
            ACTION_COPY_FP -> {
                val fp = intent.getStringExtra(EXTRA_FP)
                if (!fp.isNullOrBlank()) {
                    if (running) copyByFingerprint(fp, tries = 12)
                }
            }
        }
        return START_STICKY
    }

    private enum class Start { Started, NoConfig, Refused, NativeFailed }

    /**
     * Put a history entry on the clipboard, retrying briefly.
     *
     * The engine loads its history asynchronously, so a widget tap that had to START the engine
     * first arrives before there is anything to look up — measured on a Pixel 10a:
     * `engine start = true` and `widget copy = false` three milliseconds apart, with 后台运行 off.
     *
     * Retrying is the honest fix. The tempting alternative — carrying the text in the widget's
     * PendingIntent — would paste the widget's TRUNCATED preview instead of the real clip.
     */
    private fun copyByFingerprint(fp: String, tries: Int) {
        // Set before the attempt: the pump may run in between, and with 自动写入剪贴板 off it
        // skips draining unless this is set. A spare true costs one no-op drain.
        userRequestedCopy = true
        if (NativeBridge.nativeCopyItem(fp)) {
            Log.i(TAG, "widget copy = true")
            return
        }
        if (tries <= 0) {
            Log.w(TAG, "widget copy failed: engine has no entry for that clip")
            return
        }
        handler.postDelayed({ copyByFingerprint(fp, tries - 1) }, 250)
    }

    // ★ The ONLY clipboard read outside a focused Activity that is allowed to exist. It is here
    // because the engine boots "clipboard unknown, therefore protected", and it handles
    // readOk=false as the expected outcome rather than a failure. Any NEW entry point that wants
    // the clipboard must go through PushActivity — a Service, a TileService and a
    // BroadcastReceiver all lack window focus, and Android 10+ returns null to all three.
    private fun startEngine(fg: Boolean): Start {
        val cfg = ConfigStore.load(this)
        if (cfg == null) {
            Log.w(TAG, "no config yet — not starting the engine")
            if (fg && !goForeground("未配对", "先在 app 内粘贴配对码")) return Start.Refused
            return Start.NoConfig
        }
        // Only claim a foreground service when the user wants background sync. Without it the
        // process is an ordinary background service and Android will reclaim it once the app is
        // gone — which is exactly the intent: no persistent connection, no battery cost.
        if (fg && !goForeground("正在连接…", null)) return Start.Refused
        running = NativeBridge.nativeStart(cfg, filesDir.absolutePath)
        Log.i(TAG, "engine start = $running")
        if (!running) {
            // No engine: do not leave a "正在连接…" notification up for a service doing nothing.
            if (fg) stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return Start.NativeFailed
        }
        // Look at the clipboard immediately. The engine boots with "clipboard unknown,
        // therefore protected", and while that holds every inbound clip is filed
        // history-only — i.e. desktop -> phone appears dead. Only observing the clipboard
        // (and broadcasting whatever is there) lifts it. If we lack focus this reports
        // readOk=false and the protection correctly stays until a gesture gives us one.
        val ok = ClipboardIo.readAndPush(this)
        Log.i(TAG, "startup clipboard read: readOk=$ok")
        handler.postDelayed(pump, PUMP_MS)
        if (ConfigStore.syncScreenshots(this)) ScreenshotWatcher.start(this, handler)
        return Start.Started
    }

    /**
     * startForeground, but a refusal stops the service and says so, instead of crashing the app.
     *
     * Android can refuse (ForegroundServiceStartNotAllowedException — an IllegalStateException —
     * for a background start or an exhausted type time limit). Uncaught, that is "Unable to start
     * service" and a crash on every restart. The refusal clears the startForegroundService
     * promise first (AOSP setServiceForegroundInnerLocked), so stopSelf() is safe. Configuration
     * errors (SecurityException: a missing FGS permission) are NOT caught: they must fail loudly.
     */
    private fun goForeground(title: String, sub: String?): Boolean {
        try {
            startForeground(NOTE_ID, buildNotification(title, sub))
            return true
        } catch (e: IllegalStateException) {
            Log.w(TAG, "foreground refused, stopping: ${e.message}")
            ConfigStore.setFlag(this, "fg_refused", true)
            notifyRefused()
            stopSelf()
            return false
        }
    }

    /** Sync stopping must be visible: the 后台运行 switch alone would still say on. */
    private fun notifyRefused() {
        if (Build.VERSION.SDK_INT >= 26) {
            notificationManager().createNotificationChannel(
                NotificationChannel(CHANNEL, "同步状态", NotificationManager.IMPORTANCE_LOW)
            )
        }
        val open = PendingIntent.getActivity(
            this, 3, Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        val n = Notification.Builder(this, CHANNEL)
            .setContentTitle("后台同步被系统停止")
            .setContentText("点这里打开 Clipsync 恢复同步")
            .setSmallIcon(R.drawable.ic_notification)
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        notificationManager().notify(REFUSED_NOTE_ID, n)
    }

    private fun stopEngine() {
        handler.removeCallbacks(pump)
        ScreenshotWatcher.stop(this)
        if (running) {
            NativeBridge.nativeStop()
            running = false
        }
    }

    /**
     * Drains engine -> clipboard writes and refreshes the notification.
     *
     * Deliberately a poll rather than a callback: the engine must never call into the JVM (see
     * NativeBridge), and at 400 ms a pasted clip is on the phone well before a human can switch
     * apps and long-press a text field.
     */
    private val pump = object : Runnable {
        override fun run() {
            if (!running) return
            // Battery/consent switch: with auto-apply off, incoming clips stay in history and
            // the system clipboard is left alone until the user taps one.
            if (!ConfigStore.autoApply(this@SyncService) && !userRequestedCopy) {
                handler.postDelayed(this, PUMP_MS)
                return
            }
            userRequestedCopy = false
            // Every 2s, and only when a widget is actually on a home screen — otherwise this
            // serialises the whole history for nobody.
            // Android kills backgrounded processes without warning, and nativeStop only covers
            // the orderly exit, so flush on a slow cadence too.
            if (tick % 75 == 0) NativeBridge.nativeSaveHistory()
            if (++tick % 5 == 0 && WidgetData.isPlaced(this@SyncService)) {
                try {
                    val st = JSONObject(NativeBridge.nativeStatus())
                    WidgetData.refresh(
                        this@SyncService,
                        NativeBridge.nativeHistory(),
                        widgetStatusLine(st),
                        st.optInt("conn") == 2,
                        JSONArray(NativeBridge.nativeStashList()).length()
                    )
                } catch (e: Exception) {
                    Log.w(TAG, "widget refresh failed: ${e.message}")
                }
            }
            ClipboardIo.drainPendingWrite(this@SyncService) { ok, detail ->
                if (lastWriteOk != ok) {
                    // The measurement that matters: does a background write actually land on
                    // this Android version? Logged on every transition, not just the first.
                    Log.i(TAG, "background clipboard write ok=$ok ($detail)")
                    lastWriteOk = ok
                }
                updateNotification()
            }
            handler.postDelayed(this, PUMP_MS)
        }
    }

    /** Same wording as the notification, so the two never disagree about the connection. */
    private fun widgetStatusLine(st: JSONObject): String = try {
        when (st.optInt("conn")) {
            2 -> {
                val devs = st.optJSONArray("devices")
                var online = 0
                if (devs != null) for (i in 0 until devs.length()) {
                    if (devs.getJSONObject(i).optBoolean("online")) online++
                }
                if (online > 1) "已同步 · $online 台设备" else "已同步"
            }
            1 -> "连接中…"
            else -> "离线"
        }
    } catch (e: Exception) {
        "离线"
    }

    private fun updateNotification() {
        val st = try {
            JSONObject(NativeBridge.nativeStatus())
        } catch (e: Exception) {
            return
        }
        if (!st.optBoolean("running")) return
        val title = when (st.optInt("conn")) {
            2 -> {
                val devs = st.optJSONArray("devices")
                var online = 0
                if (devs != null) for (i in 0 until devs.length()) {
                    if (devs.getJSONObject(i).optBoolean("online")) online++
                }
                // Match the desktop wording so the two platforms read the same.
                if (online > 1) "已同步 · $online 台设备" else "已同步"
            }
            1 -> "连接中…"
            else -> "离线"
        }
        val latest = st.optString("latest").takeIf { it.isNotBlank() }?.let {
            if (it.length > 40) it.take(40) + "…" else it
        }
        notificationManager().notify(NOTE_ID, buildNotification(title, latest))
    }

    private fun notificationManager() =
        getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager

    private fun buildNotification(title: String, body: String?): Notification {
        if (Build.VERSION.SDK_INT >= 26) {
            notificationManager().createNotificationChannel(
                NotificationChannel(CHANNEL, "同步状态", NotificationManager.IMPORTANCE_LOW)
            )
        }
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        // Same focus problem as the widget's push tile: a notification action gives the app no
        // window focus, so a service-side clipboard read returns null. Route it through the
        // activity that can actually hold focus.
        val push = PendingIntent.getActivity(
            this, 1,
            Intent(this, PushActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION),
            flags
        )
        val open = PendingIntent.getActivity(
            this, 2, Intent(this, MainActivity::class.java), flags
        )
        val b = Notification.Builder(this, CHANNEL)
            .setContentTitle(title)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentIntent(open)
            .setOngoing(true)
            // The manual half of "auto-receive + manual-send": one tap ships what is on this
            // phone's clipboard, which is the only reliable way out under Android's read rules.
            .addAction(Notification.Action.Builder(null, "推送剪贴板", push).build())
        if (body != null) b.setContentText(body)
        return b.build()
    }

    override fun onDestroy() {
        stopEngine()
        super.onDestroy()
    }
}
