package com.clipsync.android

import android.app.Activity
import android.content.Context
import android.os.Environment
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/**
 * The four sections the desktop has, rebuilt for a phone: 剪贴板 / 收纳箱 / 设备 / 设置.
 *
 * Each renders into a container the activity owns, so switching tabs is just "clear and rebuild"
 * — no fragments, no navigation library. The content is whatever the engine actually holds, read
 * through NativeBridge; nothing here keeps its own copy of state that could drift from it.
 */
object Sections {

    /** Clipboard history with the desktop's filters, plus tap-to-reuse and pin. */
    fun clipboard(act: Activity, into: LinearLayout, filter: String, onChanged: () -> Unit) {
        val arr = try {
            JSONArray(NativeBridge.nativeHistory())
        } catch (e: Exception) {
            JSONArray()
        }

        val rows = ArrayList<JSONObject>()
        for (i in 0 until arr.length()) {
            val o = arr.getJSONObject(i)
            val t = o.optString("text")
            val keep = when (filter) {
                "pinned" -> o.optBoolean("pinned")
                "url" -> looksLikeUrl(t)
                "text" -> !looksLikeUrl(t)
                else -> true
            }
            if (keep) rows.add(o)
        }
        // Pinned first, mirroring the desktop's ordering.
        rows.sortWith(compareByDescending<JSONObject> { it.optBoolean("pinned") }
            .thenByDescending { it.optLong("ts") })

        if (rows.isEmpty()) {
            into.addView(Ui.text(act, "没有内容", 13f, Ui.TEXT_DIM))
            return
        }
        for (o in rows.take(40)) {
            val text = o.optString("text")
            val fp = o.optString("fp")
            val pinned = o.optBoolean("pinned")
            val mine = o.optBoolean("from_self")

            val row = Ui.column(act, 12).apply {
                background = Ui.card(act, 0xFF13171F.toInt(), Ui.CARD_BORDER)
                layoutParams = Ui.rowParams(act, 8)
            }
            val head = LinearLayout(act).apply { gravity = Gravity.CENTER_VERTICAL }
            head.addView(
                Ui.text(
                    act, (if (pinned) "📌 " else "") + if (mine) "本机" else "来自其他设备",
                    11f, if (mine) Ui.TEXT_DIM else Ui.BLUE
                )
            )
            head.addView(View(act).apply {
                layoutParams = LinearLayout.LayoutParams(0, 1, 1f)
            })
            head.addView(Ui.text(act, if (pinned) "取消置顶" else "置顶", 11.5f, Ui.TEXT_SUB).apply {
                setPadding(Ui.dp(act, 8), 0, 0, 0)
                setOnClickListener {
                    if (fp.isNotEmpty()) {
                        NativeBridge.nativeTogglePin(fp)
                        onChanged()
                    }
                }
            })
            row.addView(head)
            row.addView(
                Ui.text(act, if (text.length > 200) text.take(200) + "…" else text, 14f, Ui.TEXT)
                    .also { it.layoutParams = Ui.rowParams(act, 4) })
            // Tapping the row reuses the clip — the phone equivalent of clicking it on desktop.
            row.setOnClickListener {
                if (fp.isNotEmpty() && NativeBridge.nativeCopyItem(fp)) {
                    Toast.makeText(act, "已复制到剪贴板", Toast.LENGTH_SHORT).show()
                }
            }
            into.addView(row)
        }
    }

    private fun looksLikeUrl(s: String): Boolean {
        val t = s.trim()
        return t.startsWith("http://") || t.startsWith("https://")
    }

    /** Shared files. Android has no ~/Downloads write-by-path, so saving goes through Downloads/. */
    fun stash(act: Activity, into: LinearLayout, onChanged: () -> Unit) {
        val arr = try {
            JSONArray(NativeBridge.nativeStashList())
        } catch (e: Exception) {
            JSONArray()
        }
        if (arr.length() == 0) {
            into.addView(Ui.text(act, "收纳箱是空的", 13f, Ui.TEXT_DIM))
            into.addView(
                Ui.text(act, "在桌面端把文件拖进收纳箱，这里就会出现", 12f, Ui.TEXT_DIM)
                    .also { it.layoutParams = Ui.rowParams(act, 4) })
            return
        }
        for (i in 0 until arr.length()) {
            val o = arr.getJSONObject(i)
            val id = o.optString("id")
            val name = o.optString("name")
            val size = o.optLong("size")
            val row = Ui.column(act, 12).apply {
                background = Ui.card(act, 0xFF13171F.toInt(), Ui.CARD_BORDER)
                layoutParams = Ui.rowParams(act, 8)
            }
            row.addView(Ui.text(act, name, 14f, Ui.TEXT, bold = true))
            row.addView(
                Ui.text(act, "${humanSize(size)} · ${o.optString("status")}", 11.5f, Ui.TEXT_DIM)
                    .also { it.layoutParams = Ui.rowParams(act, 3) })
            row.addView(Ui.button(act, "保存到「下载」") {
                val dir = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
                val dest = uniqueFile(dir, name)
                val ok = try {
                    dir.mkdirs()
                    NativeBridge.nativeStashSave(id, dest.absolutePath)
                } catch (e: Exception) {
                    false
                }
                Toast.makeText(
                    act,
                    if (ok) "已保存到 下载/${dest.name}" else "保存失败",
                    Toast.LENGTH_LONG
                ).show()
                onChanged()
            }.also { it.layoutParams = Ui.rowParams(act, 10) })
            into.addView(row)
        }
    }

    /** Never clobber an existing download — the desktop learned this one the hard way. */
    private fun uniqueFile(dir: File, name: String): File {
        var f = File(dir, name)
        if (!f.exists()) return f
        val dot = name.lastIndexOf('.')
        val base = if (dot > 0) name.substring(0, dot) else name
        val ext = if (dot > 0) name.substring(dot) else ""
        var n = 2
        while (f.exists()) {
            f = File(dir, "$base ($n)$ext")
            n++
        }
        return f
    }

    private fun humanSize(b: Long): String = when {
        b >= 1024 * 1024 -> String.format("%.1f MB", b / 1024.0 / 1024.0)
        b >= 1024 -> String.format("%.0f KB", b / 1024.0)
        else -> "$b B"
    }

    fun devices(act: Activity, into: LinearLayout) {
        val st = try {
            JSONObject(NativeBridge.nativeStatus())
        } catch (e: Exception) {
            return
        }
        val devs = st.optJSONArray("devices")
        if (devs == null || devs.length() == 0) {
            into.addView(Ui.text(act, "还没有其他设备", 13f, Ui.TEXT_DIM))
            return
        }
        for (i in 0 until devs.length()) {
            val d = devs.getJSONObject(i)
            val online = d.optBoolean("online")
            val row = LinearLayout(act).apply {
                gravity = Gravity.CENTER_VERTICAL
                background = Ui.card(act, 0xFF13171F.toInt(), Ui.CARD_BORDER)
                val p = Ui.dp(act, 12)
                setPadding(p, p, p, p)
                layoutParams = Ui.rowParams(act, 8)
            }
            row.addView(TextView(act).apply {
                background = Ui.pill(act, if (online) Ui.GREEN else Ui.TEXT_DIM)
                layoutParams = LinearLayout.LayoutParams(Ui.dp(act, 8), Ui.dp(act, 8))
                    .apply { rightMargin = Ui.dp(act, 10) }
            })
            row.addView(Ui.text(act, d.optString("label"), 14f, Ui.TEXT))
            row.addView(View(act).apply { layoutParams = LinearLayout.LayoutParams(0, 1, 1f) })
            row.addView(Ui.text(act, if (online) "在线" else "离线", 12f,
                if (online) Ui.GREEN else Ui.TEXT_DIM))
            into.addView(row)
        }
    }

    /** 同步 / 存储 / 关于, matching the desktop's settings sections that apply on a phone. */
    fun settings(act: Activity, into: LinearLayout, onChanged: () -> Unit) {
        val f = try {
            JSONObject(NativeBridge.nativeGetFlags())
        } catch (e: Exception) {
            JSONObject()
        }

        into.addView(sectionLabel(act, "同步"))
        into.addView(toggleRow(act, "暂停同步", "暂停后不收发任何内容", f.optBoolean("paused")) {
            NativeBridge.nativeSetFlags(JSONObject().put("paused", it).toString())
            onChanged()
        })
        into.addView(toggleRow(act, "同步图片", "关闭后只同步文本", f.optBoolean("image_sync")) {
            NativeBridge.nativeSetFlags(JSONObject().put("image_sync", it).toString())
            onChanged()
        })

        into.addView(sectionLabel(act, "存储"))
        into.addView(toggleRow(act, "自动清理 7 天前的记录", "置顶项不受影响",
            f.optBoolean("autoclean_7d")) {
            NativeBridge.nativeSetFlags(JSONObject().put("autoclean_7d", it).toString())
            onChanged()
        })
        into.addView(infoRow(act, "保留条数", f.optInt("retention", 200).toString()))
        into.addView(Ui.button(act, "清空历史") {
            NativeBridge.nativeClearHistory()
            Toast.makeText(act, "已清空", Toast.LENGTH_SHORT).show()
            onChanged()
        }.also { it.layoutParams = Ui.rowParams(act, 10) })

        into.addView(sectionLabel(act, "关于"))
        into.addView(infoRow(act, "引擎版本", f.optString("version", "?")))
        into.addView(infoRow(act, "端到端加密", "XChaCha20-Poly1305"))
        into.addView(
            Ui.text(act, "手机 → 其他设备需要手势（分享菜单 / 快捷设置磁贴 / 本页按钮）：" +
                    "Android 不允许后台应用读取剪贴板。其他设备 → 手机是自动的。",
                12f, Ui.TEXT_DIM).also { it.layoutParams = Ui.rowParams(act, 12) })
    }

    private fun sectionLabel(ctx: Context, s: String): TextView =
        Ui.text(ctx, s, 12f, Ui.TEXT_DIM).also { it.layoutParams = Ui.rowParams(ctx, 18) }

    private fun infoRow(ctx: Context, label: String, value: String): LinearLayout =
        LinearLayout(ctx).apply {
            gravity = Gravity.CENTER_VERTICAL
            background = Ui.card(ctx, 0xFF13171F.toInt(), Ui.CARD_BORDER)
            val p = Ui.dp(ctx, 12)
            setPadding(p, p, p, p)
            layoutParams = Ui.rowParams(ctx, 8)
            addView(Ui.text(ctx, label, 14f, Ui.TEXT))
            addView(View(ctx).apply { layoutParams = LinearLayout.LayoutParams(0, 1, 1f) })
            addView(Ui.text(ctx, value, 13f, Ui.TEXT_SUB))
        }

    private fun toggleRow(
        ctx: Context, label: String, sub: String, on: Boolean, onToggle: (Boolean) -> Unit
    ): LinearLayout = LinearLayout(ctx).apply {
        gravity = Gravity.CENTER_VERTICAL
        background = Ui.card(ctx, 0xFF13171F.toInt(), Ui.CARD_BORDER)
        val p = Ui.dp(ctx, 12)
        setPadding(p, p, p, p)
        layoutParams = Ui.rowParams(ctx, 8)

        val texts = Ui.column(ctx, 0).apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        texts.addView(Ui.text(ctx, label, 14f, Ui.TEXT))
        texts.addView(Ui.text(ctx, sub, 11.5f, Ui.TEXT_DIM).also { it.layoutParams = Ui.rowParams(ctx, 2) })
        addView(texts)
        // A text switch rather than the platform Switch: the platform widget would arrive with
        // its own theme colours and break the one visual language the two clients share.
        addView(Ui.text(ctx, if (on) "开" else "关", 14f, if (on) Ui.GREEN else Ui.TEXT_DIM, bold = true))
        setOnClickListener { onToggle(!on) }
    }
}
