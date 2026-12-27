package io.github.crabplay.ui

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.plus
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyItemScope
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.crabplay.Home
import io.github.crabplay.Job
import io.github.crabplay.Kind
import io.github.crabplay.Media
import io.github.crabplay.Need
import io.github.crabplay.R
import io.github.crabplay.Receiver

/** Where to, then what. */
@Composable
fun HomeScreen(home: Home, address: String?, openSettings: () -> Unit, actions: AppActions) {
    val width = LocalWindowInfo.current.containerDpSize.width
    val low = isLow()
    val beside = home.receivers.isNotEmpty() && (width >= 840.dp || low && width >= 600.dp)
    // Without a receiver, asks for one.
    val start = { media: Media ->
        home.selected?.let { actions.start(Job(media, it)) } ?: actions.setMedia(media)
    }
    Page(
        R.string.app_name, width = 992.dp,
        actions = { BarButton(R.drawable.ic_settings, R.string.settings, openSettings) },
        bottomBar = { if (!beside) Actions(start, inRow = width >= 600.dp, low) },
    ) { insets ->
        if (beside) {
            Row(Modifier.fillMaxSize()) {
                Receivers(home, address, { actions.select(it) }, picking = false, insets, actions, Modifier.weight(1f))
                // Level with the list's first item.
                val top = with(LocalDensity.current) { MaterialTheme.typography.titleSmall.lineHeight.toDp() } + 16.dp
                Box(Modifier.weight(1f).verticalScroll(rememberScrollState()).padding(insets).padding(top = top)) {
                    Actions(start, inRow = false, low)
                }
            }
        } else {
            Receivers(home, address, { actions.select(it) }, picking = false, insets, actions)
        }
    }
}

/** Where should [media] play? A tap on a receiver starts it. */
@Composable
fun PickerScreen(media: Media, home: Home, address: String?, actions: AppActions) {
    val what = media.title ?: stringResource(
        when (media.kind) {
            Kind.SCREEN -> R.string.your_screen
            Kind.VIDEO -> R.string.a_video
            Kind.AUDIO -> R.string.music
        },
    )
    Page(
        R.string.receivers, width = 672.dp, subtitle = what,
        navigation = { BarButton(R.drawable.ic_close, R.string.cancel) { actions.setMedia(null) } },
    ) { insets ->
        // The likely one first.
        val sorted = home.copy(receivers = home.receivers.sortedByDescending { it.matches(home.lastUsed) })
        Receivers(sorted, address, { actions.start(Job(media, it)) }, picking = true, insets, actions)
    }
}

// -----------------------------------------------------------------------------
// Where to

/** [picking]: a tap does not select, it starts. */
@Composable
private fun Receivers(
    home: Home, address: String?, pick: (Receiver) -> Unit, picking: Boolean,
    insets: PaddingValues, actions: AppActions, modifier: Modifier = Modifier,
) {
    var askAddress by rememberSaveable { mutableStateOf(false) }
    var showTips by rememberSaveable { mutableStateOf(false) }
    val receivers = home.receivers
    val list = rememberLazyListState()
    LaunchedEffect(home.selected?.id, receivers.size) {
        val index = receivers.indexOf(home.selected) + 1 // after the status
        val info = list.layoutInfo
        val seen = info.visibleItemsInfo.find { it.index == index }
        if (index > 0 && (seen == null || seen.offset + seen.size > info.viewportEndOffset - info.afterContentPadding)) {
            list.animateScrollToItem(index)
        }
    }
    LazyColumn(
        modifier.fillMaxSize().then(if (picking) Modifier else Modifier.selectableGroup()), list,
        contentPadding = insets + PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(ListItemDefaults.SegmentedGap),
    ) {
        item("status") { Status(home, picking) }
        if (receivers.isNotEmpty()) {
            itemsIndexed(receivers, key = { _, r -> r.id }) { i, receiver ->
                ReceiverItem(
                    receiver, (receiver == home.selected).takeUnless { picking }, picking && receiver.matches(home.lastUsed),
                    { pick(receiver) }, i, receivers.size, Modifier.animateItem(),
                )
            }
            item("search") {
                Box(Modifier.animateItem().padding(top = 8.dp).heightIn(min = 48.dp), Alignment.CenterStart) {
                    if (home.late) {
                        QuietButton(R.drawable.ic_help, R.string.not_listed) { showTips = true }
                    } else {
                        StillSearching()
                    }
                }
            }
        } else if (home.late) {
            item("tips") { Tips(Modifier.animateItem()) }
        }
        if (receivers.isNotEmpty() || home.late) {
            item("address") {
                QuietButton(R.drawable.ic_address, R.string.connect_by_address, Modifier.animateItem()) { askAddress = true }
            }
        }
    }
    if (showTips) {
        Sheet(R.string.not_listed, { showTips = false }) {
            Text(stringResource(R.string.not_found_searching), Modifier.padding(bottom = 16.dp))
            Tips()
        }
    }
    if (askAddress) {
        AddressDialog(
            address,
            onDone = {
                askAddress = false
                actions.setAddress(it)
            },
            onDismiss = { askAddress = false },
        )
    }
}

/** How the search goes. One item for as long as it runs, so that screen readers hear of every change. */
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun LazyItemScope.Status(home: Home, picking: Boolean) {
    val count = home.receivers.size
    val found = if (count == 0) null else pluralStringResource(R.plurals.receivers_found, count, count)
    val chosen = home.selected?.takeUnless { picking }
    val spoken = if (found == null || chosen == null) found
        else stringResource(R.string.receivers_found_selected, found, chosen.name)
    Box(
        Modifier.fillMaxWidth().semantics(mergeDescendants = true) {
            heading()
            liveRegion = LiveRegionMode.Polite
            spoken?.let { contentDescription = it }
        },
    ) {
        when {
            // The title above says it.
            count > 0 && picking -> Spacer(Modifier.fillMaxWidth().height(8.dp))
            count > 0 -> SectionTitle(R.string.receivers)
            home.late -> Row(
                Modifier.padding(start = 8.dp, end = 16.dp, bottom = 16.dp),
                Arrangement.spacedBy(16.dp), Alignment.CenterVertically,
            ) {
                LoadingIndicator()
                Column {
                    Text(stringResource(R.string.not_found), style = MaterialTheme.typography.titleLarge)
                    Text(
                        stringResource(R.string.not_found_searching),
                        color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
            else -> Column(
                Modifier.fillParentMaxHeight(.9f).fillMaxWidth(),
                Arrangement.spacedBy(16.dp, Alignment.CenterVertically), Alignment.CenterHorizontally,
            ) {
                LoadingIndicator(Modifier.size(72.dp))
                Text(stringResource(R.string.searching), style = MaterialTheme.typography.titleMedium)
            }
        }
    }
}

/** [selected] null: a tap starts, it does not select. */
@Composable
private fun ReceiverItem(
    receiver: Receiver, selected: Boolean?, lastUsed: Boolean, onClick: () -> Unit, index: Int, count: Int, modifier: Modifier,
) {
    val shapes = ListItemDefaults.segmentedShapes(index, count)
    val padding = PaddingValues(horizontal = 16.dp, vertical = 16.dp)
    val icon = @Composable { Icon(painterResource(R.drawable.ic_tv), null) }
    val name = @Composable { Text(receiver.name, maxLines = 2, overflow = TextOverflow.Ellipsis) }
    val need = receiver.needs[Kind.VIDEO]
    val note = when {
        need == Need.PASSWORD -> R.string.needs_password
        need == Need.PIN -> R.string.needs_pin
        lastUsed -> R.string.last_used
        else -> null
    }?.let<Int, @Composable () -> Unit> { { Text(stringResource(it)) } }
    val enabled = need != Need.PASSWORD
    if (selected == null) {
        SegmentedListItem(
            onClick, shapes, modifier, enabled,
            leadingContent = icon, supportingContent = note, contentPadding = padding, colors = itemColors(), content = name,
        )
    } else {
        SegmentedListItem(
            selected, onClick, shapes, modifier, enabled,
            leadingContent = icon, supportingContent = note, contentPadding = padding, colors = itemColors(), content = name,
            trailingContent = { if (selected) Icon(painterResource(R.drawable.ic_check), null) },
        )
    }
}

@Composable
private fun StillSearching() {
    // In line with the buttons' icons.
    Row(Modifier.padding(start = 16.dp), Arrangement.spacedBy(8.dp), Alignment.CenterVertically) {
        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
        Text(
            stringResource(R.string.still_searching),
            color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium,
        )
    }
}

@Composable
private fun QuietButton(@DrawableRes icon: Int, @StringRes label: Int, modifier: Modifier = Modifier, onClick: () -> Unit) {
    TextButton(onClick, modifier) {
        Icon(painterResource(icon), null, Modifier.size(ButtonDefaults.IconSize))
        Spacer(Modifier.size(ButtonDefaults.IconSpacing))
        Text(stringResource(label))
    }
}

/** What to check when a receiver is missing. */
@Composable
private fun Tips(modifier: Modifier = Modifier) {
    val tips = listOf(
        Triple(R.drawable.ic_power, R.string.help_power, R.string.help_power_text),
        Triple(R.drawable.ic_wifi, R.string.help_network, R.string.help_network_text),
        Triple(R.drawable.ic_vpn, R.string.help_vpn, R.string.help_vpn_text),
    )
    Column(modifier, Arrangement.spacedBy(ListItemDefaults.SegmentedGap)) {
        tips.forEachIndexed { i, (icon, title, text) ->
            SegmentedListItem(
                ListItemDefaults.segmentedShapes(i, tips.size),
                leadingContent = { Icon(painterResource(icon), null) },
                supportingContent = { Text(stringResource(text)) },
                verticalAlignment = Alignment.Top, colors = itemColors(),
            ) { Text(stringResource(title)) }
        }
    }
}

// -----------------------------------------------------------------------------
// What

@Composable
private fun Actions(start: (Media) -> Unit, inRow: Boolean, low: Boolean) {
    val share = @Composable { modifier: Modifier, large: Boolean ->
        BigButton(
            R.drawable.ic_screen, R.string.share_screen, { start(Media(Kind.SCREEN)) }, modifier,
            height = if (large) ButtonDefaults.LargeContainerHeight else ButtonDefaults.MediumContainerHeight,
        )
    }
    val stacked = !inRow && LocalWindowInfo.current.containerDpSize.width / LocalDensity.current.fontScale < 340.dp
    val files = @Composable { modifier: Modifier ->
        BigButton(R.drawable.ic_video, R.string.play_video, { start(Media(Kind.VIDEO)) }, modifier, quiet = true, stacked)
        BigButton(R.drawable.ic_music, R.string.play_music, { start(Media(Kind.AUDIO)) }, modifier, quiet = true, stacked)
    }
    if (inRow) {
        Row(Modifier.padding(16.dp).height(IntrinsicSize.Min), Arrangement.spacedBy(8.dp)) {
            share(Modifier.weight(1.4f).fillMaxHeight(), false)
            files(Modifier.weight(1f).fillMaxHeight())
        }
    } else {
        Column(Modifier.padding(16.dp), Arrangement.spacedBy(8.dp)) {
            share(Modifier.fillMaxWidth(), !low)
            Row(Modifier.height(IntrinsicSize.Min), Arrangement.spacedBy(8.dp)) { files(Modifier.weight(1f).fillMaxHeight()) }
        }
    }
}
