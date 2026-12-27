package io.github.crabplay

import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import android.media.session.MediaSession
import android.media.session.PlaybackState
import androidx.test.core.app.ApplicationProvider
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.shadows.ShadowLooper.idleMainLooper

/** What the shade and the lock screen show. */
@RunWith(RobolectricTestRunner::class)
class StreamServiceTest {
    private val context = ApplicationProvider.getApplicationContext<Context>()
    private val service = Robolectric.buildService(StreamService::class.java)

    /** Does nothing by itself. */
    private val session by lazy {
        val job = Job(Media(Kind.VIDEO, title = "Norway"), Receiver("tv", "Living Room"))
        object : Session(context, job, Options()) {
            override fun play() {}
        }
    }

    @Before
    fun start() {
        Native.init(context.filesDir.path)
        service.create()
        Controller.begin(session)
    }

    @After
    fun stop() {
        Controller.stop()
        service.destroy()
    }

    private fun shown(phase: Phase): Notification {
        Controller.report(session, phase)
        idleMainLooper()
        val notifications = shadowOf(context.getSystemService(NotificationManager::class.java))
        return notifications.allNotifications.single()
    }

    private val Notification.title get() = extras.getString(Notification.EXTRA_TITLE)
    private val Notification.text get() = extras.getString(Notification.EXTRA_TEXT)
    private val Notification.buttons get() = actions.map { "${it.title}" }
    @Suppress("DEPRECATION")
    private val Notification.token
        get() = extras.getParcelable<MediaSession.Token>(Notification.EXTRA_MEDIA_SESSION)

    @Test
    fun `a file that the receiver plays is controlled from there`() {
        val playing = shown(Phase.Remote(Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true)))
        assertEquals("Norway" to "Living Room", playing.title to playing.text)
        assertEquals(listOf("Pause", "Stop"), playing.buttons)
        assertNotNull(playing.token)

        val paused = shown(Phase.Remote(Playback(Playback.State.PAUSED, 61_000)))
        assertEquals(listOf("Play", "Stop"), paused.buttons)
        // The buttons lead here; only the last one ends it.
        service.get().onStartCommand(shadowOf(paused.actions[0].actionIntent).savedIntent, 0, 1)
        assertTrue(Controller.state.value is State.Running)
        service.get().onStartCommand(shadowOf(paused.actions[1].actionIntent).savedIntent, 0, 2)
        assertEquals(State.Idle, Controller.state.value)
    }

    @Test
    fun `Android shows a bar only where the receiver can go to another place`() {
        val film = Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true).forAndroid("Stop")
        assertEquals(PlaybackState.STATE_PLAYING to 60_000L, film.state to film.position)
        assertTrue(film.actions and PlaybackState.ACTION_SEEK_TO != 0L)
        assertEquals("Stop", film.customActions.single().name)
        val other = Playback(Playback.State.PAUSED).forAndroid("Stop")
        assertEquals(PlaybackState.STATE_PAUSED, other.state)
        assertEquals(0L, other.actions and PlaybackState.ACTION_SEEK_TO)
        assertTrue(other.actions and PlaybackState.ACTION_PLAY != 0L)
    }

    @Test
    fun `a picture that is made here has no player`() {
        val asks = shown(Phase.Connecting(asks = true))
        assertEquals("Allow CrabPlay on your TV", asks.title)
        assertEquals(listOf("Cancel"), asks.buttons)
        val playing = shown(Phase.Playing(startedAt = 0))
        assertEquals(listOf("Stop"), playing.buttons)
        assertNull(playing.token)
    }
}
