package io.github.crabplay

import android.net.Uri
import android.os.Parcelable
import kotlin.math.abs
import kotlinx.parcelize.Parcelize

enum class Kind { SCREEN, VIDEO, AUDIO }

/** What to play: the screen, or a file. */
@Parcelize
data class Media(
    val kind: Kind,
    val uri: Uri? = null,
    /** Null for the screen and files without a real name. */
    val title: String? = null,
    /** Where a file broke off the last time and goes on now. */
    val startMs: Long = 0,
) : Parcelable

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
        /**
         * On the clock of `SystemClock.elapsedRealtime()`; for a file that goes on, as if it had started at its
         * beginning.
         */
        val startedAt: Long,
        val health: Health = Health.SMOOTH,
        val rates: Rates = Rates(),
        /** The file's, if known. */
        val durationMs: Long? = null,
        /** Other apps' sound should be sent but may not be captured. */
        val silent: Boolean = false,
        /** How much later than usual the picture is there; 0: not known, or it is not. */
        val behindMs: Long = 0,
        /** How far the receiver showed the file. */
        val seenMs: Long = 0,
    ) : Phase {
        /** Without a connection a file waits at [seenMs], while the screen goes on. */
        fun waits(kind: Kind) = kind != Kind.SCREEN && (health == Health.RECONNECTING || health == Health.ASKS)
    }

    /** The receiver plays the file by itself. What the user wants of it shows at once. */
    data class Remote(
        /** What the receiver says. */
        val playback: Playback,
        /** What it said last: [playback] does not while the file loads or the connection is lost. */
        private val wasPaused: Boolean = playback.isPaused == true,
        val wish: Wish = Wish(),
    ) : Phase {
        val isPaused get() = wish.paused ?: wasPaused

        /** The receiver can do nothing now; the core tells it the wishes when it is back. */
        val isLost get() = playback.state == Playback.State.RECONNECTING || playback.state == Playback.State.ASKS

        /** Where the file is [now], on the clock of `SystemClock.elapsedRealtime()`, or will be. */
        fun positionMs(now: Long) = wish.toMs ?: playback.positionMs(now)

        /** Where a jump by [ms] leads; null: the receiver cannot do that. */
        fun afterJump(ms: Long, now: Long): Long? =
            if (playback.seekable) (positionMs(now) + ms).coerceIn(0, playback.durationMs ?: Long.MAX_VALUE) else null

        fun setPlaying(on: Boolean) = copy(wish = wish.copy(paused = !on))

        fun seek(ms: Long) = copy(wish = wish.copy(fromMs = playback.positionMs, toMs = ms))

        /** The receiver says how it goes now. Its first words may still be about the time before a wish. */
        fun follow(now: Playback): Remote {
            val paused = now.isPaused ?: return copy(playback = now)
            // Not every receiver goes to the very second, and it goes on meanwhile.
            val isThere = wish.toMs != null && abs(now.positionMs - wish.toMs) <= abs(now.positionMs - wish.fromMs)
            return Remote(
                now, paused,
                wish.copy(paused = wish.paused.takeIf { it != paused }, toMs = wish.toMs.takeUnless { isThere }),
            )
        }

        /** The receiver has not done it, and will not any more. */
        fun giveUp() = copy(wish = Wish())
    }
}

/** What the receiver has still to do: to pause or to play on, and to go to another place in the file. */
data class Wish(val paused: Boolean? = null, val fromMs: Long = 0, val toMs: Long? = null) {
    val isDone get() = paused == null && toMs == null
}

enum class Health {
    SMOOTH, SLOW,
    /** The receiver does not show the picture yet. */
    STARTING,
    RECONNECTING,
    /** The connection was lost, and the TV asks its viewer whether to allow a new one. */
    ASKS;

    /** The receiver shows nothing new now. */
    val waits get() = this != SMOOTH && this != SLOW
}

/** What reached the receiver during the last second, and what did not. */
data class Rates(val fps: Double = 0.0, val mbitPerS: Double = 0.0, val dropped: Long = 0)

/** Why a session failed: a code (see [ended]) and the technical message. */
data class Failure(val code: String, val detail: String)
