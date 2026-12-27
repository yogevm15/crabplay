package io.github.crabplay

import io.github.crabplay.ui.Seeker
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SeekerTest {
    /** Where the receiver was told to go. */
    private val sought = mutableListOf<Long>()
    private val seeker = Seeker(sought::add)

    private fun follow(ms: Long, seekable: Boolean = true) =
        seeker.follow(Playback(Playback.State.PLAYING, ms, 600_000, seekable))

    @Test
    fun `the finger is not moved, and tells the receiver when it lets go`() {
        follow(10_000)
        assertEquals(10_000, seeker.positionMs)
        seeker.drag(200_000)
        follow(11_000)
        seeker.drag(300_000)
        assertEquals(300_000, seeker.positionMs)
        assertEquals(emptyList<Long>(), sought)
        seeker.release()
        // This was said before.
        follow(12_000)
        assertEquals(300_000, seeker.positionMs)
        follow(300_800)
        assertEquals(300_800, seeker.positionMs)
        follow(301_800)
        assertEquals(301_800, seeker.positionMs)
        assertEquals(listOf(300_000L), sought)
    }

    @Test
    fun `skips add up and stay inside the file`() {
        follow(585_000)
        seeker.skip(10_000)
        seeker.skip(10_000)
        assertEquals(listOf(595_000L, 600_000L), sought)
        follow(3_000)
        seeker.giveUp()
        assertEquals(3_000, seeker.positionMs)
        seeker.skip(-10_000)
        assertEquals(0L, sought.last())
    }

    @Test
    fun `nothing moves where the receiver cannot`() {
        follow(10_000, seekable = false)
        seeker.skip(10_000)
        assertFalse(seeker.isWaiting)
        assertTrue(sought.isEmpty())
    }
}
