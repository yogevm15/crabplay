package io.github.crabplay

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

/** Wi-Fi Direct with a phone, a Shizuku and a TV that are not real. */
@RunWith(RobolectricTestRunner::class)
class WifiDirectTest {
    private val context = ApplicationProvider.getApplicationContext<Context>()
    private val preferences = Preferences(context)

    private class FakeShell : Shell {
        override var isInstalled = true
        override var isRunning = true
        override var isOutdated = false
        override var isRoot = false
        override var isAllowed = true
        override var mayAnnounce = true
        /** The port that is announced. */
        @Volatile var port: Int? = null
        @Volatile var streaming = false
        var onChange = {}

        override fun listen(onChange: () -> Unit) { this.onChange = onChange }
        override fun request() {}
        override fun open() {}
        override suspend fun announce(port: Int): Boolean {
            this.port = port
            return true
        }
        override suspend fun silence() { port = null }
        override suspend fun setStreaming(on: Boolean) { streaming = on }
    }

    /** With a TV nearby. */
    private inner class FakeRadio : Radio {
        override val exists = true
        override var isOn = true
        override var isPermitted = true
        override var isLocated = true
        override val hasMiracast = false
        val tv = Peer(MAC, "Beamer")
        @Volatile var around = emptyList<Peer>()
        /** The TV joins a phone that wants to own the group at least this much; null: nobody reacts there. */
        var picky: Int? = 0
        val intents = mutableListOf<Int?>()
        @Volatile var group: Group? = null
        @Volatile var searching = false

        /** Android does not say that it stopped. */
        var silent = false

        override suspend fun stopDiscovery() {
            searching = false
            if (silent) awaitCancellation()
        }
        override suspend fun discover(): Boolean {
            searching = true
            if (around.isEmpty()) around = listOf(tv, Peer("02:00:00:00:00:02", "In use", isFree = false))
            return true
        }
        override suspend fun peers() = around
        override suspend fun connect(peer: Peer, ownerIntent: Int?): Boolean {
            assertEquals("the TV has to see a sender", 7236, shell.port)
            intents += ownerIntent
            when (picky) {
                null -> around = listOf(tv.copy(isJoining = true))
                in 0..(ownerIntent ?: 0) -> group = Group(listOf(MAC.uppercase()), "p2p0", 5180)
                else -> around = emptyList()
            }
            return true
        }
        override suspend fun cancel() {}
        override suspend fun group() = group
        override suspend fun removeGroup() { group = null }
        override fun addressOf(group: Group) = "127.0.0.1"
    }

    private val shell = FakeShell()
    private val radio = FakeRadio()
    private fun wifiDirect(sdk: Int = 35) = WifiDirect(radio, shell, preferences, sdk)

    @Before
    fun init() = Native.init(context.filesDir.path)

    private fun code(body: () -> Unit) = assertThrows(CodedException::class.java, body).code

    @Test
    fun `says what is in the way, one thing after the other`() {
        val steps = listOf<Pair<() -> Unit, Obstacle?>>(
            { shell.isInstalled = false; shell.isRunning = false } to Obstacle.SHIZUKU_MISSING,
            { shell.isInstalled = true } to Obstacle.SHIZUKU_STOPPED,
            { shell.isRunning = true; shell.isOutdated = true } to Obstacle.SHIZUKU_OUTDATED,
            { shell.isOutdated = false; shell.isAllowed = false } to Obstacle.SHIZUKU_NOT_ALLOWED,
            { shell.isAllowed = true } to null,
            { shell.mayAnnounce = false } to Obstacle.ANDROID_TOO_OLD,
        )
        val wifiDirect = wifiDirect()
        for ((step, obstacle) in steps) {
            step()
            shell.onChange()
            assertEquals(obstacle, wifiDirect.state.value.useObstacle)
        }
        // Nobody installs Shizuku for nothing, but root may do it on every version.
        shell.mayAnnounce = true
        assertEquals(Obstacle.ANDROID_TOO_OLD, wifiDirect(sdk = 33).state.value.useObstacle)
        shell.isRoot = true
        assertNull(wifiDirect(sdk = 33).state.value.useObstacle)
    }

    @Test
    fun `finds receivers when the user wants that and the phone can`() = runBlocking {
        val wifiDirect = wifiDirect()
        var found = listOf(radio.tv)
        suspend fun until(condition: () -> Boolean) = withTimeout(10_000) { while (!condition()) delay(20) }
        val search = launch { wifiDirect.search { found = it } }
        until { found.isEmpty() }
        assertNull(shell.port)

        radio.isOn = false
        wifiDirect.want(true)
        until { wifiDirect.state.value.findObstacle == Obstacle.WIFI_OFF }
        assertNull(shell.port)
        radio.isOn = true
        until { found.isNotEmpty() }
        assertEquals(listOf(radio.tv), found)
        assertEquals(7236, shell.port)

        // A session that begins needs the announcement, too.
        val link = wifiDirect.link { false }
        assertEquals("127.0.0.1", link.open(MAC, 7236).address)
        search.cancelAndJoin()
        assertEquals(7236, shell.port)
        assertTrue("a session may be joining a receiver", radio.searching)
        link.close()
        assertNull(shell.port)
    }

    @Test
    fun `leaves the Wi-Fi alone when the search ends`() = runBlocking {
        val wifiDirect = wifiDirect()
        wifiDirect.want(true)
        val search = launch { wifiDirect.search {} }
        withTimeout(10_000) { while (!radio.searching) delay(20) }
        search.cancelAndJoin()
        assertFalse(radio.searching)
    }

    @Test
    fun `goes on when Android does not answer`() = runBlocking {
        radio.silent = true
        val wifiDirect = wifiDirect()
        wifiDirect.want(true)
        // The test does not wait for this one at its end.
        val search = CoroutineScope(Dispatchers.Default).launch { wifiDirect.search {} }
        withTimeout(10_000) {
            while (!radio.searching) delay(20)
            search.cancelAndJoin()
        }
        val link = wifiDirect.link { false }
        assertEquals("127.0.0.1", link.open(MAC, 7236).address)
        link.close()
    }

    @Test
    fun `joins a receiver and gives the group back`() {
        val link = wifiDirect().link { false }
        val group = link.open(MAC, 7236)
        assertEquals("127.0.0.1" to 5180, group.address to group.mhz)
        assertTrue(shell.streaming)
        link.close()
        assertEquals(listOf(null, null, false), listOf(radio.group, shell.port, shell.streaming))
        assertEquals(listOf<Int?>(null), radio.intents)
    }

    @Test
    fun `insists on owning the group if nothing else helps, and remembers it`() {
        radio.picky = 15
        repeat(2) {
            val link = wifiDirect().link { false }
            link.open(MAC, 7236)
            link.close()
        }
        assertEquals(listOf(null, 15, 15), radio.intents)
    }

    @Test
    fun `groups of others stay`() {
        val other = Group(listOf("02:00:00:00:00:09"), "p2p0", 0)
        radio.group = other
        val link = wifiDirect().link { false }
        assertEquals("direct-busy", code { link.open(MAC, 7236) })
        link.close()
        assertEquals(other, radio.group)
        // One with the same TV will do.
        radio.group = Group(listOf(MAC), "p2p0", 0)
        link.open(MAC, 7236)
        link.close()
        assertEquals(emptyList<Int?>(), radio.intents)
        assertEquals(listOf(MAC), radio.group?.members)
    }

    @Test
    fun `a session that ends does not wait for the receiver`() {
        radio.picky = null
        val start = System.nanoTime()
        val link = wifiDirect().link { System.nanoTime() - start > 500_000_000 }
        assertEquals("stopped", code { link.open(MAC, 7236) })
        link.close()
        assertNull(shell.port)
    }

    /** From the list of the core to the link and back; the user gives up once it is open. */
    @Test
    fun `the core lists and joins them`() {
        val stream = Native.streamNew()
        val opened = mutableListOf<String>()
        val tv = object : DirectLink {
            override fun open(mac: String, port: Int): DirectGroup {
                opened += mac
                when (opened.count { it == mac }) {
                    1 -> throw CodedException(Obstacle.SHIZUKU_STOPPED.code, "not now")
                    2 -> error("something else")
                }
                Native.streamStop(stream)
                return DirectGroup("127.0.0.1", 2437)
            }
            override fun close() { opened += "closed" }
        }
        fun connect(receiver: String) =
            Native.streamConnect(stream, receiver, 1280, 720, 30, 0, 0, 0, { null }, tv)

        Native.discover(true)
        try {
            Native.directPeers(arrayOf("Beamer", "Nonsense"), arrayOf(MAC, "no address"))
            val beamer = Native.receivers().single { it.name == "Beamer" }
            assertEquals(Need.WIFI_DIRECT, beamer.needs[Kind.SCREEN])
            assertEquals(listOf(Protocol.MIRACAST), beamer.protocols[Kind.VIDEO])
            Native.choose(beamer.id, Protocol.MIRACAST.id)
            Native.choose(beamer.id, null)
            assertEquals("other", code { Native.choose("miracast:gone", null) })
            assertEquals("miracast:$MAC", beamer.id)
            assertEquals("needs-shizuku", code { connect(beamer.id) })
            assertEquals("unsupported", code { connect(beamer.id) })
            assertEquals("stopped", code { connect(beamer.id) })
            assertEquals(listOf(MAC, "closed", MAC, "closed", MAC, "closed"), opened)
        } finally {
            Native.discover(false)
            Native.forgetReceivers()
            Native.streamEnd(stream)
        }
    }

    private companion object {
        const val MAC = "02:00:00:00:00:01"
    }
}
