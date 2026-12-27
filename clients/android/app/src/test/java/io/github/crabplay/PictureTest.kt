package io.github.crabplay

import android.media.MediaCodecInfo.CodecProfileLevel
import org.junit.Assert.assertEquals
import org.junit.Test

class PictureTest {
    private fun picture(width: Int, height: Int, fps: Int, maxKbps: Int = 0) =
        Picture(intArrayOf(width, height, fps, 0, maxKbps))

    @Test
    fun `the bitrate stays within what the receiver takes`() {
        assertEquals(12_441_600, picture(1920, 1080, 60).bitrate)
        assertEquals(12_000_000, picture(1920, 1080, 60, maxKbps = 12_000).bitrate)
        assertEquals(2_764_800, picture(1280, 720, 30, maxKbps = 12_000).bitrate)
        assertEquals(2_000_000, picture(640, 480, 30).bitrate)
        assertEquals(1_000_000, picture(640, 480, 30, maxKbps = 1_000).bitrate)
    }

    @Test
    fun `the level is no higher than needed`() {
        assertEquals(CodecProfileLevel.AVCLevel31, picture(1280, 720, 30).level)
        assertEquals(CodecProfileLevel.AVCLevel32, picture(1280, 720, 60).level)
        assertEquals(CodecProfileLevel.AVCLevel4, picture(1920, 1080, 15).level)
        assertEquals(CodecProfileLevel.AVCLevel4, picture(1920, 1080, 30).level)
        assertEquals(CodecProfileLevel.AVCLevel42, picture(1920, 1080, 60).level)
    }
}
