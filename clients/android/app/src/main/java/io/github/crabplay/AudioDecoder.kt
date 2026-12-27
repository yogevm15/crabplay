package io.github.crabplay

import android.content.Context
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.net.Uri
import java.io.FileNotFoundException
import java.io.IOException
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

/** A file's first audio track as 16-bit PCM, mono or stereo. */
class AudioDecoder(context: Context, uri: Uri) : AutoCloseable {
    class Chunk(val pcm: ShortArray, val ptsUs: Long)

    private val extractor = MediaExtractor()
    private var codec: MediaCodec? = null
    private val info = MediaCodec.BufferInfo()
    private var inputDone = false
    private var outputDone = false
    private var decodedChannels = 0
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
        val pcm = ShortArray(info.size / 2)
        codec.getOutputBuffer(i)!!.order(ByteOrder.nativeOrder()).asShortBuffer().get(pcm)
        codec.releaseOutputBuffer(i, false)
        if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) outputDone = true
        return if (pcm.isEmpty()) null else Chunk(firstTwoChannels(pcm), info.presentationTimeUs)
    }

    private fun firstTwoChannels(pcm: ShortArray): ShortArray {
        val n = decodedChannels
        return if (n <= 2) pcm else ShortArray(pcm.size / n * 2) { pcm[it / 2 * n + it % 2] }
    }

    override fun close() {
        codec?.release()
        extractor.release()
    }
}
