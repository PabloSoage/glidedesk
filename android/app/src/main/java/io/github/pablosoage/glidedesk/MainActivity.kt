package io.github.pablosoage.glidedesk

import android.content.Context
import android.os.Bundle
import android.view.inputmethod.InputMethodManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Mic
import androidx.compose.material.icons.filled.MicOff
import androidx.compose.material.icons.filled.Usb
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SmallFloatingActionButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import io.github.pablosoage.glidedesk.update.AppUpdate
import io.github.pablosoage.glidedesk.update.UpdateDialog
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import kotlin.math.roundToInt

class MainActivity : ComponentActivity() {
    /**
     * Asks for the display's fastest mode at the current resolution (phones otherwise keep
     * apps at 60 Hz) and returns its refresh rate, which the session then runs at.
     */
    private fun fastestMode(): Int {
        @Suppress("DEPRECATION")
        val display = windowManager.defaultDisplay
        val cur = display.mode
        val best = display.supportedModes
            .filter { it.physicalWidth == cur.physicalWidth && it.physicalHeight == cur.physicalHeight }
            .maxByOrNull { it.refreshRate } ?: cur
        window.attributes = window.attributes.also { it.preferredDisplayModeId = best.modeId }
        return best.refreshRate.roundToInt()
    }

    /** Files shared from another app, until they are sent to the session. */
    private val shared = kotlinx.coroutines.flow.MutableStateFlow<List<android.net.Uri>>(emptyList())

    override fun onNewIntent(intent: android.content.Intent) {
        super.onNewIntent(intent)
        shared.value += Files.shared(this, intent)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) shared.value = Files.shared(this, intent)
        enableEdgeToEdge()
        // The Rust core fetches the session's copied files under the temporary folder: the
        // app's cache, which ClipboardBridge shares through FileProvider.
        android.system.Os.setenv("TMPDIR", cacheDir.absolutePath, true)
        val refresh = fastestMode()
        val prefs = getSharedPreferences("connection", Context.MODE_PRIVATE)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                Surface(Modifier.fillMaxSize()) {
                    var session by remember { mutableStateOf<NativeSession?>(null) }
                    var sessionHost by remember { mutableStateOf("") }
                    var sessionKey by remember { mutableStateOf("") }
                    var scale by remember { mutableStateOf(2f) }
                    var message by remember { mutableStateOf("") }
                    // Connects again with the server's fingerprint, once the user trusts it.
                    var connect by remember { mutableStateOf<(() -> Unit)?>(null) }
                    var untrusted by remember { mutableStateOf<Untrusted?>(null) }
                    // Debug builds only: `am start -e host H -e user U -e password P [-e scale S]`
                    // connects straight away (for automated tests on the emulator).
                    LaunchedEffect(Unit) {
                        val extras = intent.extras
                        if (BuildConfig.DEBUG && extras?.getString("host") != null && session == null) {
                            val sc = extras.getString("scale")?.toFloatOrNull() ?: 1f
                            scale = sc
                            val m = resources.displayMetrics
                            val lowLatency = extras.getString("native") == "true"
                            session = NativeSession.connect(
                                extras.getString("host")!!,
                                extras.getString("port")?.toIntOrNull() ?: if (lowLatency) 3391 else 3389,
                                extras.getString("user") ?: "", extras.getString("password") ?: "",
                                (m.widthPixels / sc).toInt(), (m.heightPixels / sc).toInt(), lowLatency,
                                refresh, fingerprint = extras.getString("fingerprint") ?: "",
                                forwards = extras.getString("forwards") ?: "",
                            )
                            extras.getString("folders")?.split('|')?.forEach { session?.folderAdd(it) }
                        }
                    }
                    val s = session
                    val waiting by shared.collectAsState()
                    LaunchedEffect(s, waiting) {
                        if (waiting.isEmpty()) return@LaunchedEffect
                        if (s == null) {
                            message = "Connect, and what you shared will be sent (${waiting.size})"
                            return@LaunchedEffect
                        }
                        // Taken by the session's loop once it has logged in.
                        val paths = withContext(Dispatchers.IO) { Files.copyIn(this@MainActivity, waiting) }
                        if (paths.isNotEmpty()) s.sendFiles(paths)
                        // Last: this starts the effect again.
                        shared.value -= waiting.toSet()
                    }
                    if (s == null) {
                        ConnectScreen(prefs, message) { host, port, user, password, sc, lowLatency, app, forwards ->
                            scale = sc
                            sessionHost = host
                            val m = resources.displayMetrics
                            val go = {
                                session = NativeSession.connect(
                                    host, port, user, password,
                                    (m.widthPixels / sc).toInt(), (m.heightPixels / sc).toInt(), lowLatency,
                                    refresh, if (lowLatency) app else "",
                                    prefs.getString("trusted:$host:$port", "") ?: "",
                                    if (lowLatency) forwards else "",
                                )
                                message = if (session == null) "Could not start the session" else ""
                            }
                            sessionKey = "trusted:$host:$port"
                            connect = go
                            go()
                        }
                        untrusted?.let { u ->
                            TrustDialog(u, onNo = { untrusted = null; message = "The server was not trusted" }) {
                                prefs.edit().putString(u.key, u.fingerprint).apply()
                                untrusted = null
                                connect?.invoke()
                            }
                        }
                    } else {
                        SessionScreen(s, scale, onApps = { apps ->
                            // Offered next time on the connection screen.
                            prefs.edit().putString("apps:$sessionHost", apps.joinToString("\n")).apply()
                        }) { reason ->
                            val fingerprint = s.untrusted
                            s.close()
                            session = null
                            if (fingerprint != null && sessionKey.isNotEmpty()) {
                                untrusted = Untrusted(
                                    sessionKey, sessionHost, fingerprint,
                                    changed = !prefs.getString(sessionKey, "").isNullOrEmpty(),
                                )
                                message = ""
                            } else {
                                message = reason
                            }
                        }
                    }
                }
            }
        }
    }
}

/** A server that is not the one trusted before ([changed]) or that was never seen. */
private data class Untrusted(val key: String, val host: String, val fingerprint: String, val changed: Boolean)

@Composable
private fun TrustDialog(server: Untrusted, onNo: () -> Unit, onYes: () -> Unit) {
    androidx.compose.material3.AlertDialog(
        onDismissRequest = onNo,
        title = { Text(if (server.changed) "This is not the same server" else "First connection to ${server.host}") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (server.changed) {
                    Text(
                        "The certificate of ${server.host} is not the one you trusted. Someone may be in the " +
                            "middle trying to read your password. Go on only if you know the server has a new one.",
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                Text("Certificate SHA-256:")
                Text(
                    server.fingerprint.chunked(4).joinToString(" "),
                    fontFamily = androidx.compose.ui.text.font.FontFamily.Monospace,
                )
                Text("Compare it with the one the server logs at start. Your password has not been sent.")
            }
        },
        confirmButton = {
            TextButton(onClick = onYes) { Text(if (server.changed) "Trust the new one" else "Trust") }
        },
        dismissButton = { TextButton(onClick = onNo) { Text("Cancel") } },
    )
}

@OptIn(
    androidx.compose.foundation.layout.ExperimentalLayoutApi::class,
    androidx.compose.material3.ExperimentalMaterial3Api::class,
)
@Composable
private fun ConnectScreen(
    prefs: android.content.SharedPreferences,
    message: String,
    onConnect: (String, Int, String, String, Float, Boolean, String, String) -> Unit,
) {
    var host by remember { mutableStateOf(prefs.getString("host", "") ?: "") }
    var port by remember { mutableStateOf(prefs.getInt("port", 3391).toString()) }
    var user by remember { mutableStateOf(prefs.getString("user", "") ?: "") }
    var password by remember { mutableStateOf("") }
    var scale by remember { mutableStateOf(prefs.getFloat("scale", 2f).toString()) }
    var lowLatency by remember { mutableStateOf(prefs.getBoolean("native", true)) }
    var app by remember { mutableStateOf(prefs.getString("app", "") ?: "") }
    var forwards by remember { mutableStateOf(prefs.getString("forwards", "") ?: "") }
    // The apps this host offered last time (low-latency mode).
    val knownApps = (prefs.getString("apps:${host.trim()}", "") ?: "").split('\n').filter { it.isNotBlank() }
    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterVertically),
    ) {
        Text("glidedesk", style = MaterialTheme.typography.headlineMedium)
        OutlinedTextField(host, { host = it }, Modifier.fillMaxWidth(), label = { Text("Host") }, singleLine = true)
        OutlinedTextField(
            port, { port = it }, Modifier.fillMaxWidth(), label = { Text("Port") }, singleLine = true,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
        )
        OutlinedTextField(user, { user = it }, Modifier.fillMaxWidth(), label = { Text("User") }, singleLine = true)
        OutlinedTextField(
            password, { password = it }, Modifier.fillMaxWidth(), label = { Text("Password") }, singleLine = true,
            visualTransformation = PasswordVisualTransformation(),
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
        )
        OutlinedTextField(
            scale, { scale = it }, Modifier.fillMaxWidth(), label = { Text("Scale (screen pixels per desktop pixel)") },
            singleLine = true, keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Decimal),
        )
        androidx.compose.foundation.layout.Row(verticalAlignment = Alignment.CenterVertically) {
            androidx.compose.material3.Switch(
                checked = lowLatency,
                onCheckedChange = {
                    lowLatency = it
                    // Follow the protocol's default port unless the user set another one.
                    if (port == "3389" && it) port = "3391"
                    if (port == "3391" && !it) port = "3389"
                },
            )
            Text(
                if (lowLatency) "  Low latency (glidedesk protocol)" else "  RDP (any RDP server)",
                Modifier.padding(start = 8.dp),
            )
        }
        if (lowLatency) {
            OutlinedTextField(
                app, { app = it }, Modifier.fillMaxWidth(), singleLine = true,
                label = { Text("App (empty: the whole desktop)") },
            )
            if (knownApps.isNotEmpty()) {
                androidx.compose.foundation.layout.FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    // The first one the server lists is the desktop itself.
                    knownApps.forEachIndexed { i, name ->
                        androidx.compose.material3.FilterChip(
                            selected = if (i == 0) app.isBlank() else app == name,
                            onClick = { app = if (i == 0) "" else name },
                            label = { Text(name) },
                        )
                    }
                }
            }
            OutlinedTextField(
                forwards, { forwards = it }, Modifier.fillMaxWidth(), minLines = 1, maxLines = 6,
                label = { Text("Forwarded ports, one per line") },
                supportingText = {
                    Text(
                        "local:8080:localhost:80 brings the server's port 80 here as 8080; " +
                            "remote:9000:localhost:22 takes this phone's port 22 there as 9000",
                    )
                },
            )
        }
        Button(
            onClick = {
                val p = port.toIntOrNull() ?: if (lowLatency) 3391 else 3389
                val sc = scale.toFloatOrNull()?.coerceIn(1f, 4f) ?: 2f
                prefs.edit().putString("host", host).putInt("port", p).putString("user", user)
                    .putFloat("scale", sc).putBoolean("native", lowLatency).putString("app", app.trim())
                    .putString("forwards", forwards.trim()).apply()
                onConnect(host.trim(), p, user.trim(), password, sc, lowLatency, app.trim(), forwards.trim())
            },
            enabled = host.isNotBlank() && user.isNotBlank(),
            modifier = Modifier.fillMaxWidth(),
        ) { Text("Connect") }
        if (message.isNotEmpty()) Text(message, color = MaterialTheme.colorScheme.error)
        Updates(prefs)
    }
}

/** The installed version, and whether there is a newer one on GitHub: asked when the app opens, unless turned off. */
@Composable
private fun Updates(prefs: android.content.SharedPreferences) {
    val context = androidx.compose.ui.platform.LocalContext.current.applicationContext
    var onStart by remember { mutableStateOf(prefs.getBoolean("check_updates", true)) }
    LaunchedEffect(Unit) { if (onStart) AppUpdate.checkOnStart(context) }
    val status = AppUpdate.status
    androidx.compose.foundation.layout.Row(verticalAlignment = Alignment.CenterVertically) {
        Text(
            "Version ${BuildConfig.VERSION_NAME}" + when (status) {
                AppUpdate.Status.UpToDate -> ", the newest"
                AppUpdate.Status.Failed -> ". GitHub could not be reached"
                is AppUpdate.Status.Available -> ". ${status.update.version} is available"
                else -> ""
            },
            Modifier.weight(1f),
            style = MaterialTheme.typography.bodySmall,
        )
        if (status is AppUpdate.Status.Available) {
            TextButton(onClick = { AppUpdate.dismissed = false }) { Text("See what is new") }
        } else {
            TextButton(
                onClick = { AppUpdate.check(context) },
                enabled = status != AppUpdate.Status.Checking,
            ) { Text(if (status == AppUpdate.Status.Checking) "Checking…" else "Check for updates") }
        }
    }
    androidx.compose.foundation.layout.Row(verticalAlignment = Alignment.CenterVertically) {
        Text("Check for updates when the app opens", Modifier.weight(1f), style = MaterialTheme.typography.bodySmall)
        androidx.compose.material3.Switch(
            checked = onStart,
            onCheckedChange = {
                onStart = it
                prefs.edit().putBoolean("check_updates", it).apply()
            },
        )
    }
    if (status is AppUpdate.Status.Available && !AppUpdate.dismissed) {
        UpdateDialog(status.update, onDismiss = { AppUpdate.dismissed = true })
    }
}

private fun toast(context: Context, text: String) =
    android.widget.Toast.makeText(context, text, android.widget.Toast.LENGTH_LONG).show()

@Composable
private fun SessionScreen(
    session: NativeSession,
    scale: Float,
    onApps: (List<String>) -> Unit,
    onEnd: (String) -> Unit,
) {
    var state by remember { mutableStateOf(NativeSession.State.CONNECTING) }
    var view by remember { mutableStateOf<SessionView?>(null) }
    var warning by remember { mutableStateOf<String?>(null) }
    var usbDialog by remember { mutableStateOf(false) }
    var folderDialog by remember { mutableStateOf(false) }
    var microphone by remember { mutableStateOf(false) }
    val record = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { ok ->
        if (ok) session.microphone = true
    }
    val context = androidx.compose.ui.platform.LocalContext.current
    val clipboard = remember(session) { ClipboardBridge(context, session) }
    androidx.compose.runtime.DisposableEffect(clipboard) {
        clipboard.start()
        onDispose { clipboard.stop() }
    }
    // Again when the microphone goes on or off: the service says that it is used.
    LaunchedEffect(session, microphone) { SessionService.start(context, microphone) { onEnd("") } }
    androidx.compose.runtime.DisposableEffect(session) {
        onDispose {
            SessionService.stop(context)
            // Also when the app is swiped away.
            session.close()
        }
    }
    LaunchedEffect(session) {
        var appsSeen = false
        while (true) {
            state = session.state
            warning = session.warning
            microphone = session.microphone
            clipboard.poll()
            session.takeNotice()?.let { toast(context, it) }
            session.takeReceived()?.let { paths ->
                val n = withContext(Dispatchers.IO) { Files.keep(context, paths) }
                toast(context, if (n == 1) "Received a file: it is in Download" else "Received $n files: they are in Download")
            }
            if (!appsSeen) {
                val apps = session.apps
                if (apps.isNotEmpty()) {
                    appsSeen = true
                    onApps(apps)
                }
            }
            when (state) {
                NativeSession.State.FAILED -> { onEnd(session.error.ifEmpty { "Connection failed" }); return@LaunchedEffect }
                NativeSession.State.ENDED -> { onEnd("Session ended"); return@LaunchedEffect }
                else -> delay(250)
            }
        }
    }
    BackHandler { onEnd("") }
    // The desktop takes the whole screen: hide the status and navigation bars while the
    // session is open (a swipe from the edge shows them briefly).
    val window = (androidx.compose.ui.platform.LocalContext.current as? ComponentActivity)?.window
    androidx.compose.runtime.DisposableEffect(window) {
        val controller = window?.let { androidx.core.view.WindowCompat.getInsetsController(it, it.decorView) }
        controller?.systemBarsBehavior =
            androidx.core.view.WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        controller?.hide(androidx.core.view.WindowInsetsCompat.Type.systemBars())
        onDispose { controller?.show(androidx.core.view.WindowInsetsCompat.Type.systemBars()) }
    }
    if (usbDialog) UsbDialog(session) { usbDialog = false }
    if (folderDialog) FolderDialog(session) { folderDialog = false }
    Box(Modifier.fillMaxSize()) {
        AndroidView(
            factory = { ctx -> SessionView(ctx, session, scale).also { view = it; it.requestFocus() } },
            modifier = Modifier.fillMaxSize(),
        )
        if (state == NativeSession.State.CONNECTING) {
            CircularProgressIndicator(Modifier.align(Alignment.Center))
        }
        warning?.let {
            androidx.compose.material3.Surface(
                color = MaterialTheme.colorScheme.errorContainer.copy(alpha = 0.85f),
                shape = MaterialTheme.shapes.small,
                modifier = Modifier.align(Alignment.TopStart).padding(16.dp),
            ) {
                Text(
                    it,
                    color = MaterialTheme.colorScheme.onErrorContainer,
                    style = MaterialTheme.typography.labelMedium,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                )
            }
        }
        Column(Modifier.align(Alignment.TopEnd).padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            SmallFloatingActionButton(onClick = {
                view?.let {
                    it.requestFocus()
                    val imm = it.context.getSystemService(InputMethodManager::class.java)
                    imm.showSoftInput(it, InputMethodManager.SHOW_IMPLICIT)
                }
            }) { androidx.compose.material3.Icon(Icons.Filled.Keyboard, "Keyboard") }
            if (session.lowLatency && UsbShare.available(context)) {
                SmallFloatingActionButton(onClick = { usbDialog = true }) {
                    androidx.compose.material3.Icon(Icons.Filled.Usb, "USB devices")
                }
            }
            if (session.lowLatency) {
                SmallFloatingActionButton(onClick = { folderDialog = true }) {
                    androidx.compose.material3.Icon(Icons.Filled.Folder, "Shared folders")
                }
                SmallFloatingActionButton(onClick = {
                    if (microphone) session.microphone = false
                    else record.launch(android.Manifest.permission.RECORD_AUDIO)
                }) {
                    androidx.compose.material3.Icon(
                        if (microphone) Icons.Filled.Mic else Icons.Filled.MicOff,
                        if (microphone) "Turn the microphone off" else "Turn the microphone on",
                    )
                }
            }
            SmallFloatingActionButton(onClick = { onEnd("") }) {
                androidx.compose.material3.Icon(Icons.Filled.Close, "Disconnect")
            }
        }
    }
}
