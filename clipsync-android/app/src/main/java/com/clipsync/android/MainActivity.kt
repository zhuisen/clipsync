package com.clipsync.android

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject

/**
 * The whole UI: pair, see whether sync is alive, push the clipboard by hand.
 *
 * Plain views rather than Compose on purpose for this first build — the value of the Android
 * client is entirely in the system integration (foreground service, tile, share sheet, clipboard
 * rules), and a Compose toolchain would add build surface without changing any of that. The
 * screen is small enough that hand-built views stay readable, and it can be replaced once the
 * behaviour is settled.
 *
 * Being resumed here is also the app's most reliable moment of clipboard focus, so the activity
 * reads the clipboard on resume — that is what makes "copy on the phone, then open Clipsync" work
 * without any special permission.
 */
class MainActivity : Activity() {

    private lateinit var status: TextView
    private lateinit var pairInput: EditText
    private val handler = Handler(Looper.getMainLooper())

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        // Android 13+ needs this or the foreground-service notification is silently suppressed,
        // which would make a working sync look broken.
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
        }

        val pad = (16 * resources.displayMetrics.density).toInt()
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, pad, pad, pad)
        }

        root.addView(TextView(this).apply {
            text = "Clipsync"
            textSize = 24f
        })

        status = TextView(this).apply {
            text = "…"
            textSize = 15f
            setPadding(0, pad, 0, pad)
        }
        root.addView(status)

        pairInput = EditText(this).apply {
            hint = "输入配对码（如 PX9M6-6SYCH9）"
            setSingleLine(false)
            maxLines = 3
        }
        root.addView(pairInput)

        root.addView(Button(this).apply {
            text = "配对"
            setOnClickListener { doPair() }
        })

        root.addView(Button(this).apply {
            text = "推送剪贴板到其他设备"
            setOnClickListener {
                val ok = ClipboardIo.readAndPush(this@MainActivity)
                Toast.makeText(
                    this@MainActivity,
                    if (ok) "已推送" else "读不到剪贴板（应用需在前台）",
                    Toast.LENGTH_SHORT
                ).show()
            }
        })

        root.addView(Button(this).apply {
            text = "停止同步"
            setOnClickListener { SyncService.stop(this@MainActivity) }
        })

        addView(root)

        // Provisioning without typing a 200-character code on a phone keyboard:
        //   adb shell am start -n com.clipsync.android/.MainActivity -e pair "clipsync1:..."
        // Same validated path as the paste box (Rust does the parsing), just a different way in.
        intent?.getStringExtra("pair")?.let { code -> Thread {
            if (ConfigStore.pair(this, code, "${Build.MANUFACTURER} ${Build.MODEL}".trim())) {
                android.util.Log.i("clipsync", "paired via intent")
                // restart, not start: see SyncService.restart — a live engine on the previous
                // account would survive an apparently successful pairing.
                SyncService.restart(this)
            } else {
                android.util.Log.w("clipsync", "intent pair code rejected")
            }
        }.start() }

        if (ConfigStore.isConfigured(this)) SyncService.start(this)
    }

    private fun addView(root: LinearLayout) {
        setContentView(root, ViewGroup.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT
        ))
        root.gravity = Gravity.TOP
    }

    private fun doPair() {
        val code = pairInput.text.toString().trim()
        if (code.isEmpty()) {
            Toast.makeText(this, "先输入配对码", Toast.LENGTH_SHORT).show()
            return
        }
        val label = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
        // SPAKE2 pairing talks to the relay, so it must not run on the main thread — and it takes
        // long enough (a handshake with a live peer) that the user needs to see it is working.
        status.text = "配对中…"
        Thread {
            val ok = ConfigStore.pair(this, code, label)
            runOnUiThread {
                if (ok) {
                    pairInput.setText("")
                    Toast.makeText(this, "配对成功，正在连接", Toast.LENGTH_SHORT).show()
                    // restart, not start: a running engine would otherwise keep using the old
                    // account and the pairing would appear to succeed while syncing nothing.
                    SyncService.restart(this)
                } else {
                    Toast.makeText(
                        this,
                        "配对失败：请确认桌面端的码仍在 2 分钟有效期内，且两端网络可达",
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

    /**
     * Read the clipboard HERE, not in onResume.
     *
     * Android gates clipboard reads on **window focus**, and onResume fires before the window
     * actually has it — reading there returned null even with the app plainly on screen
     * (measured: `readOk=false` at launch on Android 17). onWindowFocusChanged(true) is the first
     * moment the read is permitted, so this is where "copy on the phone, then open Clipsync"
     * becomes reliable.
     */
    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus && ConfigStore.isConfigured(this)) {
            val ok = ClipboardIo.readAndPush(this)
            android.util.Log.i("clipsync", "window-focus read: readOk=$ok")
        }
    }

    override fun onPause() {
        handler.removeCallbacks(refresh)
        super.onPause()
    }

    private val refresh = object : Runnable {
        override fun run() {
            // Read the clipboard on every tick while this screen is up. It looks redundant, but
            // it is what guarantees the engine ever gets to observe the clipboard at all: the
            // engine starts in "clipboard unknown, therefore protected" mode, and until a read
            // succeeds every clip arriving from the desktop is filed history-only — the phone
            // looks like it is syncing (connected, listed in the roster) while nothing lands.
            // Only a focused window may read, so the app being open is precisely the opportunity.
            // Cheap: unchanged content does not bump the engine's counter.
            if (ConfigStore.isConfigured(this@MainActivity)) ClipboardIo.readAndPush(this@MainActivity)
            status.text = describeStatus()
            handler.postDelayed(this, 1000)
        }
    }

    private fun describeStatus(): String {
        if (!ConfigStore.isConfigured(this)) return "未配对 — 在桌面端生成配对码并粘贴到上面"
        val st = try {
            JSONObject(NativeBridge.nativeStatus())
        } catch (e: Exception) {
            return "状态不可用"
        }
        if (!st.optBoolean("running")) return "同步未运行"
        val devs = st.optJSONArray("devices")
        val names = ArrayList<String>()
        if (devs != null) for (i in 0 until devs.length()) {
            val d = devs.getJSONObject(i)
            if (d.optBoolean("online")) names.add(d.optString("label"))
        }
        val head = when (st.optInt("conn")) {
            2 -> if (names.size > 1) "已同步 · ${names.size} 台设备" else "已同步"
            1 -> "连接中…"
            else -> "离线"
        }
        val latest = st.optString("latest").takeIf { it.isNotBlank() }
        return buildString {
            append(head)
            if (names.isNotEmpty()) append("\n在线：").append(names.joinToString("、"))
            if (latest != null) append("\n最新：").append(if (latest.length > 60) latest.take(60) + "…" else latest)
        }
    }
}
