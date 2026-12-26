package io.github.crabplay

import java.nio.ByteBuffer

/**
 * The Rust core (`crates/crabplay-ffi`).
 *
 * Failures throw RuntimeException. Pairings and streams are ids; a call on
 * one that is gone, or on 0, does nothing, so threads may end in any order.
 */
object Native {
    init {
        System.loadLibrary("crabplay_jni")
    }

    /** Sets where pairings are kept, and logs to logcat (tag `crabplay`). */
    @JvmStatic external fun init(filesDir: String)

    /** The names of the AirPlay receivers on the network; blocks for [timeoutMs]. */
    @JvmStatic external fun discover(timeoutMs: Int): Array<String>

    @JvmStatic external fun pairStart(receiver: String): Long
    /** `connecting`, `pin` (the TV shows one), `done` or `failed:<message>`. */
    @JvmStatic external fun pairState(pairing: Long): String
    @JvmStatic external fun pairSubmit(pairing: Long, pin: String)
    /** Gives up unless it is done. The last call on a pairing. */
    @JvmStatic external fun pairFree(pairing: Long)

    /**
     * Connects (blocks for seconds) and returns a stream. [latencyMs] 0:
     * automatic; [audioRate] 0: no sound. The exception's message starts with
     * `pairing-required` when the receiver needs a PIN.
     */
    @JvmStatic external fun streamStart(
        receiver: String, width: Int, height: Int, fps: Int,
        latencyMs: Int, audioRate: Int, audioChannels: Int,
    ): Long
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
     * Milliseconds streamed, pictures and video bytes sent, and 1 while the
     * connection is being restored; null when the session is over.
     */
    @JvmStatic external fun streamStats(stream: Long): LongArray?
    /** Asks the session to stop at once; any thread, does not block. */
    @JvmStatic external fun streamStop(stream: Long)
    /**
     * Plays out what is queued (unless stopped), then disconnects. The last
     * call on a stream. Returns whether the receiver had ended the session;
     * throws when it had failed.
     */
    @JvmStatic external fun streamEnd(stream: Long): Boolean
}
