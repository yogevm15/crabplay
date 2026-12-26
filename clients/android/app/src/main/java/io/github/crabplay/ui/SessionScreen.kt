package io.github.crabplay.ui

import android.content.ClipData
import android.os.SystemClock
import android.text.format.DateUtils.formatElapsedTime
import androidx.annotation.DrawableRes
import androidx.compose.animation.AnimatedContent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularWavyProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialShapes
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ProvideTextStyle
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.toShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.toClipEntry
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.crabplay.Health
import io.github.crabplay.Kind
import io.github.crabplay.Phase
import io.github.crabplay.R
import io.github.crabplay.Rates
import io.github.crabplay.State
import io.github.crabplay.ended
import io.github.crabplay.isAboutFile
import io.github.crabplay.playing
import kotlin.math.roundToLong
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** What runs, or how it ended. */
@Composable
fun SessionScreen(state: State, actions: AppActions) {
    when (state) {
        State.Idle -> {}
        is State.Running -> Running(state, actions)
        is State.Over -> Over(state, actions)
    }
}

@Composable
private fun Running(state: State.Running, actions: AppActions) {
    val receiver = state.job.receiver.name
    val phase = state.phase
    val playing = phase as? Phase.Playing
    val elapsed = playing?.let { elapsedSeconds(it.startedAt) }
    Layout(
        picture = { Ring(state.job.media.kind, playing, elapsed) },
        text = {
            if (playing == null || elapsed == null) {
                Headline(stringResource(R.string.connecting, receiver))
                Quiet(stringResource(R.string.connecting_text))
            } else {
                Headline(LocalResources.current.playing(state.job.media))
                OnReceiver(receiver)
                Clock(elapsed, playing.durationMs)
                HealthLine(playing.health)
                if (playing.silent) Note(R.drawable.ic_silent, stringResource(R.string.silent))
                Details { RateList(playing.rates) }
            }
        },
        buttons = { low ->
            if (playing == null) {
                BigButton(R.drawable.ic_close, R.string.cancel, actions::stop, Modifier.fillMaxWidth(), quiet = true)
            } else {
                val red = ButtonDefaults.buttonColors(
                    MaterialTheme.colorScheme.error, MaterialTheme.colorScheme.onError,
                )
                BigButton(
                    R.drawable.ic_stop, R.string.stop, actions::stop, Modifier.fillMaxWidth(), colors = red,
                    height = if (low) ButtonDefaults.MediumContainerHeight else ButtonDefaults.LargeContainerHeight,
                )
            }
        },
    )
    if (phase is Phase.Pairing) PinDialog(receiver, phase.again, actions::answerPin, actions::stop)
}

@Composable
private fun Over(state: State.Over, actions: AppActions) {
    val (title, hint) = LocalResources.current.ended(state)
    val failure = state.failure
    val otherFile = failure?.isAboutFile == true
    val again = {
        // The user picks another one.
        val media = if (otherFile) state.job.media.copy(uri = null, title = null) else state.job.media
        actions.start(state.job.copy(media = media))
    }
    Layout(
        picture = { EndPicture(if (failure == null) R.drawable.ic_tv_off else R.drawable.ic_error, failure != null) },
        text = {
            Headline(title)
            Quiet(hint)
            if (failure != null) Details { TechnicalText(failure.detail) }
        },
        buttons = { _ ->
            val label = when {
                otherFile -> R.string.choose_file
                failure == null -> R.string.start_again
                else -> R.string.try_again
            }
            val icon = if (otherFile) R.drawable.ic_file else R.drawable.ic_again
            BigButton(icon, label, again, Modifier.fillMaxWidth())
            BigButton(R.drawable.ic_close, R.string.close, actions::dismiss, Modifier.fillMaxWidth(), quiet = true)
        },
    )
}

/** Picture, text and buttons from top to bottom, or side by side where it is wide and low. */
@Composable
private fun Layout(
    picture: @Composable () -> Unit,
    text: @Composable () -> Unit,
    buttons: @Composable (low: Boolean) -> Unit,
) {
    BoxWithConstraints(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).padding(16.dp)) {
        val low = maxHeight < 640.dp
        val sideBySide = maxWidth > maxHeight && maxWidth >= 600.dp
        val texts = @Composable { modifier: Modifier ->
            Column(
                modifier.verticalScroll(rememberScrollState()),
                Arrangement.spacedBy(8.dp, Alignment.CenterVertically), Alignment.CenterHorizontally,
            ) {
                if (!sideBySide) {
                    picture()
                    Spacer(Modifier.height(24.dp))
                }
                text()
            }
        }
        val controls = @Composable {
            Column(Modifier.widthIn(max = 440.dp), Arrangement.spacedBy(8.dp)) { buttons(low) }
        }
        if (sideBySide) {
            Row(Modifier.fillMaxSize(), verticalAlignment = Alignment.CenterVertically) {
                Box(Modifier.weight(1f).fillMaxHeight(), Alignment.Center) { picture() }
                Column(Modifier.weight(1f), Arrangement.spacedBy(24.dp), Alignment.CenterHorizontally) {
                    texts(Modifier.weight(1f, fill = false))
                    controls()
                }
            }
        } else {
            Column(Modifier.fillMaxSize(), Arrangement.spacedBy(16.dp), Alignment.CenterHorizontally) {
                texts(Modifier.weight(1f).fillMaxWidth())
                controls()
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Pictures

/** Turns while it connects; then it is the file's progress, or closed for the screen. */
@Composable
private fun Ring(kind: Kind, playing: Phase.Playing?, elapsed: Long?) {
    val stroke = with(LocalDensity.current) { Stroke(8.dp.toPx(), cap = StrokeCap.Round) }
    val modifier = Modifier.size(208.dp).clearAndSetSemantics {}
    val icon = when (kind) {
        Kind.SCREEN -> R.drawable.ic_screen
        Kind.VIDEO -> R.drawable.ic_video
        Kind.AUDIO -> R.drawable.ic_music
    }
    Box(contentAlignment = Alignment.Center) {
        if (playing == null || playing.health == Health.RECONNECTING) {
            CircularWavyProgressIndicator(modifier, stroke = stroke, trackStroke = stroke, wavelength = 48.dp)
        } else {
            val seconds = playing.durationMs?.let { it / 1000f }
            CircularWavyProgressIndicator(
                progress = { if (seconds == null || elapsed == null) 1f else (elapsed / seconds).coerceIn(0f, 1f) },
                modifier, stroke = stroke, trackStroke = stroke, wavelength = 48.dp,
                amplitude = { 1f },
                // It would keep the phone drawing for hours.
                waveSpeed = 0.dp,
            )
        }
        Surface(Modifier.size(144.dp), CircleShape, MaterialTheme.colorScheme.primaryContainer) {
            Icon(painterResource(icon), null, Modifier.padding(40.dp))
        }
    }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun EndPicture(@DrawableRes icon: Int, failed: Boolean) {
    val colors = MaterialTheme.colorScheme
    Surface(
        Modifier.size(144.dp), MaterialShapes.Cookie9Sided.toShape(),
        if (failed) colors.errorContainer else colors.secondaryContainer,
    ) {
        Icon(painterResource(icon), null, Modifier.padding(44.dp))
    }
}

// -----------------------------------------------------------------------------
// Texts

@Composable
private fun Headline(text: String) {
    Text(
        text,
        Modifier.semantics {
            heading()
            liveRegion = LiveRegionMode.Polite
        },
        style = MaterialTheme.typography.headlineSmallEmphasized, textAlign = TextAlign.Center,
        maxLines = 3, overflow = TextOverflow.Ellipsis,
    )
}

@Composable
private fun Quiet(text: String) {
    Text(
        text, color = MaterialTheme.colorScheme.onSurfaceVariant,
        style = MaterialTheme.typography.bodyLarge, textAlign = TextAlign.Center,
    )
}

@Composable
private fun OnReceiver(name: String) = Note(R.drawable.ic_tv, name)

@Composable
private fun Note(@DrawableRes icon: Int, text: String, modifier: Modifier = Modifier) {
    Row(modifier, Arrangement.spacedBy(8.dp), Alignment.CenterVertically) {
        val color = MaterialTheme.colorScheme.onSurfaceVariant
        Icon(painterResource(icon), null, Modifier.size(20.dp), color)
        Text(text, color = color, style = MaterialTheme.typography.bodyLarge)
    }
}

@Composable
private fun Clock(elapsed: Long, durationMs: Long?) {
    val now = formatElapsedTime(elapsed)
    Text(
        if (durationMs == null) now else stringResource(R.string.time_of, now, formatElapsedTime(durationMs / 1000)),
        Modifier.padding(vertical = 8.dp),
        style = MaterialTheme.typography.displaySmall.copy(fontFeatureSettings = "tnum"), textAlign = TextAlign.Center,
    )
}

@Composable
private fun elapsedSeconds(startedAt: Long): Long {
    fun passed() = (SystemClock.elapsedRealtime() - startedAt).coerceAtLeast(0)
    val seconds by produceState(passed() / 1000, startedAt) {
        while (true) {
            value = passed() / 1000
            delay(1000 - passed() % 1000)
        }
    }
    return seconds
}

@Composable
private fun HealthLine(health: Health) {
    AnimatedContent(health, Modifier.semantics { liveRegion = LiveRegionMode.Polite }) {
        when (it) {
            Health.SMOOTH -> Note(R.drawable.ic_smooth, stringResource(R.string.health_smooth))
            Health.SLOW -> Note(R.drawable.ic_slow, stringResource(R.string.health_slow))
            Health.RECONNECTING -> Note(R.drawable.ic_sync, stringResource(R.string.health_reconnecting))
        }
    }
}

@Composable
private fun RateList(rates: Rates) {
    DetailsCard {
        for ((label, value) in listOf(
            R.string.fps to stringResource(R.string.number, rates.fps.roundToLong()),
            R.string.data_rate to stringResource(R.string.mbit, rates.mbitPerS),
            R.string.dropped to stringResource(R.string.number, rates.dropped),
        )) {
            Row(Modifier.semantics(mergeDescendants = true) {}, Arrangement.spacedBy(16.dp)) {
                Text(stringResource(label), Modifier.weight(1f), MaterialTheme.colorScheme.onSurfaceVariant)
                Text(value)
            }
        }
    }
}

@Composable
private fun DetailsCard(content: @Composable ColumnScope.() -> Unit) {
    Surface(
        Modifier.widthIn(max = 440.dp).fillMaxWidth(), MaterialTheme.shapes.large, MaterialTheme.colorScheme.surface,
    ) {
        ProvideTextStyle(MaterialTheme.typography.bodyMedium) {
            Column(Modifier.padding(16.dp), Arrangement.spacedBy(12.dp), content = content)
        }
    }
}

@Composable
private fun TechnicalText(text: String) {
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    DetailsCard {
        SelectionContainer { Text(text, fontFamily = FontFamily.Monospace) }
        TextButton(
            { scope.launch { clipboard.setClipEntry(ClipData.newPlainText(null, text).toClipEntry()) } },
            Modifier.align(Alignment.End),
        ) {
            Icon(painterResource(R.drawable.ic_copy), null, Modifier.size(ButtonDefaults.IconSize))
            Spacer(Modifier.size(ButtonDefaults.IconSpacing))
            Text(stringResource(R.string.copy))
        }
    }
}
