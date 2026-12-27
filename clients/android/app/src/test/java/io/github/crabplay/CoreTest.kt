package io.github.crabplay

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import java.io.File
import java.io.FileInputStream
import java.net.InetAddress
import java.net.ServerSocket
import kotlin.concurrent.thread
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

/** Sessions with the real core, up to where a receiver would have to answer. */
@RunWith(RobolectricTestRunner::class)
class CoreTest {
    private val context = ApplicationProvider.getApplicationContext<Context>()

    /** Only connects. */
    private inner class Dial(address: String) :
        Session(context, Job(Media(Kind.SCREEN), Receiver(address, "TV")), Options()) {
        override fun play() {
            connect(1280, 720, 30, 44_100, 2)
        }
    }

    private companion object {
        /** Kept, because Java would close once more what the core has closed. */
        val opened = mutableListOf<FileInputStream>()

        /** What `detachFd()` returns on a phone; Robolectric lacks it. */
        fun detached(file: File): Int {
            opened += file.inputStream()
            return File("/proc/self/fd").listFiles()!!.last { it.canonicalPath == file.canonicalPath }.name.toInt()
        }
    }

    @Before
    fun init() = Native.init(context.filesDir.path)

    @After
    fun reset() = Controller.stop()

    @Test
    fun `an error arrives with its code`() {
        val port = ServerSocket(0).use { it.localPort }
        val session = Dial("127.0.0.1:$port")
        Controller.begin(session)
        assertEquals(State.Running(session.job), Controller.state.value)
        Controller.ended(session, session.run())
        val over = Controller.state.value as State.Over
        assertEquals("unreachable", over.failure!!.code)
        assertTrue(over.failure.detail, "127.0.0.1:$port" in over.failure.detail)
    }

    @Test
    fun `stopping while it connects ends it quietly`() {
        // A receiver that never answers.
        ServerSocket(0, 1, InetAddress.getLoopbackAddress()).use { tv ->
            val session = Dial("127.0.0.1:${tv.localPort}")
            Controller.begin(session)
            thread {
                tv.accept()
                Controller.stop()
            }
            val end = session.run()
            assertEquals(Session.End.Quiet, end)
            Controller.ended(session, end)
            assertEquals(State.Idle, Controller.state.value)
        }
    }

    @Test
    fun `a new session replaces the old one`() {
        val (old, new) = Dial("127.0.0.1:9") to Dial("127.0.0.1:9")
        Controller.begin(old)
        Controller.begin(new)
        assertTrue(old.isOver)
        // Whatever the old one still says does not matter.
        Controller.report(old, Phase.Pairing())
        Controller.ended(old, Session.End.ByReceiver)
        assertEquals(State.Running(new.job), Controller.state.value)
    }

    @Test
    fun `a stream that never connected has not started`() {
        val stream = Native.streamNew()
        assertFalse(Native.streamStarted(stream))
        assertNull(Native.streamProtocol(stream))
        Native.streamEnd(stream)
        assertFalse(Native.streamStarted(stream))
    }

    @Test
    fun `a file that the receiver does not play by itself is left to the phone`() {
        val file = File(context.filesDir, "film.mp4").apply { writeText("a film") }
        val stream = Native.streamNew()
        val contents = FileContents("video/mp4", 60_000, "video/avc", audioMime = "audio/mp4a-latm")
        // Only an address, so an AirPlay receiver.
        assertFalse(Native.filePlay(stream, "127.0.0.1:9", detached(file), "A film", contents, startMs = 1000, only = false) {})
        Native.filePlaying(stream, false)
        Native.fileSeek(stream, 1000)
        assertFalse(Native.streamEnd(stream))
    }

    @Test
    fun `nothing is found before looking`() = assertEquals(0, Native.receivers().size)
}
