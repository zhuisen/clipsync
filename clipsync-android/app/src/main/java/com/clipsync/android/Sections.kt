package com.clipsync.android

import android.app.Activity
import android.content.Context
import android.os.Build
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
            val isImage = o.optString("kind") == "image"
            val keep = when (filter) {
                "pinned" -> o.optBoolean("pinned")
                "img" -> isImage
                "url" -> !isImage && looksLikeUrl(t)
                "text" -> !isImage && !looksLikeUrl(t)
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
            val fromName = o.optString("from")

            val row = Ui.column(act, 12).apply {
                background = Ui.card(act, 0xFF13171F.toInt(), Ui.CARD_BORDER)
                layoutParams = Ui.rowParams(act, 8)
            }
            val head = LinearLayout(act).apply { gravity = Gravity.CENTER_VERTICAL }
            head.addView(
                Ui.text(
                    act,
                    (if (pinned) "📌 " else "") + when {
                        mine -> "本机"
                        // Name the sender: "来自其他设备" says nothing when four machines sync.
                        fromName.isNotEmpty() -> "来自 $fromName"
                        // The sender left before we joined, so the roster cannot name it.
                        else -> "来自其他设备"
                    },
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
            if (o.optString("kind") == "image") {
                val thumb = decodeThumb(o.optString("path"), Ui.dp(act, 160))
                if (thumb != null) {
                    row.addView(android.widget.ImageView(act).apply {
                        setImageBitmap(thumb)
                        scaleType = android.widget.ImageView.ScaleType.CENTER_CROP
                        // Fixed height, cropped: a full-bleed thumbnail made one image taller
                        // than the whole list and buried everything under it.
                        layoutParams = LinearLayout.LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT, Ui.dp(act, 120)
                        ).apply { topMargin = Ui.dp(act, 6) }
                        background = Ui.card(act, 0xFF0F131A.toInt(), Ui.CARD_BORDER)
                        clipToOutline = true
                    })
                }
                row.addView(
                    Ui.text(act, "图片 · " + humanSize(o.optLong("size")), 12f, Ui.TEXT_SUB)
                        .also { it.layoutParams = Ui.rowParams(act, 4) })
            } else {
                row.addView(
                    Ui.text(act, if (text.length > 200) text.take(200) + "…" else text, 14f, Ui.TEXT)
                        .also { it.layoutParams = Ui.rowParams(act, 4) })
            }
            // Tapping the row reuses the clip — the phone equivalent of clicking it on desktop.
            row.setOnClickListener {
                // Let this one through even when auto-apply is off: it is an explicit request.
                SyncService.userRequestedCopy = true
                if (fp.isNotEmpty() && NativeBridge.nativeCopyItem(fp)) {
                    Toast.makeText(act, "已复制到剪贴板", Toast.LENGTH_SHORT).show()
                }
            }
            into.addView(row)
        }
    }

    /**
     * Decode a history image down to a thumbnail.
     *
     * Never decode at full size: a list of phone screenshots at native resolution is tens of
     * megabytes of bitmaps and the app would be killed for it. inSampleSize is chosen from the
     * bounds pass so decoding costs roughly the thumbnail, not the original.
     */
    private fun decodeThumb(path: String, maxPx: Int): android.graphics.Bitmap? = try {
        val bounds = android.graphics.BitmapFactory.Options().apply { inJustDecodeBounds = true }
        android.graphics.BitmapFactory.decodeFile(path, bounds)
        var sample = 1
        while (bounds.outWidth / sample > maxPx || bounds.outHeight / sample > maxPx) sample *= 2
        android.graphics.BitmapFactory.decodeFile(
            path, android.graphics.BitmapFactory.Options().apply { inSampleSize = sample }
        )
    } catch (e: Exception) {
        null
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
        into.addView(Ui.button(act, "添加文件", primary = true) {
            (act as? MainActivity)?.pickFile()
        }.also { it.layoutParams = Ui.rowParams(act, 0) })

        if (arr.length() == 0) {
            into.addView(Ui.text(act, "收纳箱是空的", 13f, Ui.TEXT_DIM)
                .also { it.layoutParams = Ui.rowParams(act, 14) })
            into.addView(
                Ui.text(act, "在这里添加文件，或在桌面端拖进收纳箱", 12f, Ui.TEXT_DIM)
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
                val saved = saveToDownloads(act, id, name)
                Toast.makeText(
                    act,
                    saved?.let { "已保存到 下载/$it" } ?: "保存失败",
                    Toast.LENGTH_LONG
                ).show()
                onChanged()
            }.also { it.layoutParams = Ui.rowParams(act, 10) })
            row.addView(Ui.text(act, "移除", 12.5f, Ui.TEXT_DIM).apply {
                isClickable = true
                setPadding(0, Ui.dp(act, 10), 0, 0)
                setOnClickListener {
                    // Local only, like the desktop: the relay keeps no tombstone, so an item it
                    // still holds can reappear on the next replay.
                    NativeBridge.nativeStashDelete(id)
                    onChanged()
                }
            })
            into.addView(row)
        }
    }

    /**
     * Publish a stash item into the user's Downloads.
     *
     * Since Android 11 an app cannot create files in the public Downloads folder by path, so the
     * engine writes to app-private cache and the file is then inserted through MediaStore. The
     * previous by-path write reported success while producing nothing the user could find — a
     * false success is worse than a visible failure, so this returns the actual display name only
     * when bytes really landed.
     *
     * @return the file name as saved, or null on failure.
     */
    private fun saveToDownloads(ctx: Context, id: String, name: String): String? {
        val tmp = File(ctx.cacheDir, "stash_$id")
        try {
            if (!NativeBridge.nativeStashSave(id, tmp.absolutePath)) return null

            val values = android.content.ContentValues().apply {
                put(android.provider.MediaStore.Downloads.DISPLAY_NAME, name)
                put(android.provider.MediaStore.Downloads.MIME_TYPE, "application/octet-stream")
                if (android.os.Build.VERSION.SDK_INT >= 29) {
                    put(android.provider.MediaStore.Downloads.IS_PENDING, 1)
                }
            }
            val resolver = ctx.contentResolver
            val collection = if (android.os.Build.VERSION.SDK_INT >= 29) {
                android.provider.MediaStore.Downloads.getContentUri(
                    android.provider.MediaStore.VOLUME_EXTERNAL_PRIMARY
                )
            } else {
                android.net.Uri.fromFile(
                    Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
                )
            }
            // MediaStore itself de-duplicates the display name (foo (1).bin), so no manual
            // uniquifying is needed here — and unlike the desktop we cannot inspect the target.
            val uri = resolver.insert(collection, values) ?: return null
            resolver.openOutputStream(uri)?.use { out -> tmp.inputStream().use { it.copyTo(out) } }
                ?: return null
            if (android.os.Build.VERSION.SDK_INT >= 29) {
                values.clear()
                values.put(android.provider.MediaStore.Downloads.IS_PENDING, 0)
                resolver.update(uri, values, null, null)
            }
            // Read the name back: MediaStore may have renamed it to avoid a collision, and the
            // toast should say where the file actually is.
            resolver.query(uri, arrayOf(android.provider.MediaStore.Downloads.DISPLAY_NAME),
                null, null, null)?.use { c ->
                if (c.moveToFirst()) return c.getString(0)
            }
            return name
        } catch (e: Exception) {
            android.util.Log.w("clipsync", "save to Downloads failed: ${e.message}")
            return null
        } finally {
            tmp.delete()
        }
    }

    /** Never clobber an existing download — the desktop learned this one the hard way. */
    @Suppress("unused")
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

    fun devices(act: Activity, into: LinearLayout, onChanged: () -> Unit) {
        val st = try {
            JSONObject(NativeBridge.nativeStatus())
        } catch (e: Exception) {
            return
        }
        val devs = st.optJSONArray("devices")
        // No roster from the relay this session (startup, or our own link is down): the list is
        // the last one we saw, so "离线" would be a guess. Say "状态未知" instead, like the desktop.
        val fresh = st.optBoolean("roster_fresh", false)
        val hidden = ConfigStore.hiddenDevices(act)
        val visible = ArrayList<JSONObject>()
        if (devs != null) for (i in 0 until devs.length()) {
            val d = devs.getJSONObject(i)
            if (!hidden.contains(d.optString("id"))) visible.add(d)
        }
        if (visible.isEmpty()) {
            into.addView(Ui.text(act, "还没有其他设备", 13f, Ui.TEXT_DIM))
        }
        if (!fresh && visible.isNotEmpty()) {
            into.addView(Ui.text(act, "未连上中转服务器，设备状态未知", 12f, Ui.TEXT_DIM)
                .also { it.layoutParams = Ui.rowParams(act, 8) })
        }
        if (hidden.isNotEmpty()) {
            into.addView(Ui.text(act, "已隐藏 ${hidden.size} 台离线设备", 12f, Ui.TEXT_DIM))
            into.addView(Ui.button(act, "恢复显示") {
                ConfigStore.unhideAll(act); onChanged()
            }.also { it.layoutParams = Ui.rowParams(act, 8) })
        }
        for (d in visible) {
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
            row.addView(Ui.text(act, if (!fresh) "状态未知" else if (online) "在线" else "离线", 12f,
                if (online) Ui.GREEN else Ui.TEXT_DIM))
            if (fresh && !online) {
                // Offline entries accumulate: the relay roster keeps every device id that ever
                // connected and only forgets on a relay restart, so re-pairing this phone (a new
                // identity each time) leaves duplicates. Hiding is local, like the desktop's —
                // a hidden device that comes back online reappears, because the roster is the
                // source of truth and this is only a view preference.
                row.addView(Ui.text(act, "移除", 12f, Ui.RED).apply {
                    setPadding(Ui.dp(act, 14), 0, 0, 0)
                    setOnClickListener {
                        val did = d.optString("id")
                        android.util.Log.i("clipsync", "hide device id='$did' label='${d.optString("label")}'")
                        ConfigStore.hideDevice(act, did)
                        android.util.Log.i("clipsync", "hidden now = ${ConfigStore.hiddenDevices(act)}")
                        onChanged()
                    }
                })
            }
            into.addView(row)
        }
    }

    /**
     * The APK's own version — the number on the release the user installed.
     *
     * This used to show the native crate's CARGO_PKG_VERSION, which nobody ever bumped: the label
     * read "引擎版本 0.1.0" on a device running 0.9.0, which is worse than showing nothing because
     * it looks like the update did not take. Read from the package manager so it cannot drift from
     * what was actually installed.
     */
    private fun appVersion(ctx: Context): String = try {
        @Suppress("DEPRECATION")
        ctx.packageManager.getPackageInfo(ctx.packageName, 0).versionName ?: "?"
    } catch (e: Exception) {
        "?"
    }

    /** 同步 / 存储 / 关于, matching the desktop's settings sections that apply on a phone. */
    fun settings(act: Activity, into: LinearLayout, onChanged: () -> Unit) {
        val f = try {
            JSONObject(NativeBridge.nativeGetFlags())
        } catch (e: Exception) {
            JSONObject()
        }

        into.addView(sectionLabel(act, "桌面微件"))
        for ((title, sub, cls) in listOf(
            Triple("快速粘贴 2×2", "最近 3 条，点一下即进剪贴板", PasteWidget::class.java),
            Triple("状态与操作 4×2", "同步状态 + 推送剪贴板 / 收纳箱", StatusWidget::class.java)
        )) {
            into.addView(actionRow(act, title, sub) {
                val ok = WidgetData.requestPin(act, cls)
                if (!ok) Toast.makeText(act, "当前启动器不支持一键添加，请长按桌面手动添加", Toast.LENGTH_LONG).show()
            })
        }

        into.addView(sectionLabel(act, "快捷设置"))
        into.addView(actionRow(act, "推送剪贴板磁贴",
            "加到下拉面板，任意应用里一下发出本机剪贴板") {
            requestTile(act)
        })

        into.addView(sectionLabel(act, "接收方式"))
        into.addView(toggleRow(act, "后台运行",
            if (ConfigStore.fgRefused(act)) "已被系统停止，重新打开本应用即可恢复"
            else "关闭后不常驻、不耗电，只在打开本应用时同步",
            ConfigStore.backgroundRun(act)) {
            ConfigStore.setFlag(act, "bg_run", it)
            // Apply immediately: leaving it until the next launch would mean the switch says
            // off while a foreground service is still running.
            if (it) SyncService.restart(act) else SyncService.stop(act)
            onChanged()
        })
        into.addView(toggleRow(act, "自动写入剪贴板",
            "关闭后内容只进「剪贴板」列表，点一下才粘贴",
            ConfigStore.autoApply(act)) {
            ConfigStore.setFlag(act, "auto_apply", it)
            onChanged()
        })

        into.addView(toggleRow(act, "自动同步截图",
            if (Permissions.hasPartialImageAccess(act))
                "只授权了「选择照片」，看不到新截图——需改成允许全部"
            else "截图后自动发到其他设备，需要照片权限",
            ConfigStore.syncScreenshots(act) && Permissions.canReadImages(act)) { want ->
            if (want && !Permissions.canReadImages(act)) {
                // Record the intent first: the permission callback re-renders, and a flag written
                // only on success would leave the switch off after the user allowed it.
                ConfigStore.setFlag(act, "sync_screenshots", true)
                Permissions.requestImages(act)
            } else {
                ConfigStore.setFlag(act, "sync_screenshots", want)
                SyncService.restart(act)
            }
            onChanged()
        })

        into.addView(sectionLabel(act, "同步"))
        into.addView(toggleRow(act, "暂停同步", "暂停后不收发任何内容", f.optBoolean("paused")) {
            NativeBridge.nativeSetFlags(JSONObject().put("paused", it).toString())
            ConfigStore.setFlag(act, "paused", it)   // survive a restart, not just this session
            onChanged()
        })
        into.addView(toggleRow(act, "同步图片", "关闭后只同步文本", f.optBoolean("image_sync")) {
            NativeBridge.nativeSetFlags(JSONObject().put("image_sync", it).toString())
            ConfigStore.setFlag(act, "image_sync", it)   // survive a restart, not just this session
            onChanged()
        })

        into.addView(sectionLabel(act, "存储"))
        into.addView(toggleRow(act, "自动清理 7 天前的记录", "置顶项不受影响",
            f.optBoolean("autoclean_7d")) {
            NativeBridge.nativeSetFlags(JSONObject().put("autoclean_7d", it).toString())
            ConfigStore.setFlag(act, "autoclean_7d", it)   // survive a restart, not just this session
            onChanged()
        })
        into.addView(infoRow(act, "保留条数", f.optInt("retention", 200).toString()))
        into.addView(Ui.button(act, "清空历史") {
            NativeBridge.nativeClearHistory()
            Toast.makeText(act, "已清空", Toast.LENGTH_SHORT).show()
            onChanged()
        }.also { it.layoutParams = Ui.rowParams(act, 10) })

        into.addView(sectionLabel(act, "配对"))
        into.addView(
            Ui.text(act, "让另一台设备加入：生成短码，在那台设备上输入（2 分钟内有效）", 12f, Ui.TEXT_DIM))
        val codeView = Ui.text(act, "", 20f, Ui.BLUE, bold = true)
            .also { it.layoutParams = Ui.rowParams(act, 8) }
        into.addView(codeView)
        into.addView(Ui.button(act, "生成配对码") {
            val cfg = ConfigStore.load(act)
            if (cfg == null) {
                Toast.makeText(act, "本机尚未配对", Toast.LENGTH_SHORT).show()
            } else if (!NativeBridge.nativePairHostStart(cfg)) {
                Toast.makeText(act, "已在等待其他设备加入", Toast.LENGTH_SHORT).show()
            }
            pollHostPairing(act, codeView)
        }.also { it.layoutParams = Ui.rowParams(act, 8) })
        into.addView(Ui.button(act, "重新配对到其他同步组") {
            ConfigStore.clear(act)
            SyncService.stop(act)
            Toast.makeText(act, "已解除配对，返回上方输入新的配对码", Toast.LENGTH_LONG).show()
            onChanged()
        }.also { it.layoutParams = Ui.rowParams(act, 8) })

        into.addView(sectionLabel(act, "关于"))
        into.addView(infoRow(act, "版本", appVersion(act)))
        into.addView(infoRow(act, "端到端加密", "XChaCha20-Poly1305"))
        into.addView(
            Ui.text(act, "手机 → 其他设备需要手势（分享菜单 / 快捷设置磁贴 / 本页按钮）：" +
                    "Android 不允许后台应用读取剪贴板。其他设备 → 手机是自动的。",
                12f, Ui.TEXT_DIM).also { it.layoutParams = Ui.rowParams(act, 12) })
    }

    /**
     * Hosting runs until a guest joins or the code expires, so the UI polls rather than blocks.
     * The code is shown the moment the relay hands it over, not when pairing completes.
     */
    private fun pollHostPairing(act: Activity, into: TextView) {
        val h = android.os.Handler(android.os.Looper.getMainLooper())
        val tick = object : Runnable {
            override fun run() {
                val st = try {
                    JSONObject(NativeBridge.nativePairHostState())
                } catch (e: Exception) {
                    return
                }
                when (st.optString("state")) {
                    "waiting" -> {
                        into.text = st.optString("code").ifEmpty { "正在生成…" }
                        h.postDelayed(this, 1000)
                    }
                    "paired" -> {
                        into.text = "✓ 已有设备加入"
                        Toast.makeText(act, "配对成功", Toast.LENGTH_SHORT).show()
                    }
                    "failed" -> into.text = "配对失败：" + st.optString("error")
                    else -> into.text = ""
                }
            }
        }
        h.post(tick)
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

    /**
     * Ask the system to add the push tile to Quick Settings.
     *
     * The tile is the cheapest manual send there is — two gestures from inside any app, with no
     * app switch — but it is buried in the QS edit screen, so most users never find it. Android 13
     * added a request API with its own confirmation dialog, which is the same bargain as the
     * widget pin request: the app can offer it, the system still decides.
     */
    private fun requestTile(act: Activity) {
        if (Build.VERSION.SDK_INT < 33) {
            Toast.makeText(act, "请下拉通知栏 → 编辑 → 找到「推送剪贴板」拖进面板", Toast.LENGTH_LONG).show()
            return
        }
        try {
            // The request API lives on StatusBarManager, not TileService — TileService only hosts
            // the tile once it exists.
            val sbm = act.getSystemService(android.app.StatusBarManager::class.java)
            sbm.requestAddTileService(
                android.content.ComponentName(act, PushTileService::class.java),
                "推送剪贴板",
                android.graphics.drawable.Icon.createWithResource(act, R.drawable.ic_notification),
                java.util.concurrent.Executor { it.run() },
                java.util.function.Consumer<Int> { result ->
                    act.runOnUiThread {
                        val msg = when (result) {
                            android.app.StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ADDED ->
                                "已添加到快捷设置"
                            android.app.StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ALREADY_ADDED ->
                                "已经在快捷设置里了"
                            else -> "未添加"
                        }
                        Toast.makeText(act, msg, Toast.LENGTH_SHORT).show()
                    }
                }
            )
        } catch (e: Exception) {
            Toast.makeText(act, "系统不支持一键添加：${e.message}", Toast.LENGTH_LONG).show()
        }
    }

    /** A tappable row shaped like [toggleRow], with an affordance instead of a switch. */
    private fun actionRow(
        ctx: Context, label: String, sub: String, onTap: () -> Unit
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
        addView(Ui.text(ctx, "添加", 13f, Ui.BLUE, bold = true))
        setOnClickListener { onTap() }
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
        // The platform Switch, tinted to our blue: Android users read a toggle by its shape, and
        // the palette survives the tint, so there is no reason to hand-draw one.
        val sw = android.widget.Switch(ctx).apply {
            isChecked = on
            isClickable = false          // the whole row is the target, per the platform's list style
            trackTintList = android.content.res.ColorStateList(
                arrayOf(intArrayOf(android.R.attr.state_checked), intArrayOf()),
                intArrayOf(Ui.BLUE and 0x80FFFFFF.toInt(), Ui.CARD_BORDER)
            )
            thumbTintList = android.content.res.ColorStateList(
                arrayOf(intArrayOf(android.R.attr.state_checked), intArrayOf()),
                intArrayOf(Ui.BLUE, 0xFF9AA3B4.toInt())
            )
        }
        addView(sw)
        setOnClickListener { onToggle(!on) }
    }
}
