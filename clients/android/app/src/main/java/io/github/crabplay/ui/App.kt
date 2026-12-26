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
import io.github.crabplay.Options
import io.github.crabplay.Receiver
import io.github.crabplay.State

/** What the user can do. */
interface AppActions {
    fun select(receiver: Receiver)
    /** null: forget it. */
    fun setAddress(address: String?)
    /** Asks for the file or the screen if [job] lacks it. */
    fun start(job: Job)
    fun dropShared()
    fun answerExplanation(allow: Boolean)
    fun answerPin(pin: String)
    fun stop()
    fun dismiss()
    fun setOptions(options: Options)
    fun allowSound()
}

private enum class Screen { HOME, SETTINGS, SESSION }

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
    var settings by rememberSaveable { mutableStateOf(false) }
    // The session's screen still shows its last state while it goes away.
    var session by remember { mutableStateOf(state) }
    if (state != State.Idle) session = state

    // An entry is made once; what it shows changes.
    val shownHome by rememberUpdatedState(home)
    val shownAddress by rememberUpdatedState(address)
    val shownOptions by rememberUpdatedState(options)
    val blocked by rememberUpdatedState(soundBlocked)

    val shared = home.shared
    LaunchedEffect(shared, home.single, home.selected) {
        if (shared != null && home.single) home.selected?.let { actions.start(Job(shared, it)) }
    }

    val screens = when {
        // Back leaves the app then, and the session goes on.
        state is State.Running && shared == null -> listOf(Screen.SESSION)
        state is State.Over && shared == null -> listOf(Screen.HOME, Screen.SESSION)
        settings && shared == null -> listOf(Screen.HOME, Screen.SETTINGS)
        else -> listOf(Screen.HOME)
    }
    Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
        val enter = MaterialTheme.motionScheme.defaultSpatialSpec<Float>()
        val fade = MaterialTheme.motionScheme.defaultEffectsSpec<Float>()
        NavDisplay(
            backStack = screens,
            onBack = {
                when (screens.last()) {
                    Screen.SETTINGS -> settings = false
                    Screen.SESSION -> actions.dismiss()
                    Screen.HOME -> {}
                }
            },
            transitionSpec = { grow(enter, fade) },
            popTransitionSpec = { grow(enter, fade) },
        ) { screen ->
            NavEntry(screen) {
                when (screen) {
                    Screen.HOME -> HomeScreen(shownHome, shownAddress, { settings = true }, actions)
                    Screen.SETTINGS -> SettingsScreen(shownOptions, blocked, { settings = false }, actions)
                    Screen.SESSION -> SessionScreen(session, actions)
                }
            }
        }
        if (explained.isNotEmpty()) PermissionDialog(explained, actions::answerExplanation)
    }
}
