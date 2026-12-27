package io.github.pablosoage.glidedesk

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.os.Build
import android.os.IBinder
import android.util.Log

/**
 * Runs for as long as a session is open. Without it Android cuts the connection as soon as another
 * app is in front, which the system's own folder picker already is; and the folders, ports and
 * USB devices shared with the server go with it.
 */
class SessionService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_DISCONNECT) {
            disconnect?.invoke()
            stopSelf()
            return START_NOT_STICKY
        }
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL, getString(R.string.session_notification_channel), NotificationManager.IMPORTANCE_LOW),
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val end = PendingIntent.getService(
            this, 0, Intent(this, SessionService::class.java).setAction(ACTION_DISCONNECT), PendingIntent.FLAG_IMMUTABLE,
        )
        val icon = Icon.createWithResource(this, R.drawable.ic_launcher_foreground)
        val notification = Notification.Builder(this, CHANNEL)
            .setSmallIcon(icon)
            .setContentTitle(getString(R.string.session_notification_title))
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(icon, getString(R.string.session_disconnect), end).build())
            .build()
        var type = 0
        if (Build.VERSION.SDK_INT >= 34) type = ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
        // Android 11 on: without saying so, the microphone is silent behind another app.
        if (Build.VERSION.SDK_INT >= 30 && intent?.getBooleanExtra(MICROPHONE, false) == true) {
            type = type or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        }
        if (type != 0) startForeground(NOTIFICATION_ID, notification, type) else startForeground(NOTIFICATION_ID, notification)
        return START_NOT_STICKY
    }

    companion object {
        private const val CHANNEL = "session"
        private const val NOTIFICATION_ID = 2
        private const val ACTION_DISCONNECT = "disconnect"
        private const val MICROPHONE = "microphone"

        /** What the notification's button does. */
        private var disconnect: (() -> Unit)? = null

        /** [microphone]: it is on, which needs its permission granted. Again when that changes. */
        fun start(context: Context, microphone: Boolean, onDisconnect: () -> Unit) {
            disconnect = onDisconnect
            try {
                context.startForegroundService(
                    Intent(context, SessionService::class.java).putExtra(MICROPHONE, microphone),
                )
            } catch (e: IllegalStateException) {
                // Not in front any more: the session goes on until Android ends it.
                Log.w("glidedesk", "No service for the session", e)
            }
        }

        fun stop(context: Context) {
            disconnect = null
            context.stopService(Intent(context, SessionService::class.java))
        }
    }
}
