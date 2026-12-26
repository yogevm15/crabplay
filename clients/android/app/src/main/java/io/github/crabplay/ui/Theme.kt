package io.github.crabplay.ui

import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialExpressiveTheme
import androidx.compose.material3.MotionScheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext

/** The system's colours, or the icon's coral where Android has none (before 12). */
@Composable
fun CrabPlayTheme(dynamic: Boolean = Build.VERSION.SDK_INT >= 31, content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val context = LocalContext.current
    MaterialExpressiveTheme(
        colorScheme = when {
            dynamic && Build.VERSION.SDK_INT >= 31 ->
                if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
            dark -> CoralDark
            else -> CoralLight
        },
        motionScheme = MotionScheme.expressive(),
        content = content,
    )
}

// From Material's colour utilities with the icon's coral as the seed; the light
// primary is as close to it as white text on it and it as text allow.
// The third colour is the sea's: a running session must not look like an alarm.
private val CoralLight = lightColorScheme(
    primary = Color(0xFFC23A2B),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFFFDAD5),
    onPrimaryContainer = Color(0xFF73342B),
    inversePrimary = Color(0xFFFFB4A9),
    secondary = Color(0xFF775651),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFFFDAD5),
    onSecondaryContainer = Color(0xFF5D3F3B),
    tertiary = Color(0xFF00696D),
    onTertiary = Color(0xFFFFFFFF),
    tertiaryContainer = Color(0xFFB9ECEE),
    onTertiaryContainer = Color(0xFF004F52),
    background = Color(0xFFFFF8F6),
    onBackground = Color(0xFF1E1B1A),
    surface = Color(0xFFFFF8F6),
    onSurface = Color(0xFF1E1B1A),
    surfaceVariant = Color(0xFFE9E1DF),
    onSurfaceVariant = Color(0xFF4A4645),
    surfaceTint = Color(0xFFB32A1E),
    inverseSurface = Color(0xFF332F2F),
    inverseOnSurface = Color(0xFFF7EFED),
    error = Color(0xFFBA1A1A),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFFFDAD6),
    onErrorContainer = Color(0xFF93000A),
    outline = Color(0xFF7C7675),
    outlineVariant = Color(0xFFCCC5C4),
    scrim = Color(0xFF000000),
    surfaceBright = Color(0xFFFFF8F6),
    surfaceContainer = Color(0xFFF4ECEB),
    surfaceContainerHigh = Color(0xFFEFE6E5),
    surfaceContainerHighest = Color(0xFFE9E1DF),
    surfaceContainerLow = Color(0xFFFAF2F0),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceDim = Color(0xFFE0D8D7),
)

private val CoralDark = darkColorScheme(
    primary = Color(0xFFFFB4A9),
    onPrimary = Color(0xFF690001),
    primaryContainer = Color(0xFF73342B),
    onPrimaryContainer = Color(0xFFFFDAD5),
    inversePrimary = Color(0xFFB32A1E),
    secondary = Color(0xFFE7BDB6),
    onSecondary = Color(0xFF442925),
    secondaryContainer = Color(0xFF5D3F3B),
    onSecondaryContainer = Color(0xFFFFDAD5),
    tertiary = Color(0xFF80D4D8),
    onTertiary = Color(0xFF003739),
    tertiaryContainer = Color(0xFF004F52),
    onTertiaryContainer = Color(0xFFB9ECEE),
    background = Color(0xFF161312),
    onBackground = Color(0xFFE9E1DF),
    surface = Color(0xFF161312),
    onSurface = Color(0xFFE9E1DF),
    surfaceVariant = Color(0xFF4A4645),
    onSurfaceVariant = Color(0xFFCCC5C4),
    surfaceTint = Color(0xFFFFB4A9),
    inverseSurface = Color(0xFFE9E1DF),
    inverseOnSurface = Color(0xFF332F2F),
    error = Color(0xFFFFB4AB),
    onError = Color(0xFF690005),
    errorContainer = Color(0xFF93000A),
    onErrorContainer = Color(0xFFFFDAD6),
    outline = Color(0xFF968F8E),
    outlineVariant = Color(0xFF4A4645),
    scrim = Color(0xFF000000),
    surfaceBright = Color(0xFF3C3838),
    surfaceContainer = Color(0xFF221F1E),
    surfaceContainerHigh = Color(0xFF2D2928),
    surfaceContainerHighest = Color(0xFF383433),
    surfaceContainerLow = Color(0xFF1E1B1A),
    surfaceContainerLowest = Color(0xFF100D0D),
    surfaceDim = Color(0xFF161312),
)
