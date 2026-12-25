package io.github.pablosoage.glidedesk

import android.content.ContentResolver
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import android.webkit.MimeTypeMap
import java.io.File

/** Files between the phone's apps and the session, through folders in the app's cache. */
object Files {
    private const val TAG = "glidedesk"
    private const val DAY = 24 * 3600 * 1000L

    /** Where the core puts what the server sends, until [keep] takes it. */
    fun received(context: Context) = File(context.cacheDir, "received").apply { mkdirs() }

    /** The files another app shares with this one (Share > glidedesk). */
    @Suppress("DEPRECATION")
    fun shared(context: Context, intent: Intent?): List<Uri> {
        val uris: List<Uri?> = when (intent?.action) {
            Intent.ACTION_SEND -> listOf(
                if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                else intent.getParcelableExtra(Intent.EXTRA_STREAM),
            )
            Intent.ACTION_SEND_MULTIPLE ->
                (if (Build.VERSION.SDK_INT >= 33) intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
                else intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)).orEmpty()
            else -> emptyList()
        }
        // Any app can start this one: it must not get it to read its own private files.
        return uris.filterNotNull().filter {
            it.scheme == ContentResolver.SCHEME_CONTENT && it.authority?.startsWith(context.packageName) != true
        }
    }

    /** Copies content URIs into a fresh folder of the cache; their paths. Not on the main thread. */
    fun copyIn(context: Context, uris: List<Uri>): Array<String> {
        val base = File(context.cacheDir, "outgoing")
        base.listFiles()?.filter { System.currentTimeMillis() - it.lastModified() > DAY }
            ?.forEach { it.deleteRecursively() }
        val dir = File(base, "${System.currentTimeMillis()}").apply { mkdirs() }
        return uris.mapIndexedNotNull { i, uri -> copyIn(context, uri, dir, i) }.toTypedArray()
    }

    /** Copies one content URI into `dir` under its display name; its path, or null. */
    private fun copyIn(context: Context, uri: Uri, dir: File, index: Int): String? = runCatching {
        val resolver = context.contentResolver
        val name = resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        }?.replace('/', '_')?.takeIf { it.isNotBlank() && it != "." && it != ".." } ?: "file-$index"
        val target = File(dir, name).let { if (it.exists()) File(dir, "$index-$name") else it }
        resolver.openInputStream(uri)?.use { input -> target.outputStream().use { input.copyTo(it) } }
            ?: return@runCatching null
        target.absolutePath
    }.onFailure { Log.w(TAG, "Could not read $uri", it) }.getOrNull()

    /** Moves what the server sent to the phone's downloads; how many files. Not on the main thread. */
    fun keep(context: Context, paths: Array<String>): Int {
        val resolver = context.contentResolver
        var kept = 0
        for (path in paths) {
            val top = File(path)
            for (f in top.walkTopDown().filter { it.isFile }) {
                // A folder keeps its shape inside Download.
                val inside = f.parentFile?.relativeTo(top.parentFile!!)?.path.orEmpty()
                val values = ContentValues().apply {
                    put(MediaStore.Downloads.DISPLAY_NAME, f.name)
                    MimeTypeMap.getSingleton().getMimeTypeFromExtension(f.extension.lowercase())
                        ?.let { put(MediaStore.Downloads.MIME_TYPE, it) }
                    put(MediaStore.Downloads.RELATIVE_PATH, "Download/$inside")
                    put(MediaStore.Downloads.IS_PENDING, 1)
                }
                runCatching {
                    val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)!!
                    resolver.openOutputStream(uri)!!.use { out -> f.inputStream().use { it.copyTo(out) } }
                    resolver.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
                    kept++
                }.onFailure { Log.w(TAG, "Could not keep ${f.name}", it) }
            }
            top.deleteRecursively()
        }
        return kept
    }
}
