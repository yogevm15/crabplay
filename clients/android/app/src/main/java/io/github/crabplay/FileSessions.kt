package io.github.crabplay

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaExtractor
import android.media.MediaFormat
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Log
import android.view.Surface

/** What the two kinds of file have in common. */
abstract class FileSession(context: Context, settings: Settings, protected val uri: Uri) :
    Session(context, settings) {

    protected val name: String by lazy {
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { if (it.moveToFirst()) it.getString(0) else null }
            ?: uri.lastPathSegment ?: "file"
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
    protected fun playToEnd(threads: List<Thread>, encoder: Encoder) {
        try {
            monitor("Playing $name") { threads.none { it.isAlive } }
        } finally {
            if (threads.any { it.isAlive }) end()
            threads.forEach { it.join() }
        }
        if (!isOver) encoder.finish()
    }
}

/** Plays a video file: decoded, and encoded again as mirroring needs it. */
class VideoSession(context: Context, settings: Settings, uri: Uri) : FileSession(context, settings, uri) {

    override fun play() {
        val extractor = MediaExtractor()
        try {
            extractor.setDataSource(context, uri, null)
            val format = extractor.selectFirst("video/") ?: throw RuntimeException("the file has no video")
            val fps = format.getInteger(MediaFormat.KEY_FRAME_RATE, 30).coerceIn(15, MAX_FPS)
            // A decoder too slow for the frame rate is still worth a try.
            format.removeKey(MediaFormat.KEY_FRAME_RATE)
            val decoder = MediaCodecList(MediaCodecList.REGULAR_CODECS).findDecoderForFormat(format)
                ?: throw RuntimeException("this phone cannot decode ${format.getString(MediaFormat.KEY_MIME)}")
            val audio = if (settings.sound) openAudio() else null
            try {
                connect(WIDTH, HEIGHT, fps, audio?.rate ?: 0, audio?.channels ?: 0)
                // The file's rate is an average: a phone's video varies around it.
                Encoder(this, WIDTH, HEIGHT, fps, MAX_FPS).use { encoder ->
                    val timeline = Timeline(minOf(extractor.sampleTime, audio?.firstPtsUs ?: Long.MAX_VALUE))
                    val threads = listOfNotNull(
                        startThread("video") { playVideo(extractor, format, decoder, encoder.surface, timeline) },
                        audio?.let { startThread("audio") { playAudio(it, timeline) } },
                    )
                    playToEnd(threads, encoder)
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
            output, WIDTH, HEIGHT,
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
class AudioSession(context: Context, settings: Settings, uri: Uri) : FileSession(context, settings, uri) {

    override fun play() {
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
                playToEnd(listOf(sound, card), encoder)
            }
        }
    }

    private val title = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        textSize = 56f
        textAlign = Paint.Align.CENTER
    }
    private val time = Paint(title).apply {
        color = Color.LTGRAY
        textSize = 32f
    }
    private val track = Paint().apply { color = Color.rgb(60, 66, 80) }
    private val bar = Paint().apply { color = Color.rgb(30, 136, 229) }

    /** [duration] 0: unknown. */
    private fun draw(canvas: Canvas, elapsed: Float, duration: Float) {
        val at = elapsed.coerceIn(0f, if (duration > 0) duration else Float.MAX_VALUE)
        canvas.drawColor(Color.rgb(20, 24, 31))
        canvas.drawText(name, CARD_WIDTH / 2f, 340f, title)
        val total = if (duration > 0) " / ${clock(duration.toLong())}" else ""
        canvas.drawText(clock(at.toLong()) + total, CARD_WIDTH / 2f, 410f, time)
        val (left, right) = CARD_WIDTH * 0.2f to CARD_WIDTH * 0.8f
        canvas.drawRect(left, 450f, right, 458f, track)
        if (duration > 0) canvas.drawRect(left, 450f, left + (right - left) * at / duration, 458f, bar)
    }

    private companion object {
        const val CARD_WIDTH = 1280
        const val CARD_HEIGHT = 720
    }
}
