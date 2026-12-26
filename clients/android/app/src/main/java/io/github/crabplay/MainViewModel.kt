package io.github.crabplay

import android.app.Application
import android.net.wifi.WifiManager
import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.flatMapLatest
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Where to play, and what if another app shared a file. */
data class Home(
    val receivers: List<Receiver> = emptyList(),
    val selected: Receiver? = null,
    /** Nothing was found for a while: time for some help. */
    val needsHelp: Boolean = false,
    val shared: Media? = null,
    /** There is no choice: the one receiver that was found is the only one listed. */
    val single: Boolean = false,
)

/** Finds the receivers and remembers the user's choices. */
@OptIn(ExperimentalCoroutinesApi::class)
class MainViewModel(app: Application, private val saved: SavedStateHandle) : AndroidViewModel(app) {

    private val preferences = Preferences(app)

    /** What another app shared and still needs a receiver. */
    private val shared = saved.getStateFlow<Media?>(SHARED, null)
    private val chosen = MutableStateFlow(preferences.receiver)
    private val typed = MutableStateFlow(preferences.address)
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
    private val found = combine(Controller.state, shared) { state, shared ->
        state !is State.Running || shared != null
    }.distinctUntilChanged().flatMapLatest { if (it) search() else emptyFlow() }

    val home: StateFlow<Home> = combine(found, chosen, typed, shared) { found, chosen, typed, shared ->
        val receivers = found.receivers + listOfNotNull(typed?.let { Receiver(id = it, name = it) })
        val usable = receivers.filterNot { it.needsPassword }
        Home(
            receivers = receivers,
            selected = usable.find { it.id == chosen } ?: usable.singleOrNull(),
            needsHelp = found.late && receivers.isEmpty(),
            shared = shared,
            single = found.receivers.size == 1 && receivers.size == 1,
        )
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(), Home())

    /** Looks for receivers as long as somebody listens. */
    private fun search(): Flow<Found> = flow {
        val lock = getApplication<Application>().getSystemService(WifiManager::class.java)
            .createMulticastLock("crabplay-discovery")
        val start = SystemClock.elapsedRealtime()
        lock.acquire()
        try {
            Native.discover(true)
            while (true) {
                emit(Found(Native.receivers().asList(), SystemClock.elapsedRealtime() - start > HELP_AFTER_MS))
                delay(POLL_MS)
            }
        } finally {
            Native.discover(false)
            lock.release()
        }
    }.distinctUntilChanged().flowOn(Dispatchers.IO)

    fun select(receiver: Receiver) {
        chosen.value = receiver.id
    }

    /** [receiver] is the one to offer next time. */
    fun remember(receiver: Receiver) {
        chosen.value = receiver.id
        preferences.receiver = receiver.id
    }

    /** Lists the receiver at [address] as well (null: no longer) and selects it. */
    fun setAddress(address: String?) {
        preferences.address = address
        typed.value = address
        address?.let { chosen.value = it }
    }

    fun setOptions(options: Options) {
        preferences.options = options
        chosenOptions.value = options
    }

    fun setShared(media: Media?) {
        saved[SHARED] = media
        val uri = media?.uri ?: return
        viewModelScope.launch {
            val title = withContext(Dispatchers.IO) { titleOf(getApplication(), uri) }
            if (shared.value == media) saved[SHARED] = media.copy(title = title)
        }
    }

    /** Those of [permissions] nobody asked the user for yet; not asked for again. */
    fun askOnce(permissions: Set<String>): Set<String> = permissions - preferences.asked

    fun asked(permissions: Set<String>) {
        preferences.asked += permissions
    }

    private companion object {
        const val SHARED = "shared"
        const val PENDING = "pending"
        const val POLL_MS = 500L
        const val HELP_AFTER_MS = 8_000
    }
}
