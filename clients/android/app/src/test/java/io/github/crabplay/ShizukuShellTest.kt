package io.github.crabplay

import android.content.Context
import android.os.Binder
import android.os.Bundle
import android.os.DeadObjectException
import android.os.IBinder
import android.os.Looper
import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import moe.shizuku.server.IShizukuService
import moe.shizuku.server.IShizukuServiceConnection
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import rikka.shizuku.Shizuku

/** The real client library with a Shizuku that is not real. */
@RunWith(RobolectricTestRunner::class)
class ShizukuShellTest {
    private val shell = ShizukuShell(ApplicationProvider.getApplicationContext<Context>())
    private val shizuku = FakeShizuku()

    /** A process of the shell. */
    private class FakeService : IWfdService.Stub() {
        var port: Int? = null
        private var isDead = false
        private var onDeath: IBinder.DeathRecipient? = null

        private fun <T> answer(value: () -> T): T = if (isDead) throw DeadObjectException() else value()
        override fun announce(port: Int) = answer { this.port = port; true }
        override fun silence() = answer { port = null }
        override fun setStreaming(on: Boolean) = answer {}
        override fun destroy() { isDead = true }
        override fun linkToDeath(recipient: IBinder.DeathRecipient, flags: Int) { onDeath = recipient }
        fun tellDeath() = onDeath?.binderDied()
    }

    private class FakeShizuku : IShizukuService.Default() {
        val binder = Binder().also { it.attachInterface(this, "moe.shizuku.server.IShizukuService") }
        val running = mutableMapOf<String, FakeService>()
        /** Their end is not told yet. */
        private val ended = mutableListOf<FakeService>()
        @Volatile var isSlow = false
        @Volatile var asked = 0

        override fun asBinder() = binder
        private val Bundle.tag get() = getString("shizuku:user-service-arg-tag")!!

        override fun addUserService(connection: IShizukuServiceConnection, options: Bundle): Int {
            asked++
            val service = running.getOrPut(options.tag) { FakeService() }
            // A process takes longer to start than to end.
            ended.forEach { it.tellDeath() }
            ended.clear()
            if (!isSlow) connection.connected(service)
            return 0
        }

        override fun removeUserService(connection: IShizukuServiceConnection?, options: Bundle): Int {
            running.remove(options.tag)?.let {
                it.destroy()
                ended += it
            }
            return 0
        }
    }

    @Before
    fun start() = Shizuku.onBinderReceived(shizuku.binder, "io.github.crabplay")

    @After
    fun end() = Shizuku.onBinderReceived(null, "io.github.crabplay")

    /** Runs [block] on another thread, as the app does, while this one is the main thread. */
    private fun <T> run(block: suspend CoroutineScope.() -> T): T = runBlocking {
        val result = async(Dispatchers.IO) { block() }
        while (!result.isCompleted) {
            shadowOf(Looper.getMainLooper()).idle()
            delay(5)
        }
        result.await()
    }

    @Test
    fun `announces again right after it was silent`() {
        repeat(3) { round ->
            assertTrue("round $round", run { shell.announce(7236) })
            assertEquals(listOf(7236), shizuku.running.values.map { it.port })
            run { shell.silence() }
            assertTrue(shizuku.running.isEmpty())
        }
    }

    @Test
    fun `ends a service that was still starting`() {
        shizuku.isSlow = true
        run {
            val search = launch { shell.announce(7236) }
            while (shizuku.asked == 0) delay(5)
            search.cancelAndJoin()
            shell.silence()
        }
        assertTrue(shizuku.running.isEmpty())
        shizuku.isSlow = false
        assertTrue(run { shell.announce(7236) })
    }

    @Test
    fun `starts another one when the shell has ended the last`() {
        assertTrue(run { shell.announce(7236) })
        val last = shizuku.running.values.single()
        shizuku.running.clear()
        last.destroy()
        assertFalse(run { shell.announce(7236) })
        last.tellDeath()
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue(run { shell.announce(7236) })
    }
}
