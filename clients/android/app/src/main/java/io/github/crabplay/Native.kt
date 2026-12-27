package io.github.crabplay

import android.os.Parcelable
import androidx.annotation.Keep
import java.nio.ByteBuffer
import kotlinx.parcelize.Parcelize

/** A receiver on the network. */
@Keep
@Parcelize
data class Receiver(
    /** Stays the same as long as its name does, unless a better one becomes known. */
    val id: String,
    val name: String,
    /** The TV will show a PIN: it is not paired yet. */
    val needsPin: Boolean = false,
    /** It asks for a password, which the core cannot give. */
    val needsPassword: Boolean = false,
    /** It is not on the network: only [WifiDirect] gets there. */
    val needsWifiDirect: Boolean = false,
    /** What may have been saved for it before [id] was known, or by an older version. */
    val otherIds: List<String> = emptyList(),
) : Parcelable {
    /** Whether [saved] is, or once was, its [id]. */
    fun matches(saved: String?) = saved == id || saved in otherIds
}

/** What to encode for the receiver, by the numbers of [Native.streamConnect]: it may take less than it was offered. */
class Picture(numbers: IntArray) {
    val width = numbers[0]
    val height = numbers[1]
    val fps = numbers[2]
    /** It decodes nothing beyond the Constrained Baseline profile. */
    val baseline = numbers[3] != 0
    /** The highest bitrate it takes; null: any. */
    val maxKbps = numbers[4].takeIf { it > 0 }
}

/** A failure the app has words for: [code] says which, the message is technical. */
@Keep
class CodedException(val code: String, message: String) : RuntimeException(message)

/** Where the core gets the PIN the TV shows. */
fun interface PinSource {
    /** Waits for the user; null: gave up. */
    @Keep fun ask(): String?
}

/** The phone's side of a connection by Wi-Fi Direct. */
@Keep
class DirectGroup(
    /** The phone's IPv4 address. */
    val address: String,
    /** The frequency of the channel; 0: unknown. */
    val mhz: Int,
)

/** How the core gets to receivers that are not on the network. It calls this on threads of its own. */
interface DirectLink {
    /**
     * Joins the receiver with this Wi-Fi Direct address, like `aa:bb:cc:dd:ee:ff`, and tells it
     * that the phone waits on [port]. Blocks until both are connected. Throws [CodedException];
     * the codes have to be in the `LINK_CODES` of `crabplay-ffi`.
     */
    @Keep fun open(mac: String, port: Int): DirectGroup
    /** Leaves it. Comes after every [open], also after one that failed; must not take longer than two seconds. */
    @Keep fun close()
}

/**
 * The Rust core (`crates/crabplay-ffi`).
 *
 * Failures throw [CodedException]. Streams are ids; a call on one that is not
 * connected or gone does nothing, so threads may end in any order.
 */
object Native {
    init {
        System.loadLibrary("crabplay_jni")
    }

    /** Sets where pairings are kept, and logs to logcat (tag `crabplay`). */
    @JvmStatic external fun init(filesDir: String)

    /** Looks for receivers in the background, or pauses that. */
    @JvmStatic external fun discover(on: Boolean)
    /** Starts over: what was found is on another network. */
    @JvmStatic external fun forgetReceivers()
    /** All Miracast receivers that Wi-Fi Direct finds now, instead of the last ones: their names and addresses. */
    @JvmStatic external fun directPeers(names: Array<String>, macs: Array<String>)
    /** The receivers found so far that take pictures; also while paused. */
    @JvmStatic external fun receivers(): Array<Receiver>

    /** A stream that is not connected yet; [streamEnd] frees it. */
    @JvmStatic external fun streamNew(): Long
    /**
     * Connects (blocks for seconds), pairs first if needed, with the PIN from
     * [pin] on the calling thread. [receiver] is a [Receiver.id] or an
     * address, and may be reached through [link]. [latencyMs] 0: automatic;
     * [audioRate] 0: no sound. Returns the numbers of the [Picture] to encode.
     */
    @JvmStatic external fun streamConnect(
        stream: Long, receiver: String, width: Int, height: Int, fps: Int,
        latencyMs: Int, audioRate: Int, audioChannels: Int, pin: PinSource, link: DirectLink,
    ): IntArray
    /** Whether the receiver is set up, a while after it is connected; what it was sent before is lost. */
    @JvmStatic external fun streamStarted(stream: Long): Boolean
    /** The encoder's SPS and PPS (Annex B). */
    @JvmStatic external fun streamConfig(stream: Long, config: ByteBuffer, offset: Int, size: Int)
    /**
     * One H.264 picture (Annex B). [ptsUs] is on the clock of
     * [System.nanoTime], here and in [streamAudio].
     */
    @JvmStatic external fun streamVideo(
        stream: Long, picture: ByteBuffer, offset: Int, size: Int, ptsUs: Long, keyframe: Boolean,
    )
    /** Interleaved PCM; [ptsUs] is when its first sample plays. */
    @JvmStatic external fun streamAudio(stream: Long, pcm: ShortArray, samples: Int, ptsUs: Long)
    /** Whether a receiver asked for a keyframe since the last call. */
    @JvmStatic external fun streamWantsKeyframe(stream: Long): Boolean
    /**
     * Milliseconds streamed, pictures sent, their bytes, pictures dropped, and
     * 1 while the connection is being restored; null when the session is over.
     */
    @JvmStatic external fun streamStats(stream: Long): LongArray?
    /** Asks the session to stop at once; any thread, any time, does not block. */
    @JvmStatic external fun streamStop(stream: Long)
    /**
     * Plays out what is queued (unless stopped), then disconnects. The last
     * call on a stream. Returns whether the receiver had ended the session;
     * throws when it had failed.
     */
    @JvmStatic external fun streamEnd(stream: Long): Boolean
}
