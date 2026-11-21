package io.github.crabplay

import java.nio.ByteBuffer

/** The Rust core (`crates/crabplay-ffi`). Blocking calls: never on the UI thread. */
object Native {
    init {
        System.loadLibrary("crabplay_jni")
    }

    @JvmStatic external fun init(filesDir: String)

    /** AirPlay receivers on the network; blocks for [timeoutMs]. */
    @JvmStatic external fun discover(timeoutMs: Int): Array<String>

    @JvmStatic external fun pairStart(receiver: String): Long
    /** `connecting`, `pin`, `done` or `failed:<message>`. */
    @JvmStatic external fun pairState(handle: Long): String
    @JvmStatic external fun pairSubmit(handle: Long, pin: String)
    @JvmStatic external fun pairFree(handle: Long)

    /**
     * Connects (blocks) and returns a stream handle. [audioRate] 0: no sound;
     * [latencyMs] 0: automatic. Throws RuntimeException; its message starts
     * with `pairing-required` when the receiver needs a PIN.
     */
    @JvmStatic external fun streamStart(
        receiver: String, width: Int, height: Int, fps: Int,
        latencyMs: Int, audioRate: Int, audioChannels: Int,
    ): Long
    @JvmStatic external fun streamConfig(handle: Long, csd: ByteBuffer, offset: Int, size: Int)
    @JvmStatic external fun streamVideo(
        handle: Long, au: ByteBuffer, offset: Int, size: Int, ptsUs: Long, keyframe: Boolean,
    ): Boolean
    @JvmStatic external fun streamAudio(handle: Long, pcm: ShortArray, samples: Int)
    @JvmStatic external fun streamWantsKeyframe(handle: Long): Boolean
    /** `running <seconds> <frames> <bytes>` or `ended`. */
    @JvmStatic external fun streamStatus(handle: Long): String
    @JvmStatic external fun streamStop(handle: Long)
}
