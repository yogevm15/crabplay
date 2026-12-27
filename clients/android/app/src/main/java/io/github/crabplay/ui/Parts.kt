package io.github.crabplay.ui

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.animation.ContentTransform
import androidx.compose.animation.core.FiniteAnimationSpec
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.scaleOut
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonColors
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LargeFlexibleTopAppBar
import androidx.compose.material3.ListItemColors
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.rememberBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.SideEffect
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.paneTitle
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogWindowProvider
import io.github.crabplay.Kind
import io.github.crabplay.R
import io.github.crabplay.Receiver

/** Not the keyboard: only dialogs have text fields, and what is behind them stays where it is. */
@Composable
fun screenInsets() = WindowInsets.systemBars.union(WindowInsets.displayCutout)

/** No room for large titles and buttons; large text needs it, too. */
@Composable
fun isLow() = LocalWindowInfo.current.containerDpSize.height / LocalDensity.current.fontScale < 640.dp

/**
 * A screen under a large title, in a wide window a column of [width] in its
 * middle. [content] scrolls behind the bars, which the insets it gets are for.
 */
@Composable
fun Page(
    @StringRes title: Int,
    width: Dp,
    subtitle: String? = null,
    navigation: @Composable () -> Unit = {},
    actions: @Composable RowScope.() -> Unit = {},
    bottomBar: (@Composable () -> Unit)? = null,
    content: @Composable (PaddingValues) -> Unit,
) {
    val name = stringResource(title)
    val low = isLow()
    val scroll = if (low) TopAppBarDefaults.pinnedScrollBehavior() else TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    val background = MaterialTheme.colorScheme.surfaceContainer
    val titleText = @Composable { Text(name) }
    val subtitleText: (@Composable () -> Unit)? =
        subtitle?.let { { Text(it, maxLines = 1, overflow = TextOverflow.Ellipsis) } }
    val colors = TopAppBarDefaults.topAppBarColors(background, scrolledContainerColor = background)
    Box(Modifier.fillMaxSize(), Alignment.TopCenter) {
        Scaffold(
            Modifier.widthIn(max = width).nestedScroll(scroll.nestedScrollConnection).semantics { paneTitle = name },
            containerColor = background,
            contentWindowInsets = screenInsets(),
            topBar = {
                if (low) {
                    TopAppBar(
                        titleText, subtitleText ?: {}, navigationIcon = navigation, actions = actions,
                        colors = colors, scrollBehavior = scroll,
                    )
                } else {
                    LargeFlexibleTopAppBar(
                        titleText, subtitle = subtitleText, navigationIcon = navigation, actions = actions,
                        colors = colors, scrollBehavior = scroll,
                    )
                }
            },
            bottomBar = {
                if (bottomBar != null) Column {
                    Fade(up = true)
                    Box(
                        Modifier.fillMaxWidth().background(background)
                            .windowInsetsPadding(screenInsets().only(WindowInsetsSides.Bottom + WindowInsetsSides.Horizontal)),
                    ) { bottomBar() }
                }
            },
        ) { insets ->
            content(insets)
            Fade(Modifier.padding(top = insets.calculateTopPadding()), up = false)
        }
    }
}

/** What scrolls fades out under the bar above or, [up], below. */
@Composable
private fun Fade(modifier: Modifier = Modifier, up: Boolean) {
    val background = MaterialTheme.colorScheme.surfaceContainer
    val colors = listOf(background, background.copy(alpha = 0f))
    Box(modifier.fillMaxWidth().height(16.dp).background(Brush.verticalGradient(if (up) colors.reversed() else colors)))
}

/** More about something, over the screen it belongs to, which does not move. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun Sheet(title: String, onClose: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
    val state = rememberBottomSheetState(SheetValue.Hidden, enabledValues = setOf(SheetValue.Hidden, SheetValue.Expanded))
    ModalBottomSheet(onClose, sheetState = state) {
        // Its own window; as in the activity's, nothing lies behind the navigation buttons.
        val window = (LocalView.current.parent as? DialogWindowProvider)?.window
        SideEffect { window?.isNavigationBarContrastEnforced = false }
        Column(Modifier.verticalScroll(rememberScrollState()).padding(start = 24.dp, end = 24.dp, bottom = 24.dp)) {
            Text(
                title, Modifier.padding(bottom = 8.dp).semantics { heading() },
                style = MaterialTheme.typography.headlineSmall,
            )
            content()
        }
    }
}

/**
 * One of a screen's main actions; [quiet] next to a more important one, [stacked] where it is
 * narrow. It is disabled if there is a reason [whyNot].
 */
@Composable
fun BigButton(
    @DrawableRes icon: Int,
    @StringRes label: Int,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    quiet: Boolean = false,
    stacked: Boolean = false,
    height: Dp = ButtonDefaults.MediumContainerHeight,
    colors: ButtonColors = if (quiet) ButtonDefaults.filledTonalButtonColors() else ButtonDefaults.buttonColors(),
    whyNot: String? = null,
) {
    Button(
        onClick, ButtonDefaults.shapesFor(height),
        modifier.heightIn(height).semantics { whyNot?.let { stateDescription = it } },
        enabled = whyNot == null, colors = colors,
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
    ) {
        val content = @Composable {
            Icon(painterResource(icon), null, Modifier.size(ButtonDefaults.iconSizeFor(height)))
            Spacer(Modifier.width(ButtonDefaults.iconSpacingFor(height)))
            Text(stringResource(label), textAlign = TextAlign.Center, style = ButtonDefaults.textStyleFor(height))
        }
        if (stacked) Column(horizontalAlignment = Alignment.CenterHorizontally) { content() } else content()
    }
}

val Receiver.icon @DrawableRes get() = if (can(Kind.VIDEO)) R.drawable.ic_tv else R.drawable.ic_speaker

@Composable
fun BarButton(@DrawableRes icon: Int, @StringRes label: Int, onClick: () -> Unit) {
    IconButton(onClick) { Icon(painterResource(icon), stringResource(label)) }
}

@Composable
fun SectionTitle(@StringRes text: Int, modifier: Modifier = Modifier) {
    Text(
        stringResource(text),
        modifier.padding(start = 16.dp, top = 16.dp, bottom = 8.dp).semantics { heading() },
        color = MaterialTheme.colorScheme.primary,
        style = MaterialTheme.typography.titleSmall,
    )
}

/** One of several ways or values, of which one is chosen. */
@Composable
fun RadioItem(selected: Boolean, title: String, text: String, index: Int, count: Int, onClick: () -> Unit) {
    SegmentedListItem(
        selected, onClick, ListItemDefaults.segmentedShapes(index, count),
        leadingContent = { RadioButton(selected, onClick = null) },
        supportingContent = { Text(text) },
        colors = plainColors(),
    ) { Text(title) }
}

/** For items with a switch or a radio button, which already shows what is on. */
@Composable
fun plainColors(): ListItemColors = with(MaterialTheme.colorScheme) {
    ListItemDefaults.segmentedColors(
        containerColor = surfaceBright,
        selectedContainerColor = surfaceBright,
        selectedContentColor = onSurface,
        selectedLeadingContentColor = onSurfaceVariant,
        selectedSupportingContentColor = onSurfaceVariant,
    )
}

/** Items stand out from what is behind them, in the dark too. */
@Composable
fun itemColors(): ListItemColors = with(MaterialTheme.colorScheme) {
    ListItemDefaults.segmentedColors(
        containerColor = surfaceBright,
        disabledContainerColor = surfaceBright,
        // It says why.
        disabledSupportingContentColor = onSurfaceVariant,
    )
}

/** The next screen comes closer. */
fun open(spatial: FiniteAnimationSpec<Float>, effects: FiniteAnimationSpec<Float>): ContentTransform =
    fadeIn(effects) + scaleIn(spatial, initialScale = .94f) togetherWith fadeOut(effects)

/** It goes away again; also follows the finger of the back gesture. */
fun close(spatial: FiniteAnimationSpec<Float>, effects: FiniteAnimationSpec<Float>): ContentTransform =
    fadeIn(effects) togetherWith fadeOut(effects) + scaleOut(spatial, targetScale = .94f)
