package io.github.pablosoage.glidedesk

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.hardware.usb.UsbConstants
import android.hardware.usb.UsbDevice
import android.hardware.usb.UsbManager
import android.os.Build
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
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay

/**
 * The USB devices plugged into the phone, plugged into the server instead (as crates/tunnel's
 * usb does on computers). Android asks the user for each device the first time.
 */
object UsbShare {
    fun available(context: Context): Boolean =
        context.packageManager.hasSystemFeature(PackageManager.FEATURE_USB_HOST)

    private fun manager(context: Context) = context.getSystemService(UsbManager::class.java)

    fun devices(context: Context): List<UsbDevice> =
        manager(context).deviceList.values.filter { it.deviceClass != UsbConstants.USB_CLASS_HUB }

    fun name(d: UsbDevice): String =
        listOfNotNull(d.manufacturerName, d.productName).joinToString(" ").trim()
            .ifEmpty { "%04x:%04x".format(d.vendorId, d.productId) }

    /** Adds the device to the session, once the user allows it; [onError] says why not. */
    fun add(context: Context, session: NativeSession, d: UsbDevice, onError: (String) -> Unit) {
        val app = context.applicationContext
        val manager = manager(app)
        if (manager.hasPermission(d)) return open(manager, session, d, onError)
        val action = app.packageName + ".USB_PERMISSION"
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                app.unregisterReceiver(this)
                // Asked again rather than believed: what counts is the permission itself.
                if (manager.hasPermission(d)) open(manager, session, d, onError)
                else onError("Android did not give access to it")
            }
        }
        val filter = IntentFilter(action)
        if (Build.VERSION.SDK_INT >= 33) {
            app.registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            app.registerReceiver(receiver, filter)
        }
        // Mutable, as the system adds its answer; explicit, so that nobody else gets it.
        val flags = if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0
        val answer = PendingIntent.getBroadcast(app, 0, Intent(action).setPackage(app.packageName), flags)
        manager.requestPermission(d, answer)
    }

    private fun open(manager: UsbManager, session: NativeSession, d: UsbDevice, onError: (String) -> Unit) {
        val c = manager.openDevice(d) ?: return onError("Android could not open it")
        session.usbAdd(d.deviceName, name(d), c.fileDescriptor)
        c.close()
    }
}

@Composable
fun UsbDialog(session: NativeSession, onDismiss: () -> Unit) {
    val context = LocalContext.current
    var devices by remember { mutableStateOf(UsbShare.devices(context)) }
    var shared by remember { mutableStateOf(session.usb) }
    var error by remember { mutableStateOf("") }
    LaunchedEffect(session) {
        while (true) {
            devices = UsbShare.devices(context)
            shared = session.usb
            delay(500)
        }
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("USB devices in the server") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(
                    if (devices.isEmpty()) "Nothing is plugged into this phone."
                    else "A device you tick leaves the phone and is plugged into the server.",
                    style = MaterialTheme.typography.bodySmall,
                )
                devices.forEach { d ->
                    val problem = shared[d.deviceName]
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(problem != null, { on ->
                            error = ""
                            if (on) UsbShare.add(context, session, d) { error = it }
                            else session.usbRemove(d.deviceName)
                            shared = session.usb
                        })
                        Column {
                            Text(UsbShare.name(d))
                            if (!problem.isNullOrEmpty()) {
                                Text(
                                    problem,
                                    color = MaterialTheme.colorScheme.error,
                                    style = MaterialTheme.typography.bodySmall,
                                )
                            }
                        }
                    }
                }
                if (error.isNotEmpty()) Text(error, color = MaterialTheme.colorScheme.error)
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}
