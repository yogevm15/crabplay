package io.github.crabplay

import android.content.Context
import android.util.Size
import androidx.core.content.edit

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
}

/** What the app remembers. */
class Preferences(context: Context) {
    private val store = context.getSharedPreferences("crabplay", Context.MODE_PRIVATE)

    var options: Options
        get() = with(Options()) {
            Options(
                store.getInt("lines", lines),
                store.getInt("fps", fps),
                store.getInt("latencyMs", latencyMs),
                store.getBoolean("sound", sound),
            )
        }
        set(value) = store.edit {
            putInt("lines", value.lines)
            putInt("fps", value.fps)
            putInt("latencyMs", value.latencyMs)
            putBoolean("sound", value.sound)
        }

    /** The [Receiver.id] used last. */
    var receiver: String?
        get() = store.getString("receiver", null)
        set(value) = store.edit { putString("receiver", value) }

    /** A receiver's address typed in, for networks where searching does not work. */
    var address: String?
        get() = store.getString("address", null)
        set(value) = store.edit { putString("address", value) }

    /** Permissions asked for once; the system's settings change them after that. */
    var asked: Set<String>
        get() = store.getStringSet("asked", null).orEmpty()
        set(value) = store.edit { putStringSet("asked", value) }
}
