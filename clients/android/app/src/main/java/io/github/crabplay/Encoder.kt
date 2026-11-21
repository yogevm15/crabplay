package io.github.crabplay

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Bundle
import android.util.Log
import android.view.Surface

/**
 * A hardware H.264 encoder fed through its input [surface]; a thread drains
 * its output into the AirPlay stream. No B-frames (the stream needs
 * presentation order = decode order), low latency, and the last frame is
 * repeated when nothing changes so the receiver keeps getting pictures.
 */
class Encoder(
    val width: Int,
    val height: Int,
    fps: Int,
    bitrate: Int,
    private val stream: Long,
) {
    private val codec: MediaCodec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    val surface: Surface
    @Volatile private var running = true
    private val thread: Thread

    init {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 1_000_000L / fps * 3)
            if (android.os.Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LATENCY, 1)
            setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
            )
        }
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        surface = codec.createInputSurface()
        codec.start()
        thread = Thread({ drain() }, "h264-encoder").apply { start() }
    }

    private fun drain() {
        val info = MediaCodec.BufferInfo()
        while (running) {
            val index = try {
                codec.dequeueOutputBuffer(info, 10_000)
            } catch (e: IllegalStateException) {
                break
            }
            if (index >= 0) {
                val buf = codec.getOutputBuffer(index)
                if (buf != null && info.size > 0) {
                    try {
                        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
                            Native.streamConfig(stream, buf, info.offset, info.size)
                        } else {
                            val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                            Native.streamVideo(stream, buf, info.offset, info.size, info.presentationTimeUs, key)
                        }
                    } catch (e: RuntimeException) {
                        Log.w(TAG, "stream rejected a frame: ${e.message}")
                    }
                }
                codec.releaseOutputBuffer(index, false)
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) break
            }
            if (Native.streamWantsKeyframe(stream)) requestKeyframe()
        }
    }

    fun requestKeyframe() {
        try {
            codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
        } catch (_: IllegalStateException) {
        }
    }

    fun release() {
        running = false
        thread.join(1000)
        try {
            codec.stop()
        } catch (_: IllegalStateException) {
        }
        codec.release()
        surface.release()
    }

    companion object {
        private const val TAG = "AirPlayEncoder"

        /** Fits w×h inside 1920×1080 (either orientation), even sides. */
        fun fit(w: Int, h: Int, maxLong: Int = 1920, maxShort: Int = 1080): Pair<Int, Int> {
            val landscape = w >= h
            val (mw, mh) = if (landscape) maxLong to maxShort else maxShort to maxLong
            val scale = minOf(1.0, mw.toDouble() / w, mh.toDouble() / h)
            val ow = ((w * scale).toInt() / 2) * 2
            val oh = ((h * scale).toInt() / 2) * 2
            return ow.coerceAtLeast(16) to oh.coerceAtLeast(16)
        }
    }
}
