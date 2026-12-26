package io.github.crabplay

import android.os.Handler
import android.os.Looper
import android.util.Log
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/** What the app is doing; outlives the activity that shows it. */
object Controller {
    enum class Mode { SCREEN, VIDEO, AUDIO }

    private val main = Handler(Looper.getMainLooper())

    /** Called on the main thread when one of the properties below changed. */
    @Volatile var onChange: (() -> Unit)? = null
    @Volatile var status = "Idle"
        private set
    /** A session is running or starting. */
    @Volatile var running = false
        private set
    /** The receiver that shows a PIN; [answerPin] takes it. */
    @Volatile var pinWanted: String? = null
        private set

    fun post(status: String, running: Boolean = this.running) {
        this.status = status
        this.running = running
        changed()
    }

    private fun changed() = main.post { onChange?.invoke() }

    // -----------------------------------------------------------------------
    // Pairing

    /** How long the TV's PIN may stay unanswered. */
    private const val PIN_TIMEOUT_S = 120L

    @Volatile private var pairing = false
    private val pins = LinkedBlockingQueue<String>()

    /** Pairs in the background; the main thread's. */
    fun pair(receiver: String) {
        if (pairing) return
        pairing = true
        post("Pairing with $receiver…")
        thread(name = "crabplay-pairing") {
            val result = try {
                runPairing(receiver)
            } catch (e: RuntimeException) {
                Log.w(Session.TAG, "pairing failed", e)
                "Pairing failed: ${e.message}"
            } finally {
                pinWanted = null
                pairing = false
            }
            main.post { post(result) }
        }
    }

    /** The PIN the user typed; null: cancelled. */
    fun answerPin(pin: String?) {
        pinWanted = null
        pins.offer(pin ?: "")
    }

    private fun runPairing(receiver: String): String {
        val id = Native.pairStart(receiver)
        try {
            var state = waitWhile(id, "connecting")
            if (state == "pin") {
                pins.clear()
                pinWanted = receiver
                changed()
                val pin = pins.poll(PIN_TIMEOUT_S, TimeUnit.SECONDS)
                if (pin.isNullOrEmpty()) return "Pairing cancelled"
                Native.pairSubmit(id, pin)
                state = waitWhile(id, "connecting", "pin")
            }
            return if (state == "done") {
                "Paired with $receiver; start again"
            } else {
                "Pairing failed: ${state.removePrefix("failed:")}"
            }
        } finally {
            Native.pairFree(id)
        }
    }

    private fun waitWhile(id: Long, vararg states: String): String {
        while (true) {
            val state = Native.pairState(id)
            if (state !in states) return state
            Thread.sleep(200)
        }
    }
}
