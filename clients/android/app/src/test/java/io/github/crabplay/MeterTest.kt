package io.github.crabplay

import org.junit.Assert.assertEquals
import org.junit.Test

class MeterTest {
    private val meter = Meter()

    private fun next(ms: Long, sent: Long, bytes: Long, dropped: Long, lost: Long = 0) =
        meter.next(longArrayOf(ms, sent, bytes, dropped, lost), now = ms)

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
}
