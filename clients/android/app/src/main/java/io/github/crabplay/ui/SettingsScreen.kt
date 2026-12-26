package io.github.crabplay.ui

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ButtonGroupDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.ToggleButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import io.github.crabplay.Options
import io.github.crabplay.R

/** [soundBlocked]: the sound is on, but the permission it needs with the screen is missing. */
@Composable
fun SettingsScreen(options: Options, soundBlocked: Boolean, onBack: () -> Unit, actions: AppActions) {
    Page(
        R.string.settings, width = 672.dp,
        navigation = { BarButton(R.drawable.ic_back, R.string.back, onBack) },
    ) { insets ->
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(insets).padding(horizontal = 16.dp).padding(bottom = 24.dp),
            Arrangement.spacedBy(ListItemDefaults.SegmentedGap),
        ) {
            Settings(options, soundBlocked, actions)
        }
    }
}

@Composable
private fun Settings(options: Options, soundBlocked: Boolean, actions: AppActions) {
    SectionTitle(R.string.picture)
    Choice(
        R.drawable.ic_resolution, R.string.resolution, R.string.resolution_text, 0,
        listOf(720, 1080).map { it to stringResource(R.string.lines, it) }, options.lines,
    ) { actions.setOptions(options.copy(lines = it)) }
    Choice(
        R.drawable.ic_framerate, R.string.frame_rate, R.string.frame_rate_text, 1,
        listOf(30, 60).map { it to stringResource(R.string.frames, it) }, options.fps,
    ) { actions.setOptions(options.copy(fps = it)) }

    SectionTitle(R.string.sound)
    SegmentedListItem(
        checked = options.sound,
        onCheckedChange = { actions.setOptions(options.copy(sound = it)) },
        shapes = ListItemDefaults.segmentedShapes(0, if (soundBlocked) 2 else 1),
        modifier = Modifier.semantics { role = Role.Switch },
        leadingContent = { Icon(painterResource(R.drawable.ic_sound), null) },
        supportingContent = { Text(stringResource(R.string.send_sound_text)) },
        trailingContent = { Switch(options.sound, onCheckedChange = null) },
        colors = plainColors(),
    ) { Text(stringResource(R.string.send_sound)) }
    if (soundBlocked) {
        SegmentedListItem(
            ListItemDefaults.segmentedShapes(1, 2),
            leadingContent = { Icon(painterResource(R.drawable.ic_mic), null) },
            trailingContent = { TextButton(actions::allowSound) { Text(stringResource(R.string.allow)) } },
            colors = itemColors(),
        ) { Text(stringResource(R.string.send_sound_blocked), style = MaterialTheme.typography.bodyMedium) }
    }

    SectionTitle(R.string.delay)
    Column(Modifier.selectableGroup(), Arrangement.spacedBy(ListItemDefaults.SegmentedGap)) {
        Options.DELAYS_MS.zip(DelayTexts).forEachIndexed { i, (ms, texts) ->
            val (title, text) = texts
            SegmentedListItem(
                selected = options.latencyMs == ms,
                onClick = { actions.setOptions(options.copy(latencyMs = ms)) },
                shapes = ListItemDefaults.segmentedShapes(i, DelayTexts.size),
                leadingContent = { RadioButton(options.latencyMs == ms, onClick = null) },
                supportingContent = { Text(stringResource(text)) },
                colors = plainColors(),
            ) { Text(stringResource(title)) }
        }
    }
}

/** For [Options.DELAYS_MS]. */
private val DelayTexts = listOf(
    R.string.delay_automatic to R.string.delay_automatic_text,
    R.string.delay_short to R.string.delay_short_text,
    R.string.delay_long to R.string.delay_long_text,
    R.string.delay_longest to R.string.delay_longest_text,
)

/** The switch or radio button already shows what is on. */
@Composable
private fun plainColors() = with(MaterialTheme.colorScheme) {
    ListItemDefaults.segmentedColors(
        containerColor = surfaceBright,
        selectedContainerColor = surfaceBright,
        selectedContentColor = onSurface,
        selectedLeadingContentColor = onSurfaceVariant,
        selectedSupportingContentColor = onSurfaceVariant,
    )
}

/** One of a few values, next to each other. */
@Composable
private fun <T> Choice(
    @DrawableRes icon: Int, @StringRes title: Int, @StringRes text: Int, index: Int,
    values: List<Pair<T, String>>, chosen: T, onChoose: (T) -> Unit,
) {
    SegmentedListItem(
        ListItemDefaults.segmentedShapes(index, 2),
        leadingContent = { Icon(painterResource(icon), null) },
        supportingContent = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(text))
                Row(
                    Modifier.selectableGroup(), Arrangement.spacedBy(ButtonGroupDefaults.ConnectedSpaceBetween),
                ) {
                    values.forEachIndexed { i, (value, label) ->
                        ToggleButton(
                            checked = value == chosen,
                            onCheckedChange = { onChoose(value) },
                            modifier = Modifier.weight(1f).semantics { role = Role.RadioButton },
                            shapes = when (i) {
                                0 -> ButtonGroupDefaults.connectedLeadingButtonShapes()
                                values.lastIndex -> ButtonGroupDefaults.connectedTrailingButtonShapes()
                                else -> ButtonGroupDefaults.connectedMiddleButtonShapes()
                            },
                        ) { Text(label) }
                    }
                }
            }
        },
        verticalAlignment = Alignment.Top, colors = itemColors(),
    ) { Text(stringResource(title)) }
}
