package com.clipsync.android

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import android.util.Log
import android.widget.RemoteViews
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/**
 * Home-screen widget: the last few clips, one tap to put one on the clipboard.
 *
 * This is the shortest path the app can offer. Everything else — opening the app, the share sheet,
 * the notification action — costs a context switch; here the content is already on the screen the
 * user is looking at, and a tap is the whole interaction.
 *
 * Two platform facts make it work:
 *
 *  1. **A widget tap is an exemption from the background-start restriction.** Android 12 forbids
 *     starting a foreground service from the background, but "the user performs an action on a UI
 *     element related to your app... widget" is explicitly exempt. So a tap can start the engine
 *     even when 后台运行 is off and nothing of ours is running.
 *
 *  2. **Items cannot each carry their own PendingIntent.** A collection gets ONE template, and each
 *     row contributes a fill-in intent that is merged into it. The template must therefore be
 *     mutable, and the row identifies itself by clip fingerprint rather than by index — an index
 *     goes stale the moment history changes, and would copy the wrong thing.
 */
class ClipWidget : AppWidgetProvider() {

    override fun onUpdate(ctx: Context, mgr: AppWidgetManager, ids: IntArray) {
        ids.forEach { mgr.updateAppWidget(it, build(ctx)) }
    }

    companion object {
        private const val TAG = "clipsync"

        /** How many rows the widget holds. Small on purpose — see [cache]. */
        const val MAX_ITEMS = 12

        /** Text kept per row. A RemoteViews tree crosses a Binder transaction with a hard size
         *  limit, and blowing it takes the whole widget down, not just one row. */
        private const val MAX_CHARS = 90

        /**
         * The widget's own copy of the last few clips.
         *
         * The widget must render when the engine is NOT running — after a reboot, on a launcher
         * restart, or simply with 后台运行 off — so it never calls into the engine. The service
         * writes this file whenever history changes; the widget only ever reads it.
         */
        private fun cache(ctx: Context) = File(ctx.filesDir, "widget_cache.json")

        fun ids(ctx: Context): IntArray = AppWidgetManager.getInstance(ctx)
            .getAppWidgetIds(ComponentName(ctx, ClipWidget::class.java))

        /** True when the user has actually placed a widget — the gate for doing any of this work. */
        fun isPlaced(ctx: Context): Boolean = ids(ctx).isNotEmpty()

        /**
         * Refresh the cache from the engine and redraw. Cheap to call: returns immediately when no
         * widget is placed, and writes nothing when the visible content has not changed.
         *
         * @return true if the widget was redrawn.
         */
        fun refresh(ctx: Context, historyJson: String, status: String): Boolean {
            if (!isPlaced(ctx)) return false
            val next = condense(historyJson, status)
            val file = cache(ctx)
            val prev = try {
                if (file.exists()) file.readText() else ""
            } catch (e: Exception) {
                ""
            }
            if (next == prev) return false
            try {
                file.writeText(next)
            } catch (e: Exception) {
                Log.w(TAG, "widget cache write failed: ${e.message}")
                return false
            }
            val mgr = AppWidgetManager.getInstance(ctx)
            val views = build(ctx)
            ids(ctx).forEach { mgr.updateAppWidget(it, views) }
            return true
        }

        /** Reduce the engine's history to the handful of fields a row shows. */
        private fun condense(historyJson: String, status: String): String {
            val out = JSONArray()
            try {
                val arr = JSONArray(historyJson)
                val rows = (0 until arr.length()).map { arr.getJSONObject(it) }
                    .sortedWith(
                        compareByDescending<JSONObject> { it.optBoolean("pinned") }
                            .thenByDescending { it.optLong("ts") }
                    )
                for (o in rows.take(MAX_ITEMS)) {
                    val image = o.optString("kind") == "image"
                    val text = if (image) "［图片］" else o.optString("text").trim()
                    if (text.isEmpty()) continue
                    out.put(JSONObject().apply {
                        put("t", if (text.length > MAX_CHARS) text.take(MAX_CHARS) + "…" else text)
                        put("f", o.optString("fp"))
                        put(
                            "s",
                            if (o.optBoolean("from_self")) "本机"
                            else o.optString("from").ifBlank { "其他设备" }
                        )
                        if (o.optBoolean("pinned")) put("p", true)
                    })
                }
            } catch (e: Exception) {
                Log.w(TAG, "widget condense failed: ${e.message}")
            }
            return JSONObject().put("status", status).put("items", out).toString()
        }

        /** Draw the widget purely from the cache file. Never touches the engine. */
        private fun build(ctx: Context): RemoteViews {
            val views = RemoteViews(ctx.packageName, R.layout.widget_clip)
            val root = try {
                cache(ctx).takeIf { it.exists() }?.let { JSONObject(it.readText()) }
            } catch (e: Exception) {
                null
            }

            views.setTextViewText(
                R.id.w_status,
                root?.optString("status")?.takeIf { it.isNotBlank() } ?: "打开 Clipsync 开始同步"
            )
            // Tapping anywhere in the header opens the app.
            views.setOnClickPendingIntent(
                R.id.w_status,
                PendingIntent.getActivity(
                    ctx, 0, Intent(ctx, MainActivity::class.java),
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
                )
            )
            views.setOnClickPendingIntent(R.id.w_push, action(ctx, ClipWidgetAction.PUSH, 1))

            val items = root?.optJSONArray("items") ?: JSONArray()
            if (items.length() == 0) {
                views.setViewVisibility(R.id.w_empty, android.view.View.VISIBLE)
                views.setViewVisibility(R.id.w_list, android.view.View.GONE)
                return views
            }
            if (Build.VERSION.SDK_INT >= 31) {
                views.setViewVisibility(R.id.w_empty, android.view.View.GONE)
                views.setViewVisibility(R.id.w_list, android.view.View.VISIBLE)
                // One template for the whole list; each row fills in its own fingerprint.
                views.setPendingIntentTemplate(
                    R.id.w_list, action(ctx, ClipWidgetAction.COPY, 2, mutable = true)
                )
                val builder = RemoteViews.RemoteCollectionItems.Builder().setViewTypeCount(1)
                for (i in 0 until items.length()) {
                    builder.addItem(i.toLong(), row(ctx, items.getJSONObject(i)))
                }
                views.setRemoteAdapter(R.id.w_list, builder.build())
            } else {
                // API 29–30 predate RemoteCollectionItems, and carrying a whole RemoteViewsService
                // to serve twelve short strings is not worth it. Show the newest clip alone; the
                // tap target and behaviour are identical, there is just one of them.
                val top = items.getJSONObject(0)
                views.setViewVisibility(R.id.w_list, android.view.View.GONE)
                views.setViewVisibility(R.id.w_empty, android.view.View.VISIBLE)
                views.setTextViewText(R.id.w_empty, top.optString("t"))
                views.setOnClickPendingIntent(
                    R.id.w_empty,
                    PendingIntent.getBroadcast(
                        ctx, 3,
                        Intent(ctx, ClipWidgetAction::class.java)
                            .setAction(ClipWidgetAction.COPY)
                            .putExtra(ClipWidgetAction.EXTRA_FP, top.optString("f")),
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
                    )
                )
            }
            return views
        }

        private fun row(ctx: Context, o: JSONObject): RemoteViews =
            RemoteViews(ctx.packageName, R.layout.widget_item).apply {
                setTextViewText(R.id.wi_text, o.optString("t"))
                setTextViewText(
                    R.id.wi_from,
                    (if (o.optBoolean("p")) "置顶 · " else "") + o.optString("s")
                )
                // Merged into the list's template when this row is tapped.
                setOnClickFillInIntent(
                    R.id.wi_root,
                    Intent().putExtra(ClipWidgetAction.EXTRA_FP, o.optString("f"))
                )
            }

        /**
         * A PendingIntent aimed at [ClipWidgetAction].
         *
         * @param mutable required for collection templates: the row's fill-in intent is merged into
         *   this one, which an immutable PendingIntent forbids.
         */
        private fun action(ctx: Context, act: String, req: Int, mutable: Boolean = false) =
            PendingIntent.getBroadcast(
                ctx, req,
                Intent(ctx, ClipWidgetAction::class.java).setAction(act),
                PendingIntent.FLAG_UPDATE_CURRENT or
                    (if (mutable) PendingIntent.FLAG_MUTABLE else PendingIntent.FLAG_IMMUTABLE)
            )
    }
}

/**
 * Where widget taps land.
 *
 * A separate, NOT exported receiver: [ClipWidget] must be exported to receive the system's
 * APPWIDGET_UPDATE broadcast, and putting "copy this clip" on an exported component would let any
 * app on the device replay it. These intents arrive through a PendingIntent, which carries our own
 * identity, so being unexported costs nothing.
 */
class ClipWidgetAction : BroadcastReceiver() {

    companion object {
        const val COPY = "com.clipsync.android.widget.COPY"
        const val PUSH = "com.clipsync.android.widget.PUSH"
        const val EXTRA_FP = "fp"
    }

    override fun onReceive(ctx: Context, intent: Intent) {
        when (intent.action) {
            COPY -> {
                val fp = intent.getStringExtra(EXTRA_FP)
                if (fp.isNullOrBlank()) return
                // The service does the work: the engine may not be running, and only it knows how
                // to start one. The tap is what makes starting it legal from here.
                SyncService.copyByFingerprint(ctx, fp)
            }
            PUSH -> SyncService.pushClipboard(ctx)
        }
    }
}
