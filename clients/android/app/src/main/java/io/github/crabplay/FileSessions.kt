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
import androidx.core.util.component1
import androidx.core.util.component2
import java.io.FileNotFoundException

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

/**
 * When a file's media times play, on the clock of [System.nanoTime]. It only
 * goes on while the receiver [isReady], or that part of the file would be lost.
 * After a loss it goes [back] to what the receiver has shown: that it was lost
 * is noticed later, [missedMs] after that was sent (0: not known).
 */
class Timeline(private val firstUs: Long, private val isReady: () -> Boolean, private val missedMs: () -> Long) {
    /** The file goes on from [us]. */
    class Back(val us: Long)

    private var startNs = Long.MAX_VALUE
    /** Where it goes on once the receiver is ready again. */
    private var next: Back? = null

    /** Another one after each loss: whoever reads the file goes there. */
    @Volatile var back: Back? = null
        private set

    /** Where it went on last, from its beginning. */
    val backMs get() = back?.let { (it.us - firstUs) / 1000 } ?: 0

    /** By how much it is later than without a loss. */
    @Volatile var waitedMs = 0L
        private set

    /** [Long.MAX_VALUE] while it stands still. */
    @Synchronized
    fun timeNs(ptsUs: Long): Long {
        val now = System.nanoTime()
        if (!isReady()) {
            if (startNs != Long.MAX_VALUE && next == null) {
                val shownNs = now - missedMs() * 1_000_000
                // It may be lost again before it has shown anything.
                val leastUs = back?.us ?: firstUs
                next = Back((firstUs + (shownNs - startNs) / 1000).coerceAtLeast(leastUs))
            }
            return Long.MAX_VALUE
        }
        // Enough for one more placeholder: the receiver takes nothing before that keyframe.
        val soon = now + 300_000_000
        if (startNs == Long.MAX_VALUE) startNs = soon
        next?.let {
            val before = startNs
            startNs = soon - (it.us - firstUs) * 1000
            waitedMs += (startNs - before) / 1_000_000
            back = it
        }
        next = null
        return startNs + (ptsUs - firstUs) * 1000
    }
}

/** Skips the pictures of a video that the phone plays too slowly, so that the rest is on time. */
class LatePictures {
    /** When the last picture was drawn: drawing may be what is slow. */
    var shownNs = 0L
    private var wentBack = false
    private var patientUntilNs = 0L

    /** The file goes on from somewhere else: the decoder begins at the keyframe before that, and is late at first. */
    fun goBack() {
        wentBack = true
    }

    /** Whether to skip to a keyframe: the decoder does not catch up by itself, and the sound does not wait for it. */
    fun isTooLate(timeNs: Long, nowNs: Long): Boolean {
        if (wentBack) patientUntilNs = nowNs + CATCH_UP_NS
        wentBack = false
        if (nowNs - timeNs <= LATE_NS) patientUntilNs = 0
        return nowNs - timeNs > TOO_LATE_NS && nowNs >= patientUntilNs
    }

    /** When to show the picture for [timeNs]; null: not at all, it is late and the last one is not old yet. */
    fun show(timeNs: Long, nowNs: Long): Long? {
        val earliest = nowNs - LATE_NS
        if (timeNs < earliest && nowNs - shownNs < Session.REPEAT_MS * 1_000_000) return null
        // An older time would hold up the sound: the core keeps the two together.
        return maxOf(timeNs, earliest)
    }

    private companion object {
        const val LATE_NS = 50_000_000L
        const val TOO_LATE_NS = 500_000_000L
        const val CATCH_UP_NS = 5_000_000_000L
    }
}

/** Goes to the first keyframe from [us] on. False when there is none: it goes on where it was. */
fun MediaExtractor.skipTo(us: Long): Boolean {
    val here = sampleTime
    seekTo(us, MediaExtractor.SEEK_TO_NEXT_SYNC)
    if (sampleTime >= us) return true
    seekTo(here, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
    // Samples are not quite in the order of their times. Not every format seeks precisely.
    while (sampleTime != here && sampleTime < here + 1_000_000 && advance()) {}
    return false
}

/** What is in the file, for a receiver that plays it by itself. */
fun MediaExtractor.contents(): FileContents {
    val tracks = (0 until trackCount).map(::getTrackFormat)
    fun first(kind: String) = tracks.find { it.mime.startsWith(kind) }
    val (video, audio) = first("video/") to first("audio/")
    return FileContents(
        mime = metrics?.getString(MediaExtractor.MetricsConstants.MIME_TYPE).orEmpty(),
        durationMs = tracks.maxOfOrNull { it.getLong(MediaFormat.KEY_DURATION, 0) / 1000 }?.toInt() ?: 0,
        videoMime = video?.mime.orEmpty(),
        profile = video?.getInteger(MediaFormat.KEY_PROFILE, 0) ?: 0,
        level = video?.getInteger(MediaFormat.KEY_LEVEL, 0) ?: 0,
        width = video?.getInteger(MediaFormat.KEY_WIDTH, 0) ?: 0,
        height = video?.getInteger(MediaFormat.KEY_HEIGHT, 0) ?: 0,
        audioMime = audio?.mime.orEmpty(),
        channels = audio?.getInteger(MediaFormat.KEY_CHANNEL_COUNT, 0) ?: 0,
        sampleRate = audio?.getInteger(MediaFormat.KEY_SAMPLE_RATE, 0) ?: 0,
    )
}

private val MediaFormat.mime get() = getString(MediaFormat.KEY_MIME).orEmpty()

/** What the two kinds of file have in common. */
abstract class FileSession(context: Context, job: Job, options: Options) : Session(context, job, options) {

    protected val uri = job.media.uri!!
    /** Where to go on. */
    protected val startUs = job.media.startMs * 1000

    protected fun setTitle(title: String?) {
        job = job.copy(media = job.media.copy(title = title))
    }

    /**
     * Has the receiver play the file by itself: in its own quality, and it can be paused. False: it
     * does not, and is to be sent a picture instead.
     */
    protected fun playThere(contents: FileContents): Boolean {
        val file = context.contentResolver.openFileDescriptor(uri, "r") ?: throw FileNotFoundException("$uri")
        val title = job.media.title ?: context.getString(if (contents.videoMime.isEmpty()) R.string.music else R.string.a_video)
        return Native.filePlay(
            stream, job.receiver.id, file.detachFd(), title, contents, job.media.startMs, only = !job.receiver.can(Kind.VIDEO),
        ) { numbers -> follow(Playback(numbers)) }
    }

    private var playsThere = false

    /** Says how the file goes there. */
    fun follow(playback: Playback) {
        if (!playsThere) {
            if (playback.isPaused == null) {
                return report(Phase.Connecting(asks = playback.state == Playback.State.ASKS))
            }
            playsThere = true
            remember()
        }
        report(Phase.Remote(playback))
    }

    protected fun timeline(firstUs: Long) =
        Timeline(firstUs, { Native.streamReady(stream) }, { Native.streamStats(stream)?.get(5) ?: 0 })

    /** Reads one track of the file for [timeline], and goes back with it by [seekTo]. */
    protected inner class Reader(private val timeline: Timeline, private val seekTo: (Long) -> Unit) {
        private var back: Timeline.Back? = null

        /**
         * Waits until [ptsUs] plays and returns when that is; null when the session is over, or
         * what comes next is from another place. Calls [meanwhile] every [REPEAT_MS].
         */
        fun await(ptsUs: Long, meanwhile: () -> Unit = {}): Long? {
            while (true) {
                val timeNs = timeline.timeNs(ptsUs)
                timeline.back?.takeIf { it !== back }?.let {
                    back = it
                    seekTo(it.us)
                    return null
                }
                val next = minOf(timeNs, System.nanoTime() + REPEAT_MS * 1_000_000)
                if (!sleepUntil(next)) return null
                if (next == timeNs) return timeNs
                meanwhile()
            }
        }
    }

    /** Sends the sound at the time it plays; the receiver does the buffering. */
    protected fun playAudio(audio: AudioDecoder, timeline: Timeline) {
        val reader = Reader(timeline, audio::seekTo)
        while (!isOver && !audio.ended) {
            val chunk = audio.poll() ?: continue
            val timeNs = reader.await(chunk.ptsUs) ?: continue
            Native.streamAudio(stream, chunk.pcm, chunk.pcm.size, timeNs / 1000)
        }
    }

    /** Waits until all [threads] played from [fromUs] to their end or the session is over. */
    protected fun playToEnd(threads: List<Thread>, encoder: Encoder, timeline: Timeline, fromUs: Long, durationUs: Long) {
        try {
            val durationMs = (durationUs / 1000).takeIf { it > 0 }
            monitor(encoder, fromUs / 1000, timeline, durationMs) { threads.none { it.isAlive } }
        } finally {
            if (threads.any { it.isAlive }) end()
            threads.forEach { it.join() }
        }
        if (!isOver) encoder.finish()
    }
}

/** Plays a video file. What the receiver does not play by itself is decoded, and encoded again as mirroring needs it. */
class VideoSession(context: Context, job: Job, options: Options) : FileSession(context, job, options) {
    override fun play() {
        setTitle(titleOf(context, uri))
        val extractor = MediaExtractor()
        try {
            extractor.open(context, uri)
            val contents = extractor.contents()
            if (isForReceiver(contents) && playThere(contents)) return
            val format = extractor.selectFirst("video/")
                ?: throw CodedException("unplayable", "the file has no video")
            val fps = format.getInteger(MediaFormat.KEY_FRAME_RATE, 30).coerceIn(15, MAX_FPS)
            // A decoder too slow for the frame rate is still worth a try.
            format.removeKey(MediaFormat.KEY_FRAME_RATE)
            val decoder = MediaCodecList(MediaCodecList.REGULAR_CODECS).findDecoderForFormat(format)
                ?: throw CodedException("unplayable", "no decoder for ${format.getString(MediaFormat.KEY_MIME)}")
            if (startUs > 0) extractor.seekTo(startUs, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
            // From that keyframe on.
            val audio = if (options.sound) openAudio(if (startUs > 0) extractor.sampleTime else 0) else null
            try {
                val (width, height) = options.resolution
                val picture = connect(width, height, fps, audio?.rate ?: 0, audio?.channels ?: 0)
                // The file's rate is an average: a phone's video varies around it. The receiver's is a limit.
                val maxFps = if (picture.fps < fps) picture.fps else MAX_FPS
                Encoder(this, picture, maxFps).use { encoder ->
                    val firstUs = minOf(extractor.sampleTime, audio?.firstPtsUs ?: Long.MAX_VALUE)
                    val timeline = timeline(firstUs)
                    val threads = listOfNotNull(
                        startThread("video") {
                            playVideo(extractor, format, decoder, encoder.surface, picture, timeline)
                        },
                        audio?.let { startThread("audio") { playAudio(it, timeline) } },
                    )
                    playToEnd(threads, encoder, timeline, firstUs, format.getLong(MediaFormat.KEY_DURATION, 0))
                }
            } finally {
                audio?.close()
            }
        } finally {
            extractor.release()
        }
    }

    /** The receiver gets a file as it is, whatever the user wants less of. */
    private fun isForReceiver(contents: FileContents): Boolean {
        val lines = minOf(contents.width, contents.height)
        return options.sound && (options.lines == Options().lines || lines <= options.lines)
    }

    private fun openAudio(startUs: Long): AudioDecoder? = try {
        AudioDecoder(context, uri, startUs)
    } catch (e: Exception) {
        Log.i(TAG, "playing the video without sound", e)
        null
    }

    private fun playVideo(
        extractor: MediaExtractor, format: MediaFormat, codecName: String,
        output: Surface, picture: Picture, timeline: Timeline,
    ) {
        val rotation = format.getInteger(MediaFormat.KEY_ROTATION, 0)
        // The canvas turns the pictures, so the decoder must not.
        format.setInteger(MediaFormat.KEY_ROTATION, 0)
        VideoCanvas(
            output, picture.width, picture.height,
            format.getInteger(MediaFormat.KEY_WIDTH), format.getInteger(MediaFormat.KEY_HEIGHT), rotation,
        ).use { canvas ->
            val codec = MediaCodec.createByCodecName(codecName)
            try {
                codec.configure(format, canvas.input, null, 0)
                codec.start()
                val info = MediaCodec.BufferInfo()
                val late = LatePictures()
                var inputDone = false
                var moreKeyframes = true
                // Decoding starts at the keyframe before it.
                var fromUs = Long.MIN_VALUE
                val reader = Reader(timeline) { us ->
                    late.goBack()
                    codec.flush()
                    extractor.seekTo(us, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
                    inputDone = false
                    fromUs = us
                }
                while (!isOver) {
                    if (!inputDone) inputDone = extractor.feed(codec)
                    val i = codec.dequeueOutputBuffer(info, 5_000)
                    if (i < 0) continue
                    val end = info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0
                    if (info.size == 0) {
                        codec.releaseOutputBuffer(i, false)
                        if (end) return else continue
                    }
                    if (info.presentationTimeUs < fromUs) {
                        codec.releaseOutputBuffer(i, false)
                        continue
                    }
                    val timeNs = reader.await(info.presentationTimeUs, canvas::drawAgain) ?: continue
                    val now = System.nanoTime()
                    val showNs = late.show(timeNs, now)
                    codec.releaseOutputBuffer(i, showNs != null)
                    if (showNs != null) {
                        canvas.draw(showNs)
                        late.shownNs = System.nanoTime()
                    }
                    if (end) return
                    if (late.isTooLate(timeNs, now) && moreKeyframes && !inputDone) {
                        moreKeyframes = extractor.skipTo(info.presentationTimeUs + (now - timeNs) / 1000)
                        if (moreKeyframes) codec.flush()
                    }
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

/** Plays an audio file. For a receiver that does not play it by itself there is a picture: a title card with a progress bar. */
class AudioSession(context: Context, job: Job, options: Options) : FileSession(context, job, options) {

    override fun play() {
        setTitle(tagged() ?: titleOf(context, uri))
        if (playThere(contents())) return
        AudioDecoder(context, uri, startUs).use { audio ->
            val picture = connect(CARD_WIDTH, CARD_HEIGHT, 30, audio.rate, audio.channels)
            Encoder(this, picture).use { encoder ->
                val timeline = timeline(audio.firstPtsUs)
                val sound = startThread("audio") { playAudio(audio, timeline) }
                val card = startThread("title-card") {
                    var playedNs = 0L
                    while (sound.isAlive && !isOver) {
                        val startNs = timeline.timeNs(audio.firstPtsUs)
                        if (startNs != Long.MAX_VALUE) playedNs = maxOf(System.nanoTime() - startNs, 0)
                        val canvas = encoder.surface.lockHardwareCanvas()
                        try {
                            draw(canvas, audio.firstPtsUs / 1e6f + playedNs / 1e9f, audio.durationUs / 1e6f)
                        } finally {
                            encoder.surface.unlockCanvasAndPost(canvas)
                        }
                        sleepUntil(System.nanoTime() + REPEAT_MS * 1_000_000)
                    }
                }
                playToEnd(listOf(sound, card), encoder, timeline, audio.firstPtsUs, audio.durationUs)
            }
        }
    }

    private fun contents(): FileContents {
        val extractor = MediaExtractor()
        try {
            extractor.open(context, uri)
            return extractor.contents()
        } finally {
            extractor.release()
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
    private fun draw(canvas: Canvas, position: Float, duration: Float) {
        val at = if (duration > 0) minOf(position, duration) else position
        canvas.drawColor(context.getColor(R.color.card))
        // The receiver may want another size than the one this is laid out for.
        val scale = minOf(canvas.width / CARD_WIDTH.toFloat(), canvas.height / CARD_HEIGHT.toFloat())
        canvas.translate((canvas.width - CARD_WIDTH * scale) / 2, (canvas.height - CARD_HEIGHT * scale) / 2)
        canvas.scale(scale, scale)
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
