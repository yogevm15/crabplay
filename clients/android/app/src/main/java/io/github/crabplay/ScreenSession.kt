package io.github.crabplay

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.hardware.display.DisplayManager
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Surface
import androidx.core.util.component1
import androidx.core.util.component2

/** Shares the screen and the sound other apps play. */
class ScreenSession(
    context: Context,
    job: Job,
    options: Options,
    private val consent: Intent,
) : Session(context, job, options) {

    override fun play() {
        val projection = context.getSystemService(MediaProjectionManager::class.java)
            .getMediaProjection(Activity.RESULT_OK, consent)
            ?: throw CodedException("not-captured", "screen capture was not allowed")
        val callback = object : MediaProjection.Callback() {
            // Stopped from the status bar, or by Android because the phone was locked.
            override fun onStop() =
                if (context.getSystemService(KeyguardManager::class.java).isKeyguardLocked) {
                    fail(CodedException("locked", "Android ended the screen capture: the phone is locked"))
                } else {
                    stop()
                }
        }
        projection.registerCallback(callback, Handler(Looper.getMainLooper()))
        try {
            share(projection)
        } finally {
            projection.unregisterCallback(callback)
            projection.stop()
        }
    }

    private fun share(projection: MediaProjection) {
        val sound = options.sound &&
            context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        val (width, height) = options.resolution
        val picture = connect(width, height, options.fps, if (sound) AUDIO_RATE else 0, 2)
        Encoder(this, picture).use { encoder ->
            val video = startThread("screen") { capture(projection, encoder.surface, picture) }
            val audio = if (sound) startThread("screen-audio") { captureAudio(projection) } else null
            try {
                monitor(encoder, silent = options.sound && !sound)
            } finally {
                end()
                audio?.join()
                video.join()
            }
        }
    }

    /** The screen only gives a picture when something on it changes; the canvas goes on with the last one. */
    private fun capture(projection: MediaProjection, output: Surface, picture: Picture) {
        val (width, height) = picture.width to picture.height
        VideoCanvas(output, width, height, width, height).use { canvas ->
            // The system fits the screen into the picture, however the phone is turned.
            val display = projection.createVirtualDisplay(
                "crabplay", width, height, context.resources.displayMetrics.densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, canvas.input, null, null,
            )
            try {
                while (!isOver) canvas.drawNext(REPEAT_MS)
            } finally {
                display?.release()
            }
        }
    }

    /** Only with the permission to record, which [share] checks. */
    @SuppressLint("MissingPermission")
    private fun captureAudio(projection: MediaProjection) {
        val pcm = ShortArray(AUDIO_RATE) // half a second
        val record = try {
            AudioRecord.Builder()
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(AUDIO_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                        .build(),
                )
                .setBufferSizeInBytes(pcm.size * 2)
                .setAudioPlaybackCaptureConfig(
                    AudioPlaybackCaptureConfiguration.Builder(projection)
                        .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                        .addMatchingUsage(AudioAttributes.USAGE_GAME)
                        .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                        .build(),
                )
                .build()
                .apply { startRecording() }
        } catch (e: RuntimeException) {
            Log.w(TAG, "sharing the screen without sound", e)
            return
        }
        try {
            do {
                // Not a blocking read: that could outlast the session.
                val n = record.read(pcm, 0, pcm.size, AudioRecord.READ_NON_BLOCKING)
                if (n < 0) {
                    Log.w(TAG, "the sound capture ended ($n)")
                    return
                }
                val now = System.nanoTime()
                // The last sample was captured just now.
                if (n > 0) Native.streamAudio(stream, pcm, n, now / 1000 - n / 2 * 1_000_000L / AUDIO_RATE)
            } while (sleepUntil(now + 10_000_000))
        } finally {
            record.release()
        }
    }

    private companion object {
        const val AUDIO_RATE = 44_100
    }
}
