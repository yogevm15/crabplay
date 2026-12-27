package io.github.crabplay.ui

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.max
import androidx.compose.ui.unit.sp
import io.github.crabplay.Nearby
import io.github.crabplay.Obstacle
import io.github.crabplay.R
import kotlinx.coroutines.delay

/**
 * What to do before CrabPlay reaches receivers that are not on the network. [sought]: the name of the one that something
 * waits for, until it is found. [onReady]: nothing is left.
 */
@Composable
fun NearbySheet(nearby: Nearby, sought: String?, onReady: () -> Unit, onClose: () -> Unit, actions: AppActions) {
    // The phone's own way is easier, if it has one.
    var own by rememberSaveable { mutableStateOf(!nearby.builtIn) }
    val isPrepared = nearby.exists && nearby.obstacles.isEmpty()
    LaunchedEffect(isPrepared, sought) {
        if (isPrepared && sought == null) {
            // The user sees the last step done.
            delay(700)
            onReady()
        }
    }
    Sheet(stringResource(R.string.nearby), onClose) {
        when {
            isPrepared && sought != null -> Search(sought)
            !own -> {
                Explanation(R.string.nearby_built_in)
                Button(
                    {
                        actions.openBuiltIn()
                        onClose()
                    },
                    Modifier.fillMaxWidth(),
                ) { Text(stringResource(R.string.open_built_in)) }
                if (!nearby.isImpossible) {
                    TextButton({ own = true }, Modifier.fillMaxWidth()) { Text(stringResource(R.string.use_crabplay)) }
                }
            }
            nearby.isImpossible -> Explanation(R.string.nearby_impossible)
            else -> {
                Explanation(R.string.nearby_why)
                Steps(nearby, actions::remove)
            }
        }
    }
}

/** For a receiver that was found before. */
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun Search(name: String) {
    var takesLong by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        delay(15_000)
        takesLong = true
    }
    Row(
        Modifier.padding(vertical = 16.dp).semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite },
        Arrangement.spacedBy(16.dp), Alignment.CenterVertically,
    ) {
        LoadingIndicator()
        Column {
            Text(stringResource(R.string.looking_for, name), style = MaterialTheme.typography.titleMedium)
            if (takesLong) {
                Text(
                    stringResource(R.string.error_direct_text),
                    color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium,
                )
            }
        }
    }
}

@Composable
private fun Explanation(@StringRes text: Int) {
    Text(
        stringResource(text), Modifier.padding(bottom = 24.dp),
        color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyLarge,
    )
}

/** Most phones pass the others without noticing. */
private val Usual = setOf(
    Obstacle.NOT_PERMITTED, Obstacle.SHIZUKU_MISSING, Obstacle.SHIZUKU_STOPPED, Obstacle.SHIZUKU_NOT_ALLOWED,
)

/** Of those of Shizuku, the ones after the next are still to come. */
private fun Nearby.needs(obstacle: Obstacle) =
    obstacle in obstacles || !obstacle.hides && useObstacle.let { it != null && it < obstacle }

@Composable
private fun Steps(nearby: Nearby, remove: (Obstacle) -> Unit) {
    // What was turned on meanwhile stays, as done.
    var seen by rememberSaveable { mutableStateOf(emptyList<Obstacle>()) }
    LaunchedEffect(nearby.obstacles) { seen = (seen + nearby.obstacles.filter { it.hides }).distinct() }
    val steps = Obstacle.entries.filter { it in Usual || it in nearby.obstacles || it in seen }
    val next = steps.find(nearby::needs)
    Column(verticalArrangement = Arrangement.spacedBy(ListItemDefaults.SegmentedGap)) {
        steps.forEachIndexed { i, step ->
            StepItem(i, steps.size, step, isDone = !nearby.needs(step), isNext = step == next) { remove(step) }
        }
    }
}

@Composable
private fun StepItem(index: Int, count: Int, step: Obstacle, isDone: Boolean, isNext: Boolean, act: () -> Unit) {
    val (title, text, button) = step.words
    val colors = MaterialTheme.colorScheme
    SegmentedListItem(
        ListItemDefaults.segmentedShapes(index, count),
        Modifier.semantics { if (isNext) liveRegion = LiveRegionMode.Polite },
        leadingContent = {
            if (isDone) {
                Icon(painterResource(R.drawable.ic_check), stringResource(R.string.step_done), tint = colors.primary)
            } else {
                Surface(shape = CircleShape, color = if (isNext) colors.primary else colors.surfaceVariant) {
                    // As large as an icon, or as large text needs it.
                    val size = with(LocalDensity.current) { max(24.dp, 20.sp.toDp()) }
                    Box(Modifier.size(size), Alignment.Center) {
                        Text("${index + 1}", style = MaterialTheme.typography.labelMedium)
                    }
                }
            }
        },
        supportingContent = if (!isNext) null else {
            {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(stringResource(text))
                    Button(act) { Text(stringResource(button)) }
                }
            }
        },
        verticalAlignment = if (isNext) Alignment.Top else Alignment.CenterVertically, colors = itemColors(),
    ) { Text(stringResource(title), color = if (isNext) colors.onSurface else colors.onSurfaceVariant) }
}

/** What to do, more about it, and the button that leads there. */
private val Obstacle.words get() = when (this) {
    Obstacle.WIFI_OFF -> Triple(R.string.step_wifi, R.string.step_wifi_text, R.string.turn_on)
    Obstacle.NOT_PERMITTED -> Triple(R.string.step_permission, R.string.step_permission_text, R.string.allow)
    Obstacle.LOCATION_OFF -> Triple(R.string.step_location, R.string.step_location_text, R.string.turn_on)
    Obstacle.SHIZUKU_MISSING -> Triple(R.string.step_install, R.string.step_install_text, R.string.get_shizuku)
    Obstacle.SHIZUKU_STOPPED -> Triple(R.string.step_start, R.string.step_start_text, R.string.open_shizuku)
    Obstacle.SHIZUKU_OUTDATED -> Triple(R.string.step_update, R.string.step_update_text, R.string.get_shizuku)
    Obstacle.SHIZUKU_NOT_ALLOWED -> Triple(R.string.step_allow, R.string.step_allow_text, R.string.allow)
    Obstacle.ANDROID_TOO_OLD -> error("no step helps")
}
