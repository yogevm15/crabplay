package io.github.crabplay.ui

import android.content.ClipData
import android.os.Build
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
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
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
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.toShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.platform.toClipEntry
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.paneTitle
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.text
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.LineBreak
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.crabplay.Health
import io.github.crabplay.Job
import io.github.crabplay.Kind
import io.github.crabplay.Phase
import io.github.crabplay.Protocol
import io.github.crabplay.R
import io.github.crabplay.Rates
import io.github.crabplay.State
import io.github.crabplay.ended
import io.github.crabplay.isAboutFile
import io.github.crabplay.playing
import kotlin.math.roundToInt
import kotlin.math.roundToLong
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** What runs, or how it ended. */
@Composable
fun SessionScreen(state: State, actions: AppActions) {
    when (state) {
        State.Idle -> {}
        is State.Running -> when (val phase = state.phase) {
            is Phase.Remote -> Player(state.job, phase.playback, actions)
            is Phase.Playing -> Playing(state.job, phase, actions)
            is Phase.Connecting -> Connecting(state.job, phase.asks, actions)
            is Phase.Pairing -> {
                Connecting(state.job, asks = false, actions)
                PinDialog(state.job.receiver.name, phase.again, actions::answerPin, actions::stop)
            }
        }
        is State.Over -> Over(state, actions)
    }
}

/** [asks]: somebody may have to allow it on the TV. */
@Composable
private fun Connecting(job: Job, asks: Boolean, actions: AppActions) {
    val receiver = job.receiver.name
    var takesLong by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        delay(8_000)
        takesLong = true
    }
    SessionLayout(
        stringResource(if (asks) R.string.allow_there else R.string.connecting, receiver),
        picture = { Ring(job.media.kind, progress = null) },
        text = {
            Quiet(
                when {
                    asks -> stringResource(R.string.allow_there_text, receiver)
                    takesLong -> stringResource(R.string.connecting_long_text)
                    else -> stringResource(R.string.connecting_text)
                },
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
        },
        buttons = { BigButton(R.drawable.ic_close, R.string.cancel, actions::stop, Modifier.fillMaxWidth(), quiet = true) },
    )
}

/** A picture that is made here. */
@Composable
private fun Playing(job: Job, phase: Phase.Playing, actions: AppActions) {
    val elapsed = elapsedSeconds(phase.startedAt)
    var showDetails by rememberSaveable { mutableStateOf(false) }
    SessionLayout(
        LocalResources.current.playing(job.media),
        picture = {
            val progress = phase.durationMs?.let { (elapsed / (it / 1000f)).coerceIn(0f, 1f) } ?: 1f
            Ring(job.media.kind, progress.takeUnless { phase.health == Health.RECONNECTING })
        },
        text = {
            Note(job.receiver.icon, job.receiver.name)
            Clock(elapsed, phase.durationMs)
            HealthLine(phase.health)
            Delay(phase.behindMs, job)
            if (phase.silent) Note(R.drawable.ic_silent, stringResource(R.string.silent))
            DetailsButton { showDetails = true }
        },
        buttons = { low -> StopButton(low, actions::stop) },
    )
    if (showDetails) Sheet(stringResource(R.string.details), { showDetails = false }) { RateList(phase.rates) }
}

@Composable
fun StopButton(low: Boolean, stop: () -> Unit) {
    // Not like any other button; an error's red would be too close to the icon's coral.
    val stark = ButtonDefaults.buttonColors(MaterialTheme.colorScheme.inverseSurface, MaterialTheme.colorScheme.inverseOnSurface)
    BigButton(
        R.drawable.ic_stop, R.string.stop, stop, Modifier.fillMaxWidth(), colors = stark,
        height = if (low) ButtonDefaults.MediumContainerHeight else ButtonDefaults.LargeContainerHeight,
    )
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
    var showDetails by rememberSaveable { mutableStateOf(false) }
    SessionLayout(
        title,
        picture = { EndPicture(if (failure == null) R.drawable.ic_tv_off else R.drawable.ic_error, failure != null) },
        text = {
            Quiet(hint)
            if (failure != null) DetailsButton { showDetails = true }
        },
        buttons = { _ ->
            val label = when {
                otherFile -> R.string.choose_file
                failure == null -> R.string.start_again
                failure.code == "locked" -> R.string.share_again
                else -> R.string.try_again
            }
            val icon = if (otherFile) R.drawable.ic_file else R.drawable.ic_again
            BigButton(icon, label, again, Modifier.fillMaxWidth())
            BigButton(R.drawable.ic_close, R.string.close, actions::dismiss, Modifier.fillMaxWidth(), quiet = true)
        },
    )
    if (failure != null && showDetails) Sheet(stringResource(R.string.details), { showDetails = false }) { TechnicalText(failure.detail) }
}

/** [title], picture, text and buttons from top to bottom, or side by side where it is wide and low. */
@Composable
fun SessionLayout(
    title: String,
    modifier: Modifier = Modifier,
    picture: @Composable () -> Unit,
    text: @Composable () -> Unit,
    buttons: @Composable (low: Boolean) -> Unit,
) {
    BoxWithConstraints(
        modifier.fillMaxSize().semantics { paneTitle = title }.windowInsetsPadding(screenInsets()).padding(16.dp),
        Alignment.Center,
    ) {
        val low = isLow()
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
                Headline(title)
                text()
            }
        }
        val controls = @Composable {
            Column(Modifier.widthIn(max = 440.dp), Arrangement.spacedBy(8.dp)) { buttons(low) }
        }
        if (sideBySide) {
            Row(Modifier.fillMaxHeight().widthIn(max = 960.dp), verticalAlignment = Alignment.CenterVertically) {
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

/** Turns as long as something is waited for ([progress] null). [isStill]: without waves. */
@Composable
fun Ring(kind: Kind, progress: Float?, isStill: Boolean = false) {
    val stroke = with(LocalDensity.current) { Stroke(8.dp.toPx(), cap = StrokeCap.Round) }
    // The rest needs the room of a small phone more.
    val size = LocalWindowInfo.current.containerDpSize
    val part = if (isLow() && size.height > size.width) .6f else 1f
    val modifier = Modifier.size(208.dp * part).clearAndSetSemantics {}
    val icon = when (kind) {
        Kind.SCREEN -> R.drawable.ic_screen
        Kind.VIDEO -> R.drawable.ic_video
        Kind.AUDIO -> R.drawable.ic_music
    }
    val color = MaterialTheme.colorScheme.tertiary
    val track = MaterialTheme.colorScheme.tertiaryContainer
    Box(contentAlignment = Alignment.Center) {
        if (progress == null) {
            CircularWavyProgressIndicator(modifier, color, track, stroke = stroke, trackStroke = stroke, wavelength = 48.dp)
        } else {
            CircularWavyProgressIndicator(
                progress = { progress },
                modifier, color, track, stroke = stroke, trackStroke = stroke, wavelength = 48.dp,
                amplitude = { if (isStill) 0f else 1f },
                // It would keep the phone drawing for hours.
                waveSpeed = 0.dp,
            )
        }
        Surface(Modifier.size(144.dp * part), CircleShape, track) {
            Icon(painterResource(icon), null, Modifier.padding(40.dp * part))
        }
    }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun EndPicture(@DrawableRes icon: Int, failed: Boolean) {
    val colors = MaterialTheme.colorScheme
    Surface(
        Modifier.size(144.dp), MaterialShapes.Cookie9Sided.toShape(),
        if (failed) colors.errorContainer else colors.surfaceContainerHighest,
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
        Modifier.semantics { heading() },
        style = MaterialTheme.typography.headlineSmallEmphasized.copy(lineBreak = LineBreak.Heading), textAlign = TextAlign.Center,
        maxLines = 3, overflow = TextOverflow.Ellipsis,
    )
}

@Composable
private fun Quiet(text: String, modifier: Modifier = Modifier) {
    Text(
        text, modifier.padding(horizontal = 16.dp), color = MaterialTheme.colorScheme.onSurfaceVariant,
        style = MaterialTheme.typography.bodyLarge.copy(lineBreak = LineBreak.Heading), textAlign = TextAlign.Center,
    )
}

@Composable
fun Note(@DrawableRes icon: Int, text: String, modifier: Modifier = Modifier) {
    Row(modifier, Arrangement.spacedBy(8.dp), Alignment.CenterVertically) {
        val color = MaterialTheme.colorScheme.onSurfaceVariant
        Icon(painterResource(icon), null, Modifier.size(20.dp), color)
        Text(text, color = color, style = MaterialTheme.typography.bodyLarge)
    }
}

@Composable
private fun Clock(elapsed: Long, durationMs: Long?) {
    val length = durationMs?.let { it / 1000 }
    // A phone too slow for the file takes longer than the file is.
    val now = formatElapsedTime(if (length == null) elapsed else minOf(elapsed, length))
    Text(
        if (length == null) now else stringResource(R.string.time_of, now, formatElapsedTime(length)),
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
    val words = stringResource(health.words)
    AnimatedContent(
        health,
        Modifier.clearAndSetSemantics {
            text = AnnotatedString(words)
            liveRegion = LiveRegionMode.Polite
        },
    ) {
        val icon = when (it) {
            Health.SMOOTH -> R.drawable.ic_smooth
            Health.SLOW -> R.drawable.ic_slow
            Health.RECONNECTING -> R.drawable.ic_sync
        }
        Note(icon, stringResource(it.words))
    }
}

/** Receivers that put seconds of the picture aside; the first ones say so only later. */
@Composable
private fun Delay(behindMs: Long, job: Job) {
    val text = if (behindMs > 0) {
        val seconds = (behindMs / 1000f).roundToInt().coerceAtLeast(1)
        pluralStringResource(R.plurals.behind, seconds, seconds)
    } else {
        if (job.receiver.method(Kind.SCREEN) != Protocol.DLNA) return
        stringResource(R.string.picture_soon)
    }
    Note(R.drawable.ic_delay, text, Modifier.semantics { liveRegion = LiveRegionMode.Polite })
}

private val Health.words get() = when (this) {
    Health.SMOOTH -> R.string.health_smooth
    Health.SLOW -> R.string.health_slow
    Health.RECONNECTING -> R.string.health_reconnecting
}

@Composable
private fun DetailsButton(onClick: () -> Unit) = TextButton(onClick) { Text(stringResource(R.string.details)) }

@Composable
private fun RateList(rates: Rates) {
    for ((label, value) in listOf(
        R.string.fps to stringResource(R.string.number, rates.fps.roundToLong()),
        R.string.data_rate to stringResource(R.string.mbit, rates.mbitPerS),
        R.string.dropped to stringResource(R.string.number, rates.dropped),
    )) {
        Row(Modifier.semantics(mergeDescendants = true) {}.padding(vertical = 12.dp), Arrangement.spacedBy(16.dp)) {
            Text(stringResource(label), Modifier.weight(1f), MaterialTheme.colorScheme.onSurfaceVariant)
            Text(value)
        }
    }
}

@Composable
private fun ColumnScope.TechnicalText(text: String) {
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    var copied by remember { mutableStateOf(false) }
    SelectionContainer(Modifier.padding(vertical = 8.dp)) {
        Text(text, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyMedium)
    }
    TextButton(
        {
            scope.launch {
                clipboard.setClipEntry(ClipData.newPlainText(null, text).toClipEntry())
                // Newer versions of Android say it themselves.
                if (Build.VERSION.SDK_INT < 33) {
                    copied = true
                    delay(2_000)
                    copied = false
                }
            }
        },
        Modifier.align(Alignment.End).semantics { liveRegion = LiveRegionMode.Polite },
    ) {
        Icon(painterResource(if (copied) R.drawable.ic_check else R.drawable.ic_copy), null, Modifier.size(ButtonDefaults.IconSize))
        Spacer(Modifier.size(ButtonDefaults.IconSpacing))
        Text(stringResource(if (copied) R.string.copied else R.string.copy))
    }
}
