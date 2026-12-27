package io.github.crabplay

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** What is shown of a file that the receiver plays, between the user's wish and what the receiver makes of it. */
class RemoteTest {
    private fun playback(ms: Long, state: Playback.State = Playback.State.PLAYING, seekable: Boolean = true, atMs: Long = 0) =
        Playback(state, ms, 600_000, seekable, atMs)

    @Test
    fun `another place shows at once, and until the receiver is there`() {
        var film = Phase.Remote(playback(10_000)).seek(300_000)
        assertEquals(300_000, film.positionMs(500))
        // This was said before, and so is what comes while it loads.
        film = film.follow(playback(12_000)).follow(playback(0, Playback.State.LOADING))
        assertEquals(300_000, film.positionMs(0))
        film = film.follow(playback(298_000))
        assertEquals(298_000, film.positionMs(0))
        // Not far away.
        film = film.seek(301_000).follow(playback(298_500))
        assertEquals(301_000, film.positionMs(0))
        assertEquals(301_200, film.follow(playback(301_200)).positionMs(0))
    }

    @Test
    fun `jumps add up and stay inside the file`() {
        val film = Phase.Remote(playback(575_000))
        val twice = film.seek(film.afterJump(10_000, 0)!!).let { it.seek(it.afterJump(10_000, 0)!!) }
        assertEquals(595_000, twice.positionMs(0))
        assertEquals(600_000L, twice.afterJump(10_000, 0))
        assertEquals(0L, Phase.Remote(playback(3_000)).afterJump(-10_000, 0))
        assertNull(Phase.Remote(playback(3_000, seekable = false)).afterJump(10_000, 0))
    }

    @Test
    fun `it is paused as the user wants, until the receiver evidently does not do that`() {
        val asked = Phase.Remote(playback(10_000)).setPlaying(false)
        assertTrue(asked.isPaused && asked.follow(playback(11_000)).isPaused)
        assertFalse(asked.giveUp().isPaused)
        val paused = asked.follow(playback(11_000, Playback.State.PAUSED))
        assertTrue(paused.wish.isDone && paused.isPaused)
        // Somebody played it on with the TV's remote control.
        assertFalse(paused.follow(playback(12_000)).isPaused)
    }

    @Test
    fun `a loss does not change what the receiver did last`() {
        val lost = playback(11_000, Playback.State.RECONNECTING)
        val paused = Phase.Remote(playback(11_000, Playback.State.PAUSED)).follow(lost)
        assertTrue(paused.isPaused && paused.isLost)
        assertFalse(Phase.Remote(playback(10_000)).follow(lost).isPaused)
        // What the user wants meanwhile waits for the receiver.
        val wanted = paused.setPlaying(true).seek(200_000).follow(lost)
        assertFalse(wanted.isPaused)
        assertEquals(200_000, wanted.positionMs(0))
    }

    @Test
    fun `the time goes on as long as it plays`() {
        assertEquals(11_500, playback(10_000, atMs = 1_000).positionMs(2_500))
        assertEquals(600_000, playback(599_000, atMs = 1_000).positionMs(9_000))
        assertEquals(10_000, playback(10_000, Playback.State.PAUSED, atMs = 1_000).positionMs(2_500))
    }
}
