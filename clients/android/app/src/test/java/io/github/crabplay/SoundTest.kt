package io.github.crabplay

import android.media.AudioFormat
import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class SoundTest {
    private fun buffer(size: Int, fill: ByteBuffer.() -> Unit) =
        ByteBuffer.allocateDirect(size).order(ByteOrder.LITTLE_ENDIAN).apply(fill).apply { flip() }

    @Test
    fun `files with more than 16 bits sound the same`() {
        val expected = shortArrayOf(0, 16384, -16384, 32767, -32768)
        val float = buffer(20) { for (s in listOf(0f, .5f, -.5f, 1.5f, -1f)) putFloat(s) }
        assertArrayEquals(expected, samples(float, AudioFormat.ENCODING_PCM_FLOAT))
        val packed = buffer(15) { for (s in expected) put(0x55).putShort(s) }
        assertArrayEquals(expected, samples(packed, AudioFormat.ENCODING_PCM_24BIT_PACKED))
        val int = buffer(20) { for (s in expected) putShort(0x5555).putShort(s) }
        assertArrayEquals(expected, samples(int, AudioFormat.ENCODING_PCM_32BIT))
        val short = buffer(10) { for (s in expected) putShort(s) }
        assertArrayEquals(expected, samples(short, AudioFormat.ENCODING_PCM_16BIT))
    }

    /** What is left of a sound in only one of the [channels]. */
    private fun heard(channels: Int, at: Int, mask: Int = 0) =
        Downmix(channels, mask).stereo(ShortArray(channels) { if (it == at) 10_000 else 0 }).toList()

    @Test
    fun `the speech of a film stays when its surround sound becomes stereo`() {
        val (left, right) = heard(6, at = 2)
        assertEquals(left, right)
        assertEquals(2_928, left.toInt())
        // Front, bass, back.
        assertEquals(listOf<Short>(4_142, 0), heard(6, at = 0))
        assertEquals(listOf<Short>(0, 4_142), heard(6, at = 1))
        assertEquals(listOf<Short>(0, 0), heard(6, at = 3))
        assertEquals(listOf<Short>(0, 2_928), heard(6, at = 5))
        // A decoder that says where its channels belong.
        val threeAndBass = AudioFormat.CHANNEL_OUT_STEREO or AudioFormat.CHANNEL_OUT_LOW_FREQUENCY
        assertEquals(listOf<Short>(0, 0), heard(3, at = 2, mask = threeAndBass))
    }

    @Test
    fun `the loudest surround sound does not clip`() {
        for (channels in 3..10) for (level in listOf(Short.MAX_VALUE, Short.MIN_VALUE)) {
            for (s in Downmix(channels, 0).stereo(ShortArray(channels * 2) { level })) {
                assertEquals("$channels", level.toFloat(), s.toFloat(), 2f)
            }
        }
    }
}
