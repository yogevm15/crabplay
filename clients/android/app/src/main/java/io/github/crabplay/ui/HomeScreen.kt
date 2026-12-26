package io.github.crabplay.ui

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyItemScope
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.Icon
import androidx.compose.material3.LargeFlexibleTopAppBar
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.TopAppBarScrollBehavior
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import io.github.crabplay.Home
import io.github.crabplay.Job
import io.github.crabplay.Kind
import io.github.crabplay.Media
import io.github.crabplay.R
import io.github.crabplay.Receiver

/** Where to, then what. With a shared file only the first is open, and a tap on a receiver starts. */
@Composable
fun HomeScreen(home: Home, address: String?, openSettings: () -> Unit, actions: AppActions) {
    var askAddress by rememberSaveable { mutableStateOf(false) }
    val scroll = TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    val shared = home.shared
    val start = { media: Media -> home.selected?.let { actions.start(Job(media, it)) } ?: Unit }
    val pick = { receiver: Receiver ->
        if (shared == null) actions.select(receiver) else actions.start(Job(shared, receiver))
    }

    BoxWithConstraints {
        val wide = maxWidth >= 600.dp
        val low = maxHeight < 640.dp
        val width = if (wide) maxWidth / 2 else maxWidth
        Scaffold(
            modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
            containerColor = MaterialTheme.colorScheme.surfaceContainer,
            contentWindowInsets = WindowInsets.safeDrawing,
            topBar = {
                HomeBar(shared, low, openSettings, actions::dropShared, scroll)
            },
            bottomBar = {
                if (!wide && shared == null) {
                    Actions(
                        home.selected != null, start, width, low,
                        Modifier
                            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal))
                            .padding(16.dp),
                    )
                }
            },
        ) { insets ->
            Row(Modifier.fillMaxSize().padding(insets), horizontalArrangement = Arrangement.Center) {
                Receivers(home, pick, { askAddress = true }, Modifier.weight(1f, fill = false).widthIn(max = 640.dp))
                if (wide && shared == null) {
                    Box(Modifier.weight(1f).fillMaxSize(), Alignment.TopCenter) {
                        Actions(
                            home.selected != null, start, width, low,
                            // Level with the list's first item.
                            Modifier.verticalScroll(rememberScrollState()).widthIn(max = 480.dp)
                                .padding(start = 16.dp, top = 52.dp, end = 16.dp, bottom = 16.dp),
                        )
                    }
                }
            }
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

@Composable
private fun HomeBar(
    shared: Media?,
    low: Boolean,
    openSettings: () -> Unit,
    dropShared: () -> Unit,
    scroll: TopAppBarScrollBehavior,
) {
    val title = @Composable {
        Text(stringResource(if (shared == null) R.string.app_name else R.string.receivers))
    }
    val subtitle: (@Composable () -> Unit)? = shared?.let {
        {
            Text(
                it.title ?: stringResource(if (it.kind == Kind.AUDIO) R.string.a_song else R.string.a_video),
                maxLines = 1, overflow = TextOverflow.Ellipsis,
            )
        }
    }
    val close = @Composable {
        if (shared != null) BarButton(R.drawable.ic_close, R.string.cancel, dropShared)
    }
    val settings: @Composable RowScope.() -> Unit = {
        if (shared == null) BarButton(R.drawable.ic_settings, R.string.settings, openSettings)
    }
    val colors = barColors()
    if (low) {
        TopAppBar(title, subtitle ?: {}, navigationIcon = close, actions = settings, colors = colors)
    } else {
        LargeFlexibleTopAppBar(
            title, subtitle = subtitle, navigationIcon = close, actions = settings,
            colors = colors, scrollBehavior = scroll,
        )
    }
}

// -----------------------------------------------------------------------------
// Where to

@Composable
private fun Receivers(home: Home, pick: (Receiver) -> Unit, askAddress: () -> Unit, modifier: Modifier) {
    val choosing = home.shared == null
    LazyColumn(
        modifier.fillMaxSize().then(if (choosing) Modifier.selectableGroup() else Modifier),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(ListItemDefaults.SegmentedGap),
    ) {
        when {
            home.receivers.isNotEmpty() -> {
                if (choosing) item("title") { SectionTitle(R.string.receivers, Modifier.animateItem()) }
                itemsIndexed(home.receivers, key = { _, r -> r.id }) { i, receiver ->
                    ReceiverItem(
                        receiver, (receiver == home.selected).takeIf { choosing }, { pick(receiver) },
                        i, home.receivers.size, Modifier.animateItem(),
                    )
                }
            }
            home.needsHelp -> help(Modifier)
            else -> item("searching") { Searching(Modifier.animateItem()) }
        }
        if (home.receivers.isNotEmpty() || home.needsHelp) {
            item("address") { AddressButton(askAddress, Modifier.animateItem()) }
        }
    }
}

/** [selected] null: a tap starts, it does not select. */
@Composable
private fun ReceiverItem(
    receiver: Receiver, selected: Boolean?, onClick: () -> Unit, index: Int, count: Int, modifier: Modifier,
) {
    val shapes = ListItemDefaults.segmentedShapes(index, count)
    val padding = PaddingValues(horizontal = 16.dp, vertical = 16.dp)
    val icon = @Composable { Icon(painterResource(R.drawable.ic_tv), null) }
    val name = @Composable { Text(receiver.name, maxLines = 2, overflow = TextOverflow.Ellipsis) }
    val note = when {
        receiver.needsPassword -> R.string.needs_password
        receiver.needsPin -> R.string.needs_pin
        else -> null
    }?.let<Int, @Composable () -> Unit> { { Text(stringResource(it)) } }
    val enabled = !receiver.needsPassword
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
private fun AddressButton(onClick: () -> Unit, modifier: Modifier) {
    TextButton(onClick, modifier.padding(top = 8.dp)) {
        Icon(painterResource(R.drawable.ic_address), null, Modifier.size(ButtonDefaults.IconSize))
        Spacer(Modifier.size(ButtonDefaults.IconSpacing))
        Text(stringResource(R.string.connect_by_address))
    }
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun LazyItemScope.Searching(modifier: Modifier) {
    Column(
        modifier.fillParentMaxHeight(.8f).fillMaxWidth(),
        Arrangement.spacedBy(16.dp, Alignment.CenterVertically), Alignment.CenterHorizontally,
    ) {
        LoadingIndicator(Modifier.size(72.dp))
        Text(
            stringResource(R.string.searching),
            Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            style = MaterialTheme.typography.titleMedium, textAlign = TextAlign.Center,
        )
    }
}

private fun LazyListScope.help(modifier: Modifier) {
    item("help") { HelpTitle(modifier.animateItem()) }
    val tips = listOf(
        Tip(R.drawable.ic_power, R.string.help_power, R.string.help_power_text),
        Tip(R.drawable.ic_wifi, R.string.help_network, R.string.help_network_text),
        Tip(R.drawable.ic_vpn, R.string.help_vpn, R.string.help_vpn_text),
    )
    itemsIndexed(tips) { i, tip ->
        SegmentedListItem(
            ListItemDefaults.segmentedShapes(i, tips.size), modifier.animateItem(),
            leadingContent = { Icon(painterResource(tip.icon), null) },
            supportingContent = { Text(stringResource(tip.text)) },
            verticalAlignment = Alignment.Top, colors = itemColors(),
        ) { Text(stringResource(tip.title)) }
    }
}

private class Tip(@param:DrawableRes val icon: Int, @param:StringRes val title: Int, @param:StringRes val text: Int)

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun HelpTitle(modifier: Modifier) {
    Row(
        modifier.padding(start = 8.dp, end = 16.dp, bottom = 16.dp),
        Arrangement.spacedBy(16.dp), Alignment.CenterVertically,
    ) {
        LoadingIndicator()
        Column(Modifier.semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite }) {
            Text(
                stringResource(R.string.not_found), Modifier.semantics { heading() },
                style = MaterialTheme.typography.titleLarge,
            )
            Text(
                stringResource(R.string.not_found_searching),
                color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium,
            )
        }
    }
}

// -----------------------------------------------------------------------------
// What

@Composable
private fun Actions(enabled: Boolean, start: (Media) -> Unit, width: Dp, low: Boolean, modifier: Modifier) {
    Column(modifier.fillMaxWidth(), Arrangement.spacedBy(8.dp)) {
        BigButton(
            R.drawable.ic_screen, R.string.share_screen, { start(Media(Kind.SCREEN)) },
            Modifier.fillMaxWidth(), enabled,
            height = if (low) ButtonDefaults.MediumContainerHeight else ButtonDefaults.LargeContainerHeight,
        )
        val files = @Composable { m: Modifier ->
            BigButton(R.drawable.ic_video, R.string.play_video, { start(Media(Kind.VIDEO)) }, m, enabled, quiet = true)
            BigButton(R.drawable.ic_music, R.string.play_music, { start(Media(Kind.AUDIO)) }, m, enabled, quiet = true)
        }
        // Large text and small phones have no room for two next to each other.
        if (width / LocalDensity.current.fontScale < 340.dp) {
            files(Modifier.fillMaxWidth())
        } else {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) { files(Modifier.weight(1f)) }
        }
    }
}
