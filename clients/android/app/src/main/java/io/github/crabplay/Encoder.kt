package io.github.crabplay

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecInfo.CodecCapabilities
import android.media.MediaCodecInfo.CodecProfileLevel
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
 * The frame rate of [picture] is what to expect, for the bitrate; more than
 * [maxFps] are dropped.
 */
class Encoder(
    private val session: Session, picture: Picture, maxFps: Int = picture.fps,
) : AutoCloseable {
    private val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    val surface: Surface
    private val thread: Thread
    @Volatile private var closing = false

    /** The part of the full bitrate to use; for networks that do not take it all. */
    @Volatile var quality = 1f
    private val fullBitrate = picture.bitrate
    private val minBitrate = minOf(MIN_BITRATE, fullBitrate)

    init {
        val format = MediaFormat.createVideoFormat(
            MediaFormat.MIMETYPE_VIDEO_AVC, picture.width, picture.height,
        ).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, fullBitrate)
            setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
            )
            setInteger(MediaFormat.KEY_FRAME_RATE, picture.fps)
            // A screen may draw at 120 Hz.
            setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, maxFps.toFloat())
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            // Mirroring has no way to reorder pictures.
            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LATENCY, 1)
            if (picture.baseline) {
                val known = codec.codecInfo.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).profileLevels
                // Encoders use nothing of Baseline that its constrained form lacks, and some only know the old name.
                val constrained = known.any { it.profile == CodecProfileLevel.AVCProfileConstrainedBaseline }
                setInteger(
                    MediaFormat.KEY_PROFILE,
                    if (constrained) CodecProfileLevel.AVCProfileConstrainedBaseline
                    else CodecProfileLevel.AVCProfileBaseline,
                )
                // The older kind of encoder (OMX) refuses a profile without a level.
                setInteger(MediaFormat.KEY_LEVEL, picture.level)
            }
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
                    (fullBitrate * used).toInt().coerceAtLeast(minBitrate),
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
}

private const val MIN_BITRATE = 2_000_000
private const val MAX_BITRATE = 16_000_000

/** A good bitrate for it, in bit/s. */
val Picture.bitrate: Int
    get() {
        val good = (width.toLong() * height * fps / 10).coerceIn(MIN_BITRATE.toLong(), MAX_BITRATE.toLong())
        return minOf(good, (maxKbps ?: Int.MAX_VALUE) * 1000L).toInt()
    }

/** The lowest H.264 level that is enough for it: receivers look at what the stream claims. */
val Picture.level: Int
    get() {
        // Table A-1 of the standard, in macroblocks for a picture and for a second.
        val size = ((width + 15) / 16) * ((height + 15) / 16)
        val speed = size * fps
        return when {
            size <= 3_600 && speed <= 108_000 -> CodecProfileLevel.AVCLevel31
            size <= 5_120 && speed <= 216_000 -> CodecProfileLevel.AVCLevel32
            size <= 8_192 && speed <= 245_760 -> CodecProfileLevel.AVCLevel4
            else -> CodecProfileLevel.AVCLevel42
        }
    }
