package io.github.crabplay

import android.net.Uri
import android.os.Parcelable
import kotlinx.parcelize.Parcelize

enum class Kind { SCREEN, VIDEO, AUDIO }

/** What to play: the screen, or a file. [title] is null for the screen and files without a real name. */
@Parcelize
data class Media(val kind: Kind, val uri: Uri? = null, val title: String? = null) : Parcelable

/** What plays where. */
@Parcelize
data class Job(val media: Media, val receiver: Receiver) : Parcelable

/** What the app is doing. */
sealed interface State {
    data object Idle : State
    data class Running(val job: Job, val phase: Phase = Phase.Connecting()) : State
    /** Ended by something else than the user: a [failure], or (null) the receiver. */
    data class Over(val job: Job, val failure: Failure? = null) : State
}

sealed interface Phase {
    /** [asks]: somebody may have to allow it on the TV. */
    data class Connecting(val asks: Boolean = false) : Phase
    /** Waits for the PIN the TV shows; [again]: the last one was wrong. */
    data class Pairing(val again: Boolean = false) : Phase
    /** A picture that is made here. */
    data class Playing(
        /** On the clock of `SystemClock.elapsedRealtime()`. */
        val startedAt: Long,
        val health: Health = Health.SMOOTH,
        val rates: Rates = Rates(),
        /** The file's, if known. */
        val durationMs: Long? = null,
        /** Other apps' sound should be sent but may not be captured. */
        val silent: Boolean = false,
        /** How much later than usual the picture is there; 0: not known, or it is not. */
        val behindMs: Long = 0,
    ) : Phase
    /** The receiver plays the file by itself. */
    data class Remote(val playback: Playback) : Phase
}

enum class Health { SMOOTH, SLOW, RECONNECTING }

/** What reached the receiver during the last second, and what did not. */
data class Rates(val fps: Double = 0.0, val mbitPerS: Double = 0.0, val dropped: Long = 0)

/** Why a session failed: a code (see [ended]) and the technical message. */
data class Failure(val code: String, val detail: String)
