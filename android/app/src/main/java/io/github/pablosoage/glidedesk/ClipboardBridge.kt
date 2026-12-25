package io.github.pablosoage.glidedesk

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.util.Log
import androidx.core.content.FileProvider
import java.io.File
import java.util.concurrent.Executors

/**
 * The phone's clipboard shared with the session (low-latency mode): text both ways, and
 * files. Files copied in the session arrive in the app's cache (the Rust core fetches them)
 * and go on the clipboard as content URIs of [FileProvider]; files copied on the phone are
 * copied into the cache first, then offered to the server by path.
 */
class ClipboardBridge(private val context: Context, private val session: NativeSession) {
    private val clipboard = context.getSystemService(ClipboardManager::class.java)
    private val io = Executors.newSingleThreadExecutor()
    /** What we put on the clipboard ourselves, not to send it back. */
    private var own: ClipData? = null

    private val listener = ClipboardManager.OnPrimaryClipChangedListener { onLocalCopy() }

    fun start() = clipboard?.addPrimaryClipChangedListener(listener)

    fun stop() {
        clipboard?.removePrimaryClipChangedListener(listener)
        io.shutdown()
    }

    /** Called often from the session screen: what the session copied goes on the clipboard. */
    fun poll() {
        val cb = clipboard ?: return
        session.takeClipboard()?.let { copy ->
            val html = copy.getOrNull(1)
            val clip = if (html != null) ClipData.newHtmlText(LABEL, copy[0], html)
            else ClipData.newPlainText(LABEL, copy[0])
            own = clip
            cb.setPrimaryClip(clip)
        }
        session.takeFiles()?.let { paths ->
            val uris = paths.flatMap { regularFiles(File(it)) }.mapNotNull { f ->
                runCatching { FileProvider.getUriForFile(context, "${context.packageName}.files", f) }
                    .onFailure { e -> Log.w(TAG, "No URI for $f", e) }
                    .getOrNull()
            }
            if (uris.isEmpty()) return@let
            val clip = ClipData.newUri(context.contentResolver, LABEL, uris[0])
            uris.drop(1).forEach { clip.addItem(ClipData.Item(it)) }
            own = clip
            cb.setPrimaryClip(clip)
        }
    }

    private fun onLocalCopy() {
        val clip = clipboard?.primaryClip ?: return
        if (clip.description?.label == LABEL && own != null) return
        val uris = (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
        if (uris.isEmpty()) {
            val text = (0 until clip.itemCount)
                .mapNotNull { clip.getItemAt(it).coerceToText(context)?.toString() }
                .joinToString("\n")
            val html = if (clip.itemCount == 1) clip.getItemAt(0).htmlText.orEmpty() else ""
            if (text.isNotEmpty()) session.clipboard(text, html)
            return
        }
        // Reading content URIs can take a while: off the main thread.
        io.execute {
            val paths = Files.copyIn(context, uris)
            if (paths.isNotEmpty()) session.files(paths)
        }
    }

    private fun regularFiles(f: File): List<File> =
        if (f.isDirectory) f.listFiles()?.sortedBy { it.name }?.flatMap { regularFiles(it) } ?: emptyList()
        else listOf(f)

    companion object {
        private const val LABEL = "glidedesk"
        private const val TAG = "glidedesk"
    }
}
