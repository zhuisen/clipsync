package com.clipsync.android

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject

/**
 * The app's one screen, laid out the way Android lays out apps.
 *
 * Top-level sections live in a bottom navigation bar rather than a row of chips, and the primary
 * action (push this phone's clipboard) is a FAB — those are the platform's conventions for
 * exactly this shape of app, and the earlier chip row was the desktop sidebar translated
 * literally. Colours stay on the desktop's D2 palette so the two clients still read as one
 * product; the *structure* is what becomes native.
 *
 * Being on screen is also the app's one reliable moment of clipboard focus, so this screen reads
 * the clipboard while it is up. That is functional, not cosmetic: a backgrounded app may not read
 * at all, so this is the window in which content copied ON the phone can get out.
 */
class MainActivity : Activity() {

    private companion object {
        const val REQ_PICK_FILE = 200
    }

    private lateinit var statusTitle: TextView
    private lateinit var statusSub: TextView
    private lateinit var statusDot: TextView
    private lateinit var pairCard: LinearLayout
    private lateinit var contentBox: LinearLayout
    private lateinit var filterRow: LinearLayout
    private lateinit var navBar: LinearLayout
    private lateinit var fab: View
    private lateinit var pairInput: EditText

    private val handler = Handler(Looper.getMainLooper())
    private var tab = "clip"          // clip | stash | devices | settings
    private var clipFilter = "all"    // all | pinned | text | url | img
    private var lastRenderSig: String? = null

    private val tabs = listOf(
        Triple("clip", "剪贴板", R.drawable.ic_clipboard),
        Triple("stash", "收纳箱", R.drawable.ic_inbox),
        Triple("devices", "设备", R.drawable.ic_devices),
        Triple("settings", "设置", R.drawable.ic_settings),
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        // Android 13+ silently suppresses the foreground-service notification without this,
        // which makes working sync look broken.
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
        }

        val root = FrameLayout(this).apply { setBackgroundColor(Ui.BG) }
        val column = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }

        column.addView(buildHeader())
        val scroller = ScrollView(this).apply {
            // The pairing field would otherwise take focus on creation and scroll the header off.
            isFocusableInTouchMode = true
            descendantFocusability = ViewGroup.FOCUS_BEFORE_DESCENDANTS
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f
            )
            addView(buildScrollBody())
        }
        column.addView(scroller)
        navBar = buildNavBar()
        column.addView(navBar)
        root.addView(column)

        fab = buildFab()
        root.addView(fab)

        // No ActionBar means the window is edge-to-edge, so pad by the real system-bar insets
        // rather than a guessed constant — cutout and gesture-bar heights differ per device.
        root.setOnApplyWindowInsetsListener { v, insets ->
            val bars = insets.getInsets(android.view.WindowInsets.Type.systemBars())
            v.setPadding(0, bars.top, 0, bars.bottom)
            insets
        }
        setContentView(root)

        // Provisioning without typing a long code by hand:
        //   adb shell am start -n com.clipsync.android/.MainActivity -e pair "<code>"
        intent?.getStringExtra("pair")?.let { code ->
            Thread {
                if (ConfigStore.pair(this, code, deviceLabel())) {
                    android.util.Log.i("clipsync", "paired via intent")
                    SyncService.restart(this)
                } else {
                    android.util.Log.w("clipsync", "intent pair code rejected")
                }
            }.start()
        }

        applyTabExtra()

        if (ConfigStore.isConfigured(this)) SyncService.start(this)
    }

    /**
     * Honour the tab the launcher asked for (the status widget's 收纳箱 tile).
     *
     * Also called from [onNewIntent]: when the activity is already in the back stack, onCreate does
     * NOT run again and `getIntent()` still returns the intent it was first started with, so a
     * tab set only here would silently be ignored on every tap after the first.
     */
    private fun applyTabExtra() {
        intent?.getStringExtra("tab")?.takeIf { it == "stash" }?.let { tab = it }
    }

    override fun onNewIntent(newIntent: Intent?) {
        super.onNewIntent(newIntent)
        setIntent(newIntent)
        applyTabExtra()
        renderNav()
        renderSection()
    }

    // ---- layout ------------------------------------------------------------------------

    private fun buildHeader(): LinearLayout {
        val head = Ui.column(this, 0).apply {
            setPadding(Ui.dp(this@MainActivity, 16), Ui.dp(this@MainActivity, 12),
                Ui.dp(this@MainActivity, 16), Ui.dp(this@MainActivity, 12))
        }
        head.addView(Ui.text(this, "Clipsync", 24f, Ui.TEXT, bold = true))

        val row = LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = Ui.rowParams(this@MainActivity, 6)
        }
        statusDot = TextView(this).apply {
            background = Ui.pill(this@MainActivity, Ui.TEXT_DIM)
            layoutParams = LinearLayout.LayoutParams(
                Ui.dp(this@MainActivity, 8), Ui.dp(this@MainActivity, 8)
            ).apply { rightMargin = Ui.dp(this@MainActivity, 8) }
        }
        statusTitle = Ui.text(this, "…", 14f, Ui.TEXT)
        row.addView(statusDot)
        row.addView(statusTitle)
        head.addView(row)
        statusSub = Ui.text(this, "", 12f, Ui.TEXT_DIM)
            .also { it.layoutParams = Ui.rowParams(this, 2) }
        head.addView(statusSub)
        return head
    }

    private fun buildScrollBody(): LinearLayout {
        val body = Ui.column(this, 0).apply {
            setPadding(Ui.dp(this@MainActivity, 16), 0, Ui.dp(this@MainActivity, 16),
                // Room for the FAB so the last row is never trapped underneath it.
                Ui.dp(this@MainActivity, 88))
        }

        pairCard = Ui.column(this, 16).apply {
            background = Ui.card(this@MainActivity)
            layoutParams = Ui.rowParams(this@MainActivity, 4)
        }
        pairCard.addView(Ui.text(this, "配对新设备", 15f, Ui.TEXT, bold = true))
        pairCard.addView(Ui.text(this, "在桌面端点「生成配对码」，2 分钟内输入下方", 12.5f, Ui.TEXT_DIM)
            .also { it.layoutParams = Ui.rowParams(this, 4) })
        pairInput = EditText(this).apply {
            hint = "配对码（如 PX9M6-6SYCH9）"
            setHintTextColor(Ui.TEXT_DIM)
            setTextColor(Ui.TEXT)
            textSize = 16f
            background = Ui.card(this@MainActivity, 0xFF0F131A.toInt(), Ui.CARD_BORDER)
            val p = Ui.dp(this@MainActivity, 12)
            setPadding(p, p, p, p)
            setSingleLine()
            layoutParams = Ui.rowParams(this@MainActivity, 10)
        }
        pairCard.addView(pairInput)
        pairCard.addView(Ui.button(this, "配对", primary = true) { doPair() }
            .also { it.layoutParams = Ui.rowParams(this, 10) })
        body.addView(pairCard)

        filterRow = LinearLayout(this).apply { layoutParams = Ui.rowParams(this@MainActivity, 4) }
        body.addView(filterRow)

        contentBox = Ui.column(this, 0)
            .apply { layoutParams = Ui.rowParams(this@MainActivity, 8) }
        body.addView(contentBox)
        return body
    }

    /**
     * Material-style bottom navigation: 80dp tall, icon in a pill-shaped active indicator with the
     * label beneath. Hand-built because pulling in the Material Components library would drag a
     * theme system in with it for one component.
     */
    private fun buildNavBar(): LinearLayout = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        setBackgroundColor(0xFF11151C.toInt())
        layoutParams = LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, Ui.dp(this@MainActivity, 76)
        )
    }

    private fun renderNav() {
        navBar.removeAllViews()
        for ((key, label, icon) in tabs) {
            val active = key == tab
            val item = Ui.column(this, 0).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f)
                setPadding(0, Ui.dp(this@MainActivity, 12), 0, 0)
                setOnClickListener {
                    tab = key
                    lastRenderSig = null
                    renderNav()
                    renderSection()
                }
            }
            // The active indicator is the pill behind the icon — Material's way of showing the
            // current destination without colouring the whole item.
            val indicator = FrameLayout(this).apply {
                background = if (active) Ui.pill(this@MainActivity, 0xFF19335C.toInt()) else null
                layoutParams = LinearLayout.LayoutParams(
                    Ui.dp(this@MainActivity, 56), Ui.dp(this@MainActivity, 30)
                )
            }
            indicator.addView(ImageView(this).apply {
                setImageResource(icon)
                setColorFilter(if (active) Ui.BLUE else Ui.TEXT_DIM)
                layoutParams = FrameLayout.LayoutParams(
                    Ui.dp(this@MainActivity, 22), Ui.dp(this@MainActivity, 22)
                ).apply { gravity = Gravity.CENTER }
            })
            item.addView(indicator)
            item.addView(Ui.text(this, label, 11.5f,
                if (active) Ui.TEXT else Ui.TEXT_DIM, bold = active).apply {
                // WRAP_CONTENT, not the row helper: a MATCH_PARENT label fills the cell and its
                // text then hugs the left edge instead of sitting under its icon.
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { topMargin = Ui.dp(this@MainActivity, 4) }
            })
            navBar.addView(item)
        }
    }

    /**
     * Primary action as a FAB, floating clear of the nav bar.
     *
     * Shown on the clipboard tab only. A FAB names the one main action of the screen it sits on;
     * a permanently-present one would sit over the settings list promising something unrelated to
     * it (and, as first built, literally covering the pairing rows).
     */
    private fun buildFab(): View = FrameLayout(this).apply {
        visibility = View.VISIBLE
        val size = Ui.dp(this@MainActivity, 56)
        layoutParams = FrameLayout.LayoutParams(size, size).apply {
            gravity = Gravity.BOTTOM or Gravity.END
            rightMargin = Ui.dp(this@MainActivity, 16)
            bottomMargin = Ui.dp(this@MainActivity, 92) // above the 76dp nav bar
        }
        background = Ui.pill(this@MainActivity, Ui.BLUE)
        elevation = Ui.dp(this@MainActivity, 6).toFloat()
        addView(ImageView(this@MainActivity).apply {
            setImageResource(R.drawable.ic_send)
            setColorFilter(Color.WHITE)
            layoutParams = FrameLayout.LayoutParams(
                Ui.dp(this@MainActivity, 24), Ui.dp(this@MainActivity, 24)
            ).apply { gravity = Gravity.CENTER }
        })
        setOnClickListener {
            val ok = ClipboardIo.readAndPush(this@MainActivity)
            toast(if (ok) "已推送本机剪贴板" else "读不到剪贴板（需应用在前台）")
        }
    }

    /** Open the system file picker; the result lands in [onActivityResult]. */
    fun pickFile() {
        val i = Intent(Intent.ACTION_OPEN_DOCUMENT)
            .addCategory(Intent.CATEGORY_OPENABLE)
            .setType("*/*")
        try {
            startActivityForResult(i, REQ_PICK_FILE)
        } catch (e: Exception) {
            toast("这台设备没有文件选择器")
        }
    }

    @Deprecated("startActivityForResult is the shortest path here; no androidx in this app")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_PICK_FILE || resultCode != RESULT_OK) return
        val uri = data?.data ?: return
        // Staged on this thread, while the picker's grant is still ours — the same rule the share
        // sheet taught us. Small files only in practice; the copy is bounded by MAX_BYTES.
        val staged = StashIo.stage(this, uri)
        if (staged == null) {
            toast("这个文件读不出来，或超过 100MB")
            return
        }
        SyncService.pushFile(this, staged.path, staged.name, staged.mime)
        toast("正在发送 ${staged.name}")
        renderSection()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int, permissions: Array<out String>, grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != Permissions.REQ_IMAGES) return
        if (Permissions.canReadImages(this)) {
            SyncService.restart(this)
            toast("截图会自动同步了")
        } else {
            // The switch was flipped on in anticipation; undo it so the UI matches reality.
            ConfigStore.setFlag(this, "sync_screenshots", false)
            toast(
                if (Permissions.hasPartialImageAccess(this)) "需要「允许全部」才能看到新截图"
                else "没有照片权限，截图同步已关闭"
            )
        }
        renderSection()
    }

    // ---- behaviour ---------------------------------------------------------------------

    private fun deviceLabel() = "${Build.MANUFACTURER} ${Build.MODEL}".trim()

    private fun toast(s: String) = Toast.makeText(this, s, Toast.LENGTH_SHORT).show()

    private fun doPair() {
        val code = pairInput.text.toString().trim()
        if (code.isEmpty()) {
            toast("先输入配对码")
            return
        }
        statusTitle.text = "配对中…"
        // SPAKE2 pairing talks to the relay: off the main thread, or it throws
        // NetworkOnMainThreadException and looks like yet another invalid code.
        Thread {
            val ok = ConfigStore.pair(this, code, deviceLabel())
            runOnUiThread {
                if (ok) {
                    pairInput.setText("")
                    toast("配对成功，正在连接")
                    // restart, not start: a live engine would keep using the previous account.
                    SyncService.restart(this)
                } else {
                    Toast.makeText(
                        this, "配对失败：确认码仍在 2 分钟有效期内，且两端网络可达",
                        Toast.LENGTH_LONG
                    ).show()
                }
            }
        }.start()
    }

    override fun onResume() {
        super.onResume()
        applyTabExtra()

        SyncService.clearRefused(this)
        if (ConfigStore.isConfigured(this)) SyncService.start(this)
        renderNav()
        handler.post(refresh)
    }

    override fun onPause() {
        handler.removeCallbacks(refresh)
        super.onPause()
    }

    /**
     * Leaving the app is exactly when the user is about to look at the home screen, so leave the
     * widget's cache fresh. Without this, adding a widget shows an empty one until the service's
     * next refresh — or forever, if 后台运行 is off and the service is about to be stopped below.
     */
    private fun refreshWidget() {
        if (!WidgetData.isPlaced(this)) return
        try {
            val st = org.json.JSONObject(NativeBridge.nativeStatus())
            WidgetData.refresh(
                this, NativeBridge.nativeHistory(), statusTitle.text.toString(),
                st.optInt("conn") == 2,
                org.json.JSONArray(NativeBridge.nativeStashList()).length()
            )
        } catch (e: Exception) {
            android.util.Log.w("clipsync", "widget refresh failed: ${e.message}")
        }
    }

    override fun onStop() {
        // With background sync off, leaving the app must actually stop the engine — otherwise
        // "off" would only remove the notification while the connection kept draining battery,
        // which is the opposite of what the switch promises.
        if (ConfigStore.isConfigured(this) && !ConfigStore.backgroundRun(this)) {
            SyncService.stop(this)
        }
        super.onStop()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        // Reads are gated on window FOCUS, which arrives after onResume — reading there returned
        // null even with the app plainly on screen.
        if (hasFocus && ConfigStore.isConfigured(this)) ClipboardIo.readAndPush(this)
    }

    private val refresh = object : Runnable {
        override fun run() {
            // Functional, not decorative: only a focused app may read, so this is the window in
            // which content copied on the phone can be picked up at all.
            if (ConfigStore.isConfigured(this@MainActivity)) {
                ClipboardIo.readAndPush(this@MainActivity)
            }
            renderStatus()
            renderSection()
            handler.postDelayed(this, 1000)
        }
    }

    private fun renderStatus() {
        val configured = ConfigStore.isConfigured(this)
        pairCard.visibility = if (configured) View.GONE else View.VISIBLE
        if (!configured) {
            statusDot.background = Ui.pill(this, Ui.TEXT_DIM)
            statusTitle.text = "未配对"
            statusSub.text = "在桌面端生成配对码并输入下方"
            return
        }
        val st = try {
            JSONObject(NativeBridge.nativeStatus())
        } catch (e: Exception) {
            return
        }
        if (!st.optBoolean("running")) {
            statusDot.background = Ui.pill(this, Ui.RED)
            statusTitle.text = "同步未运行"
            statusSub.text = ""
            return
        }
        val devs = st.optJSONArray("devices")
        val online = ArrayList<String>()
        if (devs != null) for (i in 0 until devs.length()) {
            val d = devs.getJSONObject(i)
            if (d.optBoolean("online")) online.add(d.optString("label"))
        }
        when (st.optInt("conn")) {
            2 -> {
                statusDot.background = Ui.pill(this, Ui.GREEN)
                // Same wording as the desktop's status pill.
                statusTitle.text = if (online.size > 1) "已同步 · ${online.size} 台设备" else "已同步"
                statusSub.text = if (online.isNotEmpty()) online.joinToString("、") else ""
            }
            1 -> {
                statusDot.background = Ui.pill(this, Ui.BLUE)
                statusTitle.text = "连接中…"
                statusSub.text = ""
            }
            else -> {
                statusDot.background = Ui.pill(this, Ui.RED)
                statusTitle.text = "离线"
                statusSub.text = "正在自动重连"
            }
        }
    }

    private fun renderSection() {
        fab.visibility = if (tab == "clip") View.VISIBLE else View.GONE
        filterRow.visibility = if (tab == "clip") View.VISIBLE else View.GONE

        val sig = when (tab) {
            "clip" -> "clip:$clipFilter:" + NativeBridge.nativeHistory().hashCode()
            "stash" -> "stash:" + NativeBridge.nativeStashList().hashCode()
            "devices" -> "dev:" + NativeBridge.nativeStatus().hashCode() +
                ConfigStore.hiddenDevices(this).hashCode()
            else -> "set:" + NativeBridge.nativeGetFlags().hashCode() +
                ConfigStore.backgroundRun(this) + ConfigStore.autoApply(this)
        }
        // Rebuilding identical content every second would steal touch focus mid-tap.
        if (sig == lastRenderSig) return
        lastRenderSig = sig

        if (tab == "clip") renderFilters()
        contentBox.removeAllViews()
        val redraw = { lastRenderSig = null }
        when (tab) {
            "clip" -> Sections.clipboard(this, contentBox, clipFilter, redraw)
            "stash" -> Sections.stash(this, contentBox, redraw)
            "devices" -> Sections.devices(this, contentBox, redraw)
            else -> Sections.settings(this, contentBox, redraw)
        }
    }

    private fun renderFilters() {
        filterRow.removeAllViews()
        val filters = listOf(
            "all" to "全部", "pinned" to "置顶", "text" to "文本", "url" to "链接", "img" to "图片"
        )
        for ((k, label) in filters) {
            val on = k == clipFilter
            filterRow.addView(
                Ui.text(this, label, 12.5f, if (on) Ui.TEXT else Ui.TEXT_DIM, bold = on).apply {
                    background = Ui.card(
                        this@MainActivity,
                        if (on) 0xFF19335C.toInt() else 0xFF12161D.toInt(),
                        if (on) Ui.BLUE else Ui.CARD_BORDER
                    )
                    val h = Ui.dp(this@MainActivity, 7)
                    setPadding(h + 6, h, h + 6, h)
                    layoutParams = LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT
                    ).apply { rightMargin = Ui.dp(this@MainActivity, 6) }
                    setOnClickListener {
                        clipFilter = k
                        lastRenderSig = null
                        renderSection()
                    }
                })
        }
    }
}
