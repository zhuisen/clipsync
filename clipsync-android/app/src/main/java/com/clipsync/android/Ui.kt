package com.clipsync.android

import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.TextView

/**
 * The app's visual vocabulary, in one place.
 *
 * These are the desktop's D2 tokens — dark glass panels, brand blue #0a84ff, green for online —
 * so the phone reads as the same product rather than a different one that happens to sync. Built
 * with plain views and programmatic drawables on purpose: the value of the Android client is its
 * system integration, and adding a Compose toolchain would buy styling we can express in a few
 * helpers anyway.
 */
object Ui {
    const val BG = 0xFF0D0F14.toInt()
    const val CARD = 0xFF161A22.toInt()
    const val CARD_BORDER = 0xFF243044.toInt()
    const val BLUE = 0xFF0A84FF.toInt()
    const val GREEN = 0xFF28C840.toInt()
    const val RED = 0xFFFF5F57.toInt()
    const val TEXT = 0xFFFFFFFF.toInt()
    const val TEXT_SUB = 0xFF8A93A6.toInt()
    const val TEXT_DIM = 0xFF5C6478.toInt()

    fun dp(ctx: Context, v: Int): Int = TypedValue.applyDimension(
        TypedValue.COMPLEX_UNIT_DIP, v.toFloat(), ctx.resources.displayMetrics
    ).toInt()

    /** A dark rounded panel with a faint blue-ish border — the desktop's card. */
    fun card(ctx: Context, fill: Int = CARD, stroke: Int = CARD_BORDER): GradientDrawable =
        GradientDrawable().apply {
            setColor(fill)
            cornerRadius = dp(ctx, 14).toFloat()
            setStroke(dp(ctx, 1), stroke)
        }

    fun pill(ctx: Context, fill: Int): GradientDrawable = GradientDrawable().apply {
        setColor(fill)
        cornerRadius = dp(ctx, 999).toFloat()
    }

    fun column(ctx: Context, padDp: Int = 0): LinearLayout = LinearLayout(ctx).apply {
        orientation = LinearLayout.VERTICAL
        val p = dp(ctx, padDp)
        setPadding(p, p, p, p)
    }

    fun text(
        ctx: Context, s: CharSequence, size: Float = 14f, color: Int = TEXT,
        bold: Boolean = false, topDp: Int = 0
    ): TextView = TextView(ctx).apply {
        text = s
        textSize = size
        setTextColor(color)
        if (bold) setTypeface(typeface, android.graphics.Typeface.BOLD)
        if (topDp > 0) {
            (layoutParams as? ViewGroup.MarginLayoutParams)?.topMargin = dp(ctx, topDp)
        }
    }

    /** A filled action button. Plain TextView so the styling is ours, not the platform theme's. */
    fun button(ctx: Context, label: String, primary: Boolean = false, onClick: () -> Unit): TextView =
        TextView(ctx).apply {
            text = label
            textSize = 15f
            gravity = Gravity.CENTER
            setTextColor(if (primary) Color.WHITE else BLUE)
            background = card(ctx, if (primary) BLUE else CARD, if (primary) BLUE else BLUE)
            val h = dp(ctx, 12)
            setPadding(h, h, h, h)
            isClickable = true
            setOnClickListener { onClick() }
        }

    fun spacer(ctx: Context, h: Int): View = View(ctx).apply {
        layoutParams = LinearLayout.LayoutParams(1, dp(ctx, h))
    }

    fun rowParams(ctx: Context, topDp: Int = 10): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT
        ).apply { topMargin = dp(ctx, topDp) }
}
