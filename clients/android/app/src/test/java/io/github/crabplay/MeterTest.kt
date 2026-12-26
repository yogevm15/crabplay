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
    fun `calls the network slow for a while`() {
        next(1_000, 60, 0, 0)
        // One lost picture is nothing.
        assertEquals(Health.SMOOTH, next(2_000, 119, 0, 1).first)
        assertEquals(Health.SLOW, next(3_000, 160, 0, 20).first)
        assertEquals(Health.SLOW, next(6_000, 340, 0, 20).first)
        assertEquals(Health.RECONNECTING, next(6_000, 340, 0, 20, lost = 1).first)
        assertEquals(Health.SMOOTH, next(9_000, 520, 0, 20).first)
    }
}
