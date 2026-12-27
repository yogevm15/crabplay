package io.github.crabplay

import android.content.Context
import android.util.Size
import androidx.core.content.edit
import io.github.crabplay.Options.Companion.DELAYS_MS

/** What the user chose in the settings. */
data class Options(
    /** The picture's height; receivers take 16:9. */
    val lines: Int = 1080,
    /** Of the screen; a video keeps its own. */
    val fps: Int = 60,
    /** 0: the core knows what suits the receiver. */
    val latencyMs: Int = 0,
    val sound: Boolean = true,
) {
    val resolution get() = if (lines == 720) Size(1280, 720) else Size(1920, 1080)

    companion object {
        /** Automatic is up to 750 ms, so the long ones are longer; the core takes 2000 at most. */
        val DELAYS_MS = listOf(0, 100, 1000, 2000)
    }
}

/** What the app remembers. */
class Preferences(context: Context) {
    private val store = context.getSharedPreferences("crabplay", Context.MODE_PRIVATE)

    var options: Options
        get() = with(Options()) {
            Options(
                store.getInt("lines", lines),
                store.getInt("fps", fps),
                store.getInt("latencyMs", latencyMs).takeIf { it in DELAYS_MS } ?: latencyMs,
                store.getBoolean("sound", sound),
            )
        }
        set(value) = store.edit {
            putInt("lines", value.lines)
            putInt("fps", value.fps)
            putInt("latencyMs", value.latencyMs)
            putBoolean("sound", value.sound)
        }

    /** The [Receiver.ids] of the last session that played; older versions saved one. */
    var receiver: Set<String>
        get() = store.getStringSet("receiverIds", null) ?: setOfNotNull(store.getString("receiver", null))
        set(value) = store.edit { putStringSet("receiverIds", value) }

    /**
     * The addresses of receivers typed in, for networks where searching does not work, and the name of what answered
     * there the last time; older versions saved one.
     */
    var addresses: Map<String, String?>
        get() = (store.getStringSet("addresses", null) ?: setOfNotNull(store.getString("address", null))).sorted()
            .associate { it.substringBefore(' ') to it.substringAfter(' ', "").ifEmpty { null } }
        set(value) = store.edit {
            putStringSet("addresses", value.map { (address, name) -> listOfNotNull(address, name).joinToString(" ") }.toSet())
        }

    /** The Wi-Fi Direct addresses of receivers that only join a group of the phone's own. */
    var groupOwners: Set<String>
        get() = store.getStringSet("groupOwners", null).orEmpty()
        set(value) = store.edit { putStringSet("groupOwners", value) }

    /** Permissions the user knows the reason for. */
    var explained: Set<String>
        get() = store.getStringSet("explained", null).orEmpty()
        set(value) = store.edit { putStringSet("explained", value) }

    /** Permissions Android has asked the user for. */
    var asked: Set<String>
        get() = store.getStringSet("asked", null).orEmpty()
        set(value) = store.edit { putStringSet("asked", value) }
}
