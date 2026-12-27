package io.github.crabplay

import android.app.Notification
import android.content.Context
import android.media.MediaMetadata
import android.media.VolumeProvider
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.os.Bundle
import android.os.SystemClock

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
            override fun onRewind() = Controller.skip(-SKIP_MS)
            override fun onFastForward() = Controller.skip(SKIP_MS)
            override fun onStop() = Controller.stop()
            override fun onCustomAction(action: String, extras: Bundle?) = onStop()
        })
        // The sound is there, not here: the volume keys must not turn the phone up unnoticed.
        setPlaybackToRemote(object : VolumeProvider(VOLUME_CONTROL_FIXED, 1, 1) {})
    }

    val style: Notification.MediaStyle get() = Notification.MediaStyle().setMediaSession(session.sessionToken)

    /** What the controls show. The system moves the position on by itself. */
    fun show(job: Job, phase: Phase.Remote) {
        session.setMetadata(
            MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, context.resources.playing(job.media))
                .putString(MediaMetadata.METADATA_KEY_ARTIST, job.receiver.name)
                // Without one there is no bar.
                .putLong(MediaMetadata.METADATA_KEY_DURATION, phase.playback.durationMs ?: -1)
                .build(),
        )
        session.setPlaybackState(phase.forAndroid(context.getString(R.string.stop)))
        session.isActive = true
    }

    fun release() = session.release()

    companion object {
        /** How far the buttons and keys jump. */
        const val SKIP_MS = 10_000L
    }
}

/** For the media session. Besides play and pause, it only shows buttons with a label, as [stop] is one. */
fun Phase.Remote.forAndroid(stop: String): PlaybackState {
    val state = when {
        isPaused -> PlaybackState.STATE_PAUSED
        // Has no button to pause it.
        playback.state == Playback.State.LOADING -> PlaybackState.STATE_BUFFERING
        else -> PlaybackState.STATE_PLAYING
    }
    // Until the receiver is where it shall go, the time stands still.
    val runs = !isPaused && playback.state == Playback.State.PLAYING && wish.toMs == null
    val now = SystemClock.elapsedRealtime()
    val always = PlaybackState.ACTION_PLAY or PlaybackState.ACTION_PAUSE or
        PlaybackState.ACTION_PLAY_PAUSE or PlaybackState.ACTION_STOP
    val moves = PlaybackState.ACTION_SEEK_TO or PlaybackState.ACTION_REWIND or PlaybackState.ACTION_FAST_FORWARD
    return PlaybackState.Builder()
        .setActions(if (playback.seekable) always or moves else always)
        .setState(state, positionMs(now), if (runs) 1f else 0f, now)
        .addCustomAction("stop", stop, R.drawable.ic_stop)
        .build()
}
