package io.github.crabplay

import android.app.Notification
import android.content.Context
import android.media.MediaMetadata
import android.media.VolumeProvider
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.os.Bundle

/**
 * Android's own controls for a file that the receiver plays: on the lock screen, in the shade, on
 * headsets, watches and keyboards.
 */
class MediaControls(private val context: Context) {
    private val session = MediaSession(context, "crabplay").apply {
        setCallback(object : MediaSession.Callback() {
            override fun onPlay() = Controller.setPlaying(true)
            override fun onPause() = Controller.setPlaying(false)
            override fun onSeekTo(pos: Long) = Controller.seek(pos)
            override fun onRewind() = skip(-SKIP_MS)
            override fun onFastForward() = skip(SKIP_MS)
            override fun onStop() = Controller.stop()
            override fun onCustomAction(action: String, extras: Bundle?) = onStop()
        })
        // The sound is there, not here: the volume keys must not turn the phone up unnoticed.
        setPlaybackToRemote(object : VolumeProvider(VOLUME_CONTROL_FIXED, 1, 1) {})
    }

    val style: Notification.MediaStyle get() = Notification.MediaStyle().setMediaSession(session.sessionToken)

    /** What the controls show. The system moves the position on by itself. */
    fun show(job: Job, playback: Playback) {
        session.setMetadata(
            MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, context.resources.playing(job.media))
                .putString(MediaMetadata.METADATA_KEY_ARTIST, job.receiver.name)
                // Without one there is no bar.
                .putLong(MediaMetadata.METADATA_KEY_DURATION, playback.durationMs ?: -1)
                .build(),
        )
        session.setPlaybackState(playback.forAndroid(context.getString(R.string.stop)))
        session.isActive = true
    }

    fun release() = session.release()

    private fun skip(ms: Long) {
        val playback = ((Controller.state.value as? State.Running)?.phase as? Phase.Remote)?.playback ?: return
        Controller.seek((playback.positionMs + ms).coerceAtLeast(0))
    }

    companion object {
        /** How far the buttons and keys jump. */
        const val SKIP_MS = 10_000L
    }
}

/** For the media session. Besides play and pause, it only shows buttons with a label, as [stop] is one. */
fun Playback.forAndroid(stop: String): PlaybackState {
    val now = when (state) {
        Playback.State.PLAYING -> PlaybackState.STATE_PLAYING
        Playback.State.PAUSED -> PlaybackState.STATE_PAUSED
        else -> PlaybackState.STATE_BUFFERING
    }
    val always = PlaybackState.ACTION_PLAY or PlaybackState.ACTION_PAUSE or
        PlaybackState.ACTION_PLAY_PAUSE or PlaybackState.ACTION_STOP
    val moves = PlaybackState.ACTION_SEEK_TO or PlaybackState.ACTION_REWIND or PlaybackState.ACTION_FAST_FORWARD
    return PlaybackState.Builder()
        .setActions(if (seekable) always or moves else always)
        .setState(now, positionMs, 1f)
        .addCustomAction("stop", stop, R.drawable.ic_stop)
        .build()
}
