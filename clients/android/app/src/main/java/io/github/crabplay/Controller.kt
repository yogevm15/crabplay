package io.github.crabplay

import android.os.Handler
import android.os.Looper

/** What the service does, shared with the activity (one session at a time). */
object Controller {
    enum class Mode { SCREEN, VIDEO, AUDIO }

    data class Settings(
        val receiver: String,
        val fps: Int,
        val latencyMs: Int,
        val sound: Boolean,
    )

    interface Listener {
        fun onStatus(status: String, running: Boolean)
        fun onPairingNeeded(receiver: String)
    }

    private val main = Handler(Looper.getMainLooper())
    @Volatile var listener: Listener? = null
    @Volatile var running = false
        private set
    @Volatile var status = "Idle"
        private set
    @Volatile var stopRequested = false

    fun post(status: String, running: Boolean) {
        this.status = status
        this.running = running
        main.post { listener?.onStatus(status, running) }
    }

    fun pairingNeeded(receiver: String) {
        main.post { listener?.onPairingNeeded(receiver) }
    }
}
