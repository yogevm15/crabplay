package io.github.crabplay

/**
 * Turns the running totals of [Native.streamStats] into what goes on now, and how to go on. [protocol] is the one that
 * the receiver was reached by.
 */
class Meter(private val protocol: Protocol? = null) {
    private var last = LongArray(7)
    private var rates = Rates()
    private var changedAt = 0L

    /** The part of the full bitrate the network takes: quickly down, slowly up again. */
    var quality = 1f
        private set

    /** How far the receiver showed the stream, in milliseconds; a screen goes on without it. */
    var seenMs = 0L
        private set

    /** [now] is any clock in milliseconds. A file has stood still for [waited] of them, and went [back] to there last. */
    fun next(stats: LongArray, now: Long, waited: Long = 0, back: Long = 0): Pair<Health, Rates> {
        val (ms, sent, bytes, dropped, reconnecting) = stats
        val (missed, behind) = stats.drop(5)
        val interval = ms - last[0]
        // The counters move once a second.
        if (interval > 0) {
            val sentNow = sent - last[1]
            val droppedNow = dropped - last[3]
            rates = Rates(
                fps = sentNow * 1000.0 / interval,
                mbitPerS = (bytes - last[2]) * 8 / 1000.0 / interval,
                dropped = dropped,
            )
            last = stats
            // It takes a while to notice that a receiver is gone. One that is back may have missed more than
            // was sent since then.
            if (sentNow > 0) seenMs = (ms - waited - maxOf(missed, behind)).coerceAtLeast(back)
            // Without a connection every picture is dropped; that says nothing about the network.
            // A single lost picture does not either.
            if (reconnecting == 0L) adapt(slow = droppedNow * 20 > sentNow + droppedNow, now)
        }
        val health = when {
            reconnecting != 0L -> Health.RECONNECTING
            // A renderer puts some seconds of the picture aside first. It has said by then how far it is behind, or
            // never will.
            protocol == Protocol.DLNA && behind == 0L && ms < STARTS_MS -> Health.STARTING
            quality < 1f -> Health.SLOW
            else -> Health.SMOOTH
        }
        return health to rates
    }

    private fun adapt(slow: Boolean, now: Long) {
        val next = (if (slow) quality * .7f else quality + .1f).coerceIn(MIN_QUALITY, 1f)
        // What changed last has to show its effect first.
        val wait = if (slow) DOWN_MS else UP_MS
        if (next == quality || now - changedAt < wait) return
        quality = next
        changedAt = now
    }

    private companion object {
        const val STARTS_MS = 15_000
        const val DOWN_MS = 2_000
        const val UP_MS = 5_000
        const val MIN_QUALITY = .15f
    }
}
