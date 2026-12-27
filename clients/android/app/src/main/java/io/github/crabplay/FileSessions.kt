package io.github.crabplay

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMetadataRetriever
import android.net.Uri
import android.provider.OpenableColumns
import android.text.TextPaint
import android.text.TextUtils
import android.text.format.DateUtils.formatElapsedTime
import android.util.Log
import android.view.Surface

/** A file's name for people; null if it has none, like what the photo picker gives (`1000012.mp4`). */
fun titleOf(context: Context, uri: Uri): String? = try {
    context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
        ?.use { if (it.moveToFirst()) it.getString(0) else null }
        ?.substringBeforeLast('.')
        ?.takeUnless { name -> name.all { it.isDigit() } }
} catch (e: RuntimeException) {
    // Whatever another app's provider throws; opening the file will tell.
    Log.w(Session.TAG, "no name for $uri", e)
    null
}

/** What the two kinds of file have in common. */
abstract class FileSession(context: Context, job: Job, options: Options) : Session(context, job, options) {

    protected val uri = job.media.uri!!

    protected fun setTitle(title: String?) {
        job = job.copy(media = job.media.copy(title = title))
    }

    /** When the file's media times play, on the clock of [System.nanoTime]. */
    protected class Timeline(private val firstUs: Long) {
        // Enough for the decoders to start.
        val startNs = System.nanoTime() + 300_000_000

        fun timeNs(ptsUs: Long) = startNs + (ptsUs - firstUs) * 1000
    }

    /** Sends the sound at the time it plays; the receiver does the buffering. */
    protected fun playAudio(audio: AudioDecoder, timeline: Timeline) {
        while (!isOver && !audio.ended) {
            val chunk = audio.poll() ?: continue
            val timeNs = timeline.timeNs(chunk.ptsUs)
            if (!sleepUntil(timeNs)) return
            Native.streamAudio(stream, chunk.pcm, chunk.pcm.size, timeNs / 1000)
        }
    }

    /** Waits until all [threads] played to their end or the session is over. */
    protected fun playToEnd(threads: List<Thread>, encoder: Encoder, durationUs: Long) {
        try {
            monitor(encoder, durationMs = (durationUs / 1000).takeIf { it > 0 }) { threads.none { it.isAlive } }
        } finally {
            if (threads.any { it.isAlive }) end()
            threads.forEach { it.join() }
        }
        if (!isOver) encoder.finish()
    }
}

/** Plays a video file: decoded, and encoded again as mirroring needs it. */
class VideoSession(context: Context, job: Job, options: Options) : FileSession(context, job, options) {
    private val width = options.resolution.width
    private val height = options.resolution.height

    override fun play() {
        setTitle(titleOf(context, uri))
        val extractor = MediaExtractor()
        try {
            extractor.open(context, uri)
            val format = extractor.selectFirst("video/")
                ?: throw CodedException("unplayable", "the file has no video")
            val fps = format.getInteger(MediaFormat.KEY_FRAME_RATE, 30).coerceIn(15, MAX_FPS)
            // A decoder too slow for the frame rate is still worth a try.
            format.removeKey(MediaFormat.KEY_FRAME_RATE)
            val decoder = MediaCodecList(MediaCodecList.REGULAR_CODECS).findDecoderForFormat(format)
                ?: throw CodedException("unplayable", "no decoder for ${format.getString(MediaFormat.KEY_MIME)}")
            val audio = if (options.sound) openAudio() else null
            try {
                connect(width, height, fps, audio?.rate ?: 0, audio?.channels ?: 0)
                // The file's rate is an average: a phone's video varies around it.
                Encoder(this, width, height, fps, MAX_FPS).use { encoder ->
                    val timeline = Timeline(minOf(extractor.sampleTime, audio?.firstPtsUs ?: Long.MAX_VALUE))
                    val threads = listOfNotNull(
                        startThread("video") { playVideo(extractor, format, decoder, encoder.surface, timeline) },
                        audio?.let { startThread("audio") { playAudio(it, timeline) } },
                    )
                    playToEnd(threads, encoder, format.getLong(MediaFormat.KEY_DURATION, 0))
                }
            } finally {
                audio?.close()
            }
        } finally {
            extractor.release()
        }
    }

    private fun openAudio(): AudioDecoder? = try {
        AudioDecoder(context, uri)
    } catch (e: Exception) {
        Log.i(TAG, "playing the video without sound", e)
        null
    }

    private fun playVideo(
        extractor: MediaExtractor, format: MediaFormat, codecName: String, output: Surface, timeline: Timeline,
    ) {
        val rotation = format.getInteger(MediaFormat.KEY_ROTATION, 0)
        // The canvas turns the pictures, so the decoder must not.
        format.setInteger(MediaFormat.KEY_ROTATION, 0)
        VideoCanvas(
            output, width, height,
            format.getInteger(MediaFormat.KEY_WIDTH), format.getInteger(MediaFormat.KEY_HEIGHT), rotation,
        ).use { canvas ->
            val codec = MediaCodec.createByCodecName(codecName)
            try {
                codec.configure(format, canvas.input, null, 0)
                codec.start()
                val info = MediaCodec.BufferInfo()
                var inputDone = false
                while (!isOver) {
                    if (!inputDone) inputDone = extractor.feed(codec)
                    val i = codec.dequeueOutputBuffer(info, 5_000)
                    if (i < 0) continue
                    val picture = info.size > 0
                    val timeNs = timeline.timeNs(info.presentationTimeUs)
                    if (picture && !sleepUntil(timeNs)) return
                    codec.releaseOutputBuffer(i, picture)
                    if (picture) canvas.draw(timeNs)
                    if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) return
                }
            } finally {
                codec.release()
            }
        }
    }

    private companion object {
        const val MAX_FPS = 60
    }
}

/** Plays an audio file; the picture is a title card with a progress bar. */
class AudioSession(context: Context, job: Job, options: Options) : FileSession(context, job, options) {

    override fun play() {
        setTitle(tagged() ?: titleOf(context, uri))
        AudioDecoder(context, uri).use { audio ->
            connect(CARD_WIDTH, CARD_HEIGHT, 30, audio.rate, audio.channels)
            Encoder(this, CARD_WIDTH, CARD_HEIGHT, 30).use { encoder ->
                val timeline = Timeline(audio.firstPtsUs)
                val sound = startThread("audio") { playAudio(audio, timeline) }
                val card = startThread("title-card") {
                    while (sound.isAlive && !isOver) {
                        val canvas = encoder.surface.lockHardwareCanvas()
                        try {
                            draw(canvas, (System.nanoTime() - timeline.startNs) / 1e9f, audio.durationUs / 1e6f)
                        } finally {
                            encoder.surface.unlockCanvasAndPost(canvas)
                        }
                        sleepUntil(System.nanoTime() + 200_000_000)
                    }
                }
                playToEnd(listOf(sound, card), encoder, audio.durationUs)
            }
        }
    }

    /** The song's name as its tags have it. */
    private fun tagged(): String? = MediaMetadataRetriever().use { tags ->
        try {
            tags.setDataSource(context, uri)
            tags.extractMetadata(MediaMetadataRetriever.METADATA_KEY_TITLE)?.trim()?.ifEmpty { null }
        } catch (_: RuntimeException) {
            null // no tags it can read; the decoder may do better
        }
    }

    private val title = TextPaint(Paint.ANTI_ALIAS_FLAG).apply {
        color = context.getColor(R.color.card_text)
        textSize = 56f
        textAlign = Paint.Align.CENTER
    }
    private val time = Paint(title).apply {
        color = context.getColor(R.color.card_quiet)
        textSize = 32f
    }
    private val track = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = context.getColor(R.color.card_track) }
    private val bar = Paint(track).apply { color = context.getColor(R.color.coral) }
    private val name by lazy {
        val name = job.media.title ?: context.getString(R.string.music)
        TextUtils.ellipsize(name, title, CARD_WIDTH * 0.8f, TextUtils.TruncateAt.END).toString()
    }

    /** [duration] 0: unknown. */
    private fun draw(canvas: Canvas, elapsed: Float, duration: Float) {
        val at = elapsed.coerceIn(0f, if (duration > 0) duration else Float.MAX_VALUE)
        canvas.drawColor(context.getColor(R.color.card))
        canvas.drawText(name, CARD_WIDTH / 2f, 340f, title)
        val total = if (duration > 0) " / ${formatElapsedTime(duration.toLong())}" else ""
        canvas.drawText(formatElapsedTime(at.toLong()) + total, CARD_WIDTH / 2f, 410f, time)
        // Nothing to fill without a length.
        if (duration <= 0) return
        val (left, right) = CARD_WIDTH * 0.2f to CARD_WIDTH * 0.8f
        canvas.drawRoundRect(left, 450f, right, 460f, 5f, 5f, track)
        canvas.drawRoundRect(left, 450f, left + (right - left) * at / duration, 460f, 5f, 5f, bar)
    }

    private companion object {
        const val CARD_WIDTH = 1280
        const val CARD_HEIGHT = 720
    }
}
