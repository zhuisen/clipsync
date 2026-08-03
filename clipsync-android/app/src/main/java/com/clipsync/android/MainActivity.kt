package com.clipsync.android

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject

/**
 * Pair, see whether sync is alive, browse what came across, push the clipboard by hand.
 *
 * Styled to the desktop's D2 vocabulary (see [Ui]) so the two clients read as one product. Plain
 * views rather than Compose: what makes the Android client valuable is its system integration —
 * foreground service, tile, share sheet, clipboard rules — none of which a UI toolkit changes.
 *
 * Being on screen is also the app's one reliable moment of clipboard focus, so this screen reads
 * the clipboard while it is up. That is functional, not cosmetic: a backgrounded app may not read
 * at all, so this is the window in which content copied ON the phone can get out.
 */
class MainActivity : Activity() {

    private lateinit var statusTitle: TextView
    private lateinit var statusSub: TextView
    private lateinit var statusDot: TextView
    private lateinit var pairCard: LinearLayout
    private lateinit var historyBox: LinearLayout
    private lateinit var tabsRow: LinearLayout
    private lateinit var filterRow: LinearLayout
    private var tab = "clip"      // clip | stash | devices | settings
    private var clipFilter = "all" // all | pinned | text | url
    private lateinit var pairInput: EditText
    private val handler = Handler(Looper.getMainLooper())
    private var lastRenderSig: String? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        // Android 13+ silently suppresses the foreground-service notification without this,
        // which makes working sync look broken.
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
        }

        val root = Ui.column(this, 18).apply { setBackgroundColor(Ui.BG) }

        root.addView(Ui.text(this, "Clipsync", 26f, Ui.TEXT, bold = true))
        root.addView(Ui.text(this, "跨设备端到端加密剪贴板", 13f, Ui.TEXT_DIM)
            .also { it.layoutParams = Ui.rowParams(this, 2) })

        // ---- status card ----
        val status = Ui.column(this, 16).apply {
            background = Ui.card(this@MainActivity)
            layoutParams = Ui.rowParams(this@MainActivity, 18)
        }
        val statusRow = LinearLayout(this).apply { gravity = Gravity.CENTER_VERTICAL }
        statusDot = TextView(this).apply {
            background = Ui.pill(this@MainActivity, Ui.TEXT_DIM)
            layoutParams = LinearLayout.LayoutParams(
                Ui.dp(this@MainActivity, 9), Ui.dp(this@MainActivity, 9)
            ).apply { rightMargin = Ui.dp(this@MainActivity, 9) }
        }
        statusTitle = Ui.text(this, "…", 18f, Ui.TEXT, bold = true)
        statusRow.addView(statusDot)
        statusRow.addView(statusTitle)
        status.addView(statusRow)
        statusSub = Ui.text(this, "", 13f, Ui.TEXT_SUB)
            .also { it.layoutParams = Ui.rowParams(this, 6) }
        status.addView(statusSub)
        root.addView(status)

        // ---- pairing card (hidden once paired) ----
        pairCard = Ui.column(this, 16).apply {
            background = Ui.card(this@MainActivity)
            layoutParams = Ui.rowParams(this@MainActivity, 14)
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
        root.addView(pairCard)

        root.addView(Ui.button(this, "推送本机剪贴板到其他设备") {
            val ok = ClipboardIo.readAndPush(this)
            toast(if (ok) "已推送" else "读不到剪贴板（需应用在前台）")
        }.also { it.layoutParams = Ui.rowParams(this, 14) })

        // ---- section tabs (the desktop's sidebar, flattened for a phone) ----
        tabsRow = LinearLayout(this).apply { layoutParams = Ui.rowParams(this@MainActivity, 18) }
        root.addView(tabsRow)

        // Sub-filters for the clipboard section, mirroring the desktop's 全部/置顶/文本/链接.
        filterRow = LinearLayout(this).apply { layoutParams = Ui.rowParams(this@MainActivity, 10) }
        root.addView(filterRow)

        historyBox = Ui.column(this, 0)
            .apply { layoutParams = Ui.rowParams(this@MainActivity, 8) }
        root.addView(historyBox)

        val scroller = ScrollView(this).apply {
            setBackgroundColor(Ui.BG)
            // Without this the pairing EditText grabs focus on creation and the ScrollView jumps
            // to it, hiding the header and the top of the status card — the screen opens looking
            // like it is missing its first rows.
            isFocusableInTouchMode = true
            descendantFocusability = ViewGroup.FOCUS_BEFORE_DESCENDANTS
            addView(
                root, ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT
                )
            )
        }
        // Dropping the ActionBar makes the window edge-to-edge, so without insets the header
        // draws underneath the clock and status icons. Pad by the real system-bar insets rather
        // than a guessed constant — the cutout and gesture bar differ per device.
        scroller.setOnApplyWindowInsetsListener { v, insets ->
            val bars = insets.getInsets(android.view.WindowInsets.Type.systemBars())
            v.setPadding(0, bars.top, 0, bars.bottom)
            insets
        }
        setContentView(scroller)

        // Provisioning without typing a long code by hand:
        //   adb shell am start -n com.clipsync.android/.MainActivity -e pair "<code>"
        intent?.getStringExtra("pair")?.let { code ->
            Thread {
                if (ConfigStore.pair(this, code, deviceLabel())) {
                    android.util.Log.i("clipsync", "paired via intent")
                    // restart, not start: a live engine would keep using the previous account.
                    SyncService.restart(this)
                } else {
                    android.util.Log.w("clipsync", "intent pair code rejected")
                }
            }.start()
        }

        if (ConfigStore.isConfigured(this)) SyncService.start(this)
    }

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
        handler.post(refresh)
    }

    override fun onPause() {
        handler.removeCallbacks(refresh)
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        // Reads are gated on window FOCUS, which arrives after onResume — reading there returned
        // null even with the app plainly on screen.
        if (hasFocus && ConfigStore.isConfigured(this)) ClipboardIo.readAndPush(this)
    }

    private val refresh = object : Runnable {
        override fun run() {
            if (ConfigStore.isConfigured(this@MainActivity)) {
                ClipboardIo.readAndPush(this@MainActivity)
            }
            render()
            handler.postDelayed(this, 1000)
        }
    }

    private fun render() {
        val configured = ConfigStore.isConfigured(this)
        pairCard.visibility = if (configured) View.GONE else View.VISIBLE
        if (!configured) {
            statusDot.background = Ui.pill(this, Ui.TEXT_DIM)
            statusTitle.text = "未配对"
            statusSub.text = "在桌面端生成配对码并输入下方"
            historyBox.removeAllViews()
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
            statusSub.text = "重新打开应用即可恢复"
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
                statusSub.text = if (online.isNotEmpty()) "在线：" + online.joinToString("、") else ""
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
        renderTabs()
        renderSection()
    }

    private fun tabChip(label: String, key: String, current: String, onPick: (String) -> Unit): TextView =
        Ui.text(this, label, 13.5f, if (key == current) Ui.TEXT else Ui.TEXT_DIM,
            bold = key == current).apply {
            background = Ui.card(
                this@MainActivity,
                if (key == current) 0xFF1B2433.toInt() else 0xFF12161D.toInt(),
                if (key == current) Ui.BLUE else Ui.CARD_BORDER
            )
            val h = Ui.dp(this@MainActivity, 9)
            setPadding(h + 4, h, h + 4, h)
            (layoutParams as? ViewGroup.MarginLayoutParams)?.rightMargin = Ui.dp(this@MainActivity, 6)
            setOnClickListener { onPick(key); lastRenderSig = null; renderTabs(); renderSection() }
        }

    private fun renderTabs() {
        tabsRow.removeAllViews()
        val tabs = listOf("clip" to "剪贴板", "stash" to "收纳箱", "devices" to "设备", "settings" to "设置")
        for ((k, label) in tabs) {
            val chip = tabChip(label, k, tab) { tab = it }
            chip.layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { rightMargin = Ui.dp(this@MainActivity, 6) }
            tabsRow.addView(chip)
        }
        filterRow.visibility = if (tab == "clip") View.VISIBLE else View.GONE
        if (tab != "clip") return
        filterRow.removeAllViews()
        for ((k, label) in listOf("all" to "全部", "pinned" to "置顶", "text" to "文本",
            "url" to "链接", "img" to "图片")) {
            val chip = tabChip(label, k, clipFilter) { clipFilter = it }
            chip.layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { rightMargin = Ui.dp(this@MainActivity, 6) }
            filterRow.addView(chip)
        }
    }

    private fun renderSection() {
        // Rebuilding identical content every second would steal touch focus mid-tap.
        val sig = when (tab) {
            "clip" -> "clip:" + clipFilter + ":" + NativeBridge.nativeHistory().hashCode()
            "stash" -> "stash:" + NativeBridge.nativeStashList().hashCode()
            "devices" -> "dev:" + NativeBridge.nativeStatus().hashCode() + ConfigStore.hiddenDevices(this).hashCode()
            else -> "set:" + NativeBridge.nativeGetFlags().hashCode()
        }
        if (sig == lastRenderSig) return
        lastRenderSig = sig

        historyBox.removeAllViews()
        val redraw = { lastRenderSig = null }
        when (tab) {
            "clip" -> Sections.clipboard(this, historyBox, clipFilter, redraw)
            "stash" -> Sections.stash(this, historyBox, redraw)
            "devices" -> Sections.devices(this, historyBox, redraw)
            else -> Sections.settings(this, historyBox, redraw)
        }
    }

}
