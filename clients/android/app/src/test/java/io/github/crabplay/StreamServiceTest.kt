package io.github.crabplay

import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.net.Uri
import androidx.test.core.app.ApplicationProvider
import java.util.concurrent.TimeUnit
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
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
    private val Notification.counts get() = extras.getBoolean(Notification.EXTRA_SHOW_CHRONOMETER)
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
        val film = Phase.Remote(Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true)).forAndroid("Stop")
        assertEquals(PlaybackState.STATE_PLAYING to 60_000L, film.state to film.position)
        assertTrue(film.actions and PlaybackState.ACTION_SEEK_TO != 0L)
        assertEquals("Stop", film.customActions.single().name)
        val other = Phase.Remote(Playback(Playback.State.PAUSED)).forAndroid("Stop")
        assertEquals(PlaybackState.STATE_PAUSED, other.state)
        assertEquals(0L, other.actions and PlaybackState.ACTION_SEEK_TO)
        assertTrue(other.actions and PlaybackState.ACTION_PLAY != 0L)
    }

    @Test
    fun `Android's controls show what the user wants, too`() {
        val film = Phase.Remote(Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true))
        val lost = film.follow(film.playback.copy(state = Playback.State.RECONNECTING)).forAndroid("Stop")
        // It can still be paused, but nobody knows how far it is.
        assertEquals(PlaybackState.STATE_PLAYING to 0f, lost.state to lost.playbackSpeed)
        assertEquals(PlaybackState.STATE_PAUSED, film.setPlaying(false).forAndroid("Stop").state)
        val moved = film.seek(90_000).forAndroid("Stop")
        assertEquals(90_000L to 0f, moved.position to moved.playbackSpeed)
    }

    @Test
    fun `a wish shows at once, but not forever`() {
        val playing = Phase.Remote(Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true))
        shown(playing)
        Controller.setPlaying(false)
        assertEquals(listOf("Play", "Stop"), shown(playing).buttons)
        // Not while the receiver cannot even hear of it.
        val lost = Phase.Remote(playing.playback.copy(state = Playback.State.RECONNECTING))
        shown(lost)
        idleMainLooper(20, TimeUnit.SECONDS)
        assertEquals(listOf("Play", "Stop"), shown(lost).buttons)
        shown(playing)
        idleMainLooper(20, TimeUnit.SECONDS)
        assertEquals(listOf("Pause", "Stop"), shown(playing).buttons)
    }

    @Test
    fun `jumps in a row add up`() {
        shown(Phase.Remote(Playback(Playback.State.PAUSED, 60_000, 180_000, seekable = true)))
        repeat(3) { Controller.skip(10_000) }
        val phase = (Controller.state.value as State.Running).phase as Phase.Remote
        assertEquals(90_000L, phase.wish.toMs)
    }

    @Test
    fun `a film goes on where it broke off`() {
        fun endIn(phase: Phase): Long {
            Controller.begin(session)
            shown(phase)
            Controller.ended(session, Session.End.ByReceiver)
            return (Controller.state.value as State.Over).job.media.startMs
        }
        fun there(ms: Long, seekable: Boolean = true) =
            Phase.Remote(Playback(Playback.State.PAUSED, ms, 180_000, seekable))
        fun picture(ms: Long, durationMs: Long? = 180_000) = Phase.Playing(startedAt = 0, durationMs = durationMs, seenMs = ms)
        assertEquals(50_000L, endIn(there(50_000)))
        assertEquals(50_000L, endIn(picture(50_000)))
        val fromTheBeginning = listOf(
            there(50_000, seekable = false), there(5_000), there(175_000),
            picture(5_000), picture(175_000), picture(50_000, durationMs = null),
        )
        for (phase in fromTheBeginning) assertEquals("$phase", 0L, endIn(phase))

        val media = Media(Kind.VIDEO, Uri.EMPTY, startMs = 50_000)
        val again = object : FileSession(context, Job(media, session.job.receiver), Options()) {
            override fun play() {}
        }
        Controller.begin(again)
        again.follow(Playback(Playback.State.LOADING))
        assertEquals(State.Running(again.job), Controller.state.value)
        // It broke off once more, before it had begun.
        Controller.ended(again, Session.End.Failed(Failure("unreachable", "")))
        assertEquals(50_000L, (Controller.state.value as State.Over).job.media.startMs)
    }

    @Test
    fun `a TV that asks again does not look like a new session`() {
        val playing = Phase.Playing(startedAt = 0, health = Health.RECONNECTING)
        val asked = object : Session(context, session.job, Options()) {
            public override fun play() {
                asks()
                assertEquals(Phase.Connecting(asks = true), (Controller.state.value as State.Running).phase)
                report(playing)
                asks()
            }
        }
        Controller.begin(asked)
        asked.play()
        assertEquals(playing, (Controller.state.value as State.Running).phase)
        val shown = shown(playing.copy(health = Health.ASKS))
        assertEquals("Norway", shown.title)
    }

    @Test
    fun `a picture that is made here has no player`() {
        val asks = shown(Phase.Connecting(asks = true))
        assertEquals("Allow CrabPlay on your TV", asks.title)
        assertEquals(listOf("Cancel"), asks.buttons)
        val playing = shown(Phase.Playing(startedAt = 0))
        assertEquals(listOf("Stop"), playing.buttons)
        assertNull(playing.token)
        assertTrue(playing.counts)
        // The film waits for the receiver.
        val lost = shown(Phase.Playing(startedAt = 0, health = Health.RECONNECTING))
        assertEquals(listOf("Stop"), lost.buttons)
        assertFalse(lost.counts)
    }
}
