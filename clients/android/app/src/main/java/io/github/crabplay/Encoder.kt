package io.github.crabplay

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.view.Surface
import java.nio.ByteBuffer

/**
 * A hardware H.264 encoder fed through its input [surface]; a thread sends
 * its output to the session's stream. The pictures' timestamps are on the
 * clock of [System.nanoTime]. Whoever draws has to go on while the picture
 * is still, every [Session.REPEAT_MS]: a receiver that joins (again) needs a
 * new picture, and the core notices through them that one is gone.
 *
 * [fps] is what to expect, for the bitrate; more than [maxFps] are dropped.
 */
class Encoder(
    private val session: Session, width: Int, height: Int, fps: Int, maxFps: Int = fps,
) : AutoCloseable {
    private val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    val surface: Surface
    private val thread: Thread
    @Volatile private var closing = false

    /** The part of the full bitrate to use; for networks that do not take it all. */
    @Volatile var quality = 1f
    private val fullBitrate = (width.toLong() * height * fps / 10).coerceIn(MIN_BITRATE, 16_000_000)

    init {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, fullBitrate.toInt())
            setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
            )
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            // A screen may draw at 120 Hz.
            setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, maxFps.toFloat())
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            // Mirroring has no way to reorder pictures.
            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LATENCY, 1)
        }
        surface = try {
            codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            codec.createInputSurface().also { codec.start() }
        } catch (e: Throwable) {
            codec.release()
            throw e
        }
        thread = session.startThread("encoder") {
            try {
                drain()
            } catch (e: Throwable) {
                // Whoever waits for room on the surface gets an error instead.
                codec.release()
                throw e
            }
        }
    }

    /** Goes on after the session is over: whoever draws would block otherwise. */
    private fun drain() {
        val info = MediaCodec.BufferInfo()
        var used = quality
        while (!closing) {
            val index = codec.dequeueOutputBuffer(info, 10_000)
            if (index >= 0) {
                val data = codec.getOutputBuffer(index)
                if (data != null && info.size > 0) send(data, info)
                codec.releaseOutputBuffer(index, false)
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) return
            }
            if (Native.streamWantsKeyframe(session.stream)) {
                set(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            }
            if (used != quality) {
                used = quality
                set(
                    MediaCodec.PARAMETER_KEY_VIDEO_BITRATE,
                    (fullBitrate * used).toInt().coerceAtLeast(MIN_BITRATE.toInt()),
                )
            }
        }
    }

    private fun set(key: String, value: Int) = codec.setParameters(Bundle().apply { putInt(key, value) })

    private fun send(data: ByteBuffer, info: MediaCodec.BufferInfo) {
        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
            Native.streamConfig(session.stream, data, info.offset, info.size)
        } else {
            val keyframe = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
            Native.streamVideo(session.stream, data, info.offset, info.size, info.presentationTimeUs, keyframe)
        }
    }

    /** Sends what was drawn so far. Nothing may be drawn after it. */
    fun finish() {
        codec.signalEndOfInputStream()
        thread.join(2_000)
    }

    /** Nothing may draw on [surface] any more. */
    override fun close() {
        closing = true
        thread.join()
        codec.release()
        surface.release()
    }

    private companion object {
        const val MIN_BITRATE = 2_000_000L
    }
}
