package io.github.crabplay

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import kotlin.concurrent.thread

/** Runs one [Session] at a time in the foreground. Its state is the main thread's. */
class StreamService : Service() {

    private val main = Handler(Looper.getMainLooper())
    private var session: Session? = null
    /** Starts when the current session, asked to stop, has ended. */
    private var next: Session? = null
    private var lastStartId = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent, flags: Int, startId: Int): Int {
        lastStartId = startId
        if (intent.action == ACTION_STOP) {
            next = null
            session?.stop() ?: stopSelf(startId)
            return START_NOT_STICKY
        }
        val mode = Controller.Mode.valueOf(intent.getStringExtra(EXTRA_MODE)!!)
        val settings = Session.Settings(
            receiver = intent.getStringExtra(EXTRA_RECEIVER)!!,
            fps = intent.getIntExtra(EXTRA_FPS, 30),
            latencyMs = intent.getIntExtra(EXTRA_LATENCY, 0),
            sound = intent.getBooleanExtra(EXTRA_SOUND, true),
        )
        // Every start owes the system a startForeground, whatever follows.
        val type = if (mode == Controller.Mode.SCREEN) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
        } else {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
        }
        startForeground(NOTIFICATION_ID, notification(settings.receiver), type)

        val new = when (mode) {
            Controller.Mode.SCREEN -> ScreenSession(
                this, settings,
                intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED), intent.parcelable(EXTRA_RESULT_DATA)!!,
            )
            Controller.Mode.VIDEO -> VideoSession(this, settings, intent.parcelable<Uri>(EXTRA_URI)!!)
            Controller.Mode.AUDIO -> AudioSession(this, settings, intent.parcelable<Uri>(EXTRA_URI)!!)
        }
        val current = session
        if (current == null) {
            start(new)
        } else {
            next = new
            current.stop()
        }
        return START_NOT_STICKY
    }

    private fun start(new: Session) {
        session = new
        Controller.post("Connecting to ${new.receiver}…", true)
        thread(name = "crabplay-session") {
            val result = runCatching { awake { new.run() } }
            main.post { ended(new, result) }
        }
    }

    private fun ended(old: Session, result: Result<String>) {
        session = null
        val following = next
        if (following != null) {
            next = null
            start(following)
            return
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        // Not a plain stopSelf(): that would also stop a start that is on its way.
        stopSelf(lastStartId)
        val error = result.exceptionOrNull()
        if (error != null) Log.w(Session.TAG, "the session failed", error)
        val message = error?.let { it.message ?: it.toString() }
        if (message?.startsWith("pairing-required") == true) {
            Controller.post("Pairing needed", false)
            Controller.pair(old.receiver)
        } else {
            Controller.post(result.getOrElse { "Failed: $message" }, false)
        }
    }

    /** Keeps the CPU and Wi-Fi going meanwhile, also with the screen off. */
    private fun <T> awake(body: () -> T): T {
        val wake = getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "crabplay:session")
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        // Low latency only works in the foreground with the screen on.
        @Suppress("DEPRECATION")
        val fast = listOf(WifiManager.WIFI_MODE_FULL_HIGH_PERF, WifiManager.WIFI_MODE_FULL_LOW_LATENCY)
            .map { wifi.createWifiLock(it, "crabplay") }
        val multicast = wifi.createMulticastLock("crabplay")
        try {
            wake.acquire()
            fast.forEach { it.acquire() }
            multicast.acquire()
            return body()
        } finally {
            if (multicast.isHeld) multicast.release()
            fast.forEach { if (it.isHeld) it.release() }
            if (wake.isHeld) wake.release()
        }
    }

    override fun onDestroy() {
        next = null
        session?.stop()
        super.onDestroy()
    }

    private fun notification(receiver: String): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, "Streaming", NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 0, Intent(this, StreamService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setContentTitle("Streaming to $receiver")
            .setSmallIcon(android.R.drawable.ic_menu_upload)
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .setOngoing(true)
            .build()
    }

    companion object {
        private const val CHANNEL = "streaming"
        private const val NOTIFICATION_ID = 1
        const val ACTION_STOP = "io.github.crabplay.STOP"
        const val EXTRA_MODE = "mode"
        const val EXTRA_RECEIVER = "receiver"
        const val EXTRA_FPS = "fps"
        const val EXTRA_LATENCY = "latency"
        const val EXTRA_SOUND = "sound"
        const val EXTRA_URI = "uri"
        const val EXTRA_RESULT_CODE = "resultCode"
        const val EXTRA_RESULT_DATA = "resultData"
    }
}

/** The replacement of the deprecated getter needs Android 13. */
@Suppress("DEPRECATION")
fun <T : android.os.Parcelable> Intent.parcelable(name: String): T? = getParcelableExtra(name)
