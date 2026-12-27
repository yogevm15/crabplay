package io.github.crabplay

import android.annotation.SuppressLint
import android.os.SystemClock
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * The one session and the state that the activity and the notification show;
 * outlives both. Any thread.
 */
// Its session has the application's context, and only stays while it runs.
@SuppressLint("StaticFieldLeak")
object Controller {
    private val current = MutableStateFlow<State>(State.Idle)
    val state: StateFlow<State> = current.asStateFlow()

    /** The session [state] is about; one that was stopped may still be ending. */
    private var session: Session? = null

    /** [new] is the session from now on; the caller runs it once the old one has ended. */
    @Synchronized
    fun begin(new: Session) {
        session?.stop()
        session = new
        current.value = State.Running(new.job)
    }

    /** What the user asked for; ends a session that is connecting, too. */
    @Synchronized
    fun stop() {
        session?.stop()
        session = null
        current.value = State.Idle
    }

    @Synchronized
    fun answerPin(pin: String) {
        session?.answerPin(pin)
    }

    /** Plays the file on that the receiver plays by itself, or pauses it. */
    @Synchronized
    fun setPlaying(on: Boolean) {
        session?.let { Native.filePlaying(it.stream, on) }
        update { it.setPlaying(on) }
    }

    /** Goes on from there in that file. */
    @Synchronized
    fun seek(ms: Long) {
        session?.let { Native.fileSeek(it.stream, ms) }
        update { it.seek(ms) }
    }

    /** Jumps by [ms] in it. Several in a row add up. */
    @Synchronized
    fun skip(ms: Long) {
        val phase = (current.value as? State.Running)?.phase as? Phase.Remote
        phase?.afterJump(ms, SystemClock.elapsedRealtime())?.let(::seek)
    }

    /** The receiver had time enough to do what the user asked for. */
    @Synchronized
    fun giveUp() = update { it.giveUp() }

    private fun update(change: (Phase.Remote) -> Phase.Remote) {
        val running = current.value as? State.Running ?: return
        val phase = running.phase as? Phase.Remote ?: return
        current.value = running.copy(phase = change(phase))
    }

    /** The user has seen how it ended. */
    @Synchronized
    fun dismiss() {
        if (current.value is State.Over) current.value = State.Idle
    }

    /** A session that could not even start. */
    @Synchronized
    fun fail(job: Job, failure: Failure) {
        stop()
        current.value = State.Over(job, failure)
    }

    @Synchronized
    fun report(from: Session, phase: Phase) {
        if (session !== from) return
        val last = (current.value as? State.Running)?.phase
        val next = if (phase is Phase.Remote && last is Phase.Remote) last.follow(phase.playback) else phase
        current.value = State.Running(from.job, next)
    }

    @Synchronized
    fun ended(from: Session, end: Session.End) {
        if (session !== from) return
        session = null
        val job = from.job.copy(media = from.job.media.copy(startMs = place(from.job.media)))
        current.value = when (end) {
            Session.End.Quiet -> State.Idle
            Session.End.ByReceiver -> State.Over(job)
            is Session.End.Failed -> State.Over(job, end.failure)
        }
    }

    /** Where another session can go on with [media]. */
    private fun place(media: Media): Long {
        val (ms, durationMs) = when (val phase = (current.value as? State.Running)?.phase) {
            is Phase.Remote ->
                phase.positionMs(SystemClock.elapsedRealtime()) to phase.playback.durationMs.takeIf { phase.playback.seekable }
            is Phase.Playing -> phase.seenMs to phase.durationMs
            // It has not come that far.
            else -> return media.startMs
        }
        return if (durationMs != null && ms in WORTH_MS..durationMs - WORTH_MS) ms else 0
    }

    /** Nobody minds to see less than that again, or to miss it at the end. */
    private const val WORTH_MS = 10_000
}
