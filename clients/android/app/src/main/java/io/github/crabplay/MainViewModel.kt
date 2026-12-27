package io.github.crabplay

import android.app.Application
import android.net.ConnectivityManager
import android.net.Network
import android.net.wifi.WifiManager
import android.os.SystemClock
import android.util.Log
import android.widget.Toast
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.viewModelScope
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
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
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.runningFold
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.flow.updateAndGet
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

    init {
        if (saved[NEARBY] ?: false) wifiDirect.want(true)
    }

    private val media = saved.getStateFlow<Media?>(MEDIA, null)
    private val chosen = MutableStateFlow(preferences.receiver)
    private val addresses = MutableStateFlow(preferences.addresses)
    /** What the user chose since the app started, by [Receiver.id]: the search says it only later. */
    private val methods = MutableStateFlow(emptyMap<String, Protocol?>())
    private val chosenOptions = MutableStateFlow(preferences.options)

    val options: StateFlow<Options> = chosenOptions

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

    /** Goes up with every change to another network. */
    private val moves = MutableStateFlow(0)
    /** What answered at the typed addresses since the app started, on this network. */
    private val answers = ConcurrentHashMap<String, Receiver>()

    /** The receivers at the typed addresses. */
    private val added = combine(
        looks, addresses.map { it.keys }.distinctUntilChanged(), moves, ::Triple,
    ).flatMapLatest { (looks, typed) ->
        when {
            !looks -> emptyFlow()
            typed.isEmpty() -> flowOf(emptyList())
            else -> combine(typed.map(::receiverAt)) { it.asList() }.flowOn(Dispatchers.IO)
        }
    }

    private fun receiverAt(address: String): Flow<Receiver> {
        val unknown = Receiver(address, addresses.value[address] ?: address, added = true)
        return watch(answers[address], unknown) { ask(address)?.also { answers[address] = it } }
    }

    /** Null: nothing answers there. */
    private fun ask(address: String): Receiver? = try {
        val found = Native.probe(address)
        // The user may have removed it meanwhile.
        changeAddresses { if (address in it) it + (address to found.name) else it }
        // Its own id says nothing about where it is.
        found.copy(id = address, otherIds = found.ids.toList(), added = true)
    } catch (e: CodedException) {
        Log.i(Session.TAG, "no receiver at $address: ${e.message}")
        null
    }

    /** All receivers, and whether the search has gone on for a while. */
    private val around = combine(found, added, played, methods) { found, added, played, methods ->
        // Some may be found by now.
        val known = found.receivers.map { it.copy(otherIds = it.otherIds + added.filter { a -> it.matches(a.ids) }.map(Receiver::id)) }
        found.copy(
            receivers = (known + added.filter { a -> known.none { it.matches(a.ids) } }).map {
                it.copy(
                    needs = if (it.matches(played)) it.needs.filterValues { need -> need != Need.PIN } else it.needs,
                    chosen = if (it.id in methods) methods[it.id] else it.chosen,
                )
            },
        )
    }

    val home: StateFlow<Home> = combine(around, chosen, media, wifiDirect.state) { around, chosen, media, nearby ->
        val receivers = around.receivers
        val lastUsed = preferences.receiver
        Home(
            receivers = receivers,
            selected = receivers.find { it.matches(chosen) } ?: receivers.singleOrNull(),
            lastUsed = lastUsed,
            late = around.late,
            media = media,
            obvious = receivers.singleOrNull { media == null || it.can(media.kind) }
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
                if (since != 0L) {
                    answers.clear()
                    moves.update { it + 1 }
                }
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

    /** Always uses [method] for [receiver], or (null) what suits best. Gives false if that could not be saved. */
    fun choose(receiver: Receiver, method: Protocol?): Deferred<Boolean> {
        methods.update { it + (receiver.id to method) }
        return viewModelScope.async(Dispatchers.IO) {
            try {
                Native.choose(receiver.id, method?.id)
                true
            } catch (e: CodedException) {
                Log.w(Session.TAG, "the choice is not kept", e)
                methods.update { it - receiver.id }
                withContext(Dispatchers.Main) {
                    val app = getApplication<Application>()
                    Toast.makeText(app, app.getString(R.string.choice_not_kept, receiver.name), Toast.LENGTH_LONG).show()
                }
                false
            }
        }
    }

    /** Also looks for receivers that are not on the network, or no longer; Android may end the app while the user prepares that. */
    fun lookNearby(on: Boolean) {
        saved[NEARBY] = on
        wifiDirect.want(on)
    }

    /** Lists the receiver at [address] as well, and selects it. */
    fun addAddress(address: String) {
        changeAddresses { if (address in it) it else it + (address to null) }
        chosen.value = setOf(address)
    }

    fun removeAddress(address: String) {
        changeAddresses { it - address }
        answers.remove(address)
    }

    /** Also keeps it for the next time. */
    private fun changeAddresses(change: (Map<String, String?>) -> Map<String, String?>) {
        preferences.addresses = addresses.updateAndGet(change)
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
        const val NEARBY = "nearby"
        const val POLL_MS = 500L
        const val HELP_AFTER_MS = 8_000
    }
}

/**
 * The receiver at an address that the user gave: [known], or [unknown] until something answers when it is [asked][ask],
 * again and again as long as somebody listens. It is missing when nothing answers. One that has answered before may only
 * have missed the question; it is asked twice.
 */
fun watch(known: Receiver?, unknown: Receiver, ask: () -> Receiver?): Flow<Receiver> = flow {
    var receiver = known ?: unknown
    var misses = if (known == null) 1 else 0
    emit(receiver)
    while (true) {
        val answer = ask()
        if (answer != null) receiver = answer
        misses = if (answer != null) 0 else misses + 1
        emit(receiver.copy(missing = misses > 1))
        delay(if (answer != null) 30_000 else 10_000)
    }
}
