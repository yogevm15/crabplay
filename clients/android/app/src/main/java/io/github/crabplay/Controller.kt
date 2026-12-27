package io.github.crabplay

import android.annotation.SuppressLint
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
    }

    /** Goes on from there in that file. */
    @Synchronized
    fun seek(ms: Long) {
        session?.let { Native.fileSeek(it.stream, ms) }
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
        if (session === from) current.value = State.Running(from.job, phase)
    }

    @Synchronized
    fun ended(from: Session, end: Session.End) {
        if (session !== from) return
        session = null
        current.value = when (end) {
            Session.End.Quiet -> State.Idle
            Session.End.ByReceiver -> State.Over(from.job)
            is Session.End.Failed -> State.Over(from.job, end.failure)
        }
    }
}
