package io.github.pablosoage.glidedesk

import android.view.Surface

/** One remote desktop session, backed by the Rust core (crates/android). */
class NativeSession private constructor(private var handle: Long, val lowLatency: Boolean) {

    enum class State { CONNECTING, CONNECTED, ENDED, FAILED }

    val state: State
        get() = when (nativeState(handle)) {
            0 -> State.CONNECTING
            1 -> State.CONNECTED
            3 -> State.FAILED
            else -> State.ENDED
        }

    val error: String get() = nativeError(handle) ?: ""

    /** The fingerprint of a server that is not the one trusted (the session has ended), or null. */
    val untrusted: String? get() = if (handle == 0L) null else nativeUntrusted(handle)

    /** A short line about a poor link (low-latency mode), or null when it is good. */
    val warning: String? get() = if (handle == 0L) null else nativeWarning(handle)

    /** Text copied in the session since the last call, and its HTML if it has any (low-latency mode); or null. */
    fun takeClipboard(): Array<String>? = if (handle == 0L) null else nativeTakeClipboard(handle)

    /** Files copied in the session and fetched into the app's cache since the last call, or null. */
    fun takeFiles(): Array<String>? = if (handle == 0L) null else nativeTakeFiles(handle)

    /** The apps the server can open instead of the desktop (empty until logged in). */
    val apps: List<String> get() = if (handle == 0L) emptyList() else nativeApps(handle)?.toList() ?: emptyList()

    /** Text copied on the phone. */
    fun clipboard(text: String, html: String) { if (handle != 0L) nativeClipboard(handle, text, html) }

    /** Files copied on the phone (paths of copies in the app's cache). */
    fun files(paths: Array<String>) { if (handle != 0L) nativeFiles(handle, paths) }

    /** Files for the server's downloads folder: paths in the app's cache. */
    fun sendFiles(paths: Array<String>) { if (handle != 0L) nativeSendFiles(handle, paths) }

    /** Files the server sent since the last call (in the cache, see [Files.keep]), or null. */
    fun takeReceived(): Array<String>? = if (handle == 0L) null else nativeTakeReceived(handle)

    /** Something to tell the user, such as how sending files went, or null. */
    fun takeNotice(): String? = if (handle == 0L) null else nativeTakeNotice(handle)

    /** Plugs a USB device of the phone into the server; its connection can be closed afterwards. */
    fun usbAdd(id: String, name: String, fd: Int) { if (handle != 0L) nativeUsbAdd(handle, id, name, fd) }

    /** Gives a USB device back to the phone. */
    fun usbRemove(id: String) { if (handle != 0L) nativeUsbRemove(handle, id) }

    /** The USB devices added: what is wrong with each, by its id (empty: it is in the server). */
    val usb: Map<String, String>
        get() = if (handle == 0L) emptyMap()
        else nativeUsbList(handle).orEmpty().toList().chunked(2).associate { it[0] to it[1] }

    /** Shares a folder of the phone: `here:/path`, or `here-ro:/path` to let nobody write. */
    fun folderAdd(spec: String) { if (handle != 0L) nativeFolderAdd(handle, spec) }
    fun folderRemove(spec: String) { if (handle != 0L) nativeFolderRemove(handle, spec) }

    /** The folders shared: what is wrong with each, as it was added (empty: it is in the server). */
    val folders: Map<String, String>
        get() = if (handle == 0L) emptyMap()
        else nativeFolderList(handle).orEmpty().toList().chunked(2).associate { it[0] to it[1] }

    /** Whether the server hears the phone's microphone; to set it, the app has to have the permission. */
    var microphone: Boolean
        get() = handle != 0L && nativeMicrophoneOn(handle)
        set(on) { if (handle != 0L) nativeMicrophone(handle, on) }

    fun setSurface(surface: Surface?) = nativeSetSurface(handle, surface)
    fun mouseMove(x: Int, y: Int) = nativeMouseMove(handle, x, y)
    /** 0 left, 1 middle, 2 right. */
    fun mouseButton(button: Int, pressed: Boolean) = nativeMouseButton(handle, button, pressed)
    /** RDP wheel units: 120 per notch, positive away from the user. */
    fun wheel(vertical: Boolean, units: Int) = nativeWheel(handle, vertical, units)
    fun key(scancode: Int, extended: Boolean, pressed: Boolean) = nativeKey(handle, scancode, extended, pressed)
    fun unicode(codepoint: Int, pressed: Boolean) = nativeUnicode(handle, codepoint, pressed)
    fun resize(width: Int, height: Int) = nativeResize(handle, width, height)

    fun close() {
        if (handle != 0L) {
            nativeClose(handle)
            handle = 0
        }
    }

    companion object {
        init {
            System.loadLibrary("glidedesk_android")
        }

        /**
         * `lowLatency`: the native protocol (UDP video, HEVC) instead of RDP. `app`: open
         * this app of the server instead of the desktop (low-latency mode; empty for none).
         * `fingerprint`: the server's certificate, as trusted before (empty: never); with any other the
         * session ends and [untrusted] says which. `forwards`: ports to forward, one per line, as
         * `local:8080:localhost:80` (the server's port 80 here as 8080) or `remote:…`.
         */
        fun connect(
            host: String, port: Int, user: String, password: String, width: Int, height: Int,
            lowLatency: Boolean, refresh: Int, app: String = "", fingerprint: String = "", forwards: String = "",
        ): NativeSession? {
            val h = nativeConnect(host, port, user, password, width, height, lowLatency, refresh, app, fingerprint, forwards)
            return if (h == 0L) null else NativeSession(h, lowLatency)
        }

        @JvmStatic private external fun nativeConnect(
            host: String, port: Int, user: String, password: String, width: Int, height: Int, native: Boolean,
            refresh: Int, app: String, fingerprint: String, forwards: String,
        ): Long
        @JvmStatic private external fun nativeSetSurface(handle: Long, surface: Surface?)
        @JvmStatic private external fun nativeMouseMove(handle: Long, x: Int, y: Int)
        @JvmStatic private external fun nativeMouseButton(handle: Long, button: Int, pressed: Boolean)
        @JvmStatic private external fun nativeWheel(handle: Long, vertical: Boolean, units: Int)
        @JvmStatic private external fun nativeKey(handle: Long, scancode: Int, extended: Boolean, pressed: Boolean)
        @JvmStatic private external fun nativeUnicode(handle: Long, codepoint: Int, pressed: Boolean)
        @JvmStatic private external fun nativeResize(handle: Long, width: Int, height: Int)
        @JvmStatic private external fun nativeState(handle: Long): Int
        @JvmStatic private external fun nativeError(handle: Long): String?
        @JvmStatic private external fun nativeSendFiles(handle: Long, paths: Array<String>)
        @JvmStatic private external fun nativeTakeReceived(handle: Long): Array<String>?
        @JvmStatic private external fun nativeTakeNotice(handle: Long): String?
        @JvmStatic private external fun nativeUsbAdd(handle: Long, id: String, name: String, fd: Int)
        @JvmStatic private external fun nativeUsbRemove(handle: Long, id: String)
        @JvmStatic private external fun nativeUsbList(handle: Long): Array<String>?
        @JvmStatic private external fun nativeFolderAdd(handle: Long, spec: String)
        @JvmStatic private external fun nativeFolderRemove(handle: Long, spec: String)
        @JvmStatic private external fun nativeFolderList(handle: Long): Array<String>?
        @JvmStatic private external fun nativeMicrophone(handle: Long, on: Boolean)
        @JvmStatic private external fun nativeMicrophoneOn(handle: Long): Boolean
        @JvmStatic private external fun nativeUntrusted(handle: Long): String?
        @JvmStatic private external fun nativeWarning(handle: Long): String?
        @JvmStatic private external fun nativeTakeClipboard(handle: Long): Array<String>?
        @JvmStatic private external fun nativeTakeFiles(handle: Long): Array<String>?
        @JvmStatic private external fun nativeApps(handle: Long): Array<String>?
        @JvmStatic private external fun nativeClipboard(handle: Long, text: String, html: String)
        @JvmStatic private external fun nativeFiles(handle: Long, paths: Array<String>)
        @JvmStatic private external fun nativeClose(handle: Long)
    }
}
