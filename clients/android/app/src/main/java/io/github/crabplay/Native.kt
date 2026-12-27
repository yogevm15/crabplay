package io.github.crabplay

import android.os.Parcelable
import android.os.SystemClock
import androidx.annotation.Keep
import java.nio.ByteBuffer
import kotlinx.parcelize.Parcelize

/** A way to talk to a receiver; [id] is what the core calls it, [title] what everybody does. */
enum class Protocol(val id: String, val title: String) {
    AIRPLAY("airplay", "AirPlay"), CAST("cast", "Google Cast"), MIRACAST("miracast", "Miracast"), DLNA("dlna", "DLNA");

    companion object {
        fun of(id: String) = entries.find { it.id == id }
    }
}

/** What a receiver asks for first. */
enum class Need(val id: String) {
    /** The TV will show a PIN: it is not paired yet. */
    PIN("pin"),
    /** The core cannot give one. */
    PASSWORD("password"),
    /** It is not on the network: only [WifiDirect] gets there. */
    WIFI_DIRECT("wifi-direct"),
}

/** A receiver on the network. */
@Keep
@Parcelize
data class Receiver(
    /** Stays the same as long as its name does, unless a better one becomes known. */
    val id: String,
    val name: String,
    /** What each kind can be sent with, the best first; nothing where it cannot do that. All empty: not known (yet). */
    val protocols: Map<Kind, List<Protocol>> = emptyMap(),
    /** What it asks for before each kind; nothing where it goes on at once. */
    val needs: Map<Kind, Need> = emptyMap(),
    /** The user's choice by [Native.choose]; null: automatic. */
    val chosen: Protocol? = null,
    /** What may have been saved for it before [id] was known, or by an older version. */
    val otherIds: List<String> = emptyList(),
    /** The user gave its address, but nothing answers there now. */
    val missing: Boolean = false,
) : Parcelable {
    /** All that it is known by. To be saved together: another one may be its [id] the next time. */
    val ids get() = setOf(id) + otherIds

    /** Whether one of [saved] is, or once was, its [id]. */
    fun matches(saved: Set<String>) = ids.any(saved::contains)

    /** Every way to talk to it. */
    val methods get() = protocols.values.flatten().distinct().sorted()

    /** In doubt it can; it says so if not. */
    fun can(kind: Kind) = protocols.isEmpty() || kind in protocols

    /** What [kind] is sent with first; null: not known. */
    fun method(kind: Kind) = protocols[kind]?.let { ways -> chosen?.takeIf { it in ways } ?: ways.first() }

    /** It wants a password, whatever is sent. */
    val isLocked get() = protocols.isNotEmpty() && protocols.keys.all { needs[it] == Need.PASSWORD }

    companion object {
        /** Called by the core. [protocols], separated by commas, and [needs] are those of each [Kind]. */
        @Keep
        @JvmStatic
        fun of(
            id: String, name: String, otherIds: Array<String>,
            protocols: Array<String>, needs: Array<String>, chosen: String,
        ) = Receiver(
            id, name,
            Kind.entries.associateWith { kind -> protocols[kind.ordinal].split(",").mapNotNull(Protocol::of) }
                .filterValues { it.isNotEmpty() },
            Kind.entries.mapNotNull { kind ->
                Need.entries.find { it.id == needs[kind.ordinal] }?.let { kind to it }
            }.toMap(),
            Protocol.of(chosen),
            otherIds.asList(),
        )
    }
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

/** What is in a file, as `MediaExtractor` and `MediaFormat` have it. 0 and empty: not known, or not there. */
@Keep
class FileContents(
    /** The type of the file by its contents, like `video/mp4`. */
    val mime: String,
    val durationMs: Int = 0,
    val videoMime: String = "",
    /** Of `MediaCodecInfo.CodecProfileLevel`, as [level]. */
    val profile: Int = 0,
    val level: Int = 0,
    val width: Int = 0,
    val height: Int = 0,
    val audioMime: String = "",
    val channels: Int = 0,
    val sampleRate: Int = 0,
)

/** How a file goes that the receiver plays by itself. */
data class Playback(
    val state: State,
    val positionMs: Long = 0,
    /** Null: not known. */
    val durationMs: Long? = null,
    /** Whether [Native.fileSeek] works. */
    val seekable: Boolean = false,
    /** When it was at [positionMs], on the clock of [SystemClock.elapsedRealtime]. */
    val atMs: Long = SystemClock.elapsedRealtime(),
) {
    /** By the numbers of [PlaybackListener]. */
    constructor(numbers: LongArray) : this(
        State.entries[numbers[0].toInt()], numbers[1], numbers[2].takeIf { it >= 0 }, numbers[3] != 0L,
    )

    /** Null: [state] does not say it. */
    val isPaused get() = when (state) {
        State.PLAYING -> false
        State.PAUSED -> true
        State.LOADING, State.RECONNECTING, State.ASKS -> null
    }

    /** Where it is [now], on that clock: the receiver only says it about once a second. */
    fun positionMs(now: Long) =
        if (state == State.PLAYING) (positionMs + now - atMs).coerceAtMost(durationMs ?: Long.MAX_VALUE) else positionMs

    /** In the order of `crabplay-ffi`. */
    enum class State {
        LOADING, PLAYING, PAUSED,
        /** The connection was lost; the receiver plays on meanwhile. */
        RECONNECTING,
        /** The TV asks its viewer whether to allow this. */
        ASKS,
    }
}

/** Hears how a file goes: on every change, and about every second while it plays. */
fun interface PlaybackListener {
    /** The numbers of a [Playback]; on a thread of the core. */
    @Keep fun onPlayback(numbers: LongArray)
}

/** A failure the app has words for: [code] says which, the message is technical. */
@Keep
class CodedException(val code: String, message: String) : RuntimeException(message)

/** Where the core gets the PIN the TV shows. */
fun interface PinSource {
    /** Waits for the user; null: gave up. */
    @Keep fun ask(): String?
    /** The TV asks its viewer whether to allow this; it goes on when somebody does. On a thread of the core. */
    @Keep fun asks() {}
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
    /** The receivers found so far that take anything; also while paused. */
    @JvmStatic external fun receivers(): Array<Receiver>
    /**
     * Always uses the [Protocol.id] [protocol] for the [Receiver.id] or address [receiver], or again what suits
     * best (null). Blocks for as long as [probe] for an address.
     * [Receiver.chosen] says so after the next round of the search.
     */
    @JvmStatic external fun choose(receiver: String, protocol: String?)
    /**
     * Asks the receiver at an [address] that the user gave what it is; blocks for up to two seconds.
     * One with a port is only asked for one protocol. Throws when nothing answers.
     */
    @JvmStatic external fun probe(address: String): Receiver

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
    /**
     * Whether the receiver takes the stream: not before it is set up, a while after it is connected, and not while the
     * connection is lost.
     */
    @JvmStatic external fun streamReady(stream: Long): Boolean
    /** The [Protocol.id] by which the receiver was reached, also for [filePlay]; null: it is not connected yet. */
    @JvmStatic external fun streamProtocol(stream: Long): String?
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
     * Milliseconds streamed, pictures sent, their bytes, pictures dropped, 1
     * while the connection is being restored, how many milliseconds ago that
     * was sent which the receiver has shown for sure (0: not known), and by how
     * many it is behind (0: not known, or no more than usual); null when the
     * session is over.
     */
    @JvmStatic external fun streamStats(stream: Long): LongArray?
    /**
     * Has the receiver play the file by itself, in its own quality; blocks until
     * that is over. It starts at [startMs], or at the beginning if nothing is
     * left there or [contents] do not say how long the file is. Takes [fd] over,
     * which is from `detachFd()`. False: the receiver plays no files, not this
     * one, it cannot fetch it from the phone, or it cannot be read more than
     * once; [streamConnect] may still work on this [stream]. Where that cannot work either, and for a receiver that
     * takes [only] files, a speaker, that throws instead. [receiver] is as
     * there. [streamStop] and [streamEnd] end it as they end others.
     */
    @JvmStatic external fun filePlay(
        stream: Long, receiver: String, fd: Int, title: String, contents: FileContents, startMs: Long,
        only: Boolean, listener: PlaybackListener,
    ): Boolean
    /** Plays that file on, or pauses it; any thread, does not block. */
    @JvmStatic external fun filePlaying(stream: Long, on: Boolean)
    /** Goes on from there; any thread, does not block. The newest wish wins. */
    @JvmStatic external fun fileSeek(stream: Long, ms: Long)
    /** Asks the session to stop at once; any thread, any time, does not block. */
    @JvmStatic external fun streamStop(stream: Long)
    /**
     * Plays out what is queued (unless stopped), then disconnects. The last
     * call on a stream. Returns whether the receiver had ended the session;
     * throws when it had failed.
     */
    @JvmStatic external fun streamEnd(stream: Long): Boolean
}
