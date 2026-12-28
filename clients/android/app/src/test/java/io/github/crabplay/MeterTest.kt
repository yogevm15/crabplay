package io.github.crabplay

import org.junit.Assert.assertEquals
import org.junit.Test

class MeterTest {
    private val meter = Meter()

    private fun next(ms: Long, sent: Long, bytes: Long, dropped: Long, lost: Long = 0, missed: Long = 0) =
        meter.next(longArrayOf(ms, sent, bytes, dropped, lost, missed, 0), now = ms)

    @Test
    fun `shows the last second and not the average`() {
        next(60_000, 3600, 60_000_000, 0)
        assertEquals(Health.SMOOTH to Rates(60.0, 8.0, 0), next(61_000, 3660, 61_000_000, 0))
        // The totals only move once a second.
        assertEquals(Health.SMOOTH to Rates(60.0, 8.0, 0), next(61_000, 3660, 61_000_000, 0))
        assertEquals(Health.SLOW to Rates(10.0, 1.0, 50), next(62_000, 3670, 61_125_000, 50))
    }

    @Test
    fun `lowers the quality while the network is slow`() {
        next(10_000, 600, 0, 0)
        // One lost picture is nothing.
        assertEquals(Health.SMOOTH, next(11_000, 659, 0, 1).first)
        assertEquals(1f, meter.quality)
        assertEquals(Health.SLOW, next(12_000, 700, 0, 20).first)
        assertEquals(.7f, meter.quality, .01f)
        // The encoder has not followed yet.
        next(13_000, 740, 0, 40)
        assertEquals(.7f, meter.quality, .01f)
        next(14_000, 780, 0, 60)
        assertEquals(.49f, meter.quality, .01f)
        // Slowly up again.
        next(15_000, 840, 0, 60)
        assertEquals(.49f, meter.quality, .01f)
        for (s in 16..45) next(s * 1000L, 840 + s * 60L, 0, 60)
        assertEquals(1f, meter.quality)
        assertEquals(Health.SMOOTH, next(46_000, 5000, 0, 60).first)
    }

    @Test
    fun `a lost connection does not lower the quality`() {
        next(10_000, 600, 0, 0)
        assertEquals(Health.RECONNECTING, next(11_000, 600, 0, 60, lost = 1).first)
        assertEquals(1f, meter.quality)
    }

    @Test
    fun `knows how far the receiver came before the connection was lost`() {
        assertEquals(0L, meter.seenMs)
        next(10_000, 300, 0, 0)
        next(11_000, 330, 0, 0)
        assertEquals(11_000L, meter.seenMs)
        next(12_000, 330, 0, 30)
        next(13_000, 330, 0, 60, lost = 1)
        assertEquals(11_000L, meter.seenMs)
        next(14_000, 360, 0, 60)
        assertEquals(14_000L, meter.seenMs)
        // It shows what was sent some seconds ago.
        meter.next(longArrayOf(15_000, 390, 0, 60, 0, 0, 4_000), now = 15_000)
        assertEquals(11_000L, meter.seenMs)
        // A file had waited for it.
        meter.next(longArrayOf(16_000, 420, 0, 60, 0, 0, 0), now = 16_000, waited = 2_500)
        assertEquals(13_500L, meter.seenMs)
        // It has not answered for a while, and will turn out to be gone.
        next(21_000, 570, 0, 60, missed = 5_000)
        assertEquals(16_000L, meter.seenMs)
    }

    @Test
    fun `a file that went back does so no further when it is lost again`() {
        next(10_000, 300, 0, 0)
        next(11_000, 300, 0, 0, lost = 1)
        // A renderer that is back has given no sign of life yet: the last one is from before the loss.
        val stats = longArrayOf(72_000, 330, 0, 60, 0, 62_000, 0)
        meter.next(stats, now = 72_000, waited = 61_000, back = 9_800)
        assertEquals(9_800L, meter.seenMs)
        // Then it has.
        meter.next(longArrayOf(75_000, 420, 0, 60, 0, 500, 0), now = 75_000, waited = 61_000, back = 9_800)
        assertEquals(13_500L, meter.seenMs)
    }

    @Test
    fun `a renderer starts some seconds later than the others`() {
        fun health(protocol: Protocol?, ms: Long, lost: Long = 0, behind: Long = 0) =
            Meter(protocol).next(longArrayOf(ms, 60, 0, 0, lost, 0, behind), now = ms).first
        assertEquals(Health.STARTING, health(Protocol.DLNA, 2_000))
        assertEquals(Health.RECONNECTING, health(Protocol.DLNA, 3_000, lost = 1))
        // It has said how far it is behind, or never will.
        assertEquals(Health.SMOOTH, health(Protocol.DLNA, 4_000, behind = 3_000))
        assertEquals(Health.SMOOTH, health(Protocol.DLNA, 16_000))
        assertEquals(Health.SMOOTH, health(Protocol.AIRPLAY, 2_000))
    }
}
