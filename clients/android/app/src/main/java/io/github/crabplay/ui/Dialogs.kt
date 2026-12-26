package io.github.crabplay.ui

import android.Manifest.permission.POST_NOTIFICATIONS
import android.Manifest.permission.RECORD_AUDIO
import android.net.InetAddresses
import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.input.InputTransformation
import androidx.compose.foundation.text.input.TextFieldLineLimits
import androidx.compose.foundation.text.input.rememberTextFieldState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.em
import androidx.compose.ui.window.DialogProperties
import io.github.crabplay.R

/** The PIN the TV shows, of any length. [again]: the last one was wrong. */
@Composable
fun PinDialog(receiver: String, again: Boolean, onPin: (String) -> Unit, onCancel: () -> Unit) {
    val pin = rememberTextFieldState()
    val focus = remember { FocusRequester() }
    val typed = pin.text.isNotEmpty()
    val send = { if (typed) onPin(pin.text.toString()) }
    LaunchedEffect(Unit) { focus.requestFocus() }
    AlertDialog(
        onDismissRequest = onCancel,
        // The TV shows the PIN only once: a stray touch must not lose it.
        properties = DialogProperties(dismissOnClickOutside = false),
        icon = { Icon(painterResource(R.drawable.ic_tv), null) },
        title = { Text(stringResource(R.string.pin_title)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), Arrangement.spacedBy(16.dp)) {
                Text(
                    stringResource(if (again) R.string.pin_again else R.string.pin_text, receiver),
                    Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    color = if (again) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
                )
                OutlinedTextField(
                    pin,
                    Modifier.fillMaxWidth().focusRequester(focus),
                    textStyle = MaterialTheme.typography.displaySmall.copy(
                        textAlign = TextAlign.Center, letterSpacing = .2.em, textDirection = TextDirection.Ltr,
                    ),
                    label = { Text(stringResource(R.string.pin)) },
                    isError = again && !typed,
                    inputTransformation = OnlyDigits,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword, imeAction = ImeAction.Go),
                    onKeyboardAction = { send() },
                    lineLimits = TextFieldLineLimits.SingleLine,
                )
            }
        },
        confirmButton = { TextButton(send, enabled = typed) { Text(stringResource(R.string.pair)) } },
        dismissButton = { TextButton(onCancel) { Text(stringResource(R.string.cancel)) } },
    )
}

/** Keyboards of some languages type digits of their own; the TV wants 0 to 9. */
private val OnlyDigits = InputTransformation {
    val typed = asCharSequence().toString()
    val digits = typed.filter(Char::isDigit).map(Char::digitToInt).joinToString("")
    if (digits != typed) replace(0, length, digits)
}

/** Some languages have a comma on that keyboard. */
private val OnlyDots = InputTransformation {
    val typed = asCharSequence().toString()
    if (',' in typed) replace(0, length, typed.replace(',', '.'))
}

/** For networks where searching does not work. [onDone] gets null to forget the [address]. */
@Composable
fun AddressDialog(address: String?, onDone: (String?) -> Unit, onDismiss: () -> Unit) {
    val field = rememberTextFieldState(address.orEmpty())
    var refused by rememberSaveable { mutableStateOf<String?>(null) }
    val text = field.text.trim().toString()
    val wrong = text == refused
    val focus = remember { FocusRequester() }
    val send = { if (isAddress(text)) onDone(text) else refused = text }
    LaunchedEffect(Unit) { focus.requestFocus() }
    AlertDialog(
        onDismissRequest = onDismiss,
        icon = { Icon(painterResource(R.drawable.ic_address), null) },
        title = { Text(stringResource(R.string.connect_by_address)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), Arrangement.spacedBy(16.dp)) {
                Text(stringResource(R.string.address_text))
                OutlinedTextField(
                    field,
                    Modifier.fillMaxWidth().focusRequester(focus),
                    label = { Text(stringResource(R.string.address)) },
                    placeholder = { Text(stringResource(R.string.address_example)) },
                    supportingText = if (wrong) ({ Text(stringResource(R.string.address_invalid)) }) else null,
                    isError = wrong,
                    inputTransformation = OnlyDots,
                    // Digits; the rare port or IPv6 address can be pasted.
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Decimal, imeAction = ImeAction.Done),
                    onKeyboardAction = { send() },
                    lineLimits = TextFieldLineLimits.SingleLine,
                )
            }
        },
        confirmButton = { TextButton(send) { Text(stringResource(R.string.add)) } },
        dismissButton = {
            if (address != null) TextButton({ onDone(null) }) { Text(stringResource(R.string.remove)) }
            TextButton(onDismiss) { Text(stringResource(R.string.cancel)) }
        },
    )
}

/** An IP address, maybe with a port: `192.168.1.20:7000`, `[fd00::7]:7000`. */
fun isAddress(text: String): Boolean {
    if (isIp(text)) return true
    val (host, port) = Regex("""(?:\[(.+)]|([^:]+)):(\d+)""").matchEntire(text)
        ?.let { (it.groupValues[1] + it.groupValues[2]) to it.groupValues[3] } ?: return false
    return isIp(host) && port.toIntOrNull() in 1..65535
}

/** Android has taken incomplete ones like `192.168`, too. */
private fun isIp(text: String) = (':' in text || text.count { it == '.' } == 3) && InetAddresses.isNumericAddress(text)

/** Says what [permissions] are for before Android asks. */
@Composable
fun PermissionDialog(permissions: Set<String>, onAnswer: (Boolean) -> Unit, onCancel: () -> Unit) {
    AlertDialog(
        onDismissRequest = onCancel,
        title = { Text(stringResource(R.string.permission_title)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), Arrangement.spacedBy(16.dp)) {
                if (RECORD_AUDIO in permissions) {
                    Reason(R.drawable.ic_sound, R.string.permission_sound, R.string.permission_sound_text)
                }
                if (POST_NOTIFICATIONS in permissions) {
                    Reason(
                        R.drawable.ic_notifications, R.string.permission_notifications,
                        R.string.permission_notifications_text,
                    )
                }
            }
        },
        confirmButton = { TextButton({ onAnswer(true) }) { Text(stringResource(R.string.continue_)) } },
        dismissButton = { TextButton({ onAnswer(false) }) { Text(stringResource(R.string.not_now)) } },
    )
}

@Composable
private fun Reason(@DrawableRes icon: Int, @StringRes title: Int, @StringRes text: Int) {
    Row(Modifier.semantics(mergeDescendants = true) {}, Arrangement.spacedBy(16.dp)) {
        Icon(painterResource(icon), null, tint = MaterialTheme.colorScheme.primary)
        Column {
            Text(stringResource(title), color = MaterialTheme.colorScheme.onSurface, style = MaterialTheme.typography.titleMedium)
            Text(stringResource(text))
        }
    }
}
