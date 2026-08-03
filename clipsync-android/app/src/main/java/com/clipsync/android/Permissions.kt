package com.clipsync.android

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build

/**
 * The one images permission this app asks for, and the versions it is spelled differently on.
 *
 * Kept in one place because Android 14 added a THIRD state: the permission dialog now offers
 * "select photos", which grants READ_MEDIA_VISUAL_USER_SELECTED instead. An app that only checks
 * READ_MEDIA_IMAGES reads that as "denied"; an app that accepts either reads it as "granted" and
 * then silently never sees a screenshot, because partial access shows only hand-picked items.
 * Screenshot sync needs full access, so partial is reported as its own state, not as success.
 */
object Permissions {

    val IMAGES: String = if (Build.VERSION.SDK_INT >= 33) {
        Manifest.permission.READ_MEDIA_IMAGES
    } else {
        Manifest.permission.READ_EXTERNAL_STORAGE
    }

    const val REQ_IMAGES = 101

    fun canReadImages(ctx: Context): Boolean =
        ctx.checkSelfPermission(IMAGES) == PackageManager.PERMISSION_GRANTED

    /** True when the user picked "select photos" — granted, but useless for watching screenshots. */
    fun hasPartialImageAccess(ctx: Context): Boolean =
        Build.VERSION.SDK_INT >= 34 &&
            !canReadImages(ctx) &&
            ctx.checkSelfPermission(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED) ==
            PackageManager.PERMISSION_GRANTED

    fun requestImages(act: Activity) {
        act.requestPermissions(arrayOf(IMAGES), REQ_IMAGES)
    }
}
