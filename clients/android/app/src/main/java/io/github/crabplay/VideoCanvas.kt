package io.github.crabplay

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLExt
import android.opengl.GLES20
import android.opengl.Matrix
import android.os.Handler
import android.os.HandlerThread
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit

/**
 * Draws the pictures of a decoder or the screen ([input]) turned upright and
 * fitted onto an encoder's surface: an encoder neither rotates nor scales what
 * it is given, and gets no pictures while the source is still. Made, used and
 * closed on one thread.
 */
class VideoCanvas(
    output: Surface,
    width: Int,
    height: Int,
    videoWidth: Int,
    videoHeight: Int,
    /** Degrees clockwise that turn the video upright. */
    rotation: Int = 0,
) : AutoCloseable {
    private val display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
    private var context = EGL14.EGL_NO_CONTEXT
    private var window = EGL14.EGL_NO_SURFACE
    private val callbacks = HandlerThread("crabplay-frames").apply { start() }
    private val arrived = Semaphore(0)
    private var texture: SurfaceTexture? = null
    private var surface: Surface? = null
    /** Turns positions in the upright picture into positions in the video. */
    private val turn = FloatArray(16)
    private val crop = FloatArray(16)
    private val matrix = FloatArray(16)
    private var matrixLocation = 0
    private var shownNs = 0L
    /** The unit square as a triangle strip. OpenGL reads it at every draw, but does not keep it alive. */
    private val corners = ByteBuffer.allocateDirect(8 * 4).order(ByteOrder.nativeOrder()).asFloatBuffer().apply {
        put(floatArrayOf(0f, 0f, 1f, 0f, 0f, 1f, 1f, 1f))
        position(0)
    }

    /** Where the pictures come from. */
    val input get() = surface!!

    init {
        try {
            openWindow(output)
            createProgram()
            val upright = rotation % 180 == 0
            fit(
                if (upright) videoWidth else videoHeight, if (upright) videoHeight else videoWidth,
                width, height,
            )
            Matrix.setIdentityM(turn, 0)
            Matrix.translateM(turn, 0, 0.5f, 0.5f, 0f)
            Matrix.rotateM(turn, 0, rotation.toFloat(), 0f, 0f, 1f)
            Matrix.translateM(turn, 0, -0.5f, -0.5f, 0f)
            val id = IntArray(1)
            GLES20.glGenTextures(1, id, 0)
            texture = SurfaceTexture(id[0]).apply {
                setDefaultBufferSize(videoWidth, videoHeight)
                setOnFrameAvailableListener({ arrived.release() }, Handler(callbacks.looper))
            }
            surface = Surface(texture)
        } catch (e: Throwable) {
            close()
            throw e
        }
    }

    private fun openWindow(output: Surface) {
        val version = IntArray(2)
        check(EGL14.eglInitialize(display, version, 0, version, 1)) { "eglInitialize" }
        val configs = arrayOfNulls<EGLConfig>(1)
        val count = IntArray(1)
        EGL14.eglChooseConfig(
            display,
            intArrayOf(
                EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
                EGLExt.EGL_RECORDABLE_ANDROID, 1, EGL14.EGL_NONE,
            ),
            0, configs, 0, 1, count, 0,
        )
        check(count[0] > 0) { "no OpenGL configuration for encoding" }
        context = EGL14.eglCreateContext(
            display, configs[0], EGL14.EGL_NO_CONTEXT,
            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0,
        )
        window = EGL14.eglCreateWindowSurface(display, configs[0], output, intArrayOf(EGL14.EGL_NONE), 0)
        check(EGL14.eglMakeCurrent(display, window, window, context)) { "eglMakeCurrent" }
    }

    private fun createProgram() {
        val program = GLES20.glCreateProgram()
        for ((type, source) in listOf(GLES20.GL_VERTEX_SHADER to VERTEX, GLES20.GL_FRAGMENT_SHADER to FRAGMENT)) {
            val shader = GLES20.glCreateShader(type)
            GLES20.glShaderSource(shader, source)
            GLES20.glCompileShader(shader)
            GLES20.glAttachShader(program, shader)
        }
        GLES20.glLinkProgram(program)
        val linked = IntArray(1)
        GLES20.glGetProgramiv(program, GLES20.GL_LINK_STATUS, linked, 0)
        check(linked[0] != 0) { "shaders: ${GLES20.glGetProgramInfoLog(program)}" }
        GLES20.glUseProgram(program)
        matrixLocation = GLES20.glGetUniformLocation(program, "matrix")
        val corner = GLES20.glGetAttribLocation(program, "corner")
        GLES20.glEnableVertexAttribArray(corner)
        GLES20.glVertexAttribPointer(corner, 2, GLES20.GL_FLOAT, false, 0, corners)
    }

    /** Puts a [w]×[h] picture in the middle, as large as it fits. */
    private fun fit(w: Int, h: Int, width: Int, height: Int) {
        val scale = minOf(width.toFloat() / w, height.toFloat() / h)
        val fitW = (w * scale).toInt()
        val fitH = (h * scale).toInt()
        GLES20.glViewport((width - fitW) / 2, (height - fitH) / 2, fitW, fitH)
    }

    /** Draws the picture the decoder just released, to be shown at [timeNs]. */
    fun draw(timeNs: Long) {
        if (!arrived.tryAcquire(1, TimeUnit.SECONDS)) return
        texture!!.updateTexImage() // also binds it
        show(timeNs)
    }

    /** Draws the last picture again, or black before the first. */
    fun drawAgain() = show(System.nanoTime())

    /**
     * Draws the screen's next picture, with the time it was taken, or the last
     * one again if none comes for [patienceMs].
     */
    fun drawNext(patienceMs: Long) {
        if (!arrived.tryAcquire(patienceMs, TimeUnit.MILLISECONDS)) return drawAgain()
        // More than one: the encoder was busy, and only the newest still counts.
        repeat(1 + arrived.drainPermits()) { texture!!.updateTexImage() }
        show(texture!!.timestamp)
    }

    private fun show(timeNs: Long) {
        // An encoder drops what is not newer than the picture before, which may be a repeated one.
        shownNs = maxOf(timeNs, shownNs + 1_000)
        texture!!.getTransformMatrix(crop)
        Matrix.multiplyMM(matrix, 0, crop, 0, turn, 0)
        GLES20.glUniformMatrix4fv(matrixLocation, 1, false, matrix, 0)
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
        EGLExt.eglPresentationTimeANDROID(display, window, shownNs)
        check(EGL14.eglSwapBuffers(display, window)) { "eglSwapBuffers" }
    }

    override fun close() {
        surface?.release()
        texture?.release()
        callbacks.quit()
        EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
        if (window != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, window)
        if (context != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(display, context)
        EGL14.eglReleaseThread()
        EGL14.eglTerminate(display)
    }

    private companion object {
        const val VERTEX = """
            attribute vec2 corner;
            uniform mat4 matrix;
            varying vec2 at;
            void main() {
                gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
                at = (matrix * vec4(corner, 0.0, 1.0)).xy;
            }
        """
        // highp: half floats cannot address every pixel of a 1080p picture.
        const val FRAGMENT = """
            #extension GL_OES_EGL_image_external : require
            precision highp float;
            uniform samplerExternalOES video;
            varying vec2 at;
            void main() { gl_FragColor = texture2D(video, at); }
        """
    }
}
