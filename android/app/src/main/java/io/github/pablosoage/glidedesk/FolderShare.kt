package io.github.pablosoage.glidedesk

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay

/** Folders of the phone's shared storage, mounted in the server for as long as the session lasts. */
object FolderShare {
    const val ALL = "/storage/emulated/0"

    /** Whether the app can read and write the shared storage by path, which the Rust side does. */
    fun allowed(context: Context): Boolean =
        if (Build.VERSION.SDK_INT >= 30) Environment.isExternalStorageManager()
        else context.checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED

    /**
     * The path of a folder chosen in the system's picker: its documents are named `primary:Music`,
     * or `1234-ABCD:Music` on a card. Null for those of an app (a cloud).
     */
    fun path(tree: Uri): String? {
        if (tree.authority != "com.android.externalstorage.documents") return null
        return path(DocumentsContract.getTreeDocumentId(tree))
    }

    internal fun path(document: String): String? {
        val (volume, inside) = document.split(':', limit = 2).takeIf { it.size == 2 } ?: return null
        val root = when {
            volume == "primary" -> ALL
            volume.matches(Regex("[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}")) -> "/storage/$volume"
            else -> return null
        }
        return if (inside.isEmpty()) root else "$root/$inside"
    }
}

@Composable
fun FolderDialog(session: NativeSession, onDismiss: () -> Unit) {
    val context = LocalContext.current
    var shared by remember { mutableStateOf(session.folders) }
    var allowed by remember { mutableStateOf(FolderShare.allowed(context)) }
    var readOnly by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf("") }
    LaunchedEffect(session) {
        while (true) {
            shared = session.folders
            allowed = FolderShare.allowed(context)
            delay(500)
        }
    }
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { tree ->
        val path = tree?.let { FolderShare.path(it) }
        if (path != null) session.folderAdd((if (readOnly) "here-ro:" else "here:") + path)
        error = if (tree != null && path == null) "Only folders of the phone and its cards can be shared" else ""
    }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Folders in the server") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(
                    if (allowed) "The server sees them as a network drive until the session ends."
                    else "To share folders, let glidedesk manage the phone's files.",
                    style = MaterialTheme.typography.bodySmall,
                )
                shared.forEach { (spec, problem) ->
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Column(Modifier.weight(1f)) {
                            Text(spec.substringAfter(':') + if (spec.startsWith("here-ro:")) " (read-only)" else "")
                            if (problem.isNotEmpty()) {
                                Text(
                                    problem,
                                    color = MaterialTheme.colorScheme.error,
                                    style = MaterialTheme.typography.bodySmall,
                                )
                            }
                        }
                        TextButton(onClick = {
                            session.folderRemove(spec)
                            shared = session.folders
                        }) { Text("Stop") }
                    }
                }
                if (allowed) {
                    // The picker offers neither this nor Download.
                    TextButton(onClick = { session.folderAdd((if (readOnly) "here-ro:" else "here:") + FolderShare.ALL) }) {
                        Text("Share all the phone's files")
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(readOnly, { readOnly = it })
                        Text("Read-only")
                    }
                }
                if (error.isNotEmpty()) Text(error, color = MaterialTheme.colorScheme.error)
            }
        },
        dismissButton = {
            TextButton(onClick = {
                when {
                    allowed -> pick.launch(null)
                    Build.VERSION.SDK_INT >= 30 -> context.startActivity(
                        Intent(
                            Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                            Uri.fromParts("package", context.packageName, null),
                        ),
                    )
                    else -> ask.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
                }
            }) { Text(if (allowed) "Add a folder" else "Allow") }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}
