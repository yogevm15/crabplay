package io.github.crabplay

import android.content.Context
import android.media.AudioFormat
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.net.Uri
import java.io.FileNotFoundException
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Tells a file that cannot be read from one that Android has no decoder for. */
fun MediaExtractor.open(context: Context, uri: Uri) {
    val file = context.contentResolver.openAssetFileDescriptor(uri, "r") ?: throw FileNotFoundException("$uri")
    try {
        file.use { setDataSource(it) }
    } catch (e: IOException) {
        throw CodedException("unplayable", e.message ?: e.toString())
    }
}

/** Selects the first track of type [kind] (`audio/`, `video/`) and returns its format. */
fun MediaExtractor.selectFirst(kind: String): MediaFormat? {
    for (i in 0 until trackCount) {
        val format = getTrackFormat(i)
        if (format.getString(MediaFormat.KEY_MIME)?.startsWith(kind) == true) {
            selectTrack(i)
            return format
        }
    }
    return null
}

/** Gives [codec] the next sample if it has room; true once it got the last. */
fun MediaExtractor.feed(codec: MediaCodec): Boolean {
    val i = codec.dequeueInputBuffer(5_000)
    if (i < 0) return false
    val size = readSampleData(codec.getInputBuffer(i)!!, 0)
    if (size < 0) {
        codec.queueInputBuffer(i, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
        return true
    }
    codec.queueInputBuffer(i, 0, size, sampleTime, 0)
    advance()
    return false
}

/** Decoded sound as 16-bit samples: files with more bits are decoded to more, too. */
fun samples(pcm: ByteBuffer, encoding: Int): ShortArray {
    val data = pcm.slice().order(ByteOrder.nativeOrder())
    return when (encoding) {
        AudioFormat.ENCODING_PCM_FLOAT -> ShortArray(data.remaining() / 4) {
            (data.getFloat(it * 4) * 32768).toInt().coerceIn(-32768, 32767).toShort()
        }
        AudioFormat.ENCODING_PCM_24BIT_PACKED -> ShortArray(data.remaining() / 3) { data.getShort(it * 3 + 1) }
        AudioFormat.ENCODING_PCM_32BIT -> ShortArray(data.remaining() / 4) { data.getShort(it * 4 + 2) }
        else -> ShortArray(data.remaining() / 2).also { data.asShortBuffer().get(it) }
    }
}

/**
 * Surround sound as stereo. The speech of a film is in the centre, so that and the channels at the
 * sides and back go to both or their side, 3 dB quieter; the bass channel is left out. All of it is
 * scaled so that nothing clips.
 */
class Downmix(private val channels: Int, mask: Int) {
    private val left = FloatArray(channels)
    private val right = FloatArray(channels)

    init {
        // The channels come in the order of their bits.
        var rest = if (mask.countOneBits() == channels) mask else usualMask(channels)
        for (i in 0 until channels) {
            val position = rest.takeLowestOneBit()
            rest -= position
            val gain = if (position and AudioFormat.CHANNEL_OUT_STEREO != 0) 1f else .707f
            if (position and (LEFT or CENTRE) != 0) left[i] = gain
            if (position and (RIGHT or CENTRE) != 0) right[i] = gain
        }
        val most = maxOf(left.sum(), right.sum())
        for (side in listOf(left, right)) for (i in side.indices) side[i] /= most
    }

    fun stereo(pcm: ShortArray) = ShortArray(pcm.size / channels * 2) {
        val gains = if (it % 2 == 0) left else right
        var sum = 0f
        for (i in 0 until channels) sum += pcm[it / 2 * channels + i] * gains[i]
        sum.toInt().toShort()
    }

    private companion object {
        const val LEFT = AudioFormat.CHANNEL_OUT_FRONT_LEFT or AudioFormat.CHANNEL_OUT_FRONT_LEFT_OF_CENTER or
            AudioFormat.CHANNEL_OUT_SIDE_LEFT or AudioFormat.CHANNEL_OUT_BACK_LEFT
        const val RIGHT = AudioFormat.CHANNEL_OUT_FRONT_RIGHT or AudioFormat.CHANNEL_OUT_FRONT_RIGHT_OF_CENTER or
            AudioFormat.CHANNEL_OUT_SIDE_RIGHT or AudioFormat.CHANNEL_OUT_BACK_RIGHT
        const val CENTRE = AudioFormat.CHANNEL_OUT_FRONT_CENTER or AudioFormat.CHANNEL_OUT_BACK_CENTER

        /** For decoders that do not say. */
        fun usualMask(channels: Int) = when (channels) {
            3 -> AudioFormat.CHANNEL_OUT_STEREO or AudioFormat.CHANNEL_OUT_FRONT_CENTER
            4 -> AudioFormat.CHANNEL_OUT_QUAD
            5 -> AudioFormat.CHANNEL_OUT_QUAD or AudioFormat.CHANNEL_OUT_FRONT_CENTER
            6 -> AudioFormat.CHANNEL_OUT_5POINT1
            7 -> AudioFormat.CHANNEL_OUT_5POINT1 or AudioFormat.CHANNEL_OUT_BACK_CENTER
            8 -> AudioFormat.CHANNEL_OUT_7POINT1_SURROUND
            else -> AudioFormat.CHANNEL_OUT_STEREO
        }
    }
}

/** A file's first audio track as 16-bit PCM, mono or stereo, from [startUs] on. */
class AudioDecoder(context: Context, uri: Uri, startUs: Long) : AutoCloseable {
    class Chunk(val pcm: ShortArray, val ptsUs: Long)

    private val extractor = MediaExtractor()
    private var codec: MediaCodec? = null
    private val info = MediaCodec.BufferInfo()
    private var inputDone = false
    private var outputDone = false
    private var decodedChannels = 0
    private var encoding = AudioFormat.ENCODING_PCM_16BIT
    private var downmix: Downmix? = null
    private var first: Chunk? = null

    var rate = 0
        private set
    val channels get() = decodedChannels.coerceAtMost(2)
    val durationUs: Long
    val firstPtsUs: Long
    val ended get() = outputDone && first == null

    init {
        try {
            extractor.open(context, uri)
            val format = extractor.selectFirst("audio/") ?: throw CodedException("unplayable", "the file has no sound")
            if (startUs > 0) extractor.seekTo(startUs, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
            durationUs = format.getLong(MediaFormat.KEY_DURATION, 0)
            setOutput(format)
            codec = MediaCodec.createDecoderByType(format.getString(MediaFormat.KEY_MIME)!!).apply {
                configure(format, null, null, 0)
                start()
            }
            // Only the first output tells the rate: HE-AAC doubles it.
            val deadline = System.nanoTime() + 5_000_000_000
            while (first == null && !outputDone) {
                if (System.nanoTime() > deadline) throw CodedException("unplayable", "the sound cannot be decoded")
                first = poll()
            }
            firstPtsUs = first?.ptsUs ?: 0
        } catch (e: Throwable) {
            close()
            throw e
        }
    }

    private fun setOutput(format: MediaFormat) {
        rate = format.getInteger(MediaFormat.KEY_SAMPLE_RATE)
        decodedChannels = format.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
        encoding = format.getInteger(MediaFormat.KEY_PCM_ENCODING, AudioFormat.ENCODING_PCM_16BIT)
        downmix = if (decodedChannels <= 2) null else {
            Downmix(decodedChannels, format.getInteger(MediaFormat.KEY_CHANNEL_MASK, 0))
        }
    }

    /** Decodes on for a few milliseconds; the next PCM if there is some. */
    fun poll(): Chunk? {
        first?.let {
            first = null
            return it
        }
        val codec = codec!!
        if (!inputDone) inputDone = extractor.feed(codec)
        val i = codec.dequeueOutputBuffer(info, 5_000)
        if (i == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) setOutput(codec.outputFormat)
        if (i < 0) return null
        val pcm = samples(codec.getOutputBuffer(i)!!, encoding)
        codec.releaseOutputBuffer(i, false)
        if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) outputDone = true
        return if (pcm.isEmpty()) null else Chunk(downmix?.stereo(pcm) ?: pcm, info.presentationTimeUs)
    }

    /** Goes on from [us], or shortly before. */
    fun seekTo(us: Long) {
        codec!!.flush()
        extractor.seekTo(us, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
        first = null
        inputDone = false
        outputDone = false
    }

    override fun close() {
        codec?.release()
        extractor.release()
    }
}
