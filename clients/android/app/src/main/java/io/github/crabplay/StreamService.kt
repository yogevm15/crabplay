package io.github.crabplay

import android.annotation.SuppressLint
import android.app.ActivityManager
import android.app.ActivityManager.RunningAppProcessInfo
import android.app.Notification
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import androidx.core.app.NotificationChannelCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.IntentCompat
import java.util.concurrent.Executors
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch

/** Runs one [Session] at a time in the foreground and shows it as a notification. */
class StreamService : Service() {

    private val main = Handler(Looper.getMainLooper())
    private val scope = MainScope()
    /** One thread: a session starts when the one before, asked to stop, has ended. */
    private val sessions = Executors.newSingleThreadExecutor { Thread(it, "crabplay-session") }
    private val notifications by lazy { NotificationManagerCompat.from(this) }

    override fun onBind(intent: Intent?): IBinder? = null

    // Without the permission to notify, this does nothing.
    @SuppressLint("MissingPermission")
    override fun onCreate() {
        super.onCreate()
        notifications.createNotificationChannel(
            NotificationChannelCompat.Builder(CHANNEL, NotificationManagerCompat.IMPORTANCE_LOW)
                .setName(getString(R.string.notification_channel))
                .build(),
        )
        scope.launch {
            Controller.state.filterIsInstance<State.Running>().map(::Notice).distinctUntilChanged()
                .collect { notifications.notify(RUNNING_ID, notification(it)) }
        }
    }

    override fun onStartCommand(intent: Intent, flags: Int, startId: Int): Int {
        val job = IntentCompat.getParcelableExtra(intent, EXTRA_JOB, Job::class.java)
        if (job == null) {
            Controller.stop()
        } else {
            // Every start owes the system a startForeground, whatever follows.
            val type = when (job.media.kind) {
                Kind.SCREEN -> ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
                Kind.VIDEO, Kind.AUDIO -> ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            }
            startForeground(RUNNING_ID, notification(Notice(State.Running(job))), type)
            val session = session(job, intent)
            Controller.begin(session)
            sessions.execute { Controller.ended(session, awake(screen = job.media.kind == Kind.SCREEN) { session.run() }) }
        }
        // Once everything asked for so far is over; not if more was asked for by then.
        sessions.execute { main.post { if (stopSelfResult(startId)) tellEnd() } }
        return START_NOT_STICKY
    }

    private fun session(job: Job, intent: Intent): Session {
        val options = Preferences(this).options
        return when (job.media.kind) {
            Kind.SCREEN -> {
                val consent = IntentCompat.getParcelableExtra(intent, EXTRA_CONSENT, Intent::class.java)!!
                ScreenSession(applicationContext, job, options, consent)
            }
            Kind.VIDEO -> VideoSession(applicationContext, job, options)
            Kind.AUDIO -> AudioSession(applicationContext, job, options)
        }
    }

    /**
     * Keeps the CPU and Wi-Fi going meanwhile, also with the screen off. A shared
     * [screen] stays on: Android stops sharing when the phone locks itself.
     */
    // No timeout: a film has any length. Lint misses that `finally` releases what is held.
    @SuppressLint("WakelockTimeout", "Wakelock")
    private fun <T> awake(screen: Boolean, body: () -> T): T {
        val power = getSystemService(PowerManager::class.java)
        // For the screen: the window's flag would only help while the app itself is in front.
        @Suppress("DEPRECATION")
        val wake = listOfNotNull(
            PowerManager.PARTIAL_WAKE_LOCK, PowerManager.SCREEN_DIM_WAKE_LOCK.takeIf { screen },
        ).map { power.newWakeLock(it, "crabplay:session") }
        val wifi = applicationContext.getSystemService(WifiManager::class.java)
        // Low latency only works in the foreground with the screen on.
        @Suppress("DEPRECATION")
        val fast = listOf(WifiManager.WIFI_MODE_FULL_HIGH_PERF, WifiManager.WIFI_MODE_FULL_LOW_LATENCY)
            .map { wifi.createWifiLock(it, "crabplay") }
        val multicast = wifi.createMulticastLock("crabplay")
        try {
            wake.forEach { it.acquire() }
            fast.forEach { it.acquire() }
            multicast.acquire()
            return body()
        } finally {
            wake.forEach { if (it.isHeld) it.release() }
            if (multicast.isHeld) multicast.release()
            fast.forEach { if (it.isHeld) it.release() }
        }
    }

    override fun onDestroy() {
        if (Controller.state.value is State.Running) Controller.stop()
        sessions.shutdown()
        scope.cancel()
        super.onDestroy()
    }

    // -----------------------------------------------------------------------
    // Notifications

    /** What the notification says; the system counts the time from [startedAt]. */
    private data class Notice(val title: String, val text: String, val startedAt: Long?)

    private fun Notice(running: State.Running): Notice {
        val receiver = running.job.receiver.name
        val phase = running.phase
        val playing = phase as? Phase.Playing
        return Notice(
            title = when (phase) {
                Phase.Connecting -> getString(R.string.connecting, receiver)
                is Phase.Pairing -> getString(R.string.pin_title)
                is Phase.Playing -> resources.playing(running.job.media)
            },
            text = when {
                phase is Phase.Pairing -> getString(R.string.pin_text, receiver)
                playing?.health == Health.RECONNECTING -> getString(R.string.health_reconnecting)
                playing != null -> receiver
                else -> ""
            },
            startedAt = playing?.startedAt,
        )
    }

    private fun notification(notice: Notice): Notification {
        val stop = PendingIntent.getService(
            this, 0, Intent(this, StreamService::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val stopLabel = if (notice.startedAt == null) R.string.cancel else R.string.stop
        return builder(notice.title, notice.text)
            .addAction(R.drawable.ic_stop, getString(stopLabel), stop)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .apply {
                if (notice.startedAt == null) {
                    setShowWhen(false)
                } else {
                    setUsesChronometer(true)
                    setWhen(System.currentTimeMillis() - SystemClock.elapsedRealtime() + notice.startedAt)
                }
            }
            .build()
    }

    /** Says why it ended, unless the app is open and does. */
    @SuppressLint("MissingPermission")
    private fun tellEnd() {
        val over = Controller.state.value as? State.Over ?: return
        val process = RunningAppProcessInfo().also(ActivityManager::getMyMemoryState)
        if (process.importance <= RunningAppProcessInfo.IMPORTANCE_FOREGROUND) return
        val (title, hint) = resources.ended(over)
        notifications.notify(ENDED_ID, builder(title, hint).setAutoCancel(true).build())
    }

    private fun builder(title: String, text: String): NotificationCompat.Builder {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setContentTitle(title)
            .setContentText(text)
            .setStyle(NotificationCompat.BigTextStyle().bigText(text))
            .setSmallIcon(R.drawable.ic_crab)
            .setColor(getColor(R.color.coral))
            .setContentIntent(open)
    }

    companion object {
        private const val CHANNEL = "streaming"
        private const val RUNNING_ID = 1
        const val ENDED_ID = 2
        private const val EXTRA_JOB = "job"
        private const val EXTRA_CONSENT = "consent"

        /** Starts [job], instead of what runs now; the screen needs the [consent] Android asked for. */
        fun start(context: Context, job: Job, consent: Intent? = null) {
            val intent = Intent(context, StreamService::class.java)
                .putExtra(EXTRA_JOB, job)
                .putExtra(EXTRA_CONSENT, consent)
            // The permission to read the file that the picker or the other app
            // gave the activity has to go on to the service.
            job.media.uri?.let {
                intent.clipData = ClipData.newRawUri(null, it)
                intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            try {
                context.startForegroundService(intent)
            } catch (e: SecurityException) {
                Controller.fail(job, Failure("unreadable", e.message ?: "$e"))
            }
        }
    }
}
