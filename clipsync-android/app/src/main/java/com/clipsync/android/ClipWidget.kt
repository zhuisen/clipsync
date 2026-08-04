package com.clipsync.android

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.util.Log
import android.view.View
import android.widget.RemoteViews
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/**
 * Home-screen widgets, in the Pixel's own visual language.
 *
 * Two of them, because they answer different questions:
 *   - [PasteWidget] (2×2) — "what did I copy?" Three recent clips; a tap puts one on the clipboard.
 *   - [StatusWidget] (4×2) — "is it working, and send this." Sync state plus two actions.
 *
 * Both borrow the structure of the system's own widgets: an accent-filled pill above neutral
 * tiles, which is exactly how the Gemini widget is built. The colours come from
 * `values-v31/colors.xml`, which maps them to the Material You palette, so they re-tint with the
 * wallpaper along with everything else on the home screen — that following-along is the Pixel
 * look, not any particular shade of green.
 *
 * Two platform facts shape the behaviour:
 *
 *  1. **A widget tap is exempt from the background-start restriction.** Android 12 forbids
 *     starting a foreground service from the background, but "the user performs an action on a UI
 *     element related to your app... widget" is explicitly exempt. So a tap can start the engine
 *     even with 后台运行 off and nothing of ours running.
 *
 *  2. **The widget must draw with no engine at all** — after a reboot, on a launcher restart, or
 *     with the service deliberately stopped. So it never calls into the engine; it renders from a
 *     small cache file that the service keeps up to date.
 */
object WidgetData {
    private const val TAG = "clipsync"

    /** Rows the paste widget shows. Fixed, and small: three IS the widget. */
    const val ROWS = 3

    /** Text kept per row. A RemoteViews tree crosses a Binder transaction with a hard size limit. */
    private const val MAX_CHARS = 70

    private fun cache(ctx: Context) = File(ctx.filesDir, "widget_cache.json")

    private fun idsOf(ctx: Context, cls: Class<*>): IntArray =
        AppWidgetManager.getInstance(ctx).getAppWidgetIds(ComponentName(ctx, cls))

    /** True when the user has placed either widget — the gate for doing any of this work. */
    fun isPlaced(ctx: Context): Boolean =
        idsOf(ctx, PasteWidget::class.java).isNotEmpty() ||
            idsOf(ctx, StatusWidget::class.java).isNotEmpty()

    fun read(ctx: Context): JSONObject? = try {
        cache(ctx).takeIf { it.exists() }?.let { JSONObject(it.readText()) }
    } catch (e: Exception) {
        null
    }

    /**
     * Rewrite the cache and redraw both widgets. Cheap to call: returns immediately when nothing is
     * placed, and does nothing more when the visible content has not changed.
     */
    fun refresh(ctx: Context, historyJson: String, status: String, online: Boolean, stash: Int) {
        if (!isPlaced(ctx)) return
        val next = condense(historyJson, status, online, stash)
        val file = cache(ctx)
        val prev = try {
            if (file.exists()) file.readText() else ""
        } catch (e: Exception) {
            ""
        }
        if (next == prev) return
        try {
            file.writeText(next)
        } catch (e: Exception) {
            Log.w(TAG, "widget cache write failed: ${e.message}")
            return
        }
        redraw(ctx)
    }

    fun redraw(ctx: Context) {
        val mgr = AppWidgetManager.getInstance(ctx)
        idsOf(ctx, PasteWidget::class.java).forEach { mgr.updateAppWidget(it, PasteWidget.views(ctx)) }
        idsOf(ctx, StatusWidget::class.java).forEach { mgr.updateAppWidget(it, StatusWidget.views(ctx)) }
    }

    /** Reduce the engine's history to the handful of fields a row shows. */
    private fun condense(historyJson: String, status: String, online: Boolean, stash: Int): String {
        val out = JSONArray()
        try {
            val arr = JSONArray(historyJson)
            val rows = (0 until arr.length()).map { arr.getJSONObject(it) }
                .sortedWith(
                    compareByDescending<JSONObject> { it.optBoolean("pinned") }
                        .thenByDescending { it.optLong("ts") }
                )
            for (o in rows) {
                if (out.length() >= ROWS) break
                val text = if (o.optString("kind") == "image") "［图片］"
                else o.optString("text").trim().replace(Regex("\\s+"), " ")
                if (text.isEmpty()) continue
                out.put(JSONObject().apply {
                    put("t", if (text.length > MAX_CHARS) text.take(MAX_CHARS) + "…" else text)
                    put("f", o.optString("fp"))
                    put(
                        "s",
                        (if (o.optBoolean("pinned")) "置顶 · " else "") +
                            if (o.optBoolean("from_self")) "本机"
                            else o.optString("from").ifBlank { "其他设备" }
                    )
                })
            }
        } catch (e: Exception) {
            Log.w(TAG, "widget condense failed: ${e.message}")
        }
        return JSONObject()
            .put("status", status).put("online", online).put("stash", stash).put("items", out)
            .toString()
    }

    /** Fill the status pill both widgets share. */
    fun pill(ctx: Context, views: RemoteViews, root: JSONObject?) {
        views.setTextViewText(
            R.id.w_status,
            root?.optString("status")?.takeIf { it.isNotBlank() } ?: "打开 Clipsync 开始同步"
        )
        views.setImageViewResource(
            R.id.w_dot,
            if (root?.optBoolean("online") == true) R.drawable.widget_dot else R.drawable.widget_dot_off
        )
        // The pill opens the app; the tiles below own the real actions.
        views.setOnClickPendingIntent(
            R.id.w_pill,
            PendingIntent.getActivity(
                ctx, 0, Intent(ctx, MainActivity::class.java),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
            )
        )
    }

    /**
     * Ask the launcher to pin one of our widgets.
     *
     * Worth having on its own merits: the alternative is telling the user to long-press the home
     * screen, find a widget list, scroll to this app and drag — four steps outside the app for
     * something the app can just offer. The launcher still shows its own confirmation, so this
     * cannot place anything behind the user's back.
     *
     * @return false if the launcher does not support pinning (some third-party ones do not).
     */
    fun requestPin(ctx: Context, cls: Class<out AppWidgetProvider>): Boolean {
        val mgr = AppWidgetManager.getInstance(ctx)
        if (!mgr.isRequestPinAppWidgetSupported) return false
        return try {
            mgr.requestPinAppWidget(ComponentName(ctx, cls), null, null)
        } catch (e: Exception) {
            Log.w(TAG, "pin request failed: ${e.message}")
            false
        }
    }

    /**
     * A PendingIntent that copies one clip.
     *
     * Every row needs its own request code: two PendingIntents whose Intents differ only in extras
     * are the SAME PendingIntent to the system, so sharing a code would make every row copy
     * whatever the last one wrote.
     */
    fun copy(ctx: Context, req: Int, fp: String): PendingIntent =
        PendingIntent.getActivity(
            ctx, req,
            Intent(ctx, PushActivity::class.java)
                .putExtra(PushActivity.EXTRA_FP, fp)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
}

/** E — 2×2: three recent clips, tap one to put it on the clipboard. */
class PasteWidget : AppWidgetProvider() {
    override fun onUpdate(ctx: Context, mgr: AppWidgetManager, ids: IntArray) {
        ids.forEach { mgr.updateAppWidget(it, views(ctx)) }
    }

    companion object {
        private val ROW_IDS = intArrayOf(R.id.row1, R.id.row2, R.id.row3)
        private val FROM_IDS = intArrayOf(R.id.row1_from, R.id.row2_from, R.id.row3_from)
        private val TEXT_IDS = intArrayOf(R.id.row1_text, R.id.row2_text, R.id.row3_text)

        fun views(ctx: Context): RemoteViews {
            val v = RemoteViews(ctx.packageName, R.layout.widget_paste)
            val root = WidgetData.read(ctx)
            WidgetData.pill(ctx, v, root)

            val items = root?.optJSONArray("items") ?: JSONArray()
            v.setViewVisibility(R.id.w_empty, if (items.length() == 0) View.VISIBLE else View.GONE)
            for (i in 0 until WidgetData.ROWS) {
                if (i >= items.length()) {
                    v.setViewVisibility(ROW_IDS[i], View.GONE)
                    continue
                }
                val o = items.getJSONObject(i)
                v.setViewVisibility(ROW_IDS[i], View.VISIBLE)
                v.setTextViewText(FROM_IDS[i], o.optString("s"))
                v.setTextViewText(TEXT_IDS[i], o.optString("t"))
                v.setOnClickPendingIntent(ROW_IDS[i], WidgetData.copy(ctx, 100 + i, o.optString("f")))
            }
            return v
        }
    }
}

/** D — 4×2: sync state, plus push-my-clipboard and open-the-stash. */
class StatusWidget : AppWidgetProvider() {
    override fun onUpdate(ctx: Context, mgr: AppWidgetManager, ids: IntArray) {
        ids.forEach { mgr.updateAppWidget(it, views(ctx)) }
    }

    companion object {
        fun views(ctx: Context): RemoteViews {
            val v = RemoteViews(ctx.packageName, R.layout.widget_status)
            val root = WidgetData.read(ctx)
            WidgetData.pill(ctx, v, root)

            // An activity, not the service: reading the clipboard needs window focus, which a
            // widget tap does not provide. See PushActivity.
            v.setOnClickPendingIntent(
                R.id.tile_push,
                PendingIntent.getActivity(
                    ctx, 200, Intent(ctx, PushActivity::class.java)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION),
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
                )
            )
            val n = root?.optInt("stash", -1) ?: -1
            if (n >= 0) v.setTextViewText(R.id.tile_stash_sub, "$n 个文件")
            v.setOnClickPendingIntent(
                R.id.tile_stash,
                PendingIntent.getActivity(
                    ctx, 201,
                    Intent(ctx, MainActivity::class.java).putExtra("tab", "stash")
                        // SINGLE_TOP matters: with NEW_TASK alone, an already-running task is just
                        // brought to the front and the new intent is never delivered — no onCreate,
                        // no onNewIntent — so the tab extra is silently dropped on every tap after
                        // the first. Measured: the tile opened the app on the clipboard tab.
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
                )
            )
            return v
        }
    }
}

