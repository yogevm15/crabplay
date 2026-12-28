package io.github.crabplay

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertTrue
import org.junit.Test

class TimingTest {
    @Test
    fun `a file waits for the receiver`() {
        var ready = false
        val timeline = Timeline(firstUs = 5_000, { ready }, { 0 })
        assertEquals(Long.MAX_VALUE, timeline.timeNs(5_000))
        ready = true
        val before = System.nanoTime()
        val start = timeline.timeNs(5_000)
        assertTrue(start > before)
        // From then on it does not move.
        assertEquals(start + 1_000_000, timeline.timeNs(6_000))
        assertEquals(start, timeline.timeNs(5_000))
    }

    @Test
    fun `a file stands still while the receiver is away`() {
        var ready = true
        val timeline = Timeline(firstUs = 0, { ready }, { 0 })
        val start = timeline.timeNs(0)
        // It has begun to play.
        Thread.sleep(350)
        ready = false
        val lost = System.nanoTime()
        assertEquals(Long.MAX_VALUE, timeline.timeNs(7_000))
        assertEquals(0, timeline.waitedMs)
        Thread.sleep(50)
        // Asking again does not begin anew.
        assertEquals(Long.MAX_VALUE, timeline.timeNs(7_000))
        ready = true
        val moved = timeline.timeNs(0) - start
        val waited = System.nanoTime() - lost
        // There is time for a keyframe first.
        assertTrue("$moved of $waited", moved in 350_000_000..waited + 300_000_000)
        assertEquals(moved / 1_000_000, timeline.waitedMs)
        assertEquals(start + moved + 7_000_000, timeline.timeNs(7_000))
    }

    @Test
    fun `a file goes back to what the receiver has shown`() {
        var ready = true
        var missedMs = 150L
        val timeline = Timeline(firstUs = 1_000, { ready }, { missedMs })
        val start = timeline.timeNs(1_000)
        fun lose() {
            ready = false
            timeline.timeNs(1_000)
        }
        // It played for 200 ms.
        Thread.sleep(500)
        lose()
        val lost = System.nanoTime()
        assertEquals(null, timeline.back)
        // By then the next one answers.
        missedMs = 0
        ready = true
        val again = timeline.timeNs(1_000)
        val back = timeline.back!!
        val shownUs = 1_000 + (lost - start) / 1000 - 150_000
        assertTrue("${back.us}, $shownUs", back.us in shownUs - 50_000..shownUs)
        assertEquals(again, timeline.timeNs(1_000))
        assertTrue(timeline.timeNs(back.us) >= lost + 300_000_000)
        assertEquals((again - start) / 1_000_000, timeline.waitedMs)
        // It is lost once more before it shows anything.
        missedMs = 60_000
        lose()
        ready = true
        timeline.timeNs(1_000)
        assertNotSame(back, timeline.back)
        assertEquals(back.us, timeline.back!!.us)
        assertEquals((back.us - 1_000) / 1000, timeline.backMs)
    }

    /** When the pictures of [seconds] at 60 fps are shown, each decoded and shown in so many ms: due to shown. */
    private fun play(seconds: Int, decodeMs: Double, showMs: Double): List<Pair<Long, Long>> {
        val late = LatePictures()
        var now = 1_000_000_000_000L
        val start = now
        return (0 until seconds * 60).mapNotNull { n ->
            val due = start + n * 1_000_000_000L / 60
            now = maxOf(now + (decodeMs * 1e6).toLong(), due)
            late.show(due, now)?.let {
                now += (showMs * 1e6).toLong()
                late.shownNs = now
                due to it
            }
        }
    }

    @Test
    fun `a phone that decodes in time shows every picture on time`() {
        val shown = play(seconds = 10, decodeMs = 8.0, showMs = 5.0)
        assertEquals(600, shown.size)
        assertTrue(shown.all { (due, time) -> due == time })
    }

    @Test
    fun `a phone too slow to show every picture skips some and stays on time`() {
        val shown = play(seconds = 60, decodeMs = 10.0, showMs = 15.0)
        assertTrue("${shown.size}", shown.size in 1200..3000)
        assertTrue(shown.all { (due, time) -> time - due < 50_000_000 })
    }

    @Test
    fun `late pictures are shown now and then, and not with old times`() {
        val shown = play(seconds = 60, decodeMs = 22.0, showMs = 0.0)
        val times = shown.map { it.second }
        val gaps = times.zipWithNext { a, b -> (b - a) / 1_000_000 }
        assertTrue("${gaps.max()} ms", gaps.max() <= 150)
        assertTrue("${times.size}", times.size < 60 * 15)
        // It takes 22 ms for every 16.7 of the video.
        assertEquals(60 * 60 * .022, (times.last() - times.first()) / 1e9, .2)
    }

    /**
     * How long the picture of a film at 24 fps stands still at the most, when it goes on 5 s after a keyframe, the only
     * one for 10.4 s: from the first picture on. And how late the last one is.
     */
    private fun goBack(decodeMs: Double): Pair<Double, Double> {
        val late = LatePictures()
        late.goBack()
        val (fps, every) = 24 to 250
        var now = 0L
        // When the first picture that is wanted is due.
        val from = 5 * fps
        val start = 300_000_000L
        val times = mutableListOf<Long>()
        var lateNs = 0L
        var n = 0
        while (n < 60 * fps) {
            now += (decodeMs * 1e6).toLong()
            if (n < from) {
                n++
                continue
            }
            val due = start + (n - from) * 1_000_000_000L / fps
            now = maxOf(now, due)
            lateNs = now - due
            late.show(due, now)?.let {
                late.shownNs = now
                times += it
            }
            n = if (late.isTooLate(due, now)) ((n + lateNs * fps / 1_000_000_000) / every + 1).toInt() * every else n + 1
        }
        return times.zipWithNext { a, b -> (b - a) / 1e9 }.max() to lateNs / 1e9
    }

    @Test
    fun `a phone that decodes in time catches up after it went back`() {
        for (decodeMs in listOf(3.0, 8.0, 12.0)) {
            val (stands, late) = goBack(decodeMs)
            assertTrue("$decodeMs: $stands s", stands < .2)
            assertEquals(0.0, late, .05)
        }
        // One that does not catch up skips the rest, after a while.
        val (_, late) = goBack(45.0)
        assertTrue("$late s", late < 1)
    }

    @Test
    fun `a phone very slow to show pictures still skips the rest`() {
        val shown = play(seconds = 12, decodeMs = 5.0, showMs = 200.0)
        assertTrue("${shown.size}", shown.size in 30..60)
        assertTrue(shown.all { (due, time) -> time - due < 200_000_000 })
    }
}
