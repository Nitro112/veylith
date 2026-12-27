package dev.veylith.tv

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * "Graphics" video output (experimental, Settings → Video output). The decoder renders into a SurfaceTexture and
 * this thread draws each frame with OpenGL ES onto the window, so the picture reaches the screen as an ordinary
 * graphics layer instead of the TV's hardware video plane.
 *
 * Why: on the Philips/MediaTek TV the video plane (`vendor.mtk.omx.vdp=1`) runs the TV's picture processing and
 * holds frames: MediaCodec's frame-rendered callback arrives ~70 ms after release, while SurfaceFlinger presents
 * the layer within ~5 ms (dumpsys SurfaceFlinger --latency), and the platform tells Netflix to delay UI audio by
 * 130 ms. Graphics layers are blended after that processing. Cost: one GPU draw per frame.
 *
 * The window surface uses swap interval 0, so a newer frame replaces an older one in the queue instead of waiting
 * behind it. With smooth motion the frame's release timestamp is passed on with eglPresentationTimeANDROID.
 */
class GlVideoRenderer(private val window: Surface, private var viewW: Int, private var viewH: Int) {
    private val thread = HandlerThread("gl-video").apply { start() }
    private val handler = Handler(thread.looper)
    private var display: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var context: EGLContext = EGL14.EGL_NO_CONTEXT
    private var eglSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var texture: SurfaceTexture? = null
    private var program = 0
    private var texId = 0
    private var videoW = 0
    private var videoH = 0
    @Volatile private var released = false
    @Volatile var framesDrawn = 0L; private set
    /** Total time spent latching and drawing frames (updateTexImage .. eglSwapBuffers), for [OutputProbe]. */
    @Volatile var drawNsTotal = 0L; private set

    /** Surface for MediaCodec; valid after [start] returned. */
    lateinit var inputSurface: Surface; private set

    /** Creates EGL state and the decoder's input surface on the GL thread. Blocks up to 2 s. */
    fun start(videoWidth: Int, videoHeight: Int): Boolean {
        videoW = videoWidth; videoH = videoHeight
        val done = CountDownLatch(1)
        var ok = false
        handler.post {
            ok = try { setup(); true } catch (e: Exception) { Log.e(TAG, "GL video setup failed", e); false }
            done.countDown()
        }
        return done.await(2, TimeUnit.SECONDS) && ok
    }

    fun resize(w: Int, h: Int) { handler.post { viewW = w; viewH = h } }

    fun release() {
        released = true
        val done = CountDownLatch(1)
        handler.post {
            try {
                texture?.release()
                if (::inputSurface.isInitialized) inputSurface.release()
                if (display != EGL14.EGL_NO_DISPLAY) {
                    EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
                    EGL14.eglDestroySurface(display, eglSurface)
                    EGL14.eglDestroyContext(display, context)
                    EGL14.eglTerminate(display)
                }
            } catch (e: Exception) { Log.w(TAG, "GL release: ${e.message}") }
            done.countDown()
        }
        done.await(1, TimeUnit.SECONDS)
        thread.quitSafely()
    }

    private fun setup() {
        display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        val ver = IntArray(2)
        check(EGL14.eglInitialize(display, ver, 0, ver, 1)) { "eglInitialize" }
        val attribs = intArrayOf(
            EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT, EGL14.EGL_NONE)
        val configs = arrayOfNulls<EGLConfig>(1)
        val n = IntArray(1)
        check(EGL14.eglChooseConfig(display, attribs, 0, configs, 0, 1, n, 0) && n[0] > 0) { "eglChooseConfig" }
        context = EGL14.eglCreateContext(display, configs[0], EGL14.EGL_NO_CONTEXT,
            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0)
        eglSurface = EGL14.eglCreateWindowSurface(display, configs[0], window, intArrayOf(EGL14.EGL_NONE), 0)
        check(EGL14.eglMakeCurrent(display, eglSurface, eglSurface, context)) { "eglMakeCurrent" }
        EGL14.eglSwapInterval(display, 0)

        program = buildProgram()
        val tex = IntArray(1)
        GLES20.glGenTextures(1, tex, 0)
        texId = tex[0]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texId)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
        val st = SurfaceTexture(texId)
        st.setDefaultBufferSize(videoW, videoH)
        st.setOnFrameAvailableListener({ draw() }, handler)
        texture = st
        inputSurface = Surface(st)
        Log.i(TAG, "GL video output ready: EGL ${ver[0]}.${ver[1]}, video ${videoW}x$videoH, view ${viewW}x$viewH")
    }

    private val mtx = FloatArray(16)

    private fun draw() {
        if (released) return
        val st = texture ?: return
        val t0 = System.nanoTime()
        try { st.updateTexImage() } catch (e: Exception) { Log.w(TAG, "updateTexImage: ${e.message}"); return }
        st.getTransformMatrix(mtx)
        // Letterbox to the video's aspect ratio.
        val va = videoW.toFloat() / videoH; val wa = viewW.toFloat() / viewH
        val (w, h) = if (wa > va) ((viewH * va).toInt() to viewH) else (viewW to (viewW / va).toInt())
        GLES20.glViewport(0, 0, viewW, viewH)
        GLES20.glClearColor(0f, 0f, 0f, 1f)
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
        GLES20.glViewport((viewW - w) / 2, (viewH - h) / 2, w, h)
        GLES20.glUseProgram(program)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texId)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "uTex"), 1, false, mtx, 0)
        val pos = GLES20.glGetAttribLocation(program, "aPos")
        GLES20.glEnableVertexAttribArray(pos)
        GLES20.glVertexAttribPointer(pos, 2, GLES20.GL_FLOAT, false, 0, QUAD)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
        // Smooth motion released the frame with a future timestamp: present it then, not now.
        val ts = st.timestamp
        if (ts > System.nanoTime()) EGLExt.eglPresentationTimeANDROID(display, eglSurface, ts)
        EGL14.eglSwapBuffers(display, eglSurface)
        drawNsTotal += System.nanoTime() - t0
        framesDrawn++
    }

    private fun buildProgram(): Int {
        fun shader(type: Int, src: String): Int {
            val s = GLES20.glCreateShader(type)
            GLES20.glShaderSource(s, src); GLES20.glCompileShader(s)
            val ok = IntArray(1); GLES20.glGetShaderiv(s, GLES20.GL_COMPILE_STATUS, ok, 0)
            check(ok[0] != 0) { "shader: " + GLES20.glGetShaderInfoLog(s) }
            return s
        }
        val p = GLES20.glCreateProgram()
        GLES20.glAttachShader(p, shader(GLES20.GL_VERTEX_SHADER, VS))
        GLES20.glAttachShader(p, shader(GLES20.GL_FRAGMENT_SHADER, FS))
        GLES20.glLinkProgram(p)
        return p
    }

    companion object {
        private const val TAG = "VEYLITH"
        private const val VS = """
            attribute vec2 aPos;
            uniform mat4 uTex;
            varying vec2 vUv;
            void main() {
                gl_Position = vec4(aPos, 0.0, 1.0);
                vUv = (uTex * vec4((aPos + 1.0) * 0.5, 0.0, 1.0)).xy;
            }"""
        private const val FS = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            uniform samplerExternalOES sTex;
            varying vec2 vUv;
            void main() { gl_FragColor = texture2D(sTex, vUv); }"""
        private val QUAD = ByteBuffer.allocateDirect(8 * 4).order(ByteOrder.nativeOrder()).asFloatBuffer()
            .apply { put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f)); position(0) }
    }
}
