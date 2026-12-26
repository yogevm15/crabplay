package io.github.crabplay

import android.content.Context
import android.util.Log
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread

/**
 * One streaming session. [run] blocks until it is over; the media comes from
 * [play]. Everything a session starts watches [isOver] and ends within moments,
 * so whoever started a thread joins it before closing what the thread uses.
 */
abstract class Session(protected val context: Context, protected val settings: Settings) {
    data class Settings(val receiver: String, val fps: Int, val latencyMs: Int, val sound: Boolean)

    val receiver get() = settings.receiver

    private val over = CountDownLatch(1)
    private val error = AtomicReference<Throwable>()
    @Volatile private var cancelled = false

    @Volatile var stream = 0L
        private set
    val isOver get() = over.count == 0L

    /** Connects, streams, and releases everything it made. */
    protected abstract fun play()

    /** Runs the session and returns how it ended; throws what made it fail. */
    fun run(): String {
        try {
            play()
        } catch (e: Throwable) {
            fail(e)
        }
        var byReceiver = false
        try {
            byReceiver = Native.streamEnd(stream)
        } catch (e: RuntimeException) {
            error.compareAndSet(null, e)
        }
        if (!cancelled) error.get()?.let { throw it }
        return if (byReceiver) "The receiver ended the session" else "Idle"
    }

    /** Stops the session; does not wait for its end. Any thread. */
    fun stop() {
        cancelled = true
        end()
        Native.streamStop(stream)
    }

    private fun fail(e: Throwable) {
        // What breaks while everything is torn down is not the reason.
        if (isOver) return
        error.compareAndSet(null, e)
        end()
        Native.streamStop(stream)
    }

    /** Makes the session's threads end. */
    protected fun end() = over.countDown()

    protected fun connect(width: Int, height: Int, fps: Int, audioRate: Int, audioChannels: Int) {
        stream = Native.streamStart(
            receiver, width, height, fps, settings.latencyMs, audioRate, audioChannels,
        )
        // stop() may have come before there was a stream to stop.
        if (isOver) Native.streamStop(stream)
    }

    /** A thread of the session; the session fails when [body] throws. */
    fun startThread(name: String, body: () -> Unit): Thread = thread(name = "crabplay-$name") {
        try {
            body()
        } catch (e: Throwable) {
            Log.w(TAG, "$name failed", e)
            fail(e)
        }
    }

    /** Sleeps until [System.nanoTime] is [timeNs]; false when the session is over. */
    protected fun sleepUntil(timeNs: Long): Boolean =
        !over.await(timeNs - System.nanoTime(), TimeUnit.NANOSECONDS)

    /** Posts [title] and statistics until [done] or the session is over. */
    protected fun monitor(title: String, done: () -> Boolean) {
        var (lastMs, lastFrames, lastBytes) = longArrayOf(0, 0, 0)
        var rates = ""
        while (!done() && !over.await(500, TimeUnit.MILLISECONDS)) {
            val (ms, frames, bytes, reconnecting) = Native.streamStats(stream) ?: return
            if (reconnecting != 0L) {
                Controller.post("Reconnecting to $receiver…", true)
                continue
            }
            // The counters move once a second.
            if (ms > lastMs) {
                val seconds = (ms - lastMs) / 1000.0
                rates = " · %.0f fps · %.1f Mbit/s".format(
                    (frames - lastFrames) / seconds, (bytes - lastBytes) * 8 / 1e6 / seconds,
                )
                lastMs = ms
                lastFrames = frames
                lastBytes = bytes
            }
            Controller.post("$title\n${clock(ms / 1000)}$rates", true)
        }
    }

    protected fun clock(seconds: Long): String = "%d:%02d".format(seconds / 60, seconds % 60)

    companion object {
        const val TAG = "crabplay"
        /** The canvas for pictures of any shape: what every receiver takes. */
        const val WIDTH = 1920
        const val HEIGHT = 1080
    }
}
