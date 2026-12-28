package io.github.crabplay

import android.content.Context
import android.os.Build
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeSource
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/**
 * What keeps the phone from Wi-Fi Direct, in the order to remove it. [code] is that of a session that
 * fails because of it; [hides]: it also keeps the phone from finding anybody.
 */
enum class Obstacle(val code: String, val hides: Boolean = false) {
    WIFI_OFF("wifi-off", hides = true),
    /** Android wants the user to allow it: [SystemRadio.PERMISSIONS]. */
    NOT_PERMITTED("needs-permission", hides = true),
    /** Before Android 13, the phone's location has to be on. */
    LOCATION_OFF("location-off", hides = true),

    // Receivers only connect to a phone that announces itself, which takes Shizuku.
    /** Not even Shizuku can do it on this Android version. */
    ANDROID_TOO_OLD("needs-android-14"),
    SHIZUKU_MISSING("needs-shizuku"),
    /** Also after every restart of the phone. */
    SHIZUKU_STOPPED("needs-shizuku"),
    SHIZUKU_OUTDATED("needs-shizuku"),
    /** The user has to allow CrabPlay to use it. */
    SHIZUKU_NOT_ALLOWED("needs-shizuku"),
}

/** Miracast receivers that are not on the network: what is in the way of finding and of using them. */
data class Nearby(
    /** False: the phone has no Wi-Fi Direct, and there is nothing to offer. */
    val exists: Boolean = false,
    /** The user wants to see them: they are searched for as long as nothing is in the way. */
    val wanted: Boolean = false,
    /** All that is in the way now. Of Shizuku's only the next one is known. */
    val obstacles: List<Obstacle> = emptyList(),
    /** The phone has its own Miracast, which mirrors its screen without Shizuku ([android.provider.Settings.ACTION_CAST_SETTINGS]). */
    val builtIn: Boolean = false,
) {
    /** Why none can be found. */
    val findObstacle get() = obstacles.find { it.hides }
    /** Why a session with one would fail, apart from [findObstacle]. */
    val useObstacle get() = obstacles.find { !it.hides }
    /** Nothing the user does helps. */
    val isImpossible get() = Obstacle.ANDROID_TOO_OLD in obstacles
}

/** A receiver that Wi-Fi Direct found. */
data class Peer(
    /** Like `aa:bb:cc:dd:ee:ff`. */
    val mac: String,
    val name: String,
    /** It has no session with another device. */
    val isFree: Boolean = true,
    /** It has no button to press, but shows a PIN. */
    val showsPin: Boolean = false,
    /** It was asked to join this phone and has not refused, or has joined. */
    val isJoining: Boolean = false,
)

/** Devices that joined by Wi-Fi Direct, by their addresses, and their network. */
data class Group(val members: List<String>, val network: String?, val mhz: Int)

/** The phone's Wi-Fi Direct. */
interface Radio {
    val exists: Boolean
    val isOn: Boolean
    val isPermitted: Boolean
    /** The location is on, where Android asks for that. */
    val isLocated: Boolean
    /** The phone has its own Miracast. */
    val hasMiracast: Boolean

    /** Searches for two minutes, or until it connects. False: Android refuses. */
    suspend fun discover(): Boolean
    suspend fun stopDiscovery()
    /** All Miracast receivers found. */
    suspend fun peers(): List<Peer>
    /** Invites a receiver. [ownerIntent] says how much the phone wants to own the group, 0 to 15. False: Android refuses. */
    suspend fun connect(peer: Peer, ownerIntent: Int? = null): Boolean
    suspend fun cancel()
    /** The group that the phone is in, whoever made it. */
    suspend fun group(): Group?
    suspend fun removeGroup()
    /** The phone's IPv4 address in it, once it has one. */
    fun addressOf(group: Group): String?
}

/** Rights that an app does not have, but Shizuku. */
interface Shell {
    val isInstalled: Boolean
    val isRunning: Boolean
    val isOutdated: Boolean
    val isRoot: Boolean
    val isAllowed: Boolean
    /** Android lets it announce the phone as a Miracast sender. Only known when it [isAllowed]. */
    val mayAnnounce: Boolean

    /** Calls [onChange] whenever one of these may have changed. */
    fun listen(onChange: () -> Unit)
    /** Asks the user to allow it. */
    fun request()
    /** Opens the app. */
    fun open()

    /** Announces the phone as a Miracast sender that waits on [port]. */
    suspend fun announce(port: Int): Boolean
    suspend fun silence()
    /** A picture is being sent: nothing may hold up the Wi-Fi. */
    suspend fun setStreaming(on: Boolean)
}

/** Finds Miracast receivers by Wi-Fi Direct and joins them. One for the whole app; any thread. */
class WifiDirect(
    private val radio: Radio,
    val shell: Shell,
    private val preferences: Preferences,
    private val sdk: Int = Build.VERSION.SDK_INT,
) {
    private val current = MutableStateFlow(Nearby())
    val state: StateFlow<Nearby> = current.asStateFlow()

    init {
        refresh()
        shell.listen(::refresh)
    }

    /** Looks again what is in the way. The user may have changed anything while the app was not in front. */
    fun refresh() = current.update {
        Nearby(radio.exists, it.wanted, obstacles(), radio.hasMiracast)
    }

    private fun obstacles() = listOfNotNull(
        Obstacle.WIFI_OFF.takeUnless { radio.isOn },
        Obstacle.NOT_PERMITTED.takeUnless { radio.isPermitted },
        Obstacle.LOCATION_OFF.takeUnless { radio.isLocated },
        missingRight(),
    )

    /** Why the phone cannot be announced as a sender. */
    private fun missingRight() = when {
        // The shell may only announce from 14 on, but root may always.
        sdk < 34 && !shell.isRoot -> Obstacle.ANDROID_TOO_OLD
        !shell.isRunning -> if (shell.isInstalled) Obstacle.SHIZUKU_STOPPED else Obstacle.SHIZUKU_MISSING
        shell.isOutdated -> Obstacle.SHIZUKU_OUTDATED
        !shell.isAllowed -> Obstacle.SHIZUKU_NOT_ALLOWED
        // The maker of the phone took it away.
        !shell.mayAnnounce -> Obstacle.ANDROID_TOO_OLD
        else -> null
    }

    /** Whether the user wants to see receivers nearby. */
    fun want(on: Boolean) = current.update { it.copy(wanted = on) }

    /** Tells [report] who is there as long as the user [wants][want] that; until it is cancelled. */
    suspend fun search(report: (List<Peer>) -> Unit) =
        state.map { it.wanted && it.exists }.distinctUntilChanged().collectLatest { wanted ->
            report(emptyList())
            if (!wanted) return@collectLatest
            val me = Any()
            var asked: TimeSource.Monotonic.ValueTimeMark? = null
            try {
                while (true) {
                    refresh()
                    if (state.value.findObstacle != null) {
                        asked = null
                        report(emptyList())
                    } else {
                        if (asked == null || asked.elapsedNow() > SEARCH_AGAIN) {
                            // Some receivers only answer a sender.
                            if (state.value.useObstacle == null) announce(me, PORT)
                            radio.discover()
                            asked = TimeSource.Monotonic.markNow()
                        }
                        report(radio.peers().filter { it.isFree })
                    }
                    delay(LOOK_AGAIN)
                }
            } finally {
                withContext(NonCancellable) {
                    silence(me)
                    // Android would search on, on the Wi-Fi that a stream may need now. But not while a session,
                    // which announces itself first, may be joining a receiver: that would fail.
                    announcing.withLock {
                        if (asked != null && announcers.isEmpty()) withTimeoutOrNull(LEAVE) { radio.stopDiscovery() }
                    }
                }
            }
        }

    // -----------------------------------------------------------------------
    // The announcement

    private val announcing = Mutex()
    /** Who needs it: a search ends about when a session begins. */
    private val announcers = mutableSetOf<Any>()

    private suspend fun announce(who: Any, port: Int): Boolean = announcing.withLock {
        announcers += who
        shell.announce(port)
    }

    private suspend fun silence(who: Any) = announcing.withLock {
        if (announcers.remove(who) && announcers.isEmpty()) shell.silence()
    }

    // -----------------------------------------------------------------------
    // Sessions

    /** For a session, which [isOver] tells the end of. */
    fun link(isOver: () -> Boolean): DirectLink = Link(isOver)

    private inner class Link(private val isOver: () -> Boolean) : DirectLink {
        /** The phone was announced for this. */
        private var announced = false
        /** The group is of this link's making, not of another app's. */
        private var made = false

        override fun open(mac: String, port: Int): DirectGroup = runBlocking {
            refresh()
            val obstacle = state.value.obstacles.firstOrNull()
            if (obstacle != null) throw CodedException(obstacle.code, "Wi-Fi Direct: $obstacle")
            announced = announce(this@Link, port)
            if (!announced) throw CodedException("direct-failed", "Android did not announce the phone as a Miracast sender")
            val group = join(mac)
            val address = await(ADDRESS) { radio.addressOf(group) }
                ?: throw CodedException("direct-failed", "the phone got no address from the receiver")
            shell.setStreaming(true)
            DirectGroup(address, group.mhz)
        }

        private suspend fun join(mac: String): Group {
            radio.group()?.let { group ->
                if (mac in group) return group
                throw CodedException("direct-busy", "the phone is connected to another Wi-Fi Direct device")
            }
            // Some receivers only join when the phone insists on owning the group.
            for (insist in if (mac in preferences.groupOwners) listOf(true) else listOf(false, true)) {
                val peer = find(mac)
                made = true
                if (radio.connect(peer, INSIST.takeIf { insist })) {
                    // Somebody may have to allow it there, or to type the PIN here.
                    val limit = if (peer.showsPin) JOIN_WITH_PIN else JOIN
                    val joined = await(limit) { radio.group()?.takeIf { mac in it } ?: Unit.takeIf { refused(mac) } }
                    if (joined is Group) {
                        if (insist) preferences.groupOwners += mac
                        return joined
                    }
                    radio.cancel()
                    // Nobody has reacted: asking again would not change that.
                    if (joined == null) break
                }
            }
            throw CodedException("direct-failed", "the receiver did not join")
        }

        /** The receiver, once it is around. Android forgets one that refused. */
        private suspend fun find(mac: String): Peer {
            var asked = false
            return await(FIND) {
                radio.peers().find { it.mac.equals(mac, ignoreCase = true) }.also {
                    if (it == null && !asked) asked = radio.discover()
                }
            } ?: throw CodedException("direct-failed", "the receiver is not around")
        }

        private suspend fun refused(mac: String) =
            radio.peers().none { it.mac.equals(mac, ignoreCase = true) && it.isJoining }

        private operator fun Group.contains(mac: String) = members.any { it.equals(mac, ignoreCase = true) }

        /** Waits until [look] sees something; null: not within [limit]. */
        private suspend fun <T : Any> await(limit: Duration, look: suspend () -> T?): T? {
            val start = TimeSource.Monotonic.markNow()
            while (start.elapsedNow() < limit) {
                if (isOver()) throw CodedException("stopped", "the session is over")
                look()?.let { return it }
                delay(POLL)
            }
            return null
        }

        override fun close(): Unit = runBlocking {
            if (made) {
                made = false
                withTimeoutOrNull(LEAVE) {
                    radio.cancel()
                    radio.removeGroup()
                }
            }
            if (announced) {
                announced = false
                shell.setStreaming(false)
            }
            silence(this@Link)
        }
    }

    companion object {
        /** Until the core says another one; it nearly always takes this. */
        private const val PORT = 7236
        private val SEARCH_AGAIN = 20.seconds
        private val LOOK_AGAIN = 1.seconds
        private val POLL = 250.milliseconds
        private val FIND = 15.seconds
        private val JOIN = 60.seconds
        private val JOIN_WITH_PIN = 120.seconds
        private val ADDRESS = 10.seconds
        /** Android answers at once, if at all. */
        private val LEAVE = 1.seconds
        /** The highest wish to own the group. */
        private const val INSIST = 15

        @Volatile private var instance: WifiDirect? = null

        /** The one of the app. */
        fun of(context: Context): WifiDirect = instance ?: synchronized(this) {
            instance ?: context.applicationContext
                .let { WifiDirect(SystemRadio(it), ShizukuShell(it), Preferences(it)) }
                .also { instance = it }
        }
    }
}
