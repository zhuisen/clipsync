package com.clipsync.android

/**
 * The only door between Kotlin and the Rust sync engine (`libclipsync_jni.so`).
 *
 * Calls go **one way — Kotlin into Rust**. The engine never calls back into the JVM, so there is
 * no thread-attachment dance and no callback that can fire after the service is gone. Android's
 * clipboard rules make this natural rather than restrictive: since API 29 a background app cannot
 * read the clipboard at all, so reads only ever happen when *Android* hands us a moment of focus,
 * and that is exactly when Kotlin is the one running.
 *
 * The signatures here must match the exported symbols in clipsync-jni byte for byte; JNI binds at
 * runtime, so a rename that compiles fine crashes on the device instead.
 */
object NativeBridge {
    init {
        System.loadLibrary("clipsync_jni")
    }

    /**
     * Start the engine. [configJson] mirrors the desktop `config.json`
     * (relay/account/token/group_key/device/device_uuid); [filesDir] is app-private storage where
     * the anti-replay watermark lives, since Android has no `~/.config`.
     * Returns false on a malformed config or when an engine is already running.
     */
    external fun nativeStart(configJson: String, filesDir: String): Boolean

    /** Stop the engine and release its runtime. Safe when nothing is running. */
    external fun nativeStop()

    /**
     * Report a clipboard read. [readOk] = false means "could not read" (we were in the
     * background) which is NOT "the clipboard is empty" — the engine keeps its last known content
     * and retries instead of broadcasting a phantom deletion.
     */
    external fun nativePushClipboard(text: String?, markerHex: String?, readOk: Boolean)

    /**
     * Poll for content the engine wants placed on the clipboard.
     * Returns `{"text":..,"marker":"<32 hex>","sensitive":bool}` or null when there is nothing.
     */
    external fun nativeTakePendingWrite(): String?

    /** Confirm the write actually landed, so the echo we observe is recognised as our own. */
    external fun nativeConfirmWrite(text: String, markerHex: String)

    /** `{"running":bool,"conn":0|1|2,"devices":[{label,online}],"latest":String?}` for the UI. */
    external fun nativeStatus(): String

    /**
     * Turn a `clipsync1:` pair code into a ready-to-store config (minting this phone's persistent
     * `device_uuid`), or null if the code is malformed — the reason lands in logcat.
     *
     * Parsed in Rust rather than here on purpose: the blob carries the E2EE `group_key`, the
     * desktop already owns one implementation of the format, and a second hand-written parser for
     * that particular value is exactly the kind of duplication that drifts.
     */
    external fun nativeImportPairCode(code: String, deviceLabel: String): String?

    /**
     * Join a sync group with the SHORT code the desktop displays (`PX9M6-6SYCH9`, 2 min TTL).
     * This is the primary pairing path — the code carries no key material, the group_key arrives
     * over a SPAKE2 handshake. **Blocking network call: never invoke on the main thread.**
     * Returns config JSON, or null with the reason in logcat.
     */
    external fun nativePairJoin(code: String, deviceLabel: String): String?

    /** History, newest first: `[{"text","from_self","ts","pinned","fp"}]`. */
    external fun nativeHistory(): String

    /**
     * Put a history entry back on the clipboard. Identified by content fingerprint, not index —
     * the list re-sorts and trims underneath the UI, and an index would act on the wrong row.
     */
    external fun nativeCopyItem(fp: String): Boolean

    /** Pin / unpin. Pinned entries survive the retention cap and autoclean. */
    external fun nativeTogglePin(fp: String)

    /** Drop all history, pinned included. */
    external fun nativeClearHistory()

    /** Shared-files inbox: `[{"id","name","mime","size","origin","ts","status"}]` (no bytes). */
    external fun nativeStashList(): String

    /** Write one stash item to [destPath]. Kotlin picks the destination (MediaStore/SAF). */
    external fun nativeStashSave(id: String, destPath: String): Boolean

    /** Put a file into the stash. Rust reads the path itself, so no file ever lands on the JVM heap. */
    /** Flush clipboard history to disk without stopping the engine. */
    external fun nativeSaveHistory()

    external fun nativeStashAdd(path: String, name: String, mime: String): Boolean

    /** Drop a stash item locally (same semantics as the desktop's delete). */
    external fun nativeStashDelete(id: String): Boolean

    /** `{"paused","image_sync","retention","autoclean_7d","version"}`. */
    external fun nativeGetFlags(): String

    /** Apply only the keys present, so the UI can send one toggle at a time. */
    external fun nativeSetFlags(patchJson: String)

    /**
     * Start hosting a pairing so another device can join with a short code. Returns immediately;
     * poll [nativePairHostState], because hosting runs until a guest joins or the code expires
     * and a blocking call would freeze the UI.
     */
    external fun nativePairHostStart(configJson: String): Boolean

    /** `{"state":"idle|waiting|paired|failed","code":..,"error":..}` */
    external fun nativePairHostState(): String

    /**
     * Report an IMAGE read from the clipboard, handed over as a file path — a screenshot is
     * several MB and copying that through JNI on every observation would be paid on every poll.
     */
    external fun nativePushClipboardImage(pngPath: String, markerHex: String?)
}
