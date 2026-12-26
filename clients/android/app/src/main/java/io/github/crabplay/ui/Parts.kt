package io.github.crabplay.ui

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.ContentTransform
import androidx.compose.animation.core.FiniteAnimationSpec
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonColors
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ListItemColors
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBarColors
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import io.github.crabplay.R

/** One of a screen's main actions; [quiet] next to a more important one. */
@Composable
fun BigButton(
    @DrawableRes icon: Int,
    @StringRes label: Int,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    quiet: Boolean = false,
    height: Dp = ButtonDefaults.MediumContainerHeight,
    colors: ButtonColors = if (quiet) ButtonDefaults.filledTonalButtonColors() else ButtonDefaults.buttonColors(),
) {
    Button(
        onClick, ButtonDefaults.shapesFor(height), modifier.heightIn(height), enabled, colors,
        // Two next to each other fit a narrow phone.
        contentPadding = ButtonDefaults.ContentPadding,
    ) {
        Icon(painterResource(icon), null, Modifier.size(ButtonDefaults.iconSizeFor(height)))
        Spacer(Modifier.width(ButtonDefaults.iconSpacingFor(height)))
        Text(stringResource(label), textAlign = TextAlign.Center, style = ButtonDefaults.textStyleFor(height))
    }
}

@Composable
fun BarButton(@DrawableRes icon: Int, @StringRes label: Int, onClick: () -> Unit) {
    IconButton(onClick) { Icon(painterResource(icon), stringResource(label)) }
}

/** App bars lie on the same colour as the lists below them. */
@Composable
fun barColors(): TopAppBarColors = TopAppBarDefaults.topAppBarColors(
    containerColor = Color.Transparent,
    scrolledContainerColor = MaterialTheme.colorScheme.surfaceContainer,
)

@Composable
fun SectionTitle(@StringRes text: Int, modifier: Modifier = Modifier) {
    Text(
        stringResource(text),
        modifier.padding(start = 16.dp, top = 16.dp, bottom = 8.dp).semantics { heading() },
        color = MaterialTheme.colorScheme.primary,
        style = MaterialTheme.typography.titleSmall,
    )
}

/** Items stand out from what is behind them, in the dark too. */
@Composable
fun itemColors(): ListItemColors = with(MaterialTheme.colorScheme) {
    ListItemDefaults.segmentedColors(containerColor = surfaceBright, disabledContainerColor = surfaceBright)
}

/** Technical things, for those who ask. */
@Composable
fun Details(modifier: Modifier = Modifier, content: @Composable () -> Unit) {
    var open by rememberSaveable { mutableStateOf(false) }
    val state = stringResource(if (open) R.string.details_shown else R.string.details_hidden)
    val turn by animateFloatAsState(if (open) 180f else 0f, MaterialTheme.motionScheme.fastSpatialSpec())
    Column(modifier, horizontalAlignment = Alignment.CenterHorizontally) {
        TextButton({ open = !open }, Modifier.semantics { stateDescription = state }) {
            Text(stringResource(R.string.details))
            Spacer(Modifier.width(4.dp))
            Icon(painterResource(R.drawable.ic_expand), null, Modifier.size(20.dp).rotate(turn))
        }
        AnimatedVisibility(open) { content() }
    }
}

/** One screen gives way to the next, which comes a little closer. */
fun grow(spatial: FiniteAnimationSpec<Float>, effects: FiniteAnimationSpec<Float>): ContentTransform =
    fadeIn(effects) + scaleIn(spatial, initialScale = .94f) togetherWith fadeOut(effects)
