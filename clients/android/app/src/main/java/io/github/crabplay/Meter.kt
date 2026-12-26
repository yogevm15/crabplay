package io.github.crabplay

/** Turns the running totals of [Native.streamStats] into what goes on now. */
class Meter {
    private var last = LongArray(5)
    private var rates = Rates()
    private var slowUntil = Long.MIN_VALUE

    /** [now] is any clock in milliseconds. */
    fun next(stats: LongArray, now: Long): Pair<Health, Rates> {
        val (ms, sent, bytes, dropped, reconnecting) = stats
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
            // A single lost picture is nothing to talk about.
            if (droppedNow * 20 > sentNow + droppedNow) slowUntil = now + SLOW_MS
            last = stats
        }
        val health = when {
            reconnecting != 0L -> Health.RECONNECTING
            now < slowUntil -> Health.SLOW
            else -> Health.SMOOTH
        }
        return health to rates
    }

    private companion object {
        /** How long to call the network slow after it was: it comes in bursts. */
        const val SLOW_MS = 5_000
    }
}
