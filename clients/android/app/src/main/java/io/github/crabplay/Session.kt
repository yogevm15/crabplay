package io.github.crabplay

import android.content.Context
import android.os.SystemClock
import android.util.Log
import java.io.FileNotFoundException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread

/**
 * One streaming session. [run] blocks until it is over; the media comes from
 * [play]. Everything a session starts watches [isOver] and ends within moments,
 * so whoever started a thread joins it before closing what the thread uses.
 */
abstract class Session(
    protected val context: Context,
    job: Job,
    protected val options: Options,
) : PinSource {
    sealed interface End {
        /** The user stopped it, or the file played to its end. */
        data object Quiet : End
        data object ByReceiver : End
        data class Failed(val failure: Failure) : End
    }

    @Volatile var job = job
        protected set

    private val over = CountDownLatch(1)
    private val error = AtomicReference<Throwable>()
    @Volatile private var cancelled = false

    private val direct = WifiDirect.of(context).link(::isOver)

    val stream = Native.streamNew()
    val isOver get() = over.count == 0L

    /** Connects, streams, and releases everything it made. */
    protected abstract fun play()

    fun run(): End {
        try {
            if (!isOver) play()
        } catch (e: Throwable) {
            fail(e)
        }
        var byReceiver = false
        try {
            byReceiver = Native.streamEnd(stream)
        } catch (e: RuntimeException) {
            error.compareAndSet(null, e)
        }
        // A receiver that was being reconnected is not wanted any more.
        end()
        val failure = error.get()?.let(::failure)
        return when {
            cancelled -> End.Quiet
            failure != null -> End.Failed(failure)
            byReceiver -> End.ByReceiver
            else -> End.Quiet
        }
    }

    private fun failure(e: Throwable): Failure {
        if (!cancelled) Log.w(TAG, "the session failed", e)
        val code = when (e) {
            is CodedException -> e.code
            // Moved, deleted, or the permission to read it is gone.
            is FileNotFoundException, is SecurityException -> "unreadable"
            else -> "other"
        }
        return Failure(code, e.message ?: e.toString())
    }

    /** Stops the session; does not wait for its end. Any thread. */
    fun stop() {
        cancelled = true
        end()
        pins.offer("") // whoever waits for one
        Native.streamStop(stream)
    }

    protected fun fail(e: Throwable) {
        // What breaks while everything is torn down is not the reason.
        if (isOver) return
        error.compareAndSet(null, e)
        end()
        Native.streamStop(stream)
    }

    /** Makes the session's threads end. */
    protected fun end() = over.countDown()

    @Volatile private var phase: Phase = Phase.Connecting()

    protected fun report(phase: Phase) {
        this.phase = phase
        Controller.report(this, phase)
    }

    /** Offers this picture and sound; returns the picture that the receiver takes. */
    protected fun connect(width: Int, height: Int, fps: Int, audioRate: Int, audioChannels: Int): Picture {
        asks = false
        report(Phase.Connecting())
        while (true) {
            val asked = pinsAsked
            try {
                val numbers = Native.streamConnect(
                    stream, job.receiver.id, width, height, fps,
                    options.latencyMs, audioRate, audioChannels, this, direct,
                )
                return Picture(numbers)
            } catch (e: CodedException) {
                // A wrong PIN; the TV shows a new one.
                if (e.code != "pairing-rejected" || pinsAsked == asked || isOver) throw e
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pairing

    private val pins = LinkedBlockingQueue<String>()
    private var pinsAsked = 0

    /** Called by the core while it connects. */
    override fun ask(): String? {
        pins.clear()
        if (isOver) return null
        report(Phase.Pairing(again = pinsAsked++ > 0))
        val pin = pins.poll(PIN_TIMEOUT_MIN, TimeUnit.MINUTES)?.ifEmpty { null }
        if (pin != null) report(Phase.Connecting())
        return pin
    }

    /** The TV asks its viewer whether to allow this, or did when it was connected the last time. */
    @Volatile private var asks = false

    /** Called by the core while it connects, also again after a loss. */
    override fun asks() {
        asks = true
        // [monitor] says it later.
        if (phase is Phase.Connecting) report(Phase.Connecting(asks = true))
    }

    fun answerPin(pin: String) {
        pins.offer(pin)
    }

    /** A thread of the session; the session fails when [body] throws. */
    fun startThread(name: String, body: () -> Unit): Thread = thread(name = "crabplay-$name") {
        try {
            body()
        } catch (e: Throwable) {
            fail(e)
        }
    }

    /** Waits until [timeNs] ([System.nanoTime]); false when the session is over. */
    protected fun sleepUntil(timeNs: Long): Boolean =
        !over.await(timeNs - System.nanoTime(), TimeUnit.NANOSECONDS)

    /**
     * Reports how it goes, and has [encoder] adapt to it, until [done] or the session is over. A file starts at [fromMs],
     * and plays by [timeline].
     */
    protected fun monitor(
        encoder: Encoder, fromMs: Long = 0, timeline: Timeline? = null, durationMs: Long? = null, silent: Boolean = false,
        done: () -> Boolean = { false },
    ) {
        // Another protocol may turn out to work until it has started.
        val meter by lazy { Meter(Native.streamProtocol(stream)?.let(Protocol::of)) }
        var startedAt = 0L
        while (!done() && !over.await(500, TimeUnit.MILLISECONDS)) {
            val stats = Native.streamStats(stream) ?: return
            if (startedAt == 0L) {
                if (stats[0] == 0L) continue // still connecting
                startedAt = SystemClock.elapsedRealtime() - stats[0] - fromMs
                remember()
            }
            val (waited, back) = (timeline?.waitedMs ?: 0) to (timeline?.backMs ?: 0)
            val (health, rates) = meter.next(stats, SystemClock.elapsedRealtime(), waited, back)
            encoder.quality = meter.quality
            if (health != Health.RECONNECTING) asks = false
            report(
                Phase.Playing(
                    startedAt + waited, if (asks) Health.ASKS else health, rates, durationMs, silent,
                    behindMs = stats[6], seenMs = fromMs + meter.seenMs,
                ),
            )
        }
    }

    /** It works with this receiver: it is the one to offer the next time. */
    protected fun remember() {
        Preferences(context).receiver = job.receiver.ids
    }

    companion object {
        const val TAG = "crabplay"
        /** How often a still picture is sent again. */
        const val REPEAT_MS = 100L
        private const val PIN_TIMEOUT_MIN = 5L
    }
}
