package io.github.crabplay

import android.app.Application
import android.net.ConnectivityManager
import android.net.Network
import android.net.wifi.WifiManager
import android.os.SystemClock
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.emitAll
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.flatMapLatest
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.runningFold
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Where to play, and what if that is known first. */
data class Home(
    val receivers: List<Receiver> = emptyList(),
    val selected: Receiver? = null,
    /** The [Receiver.ids] of the one used last. */
    val lastUsed: Set<String> = emptySet(),
    /** The search has gone on for a while: time to offer some help. */
    val late: Boolean = false,
    /** Waits for a receiver: another app shared it, or none was selected. */
    val media: Media? = null,
    /** Where [media] plays without asking: the only receiver around, and the one used last. */
    val obvious: Receiver? = null,
    /** Receivers that are not on the network. */
    val nearby: Nearby = Nearby(),
)

/** Finds the receivers and remembers the user's choices. */
@OptIn(ExperimentalCoroutinesApi::class)
class MainViewModel(app: Application, private val saved: SavedStateHandle) : AndroidViewModel(app) {

    private val preferences = Preferences(app)
    private val wifiDirect = WifiDirect.of(app)

    private val media = saved.getStateFlow<Media?>(MEDIA, null)
    private val chosen = MutableStateFlow(preferences.receiver)
    private val typed = MutableStateFlow(preferences.address)
    /** What the user chose since the app started, by [Receiver.id]: the search says it only later. */
    private val methods = MutableStateFlow(emptyMap<String, Protocol?>())
    private val chosenOptions = MutableStateFlow(preferences.options)

    val options: StateFlow<Options> = chosenOptions
    val address: StateFlow<String?> = typed

    /** The permissions to explain before Android asks for them. */
    var explained by mutableStateOf(emptySet<String>())

    /** Asked for by the user, and waiting for a permission, a file or the screen; survives the wait. */
    var pending: Job?
        get() = saved[PENDING]
        set(value) = saved.set(PENDING, value)

    private data class Found(val receivers: List<Receiver> = emptyList(), val late: Boolean = false)

    // Not while streaming: it would share the Wi-Fi with the stream.
    private val looks = combine(Controller.state, media) { state, media ->
        state !is State.Running || media != null
    }.distinctUntilChanged()

    private val found = looks.flatMapLatest { if (it) search() else emptyFlow() }

    /** Those that played since the app started: paired, even if the search does not know yet. */
    private val played = Controller.state.runningFold(emptySet<String>()) { played, state ->
        if (state is State.Running && state.phase is Phase.Playing) played + state.job.receiver.ids else played
    }.distinctUntilChanged()

    /** What answered at the typed address since the app started. */
    private var answer: Receiver? = null

    /** The receiver at the typed address, which is asked what it is until it answers. */
    private val added = combine(looks, typed, ::Pair).flatMapLatest { (looks, address) ->
        when {
            !looks -> emptyFlow()
            address == null -> flowOf(null)
            else -> flow {
                val unknown = Receiver(address, preferences.addressName ?: address)
                var known = answer?.takeIf { it.id == address }
                emit(known ?: unknown)
                while (known == null) {
                    known = ask(address)
                    answer = known
                    emit(known ?: unknown.copy(missing = true))
                    if (known == null) delay(ASK_AGAIN_MS)
                }
            }.flowOn(Dispatchers.IO)
        }
    }

    /** Null: nothing answers there. */
    private fun ask(address: String): Receiver? = try {
        val found = Native.probe(address)
        // The user may have typed another one meanwhile.
        if (typed.value == address) preferences.addressName = found.name
        // Its own id says nothing about where it is.
        found.copy(id = address, otherIds = found.ids.toList())
    } catch (e: CodedException) {
        Log.i(Session.TAG, "no receiver at $address: ${e.message}")
        null
    }

    /** All receivers, and whether the search has gone on for a while. */
    private val around = combine(found, added, played, methods) { found, added, played, methods ->
        // It may be found by now.
        val same = added?.let { found.receivers.find { it.matches(added.ids) } }
        val receivers = when {
            added == null -> found.receivers
            same == null -> found.receivers + added
            else -> found.receivers.map { if (it == same) it.copy(otherIds = it.otherIds + added.id) else it }
        }
        found.copy(
            receivers = receivers.map {
                it.copy(
                    needs = if (it.matches(played)) it.needs.filterValues { need -> need != Need.PIN } else it.needs,
                    chosen = if (it.id in methods) methods[it.id] else it.chosen,
                )
            },
        )
    }

    val home: StateFlow<Home> = combine(around, chosen, media, wifiDirect.state) { around, chosen, media, nearby ->
        val usable = around.receivers.filterNot { it.isLocked }
        val lastUsed = preferences.receiver
        Home(
            receivers = around.receivers,
            selected = usable.find { it.matches(chosen) } ?: usable.singleOrNull(),
            lastUsed = lastUsed,
            late = around.late,
            media = media,
            obvious = usable.singleOrNull { media == null || it.can(media.kind) }
                ?.takeIf { it.matches(lastUsed) && !it.missing },
            nearby = nearby,
        )
        // Turning the phone does not start the search anew.
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), Home())

    /** The network searched so far, and since when. */
    private var searched: Network? = null
    private var since = 0L

    /** Looks for receivers as long as somebody listens. */
    private fun search(): Flow<Found> = flow {
        val app = getApplication<Application>()
        val networks = app.getSystemService(ConnectivityManager::class.java)
        val lock = app.getSystemService(WifiManager::class.java).createMulticastLock("crabplay-discovery")
        lock.acquire()
        try {
            coroutineScope {
                launch {
                    wifiDirect.search { peers ->
                        Native.directPeers(peers.map { it.name }.toTypedArray(), peers.map { it.mac }.toTypedArray())
                    }
                }
                emitAll(found(networks))
            }
        } finally {
            Native.discover(false)
            lock.release()
        }
    }.distinctUntilChanged().flowOn(Dispatchers.IO)

    /** Those that the core finds. */
    private fun found(networks: ConnectivityManager): Flow<Found> = flow {
        while (true) {
            val network = networks.activeNetwork
            if (network != searched || since == 0L) {
                // Another network has other receivers, maybe of the same name.
                Native.forgetReceivers()
                searched = network
                since = SystemClock.elapsedRealtime()
            }
            Native.discover(true)
            emit(Found(Native.receivers().asList(), SystemClock.elapsedRealtime() - since > HELP_AFTER_MS))
            delay(POLL_MS)
        }
    }

    fun select(receiver: Receiver) {
        chosen.value = receiver.ids
    }

    /** Always uses [method] for [receiver], or (null) what suits best. */
    fun choose(receiver: Receiver, method: Protocol?) {
        methods.update { it + (receiver.id to method) }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                Native.choose(receiver.id, method?.id)
            } catch (e: CodedException) {
                Log.w(Session.TAG, "the choice is not kept", e)
            }
        }
    }

    /** Lists the receiver at [address] as well (null: no longer) and selects it. */
    fun setAddress(address: String?) {
        preferences.address = address
        typed.value = address
        address?.let { chosen.value = setOf(it) }
    }

    fun setOptions(options: Options) {
        preferences.options = options
        chosenOptions.value = options
    }

    /** [media] waits for a receiver from now on; null: nothing does. */
    fun setMedia(media: Media?) {
        saved[MEDIA] = media
        val uri = media?.uri ?: return
        viewModelScope.launch {
            val title = withContext(Dispatchers.IO) { titleOf(getApplication(), uri) }
            if (this@MainViewModel.media.value == media) saved[MEDIA] = media.copy(title = title)
        }
    }

    /** Explains those of [permissions] that were not explained yet; false if there are none. */
    fun explain(permissions: Set<String>): Boolean {
        explained = permissions - preferences.explained
        return explained.isNotEmpty()
    }

    /** The user has read it and answered. */
    fun answered(): Set<String> = explained.also {
        preferences.explained += it
        explained = emptySet()
    }

    /** Nothing starts after all. */
    fun cancel() {
        explained = emptySet()
        pending = null
    }

    /** Android has asked for these; it asks twice at most. */
    var asked: Set<String> by preferences::asked

    private companion object {
        const val MEDIA = "media"
        const val PENDING = "pending"
        const val POLL_MS = 500L
        const val HELP_AFTER_MS = 8_000
        const val ASK_AGAIN_MS = 10_000L
    }
}
