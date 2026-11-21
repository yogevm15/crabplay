package io.github.crabplay

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.IBinder
import android.util.Log
import android.view.WindowManager
import java.nio.ByteOrder
import kotlin.concurrent.thread

/**
 * Runs one session in the foreground: the screen (MediaProjection into a
 * hardware encoder), a video file (decoded onto the encoder's surface) or
 * an audio file (with a drawn title card as the picture).
 */
class StreamService : Service() {

    private var worker: Thread? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            Controller.stopRequested = true
            return START_NOT_STICKY
        }
        if (intent == null || worker?.isAlive == true) return START_NOT_STICKY
        val mode = Controller.Mode.valueOf(intent.getStringExtra(EXTRA_MODE) ?: return START_NOT_STICKY)
        val settings = Controller.Settings(
            receiver = intent.getStringExtra(EXTRA_RECEIVER) ?: return START_NOT_STICKY,
            fps = intent.getIntExtra(EXTRA_FPS, 30),
            latencyMs = intent.getIntExtra(EXTRA_LATENCY, 0),
            sound = intent.getBooleanExtra(EXTRA_SOUND, true),
        )
        val type = if (mode == Controller.Mode.SCREEN) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
        } else {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
        }
        startForeground(NOTIFICATION_ID, notification(settings.receiver), type)

        val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
        val resultData: Intent? = intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
        val uri: Uri? = intent.getParcelableExtra(EXTRA_URI, Uri::class.java)
        Controller.stopRequested = false
        worker = thread(name = "airplay-session") {
            val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val lock = wifi.createMulticastLock("airplay").apply { setReferenceCounted(false); acquire() }
            try {
                when (mode) {
                    Controller.Mode.SCREEN -> runScreen(settings, resultCode, resultData!!)
                    Controller.Mode.VIDEO -> runVideo(settings, uri!!)
                    Controller.Mode.AUDIO -> runAudio(settings, uri!!)
                }
                Controller.post("Idle", false)
            } catch (e: Throwable) {
                Log.w(TAG, "session failed", e)
                val msg = e.message ?: e.toString()
                if (msg.startsWith("pairing-required")) {
                    Controller.post("Pairing needed", false)
                    Controller.pairingNeeded(settings.receiver)
                } else {
                    Controller.post("Failed: $msg", false)
                }
            } finally {
                lock.release()
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        Controller.stopRequested = true
        super.onDestroy()
    }

    private fun notification(receiver: String): Notification {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL, "Streaming", NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 0, Intent(this, StreamService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setContentTitle("Streaming to $receiver")
            .setSmallIcon(android.R.drawable.ic_menu_upload)
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .setOngoing(true)
            .build()
    }

    /** Waits until stopped or the session ends, posting stats. */
    private fun waitWhileRunning(stream: Long, title: String, done: () -> Boolean = { false }) {
        while (!Controller.stopRequested && !done()) {
            val st = Native.streamStatus(stream)
            if (st.startsWith("ended")) break
            val parts = st.split(" ")
            if (parts.size == 4) {
                val secs = parts[1].toLong()
                val fps = if (secs > 0) parts[2].toLong() / secs else 0
                val mbps = if (secs > 0) parts[3].toLong() * 8.0 / secs / 1e6 else 0.0
                Controller.post(
                    "$title\n%d:%02d · %d fps · %.1f Mbit/s".format(secs / 60, secs % 60, fps, mbps),
                    true,
                )
            }
            Thread.sleep(500)
        }
    }

    // -----------------------------------------------------------------------
    // Screen

    private fun runScreen(s: Controller.Settings, resultCode: Int, data: Intent) {
        val mpm = getSystemService(MediaProjectionManager::class.java)
        val projection = mpm.getMediaProjection(resultCode, data)
            ?: throw RuntimeException("screen capture was not allowed")
        val stopped = object : MediaProjection.Callback() {
            override fun onStop() {
                Controller.stopRequested = true
            }
        }
        projection.registerCallback(stopped, null)
        val bounds = getSystemService(WindowManager::class.java).currentWindowMetrics.bounds
        val (w, h) = Encoder.fit(bounds.width(), bounds.height())
        val dpi = resources.displayMetrics.densityDpi
        val captureAudio = s.sound &&
            checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        Controller.post("Connecting to ${s.receiver}…", true)
        val stream = Native.streamStart(
            s.receiver, w, h, s.fps, s.latencyMs,
            if (captureAudio) 44100 else 0, if (captureAudio) 2 else 0,
        )
        var encoder: Encoder? = null
        var display: VirtualDisplay? = null
        var audio: Thread? = null
        try {
            encoder = Encoder(w, h, s.fps, bitrate(w, h, s.fps), stream)
            display = projection.createVirtualDisplay(
                "airplay", w, h, dpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                encoder.surface, null, null,
            )
            if (captureAudio) audio = thread(name = "airplay-screen-audio") { captureAudio(projection, stream) }
            waitWhileRunning(stream, "Sharing the screen")
        } finally {
            Controller.stopRequested = true
            audio?.join(1000)
            display?.release()
            encoder?.release()
            projection.stop()
            Native.streamStop(stream)
        }
    }

    private fun captureAudio(projection: MediaProjection, stream: Long) {
        val config = AudioPlaybackCaptureConfiguration.Builder(projection)
            .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
            .addMatchingUsage(AudioAttributes.USAGE_GAME)
            .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
            .build()
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(44100)
            .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
            .build()
        val record = try {
            AudioRecord.Builder()
                .setAudioFormat(format)
                .setAudioPlaybackCaptureConfig(config)
                .build()
        } catch (e: SecurityException) {
            Log.w(TAG, "no audio capture", e); return
        }
        val buf = ShortArray(44100 / 50 * 2) // 20 ms
        record.startRecording()
        try {
            while (!Controller.stopRequested) {
                val n = record.read(buf, 0, buf.size)
                if (n > 0) Native.streamAudio(stream, buf, n)
            }
        } finally {
            record.stop()
            record.release()
        }
    }

    // -----------------------------------------------------------------------
    // Files

    /** An audio track decoded to 16-bit PCM, its output format known. */
    private inner class AudioTrack(uri: Uri) {
        val extractor = MediaExtractor().apply { setDataSource(this@StreamService, uri, null) }
        val decoder: MediaCodec
        var rate = 44100
        var channels = 2
        val durationUs: Long
        private val pending = ArrayDeque<Pair<ShortArray, Long>>()
        private var inputDone = false
        private var outputDone = false
        private val info = MediaCodec.BufferInfo()

        init {
            val track = (0 until extractor.trackCount).firstOrNull {
                extractor.getTrackFormat(it).getString(MediaFormat.KEY_MIME)?.startsWith("audio/") == true
            } ?: throw RuntimeException("the file has no audio")
            extractor.selectTrack(track)
            val format = extractor.getTrackFormat(track)
            durationUs = if (format.containsKey(MediaFormat.KEY_DURATION)) format.getLong(MediaFormat.KEY_DURATION) else 0
            decoder = MediaCodec.createDecoderByType(format.getString(MediaFormat.KEY_MIME)!!)
            decoder.configure(format, null, null, 0)
            decoder.start()
            rate = format.getInteger(MediaFormat.KEY_SAMPLE_RATE)
            channels = format.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
            // Decode until the output format is known (HE-AAC doubles the
            // rate, for example), keeping what was decoded.
            var tries = 0
            while (pending.isEmpty() && !outputDone && tries++ < 500) step()
        }

        /** Feeds input and collects one output buffer if ready. */
        fun step() {
            if (!inputDone) {
                val i = decoder.dequeueInputBuffer(5_000)
                if (i >= 0) {
                    val buf = decoder.getInputBuffer(i)!!
                    val n = extractor.readSampleData(buf, 0)
                    if (n < 0) {
                        decoder.queueInputBuffer(i, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                        inputDone = true
                    } else {
                        decoder.queueInputBuffer(i, 0, n, extractor.sampleTime, 0)
                        extractor.advance()
                    }
                }
            }
            val o = decoder.dequeueOutputBuffer(info, 5_000)
            when {
                o == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    val f = decoder.outputFormat
                    rate = f.getInteger(MediaFormat.KEY_SAMPLE_RATE)
                    channels = f.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
                }
                o >= 0 -> {
                    val buf = decoder.getOutputBuffer(o)!!.order(ByteOrder.nativeOrder()).asShortBuffer()
                    val all = ShortArray(info.size / 2)
                    buf.get(all)
                    pending.addLast(stereo(all) to info.presentationTimeUs)
                    decoder.releaseOutputBuffer(o, false)
                    if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) outputDone = true
                }
            }
        }

        /** Interleaved PCM with at most two channels (the first two kept). */
        private fun stereo(pcm: ShortArray): ShortArray {
            if (channels <= 2) return pcm
            val frames = pcm.size / channels
            return ShortArray(frames * 2) { pcm[(it / 2) * channels + it % 2] }
        }

        val outChannels get() = channels.coerceAtMost(2)

        /** Sends decoded audio paced to the wall clock from [t0Ns]; false at the end. */
        fun pump(stream: Long, t0Ns: Long): Boolean {
            if (pending.isEmpty()) {
                if (outputDone) return false
                step()
                return true
            }
            val (pcm, ptsUs) = pending.first()
            // A little ahead of real time; the receiver buffers.
            val due = t0Ns + ptsUs * 1000 - 150_000_000
            val wait = due - System.nanoTime()
            if (wait > 0) Thread.sleep(wait / 1_000_000, (wait % 1_000_000).toInt())
            pending.removeFirst()
            if (pcm.isNotEmpty()) Native.streamAudio(stream, pcm, pcm.size)
            return true
        }

        fun release() {
            try { decoder.stop() } catch (_: IllegalStateException) {}
            decoder.release()
            extractor.release()
        }
    }

    private fun runVideo(s: Controller.Settings, uri: Uri) {
        val extractor = MediaExtractor().apply { setDataSource(this@StreamService, uri, null) }
        val track = (0 until extractor.trackCount).firstOrNull {
            extractor.getTrackFormat(it).getString(MediaFormat.KEY_MIME)?.startsWith("video/") == true
        } ?: run { extractor.release(); throw RuntimeException("the file has no video") }
        extractor.selectTrack(track)
        val format = extractor.getTrackFormat(track)
        var vw = format.getInteger(MediaFormat.KEY_WIDTH)
        var vh = format.getInteger(MediaFormat.KEY_HEIGHT)
        val rotation = if (format.containsKey(MediaFormat.KEY_ROTATION)) format.getInteger(MediaFormat.KEY_ROTATION) else 0
        if (rotation == 90 || rotation == 270) vw = vh.also { vh = vw }
        val fps = if (format.containsKey(MediaFormat.KEY_FRAME_RATE)) format.getInteger(MediaFormat.KEY_FRAME_RATE).coerceIn(15, 60) else 30
        val (w, h) = Encoder.fit(vw, vh)
        val audio = if (s.sound) runCatching { AudioTrack(uri) }.getOrNull() else null

        Controller.post("Connecting to ${s.receiver}…", true)
        val stream = try {
            Native.streamStart(s.receiver, w, h, fps, s.latencyMs, audio?.rate ?: 0, audio?.outChannels ?: 0)
        } catch (e: Throwable) {
            audio?.release(); extractor.release(); throw e
        }
        val encoder = Encoder(w, h, fps, bitrate(w, h, fps), stream)
        val decoder = MediaCodec.createDecoderByType(format.getString(MediaFormat.KEY_MIME)!!)
        decoder.configure(format, encoder.surface, null, 0)
        decoder.start()
        val t0 = System.nanoTime() + 300_000_000
        var videoDone = false
        val audioThread = audio?.let { a ->
            thread(name = "airplay-file-audio") {
                while (!Controller.stopRequested && a.pump(stream, t0)) Unit
            }
        }
        val videoThread = thread(name = "airplay-file-video") {
            val info = MediaCodec.BufferInfo()
            var inputDone = false
            var firstPts = -1L
            try {
                while (!Controller.stopRequested) {
                    if (!inputDone) {
                        val i = decoder.dequeueInputBuffer(5_000)
                        if (i >= 0) {
                            val n = extractor.readSampleData(decoder.getInputBuffer(i)!!, 0)
                            if (n < 0) {
                                decoder.queueInputBuffer(i, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                                inputDone = true
                            } else {
                                decoder.queueInputBuffer(i, 0, n, extractor.sampleTime, 0)
                                extractor.advance()
                            }
                        }
                    }
                    val o = decoder.dequeueOutputBuffer(info, 5_000)
                    if (o >= 0) {
                        if (firstPts < 0) firstPts = info.presentationTimeUs
                        val due = t0 + (info.presentationTimeUs - firstPts) * 1000
                        val wait = due - System.nanoTime()
                        if (wait > 0) Thread.sleep(wait / 1_000_000, (wait % 1_000_000).toInt())
                        decoder.releaseOutputBuffer(o, System.nanoTime())
                        if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) break
                    }
                }
            } finally {
                videoDone = true
            }
        }
        val name = displayName(uri)
        try {
            waitWhileRunning(stream, "Playing $name") { videoDone }
        } finally {
            Controller.stopRequested = true
            videoThread.join(2000)
            audioThread?.join(2000)
            try { decoder.stop() } catch (_: IllegalStateException) {}
            decoder.release()
            encoder.release()
            audio?.release()
            extractor.release()
            Native.streamStop(stream)
        }
    }

    private fun runAudio(s: Controller.Settings, uri: Uri) {
        val audio = AudioTrack(uri)
        val (w, h) = 1280 to 720
        val fps = 30
        Controller.post("Connecting to ${s.receiver}…", true)
        val stream = try {
            Native.streamStart(
                s.receiver, w, h, fps, s.latencyMs,
                if (s.sound) audio.rate else 0, if (s.sound) audio.outChannels else 0,
            )
        } catch (e: Throwable) {
            audio.release(); throw e
        }
        val encoder = Encoder(w, h, fps, 2_000_000, stream)
        val name = displayName(uri)
        val t0 = System.nanoTime() + 300_000_000
        var audioDone = false
        val audioThread = thread(name = "airplay-file-audio") {
            try {
                while (!Controller.stopRequested && audio.pump(stream, t0)) {
                    if (!s.sound) Unit
                }
            } finally {
                audioDone = true
            }
        }
        val cardThread = thread(name = "airplay-title-card") {
            val title = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE; textSize = 56f; textAlign = Paint.Align.CENTER }
            val small = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.LTGRAY; textSize = 32f; textAlign = Paint.Align.CENTER }
            val bar = Paint().apply { color = Color.rgb(30, 136, 229) }
            val track = Paint().apply { color = Color.rgb(60, 66, 80) }
            while (!Controller.stopRequested && !audioDone) {
                val elapsedUs = ((System.nanoTime() - t0) / 1000).coerceAtLeast(0)
                val canvas: Canvas = try {
                    encoder.surface.lockHardwareCanvas()
                } catch (e: Exception) {
                    break
                }
                canvas.drawColor(Color.rgb(20, 24, 31))
                canvas.drawText(name, w / 2f, h / 2f - 20, title)
                val secs = elapsedUs / 1_000_000
                val total = audio.durationUs / 1_000_000
                val time = if (total > 0) "%d:%02d / %d:%02d".format(secs / 60, secs % 60, total / 60, total % 60)
                else "%d:%02d".format(secs / 60, secs % 60)
                canvas.drawText(time, w / 2f, h / 2f + 50, small)
                val left = w * 0.2f
                val right = w * 0.8f
                canvas.drawRect(left, h / 2f + 90, right, h / 2f + 98, track)
                if (audio.durationUs > 0) {
                    val p = (elapsedUs.toFloat() / audio.durationUs).coerceIn(0f, 1f)
                    canvas.drawRect(left, h / 2f + 90, left + (right - left) * p, h / 2f + 98, bar)
                }
                encoder.surface.unlockCanvasAndPost(canvas)
                Thread.sleep(200)
            }
        }
        try {
            waitWhileRunning(stream, "Playing $name") { audioDone }
        } finally {
            Controller.stopRequested = true
            audioThread.join(2000)
            cardThread.join(2000)
            encoder.release()
            audio.release()
            Native.streamStop(stream)
        }
    }

    private fun displayName(uri: Uri): String {
        contentResolver.query(uri, arrayOf(android.provider.OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) return it.getString(0)
        }
        return uri.lastPathSegment ?: "file"
    }

    private fun bitrate(w: Int, h: Int, fps: Int): Int =
        (w.toLong() * h * fps / 10).coerceIn(2_000_000, 16_000_000).toInt()

    companion object {
        private const val TAG = "AirPlaySender"
        private const val CHANNEL = "streaming"
        private const val NOTIFICATION_ID = 1
        const val ACTION_STOP = "io.github.crabplay.STOP"
        const val EXTRA_MODE = "mode"
        const val EXTRA_RECEIVER = "receiver"
        const val EXTRA_FPS = "fps"
        const val EXTRA_LATENCY = "latency"
        const val EXTRA_SOUND = "sound"
        const val EXTRA_URI = "uri"
        const val EXTRA_RESULT_CODE = "resultCode"
        const val EXTRA_RESULT_DATA = "resultData"
    }
}
