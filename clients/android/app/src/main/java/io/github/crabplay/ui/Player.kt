package io.github.crabplay.ui

import android.text.format.DateUtils.formatElapsedTime
import androidx.compose.animation.AnimatedContent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.SliderState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.focusTarget
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onKeyEvent
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.semantics.text
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import io.github.crabplay.Job
import io.github.crabplay.MediaControls.Companion.SKIP_MS
import io.github.crabplay.Playback
import io.github.crabplay.R
import io.github.crabplay.Receiver
import io.github.crabplay.playing
import kotlin.math.abs
import kotlinx.coroutines.delay

/**
 * Where a file is, for whoever moves it: where the finger is, and then where it let go, until the
 * receiver is there as well.
 */
class Seeker(private val seek: (Long) -> Unit) {
    private var playback by mutableStateOf(Playback(Playback.State.LOADING))
    private var wished by mutableStateOf<Long?>(null)
    var isHeld by mutableStateOf(false)
        private set
    /** It let go, and the receiver is not there yet. */
    val isWaiting get() = wished != null && !isHeld
    val positionMs get() = wished ?: playback.positionMs

    /** What the receiver says. */
    fun follow(now: Playback) {
        playback = now
        if (isWaiting && abs(now.positionMs - positionMs) < CLOSE_MS) wished = null
    }

    /** The finger is there. */
    fun drag(ms: Long) {
        isHeld = true
        wished = ms
    }

    fun release() {
        isHeld = false
        wished?.let(seek)
    }

    /** Several in a row add up. */
    fun skip(ms: Long) {
        if (!playback.seekable || isHeld) return
        wished = (positionMs + ms).coerceIn(0, playback.durationMs ?: Long.MAX_VALUE)
        release()
    }

    /** The receiver did not go there. */
    fun giveUp() {
        if (!isHeld) wished = null
    }

    private companion object {
        /** It goes on meanwhile, and not every receiver goes to the very second. */
        const val CLOSE_MS = 5_000
    }
}

/** A file that the receiver plays by itself: the controls are for the player there. */
@Composable
fun Player(job: Job, playback: Playback, actions: AppActions) {
    val seeker = remember { Seeker(actions::seek) }
    LaunchedEffect(playback) { seeker.follow(playback) }
    LaunchedEffect(seeker.isWaiting, seeker.positionMs) {
        if (seeker.isWaiting) {
            delay(PATIENCE_MS)
            seeker.giveUp()
        }
    }
    val paused = playback.state == Playback.State.PAUSED
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    SessionLayout(
        LocalResources.current.playing(job.media),
        Modifier
            // Also while the slider has the focus, for which an arrow would be a hundredth of the file.
            .onPreviewKeyEvent {
                val isArrow = it.key == Key.DirectionLeft || it.key == Key.DirectionRight
                if (isArrow && it.type == KeyEventType.KeyDown) seeker.skip(if (it.key == Key.DirectionRight) SKIP_MS else -SKIP_MS)
                isArrow
            }
            // Unless it is for the button that has the focus.
            .onKeyEvent {
                if (it.key == Key.Spacebar && it.type == KeyEventType.KeyDown) actions.setPlaying(paused)
                it.key == Key.Spacebar
            }
            .focusRequester(focus).focusTarget(),
        picture = {
            val turns = playback.state == Playback.State.LOADING || playback.state == Playback.State.RECONNECTING
            Ring(job.media.kind, if (turns) null else 1f, isStill = paused)
        },
        text = {
            StateLine(playback.state, job.receiver)
            // Time goes from left to right in every language.
            CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Ltr) {
                Position(playback, seeker)
                Buttons(paused, playback.seekable, seeker, actions)
            }
        },
        buttons = { low -> StopButton(low, actions::stop) },
    )
}

@Composable
private fun StateLine(state: Playback.State, receiver: Receiver) {
    val words = when (state) {
        Playback.State.PLAYING -> stringResource(R.string.playing_on, receiver.name)
        Playback.State.PAUSED -> stringResource(R.string.paused_on, receiver.name)
        Playback.State.LOADING -> stringResource(R.string.loading_on, receiver.name)
        Playback.State.RECONNECTING -> stringResource(R.string.health_reconnecting)
        Playback.State.ASKS -> stringResource(R.string.allow_there)
    }
    AnimatedContent(
        words,
        Modifier.clearAndSetSemantics {
            text = AnnotatedString(words)
            liveRegion = LiveRegionMode.Polite
        },
    ) { Note(if (state == Playback.State.RECONNECTING) R.drawable.ic_sync else receiver.icon, it) }
}

/** How far it is, to be moved if the receiver can do that. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Position(playback: Playback, seeker: Seeker) {
    val colors = MaterialTheme.colorScheme
    val length = playback.durationMs
    val now = formatElapsedTime(seeker.positionMs / 1000)
    val total = length?.let { formatElapsedTime(it / 1000) }
    val name = stringResource(R.string.position)
    val value = if (total == null) now else stringResource(R.string.position_of, now, total)
    Column(Modifier.widthIn(max = 440.dp).padding(top = 8.dp)) {
        val spoken = Modifier.fillMaxWidth().semantics {
            contentDescription = name
            stateDescription = value
        }
        if (length != null && length > 0) {
            if (playback.seekable) {
                val state = remember(length) { SliderState(trackRange = 0f..length.toFloat()) }
                state.value = seeker.positionMs.toFloat()
                Slider(
                    state, { seeker.drag(it.toLong()) }, spoken, onValueChangeFinished = seeker::release,
                    colors = SliderDefaults.colors(
                        thumbColor = colors.tertiary, activeTrackColor = colors.tertiary,
                        inactiveTrackColor = colors.tertiaryContainer,
                    ),
                )
            } else {
                LinearProgressIndicator(
                    { (seeker.positionMs / length.toFloat()).coerceIn(0f, 1f) },
                    spoken.padding(vertical = 20.dp), colors.tertiary, colors.tertiaryContainer,
                )
            }
        }
        // The bar says it, too.
        Row(
            Modifier.fillMaxWidth().then(if (total == null) Modifier else Modifier.clearAndSetSemantics {}),
            if (total == null) Arrangement.Center else Arrangement.SpaceBetween,
        ) {
            val style = MaterialTheme.typography.bodyLarge.copy(fontFeatureSettings = "tnum")
            Text(now, color = colors.onSurfaceVariant, style = style)
            if (total != null) Text(total, color = colors.onSurfaceVariant, style = style)
        }
    }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun Buttons(paused: Boolean, seekable: Boolean, seeker: Seeker, actions: AppActions) {
    val colors = MaterialTheme.colorScheme
    val skip = @Composable { icon: Int, label: Int, ms: Long ->
        FilledTonalIconButton(
            { seeker.skip(ms) }, IconButtonDefaults.shapes(), Modifier.size(IconButtonDefaults.mediumContainerSize()),
            colors = IconButtonDefaults.filledTonalIconButtonColors(colors.tertiaryContainer, colors.onTertiaryContainer),
        ) { Icon(painterResource(icon), stringResource(label), Modifier.size(IconButtonDefaults.mediumIconSize)) }
    }
    Row(Modifier.padding(vertical = 8.dp), Arrangement.spacedBy(16.dp), Alignment.CenterVertically) {
        if (seekable) skip(R.drawable.ic_back_10, R.string.skip_back, -SKIP_MS)
        FilledIconButton(
            { actions.setPlaying(paused) }, IconButtonDefaults.shapes(IconButtonDefaults.largeRoundShape),
            Modifier.size(80.dp), colors = IconButtonDefaults.filledIconButtonColors(colors.tertiary, colors.onTertiary),
        ) {
            Icon(
                painterResource(if (paused) R.drawable.ic_play else R.drawable.ic_pause),
                stringResource(if (paused) R.string.play else R.string.pause), Modifier.size(40.dp),
            )
        }
        if (seekable) skip(R.drawable.ic_forward_10, R.string.skip_forward, SKIP_MS)
    }
}

/** How long the receiver may take to go to another place. */
private const val PATIENCE_MS = 10_000L
