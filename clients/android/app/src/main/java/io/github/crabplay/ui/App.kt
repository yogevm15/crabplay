package io.github.crabplay.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.navigation3.runtime.NavEntry
import androidx.navigation3.ui.NavDisplay
import io.github.crabplay.Home
import io.github.crabplay.Job
import io.github.crabplay.Media
import io.github.crabplay.Nearby
import io.github.crabplay.Need
import io.github.crabplay.Obstacle
import io.github.crabplay.Options
import io.github.crabplay.Protocol
import io.github.crabplay.Receiver
import io.github.crabplay.State

/** What the user can do. */
interface AppActions {
    fun select(receiver: Receiver)
    /** Always connects to it by [method], or (null) by what suits best. */
    fun choose(receiver: Receiver, method: Protocol?)
    /** null: forget it. */
    fun setAddress(address: String?)
    /** Asks for the file or the screen if [job] lacks it. */
    fun start(job: Job)
    /** The same, but with what suits best from now on instead of the method that the user chose. */
    fun startAutomatically(job: Job)
    /** Asks for a receiver for [media]; null: not any more. */
    fun setMedia(media: Media?)
    fun answerExplanation(allow: Boolean)
    /** Not even without the permissions. */
    fun cancelStart()
    fun answerPin(pin: String)
    /** Plays the file on that the receiver plays by itself, or pauses it. */
    fun setPlaying(on: Boolean)
    /** Goes on from there in that file. */
    fun seek(ms: Long)
    /** Jumps by [ms] in it. */
    fun skip(ms: Long)
    fun stop()
    fun dismiss()
    fun setOptions(options: Options)
    fun allowSound()
    /** Also looks for Miracast receivers that are not on the network ([Home.nearby]), or no longer. */
    fun lookNearby(on: Boolean)
    /** Takes the user to where [obstacle] can be removed. */
    fun remove(obstacle: Obstacle)
    /** Opens the phone's own screen mirroring ([Nearby.builtIn]). */
    fun openBuiltIn()
}

/** The receiver that [job] is for, if it is around. */
private fun Home.found(job: Job) = receivers.find { it.matches(job.receiver.ids) }

private enum class Screen { HOME, PICKER, SETTINGS, LICENCES, SESSION }

@Composable
fun App(
    state: State,
    home: Home,
    options: Options,
    address: String?,
    soundBlocked: Boolean,
    explained: Set<String>,
    actions: AppActions,
) {
    val running = state is State.Running
    val media = home.media
    var settings by rememberSaveable { mutableStateOf(false) }
    var licences by rememberSaveable { mutableStateOf(false) }
    // What a screen is about, also while it goes away.
    var session by remember { mutableStateOf(state) }
    if (state != State.Idle) session = state
    var picked by remember { mutableStateOf(media) }
    if (media != null) picked = media

    // An entry is made once; what it shows changes.
    val shownHome by rememberUpdatedState(home)
    val shownAddress by rememberUpdatedState(address)
    val shownOptions by rememberUpdatedState(options)
    val blocked by rememberUpdatedState(soundBlocked)

    // Receivers that are not on the network may need some steps first, and are only found after them; then goes on what
    // waits for them.
    var settingUp by rememberSaveable { mutableStateOf(false) }
    var waiting by rememberSaveable { mutableStateOf<Job?>(null) }
    val prepared = remember(actions) {
        object : AppActions by actions {
            override fun start(job: Job) {
                val found = shownHome.found(job)
                val isNearby = (found ?: job.receiver).needs[job.media.kind] == Need.WIFI_DIRECT
                if (isNearby && (shownHome.nearby.obstacles.isNotEmpty() || found == null)) {
                    waiting = job
                    actions.lookNearby(true)
                    settingUp = true
                } else {
                    actions.start(job)
                }
            }

            override fun lookNearby(on: Boolean) {
                actions.lookNearby(on)
                settingUp = on && shownHome.nearby.obstacles.isNotEmpty()
            }
        }
    }

    // Once for each: the user may have refused the screen, or turned the phone since.
    var tried by rememberSaveable(media?.kind, media?.uri) { mutableStateOf(false) }
    LaunchedEffect(media, home.obvious, running) {
        if (media != null && home.obvious != null && !running && !tried) {
            tried = true
            prepared.start(Job(media, home.obvious))
        }
    }
    LaunchedEffect(running, media != null) {
        if (running || media != null) {
            settings = false
            licences = false
        }
    }

    val screens = buildList {
        // Back leaves the app while a session runs, and it goes on.
        add(if (running) Screen.SESSION else Screen.HOME)
        when {
            media != null -> add(Screen.PICKER)
            state is State.Over -> add(Screen.SESSION)
            settings && !running -> {
                add(Screen.SETTINGS)
                if (licences) add(Screen.LICENCES)
            }
        }
    }
    Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
        val spatial = MaterialTheme.motionScheme.defaultSpatialSpec<Float>()
        val effects = MaterialTheme.motionScheme.defaultEffectsSpec<Float>()
        NavDisplay(
            backStack = screens,
            onBack = {
                when (screens.last()) {
                    Screen.PICKER -> actions.setMedia(null)
                    Screen.SETTINGS -> settings = false
                    Screen.LICENCES -> licences = false
                    Screen.SESSION -> actions.dismiss()
                    Screen.HOME -> {}
                }
            },
            transitionSpec = { open(spatial, effects) },
            popTransitionSpec = { close(spatial, effects) },
            predictivePopTransitionSpec = { close(spatial, effects) },
        ) { screen ->
            NavEntry(screen) {
                when (screen) {
                    Screen.HOME -> HomeScreen(shownHome, shownAddress, { settings = true }, prepared)
                    Screen.PICKER -> picked?.let { PickerScreen(it, shownHome, shownAddress, prepared) }
                    Screen.SETTINGS ->
                        SettingsScreen(shownOptions, blocked, { settings = false }, { licences = true }, actions)
                    Screen.LICENCES -> LicencesScreen { licences = false }
                    Screen.SESSION -> SessionScreen(session, prepared)
                }
            }
        }
        if (settingUp) {
            val job = waiting
            val receiver = job?.let(home::found)
            NearbySheet(
                home.nearby,
                sought = job?.receiver?.name.takeIf { receiver == null },
                onReady = {
                    settingUp = false
                    waiting = null
                    if (job != null && receiver != null) actions.start(job.copy(receiver = receiver))
                },
                onClose = {
                    settingUp = false
                    waiting = null
                    // Without these steps, nothing is found.
                    if (home.nearby.findObstacle != null || home.nearby.isImpossible) actions.lookNearby(false)
                },
                actions,
            )
        }
        if (explained.isNotEmpty()) PermissionDialog(explained, actions::answerExplanation, actions::cancelStart)
    }
}
