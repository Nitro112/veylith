package dev.veylith.tv

import android.media.MediaCodec
import android.media.MediaFormat
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLSurface
import android.opengl.GLES20
import android.opengl.GLES30
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.util.Log
import android.view.Choreographer
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * "Graphics 60 fps" video output, experimental (Settings → Video output, or launch extra `--es output yuv`). The decoder writes each frame
 * to a ByteBuffer (no output surface); this thread uploads its Y and UV planes as two textures, converts to RGB in a
 * shader and draws on the display's vsync onto the window, an ordinary graphics layer (like [GlVideoRenderer], so
 * the TV's video-plane processing is skipped).
 *
 * Why not SurfaceTexture: on the Philips/MT5887 the decoder's surface output is MediaTek's proprietary format and
 * `updateTexImage` costs 18.6 ms per frame on the GL thread, capping that path at ~47 fps (measured). In
 * ByteBuffer mode the decoder outputs NV12 (color-format 21, stride 1920, slice-height 1088, BT.709 limited) at
 * a full 60 fps; the conversion is pipelined inside the decoder (decode 17–18 ms instead of 5 ms).
 *
 * Pacing: frames are uploaded into a FIFO of [RING] texture pairs as they arrive (the codec buffer is released
 * right after the upload: glTexSubImage2D copies client memory before it returns); on each vsync (Choreographer
 * on this thread) the oldest is drawn, with at most [MAX_BEHIND] waiting behind it. Supports NV12 only (color-format
 * 21); other formats are logged and dropped.
 */
class YuvVideoRenderer(
    private val window: Surface, private var viewW: Int, private var viewH: Int, refreshHz: Float = 60f,
    /** Called once (on the GL thread) with "ok" or "fail: reason" ([OutputChooser.yuvHealth], unsupported format). */
    private val onVerdict: (String) -> Unit = {},
    /** Frames allowed to wait behind the one drawn: 1 (default, smoothest) or 0 ("low delay": always the newest). */
    private val maxBehind: Int = MAX_BEHIND,
) {
    private val ringArrivalNs = LongArray(RING)
    private var winWaitNs = 0L; private var winWaitMaxNs = 0L
    /** Last 5 s window: average time a frame waited between upload and draw (for [OutputProbe]). */
    @Volatile var lastWaitMs = 0.0; private set
    /** Last 5 s window, for [OutputProbe]: frames drawn per second and average upload time. */
    @Volatile var lastDrawnPerS = 0.0; private set
    @Volatile var lastUploadMs = 0.0; private set
    private var verdictGiven = false
    private fun verdict(v: String) { if (!verdictGiven) { verdictGiven = true; Log.i(TAG, "YUV output verdict: $v"); onVerdict(v) } }
    private val periodNs = (1e9 / (if (refreshHz > 1f) refreshHz else 60f)).toLong()
    private val thread = HandlerThread("yuv-video").apply { start() }
    private val handler = Handler(thread.looper)
    private var display: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var context: EGLContext = EGL14.EGL_NO_CONTEXT
    private var eglSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var program = 0
    @Volatile private var released = false
    @Volatile private var retired: MediaCodec? = null

    private val yTex = IntArray(RING)
    private val uvTex = IntArray(RING)
    private var texW = 0
    private var texH = 0
    private var ringRead = 0
    private var ringCount = 0

    // Output format of the codec (from getOutputFormat(index)); GL thread only.
    private var fmtCodec: MediaCodec? = null
    private var stride = 0
    private var sliceH = 0
    private var cropW = 0
    private var cropH = 0
    private var colorFormat = -1
    private var badFormatLogged = false

    private var choreographer: Choreographer? = null
    private var callbackPosted = false
    private val frameCallback = Choreographer.FrameCallback { onVsync(it) }
    private var lastDrawVsync = 0L
    private var winStartNs = 0L
    private var winAvailable = 0; private var winDrawn = 0; private var winSkipped = 0
    private val winGaps = IntArray(4)
    private var winUploadNs = 0L; private var winUploadMaxNs = 0L
    private var winDrawNs = 0L; private var winDrawMaxNs = 0L

    /** Creates EGL state on the GL thread. Blocks up to 2 s. */
    fun start(): Boolean {
        val done = CountDownLatch(1)
        var ok = false
        handler.post {
            ok = try { setup(); true } catch (e: Exception) { Log.e(TAG, "YUV video setup failed", e); false }
            done.countDown()
        }
        return done.await(2, TimeUnit.SECONDS) && ok
    }

    fun resize(w: Int, h: Int) { handler.post { viewW = w; viewH = h } }

    /** Decoder output callback: [index] is an output buffer of [codec]; this renderer releases it. */
    fun submit(codec: MediaCodec, index: Int) {
        if (released || !handler.post { upload(codec, index) }) {
            try { codec.releaseOutputBuffer(index, false) } catch (_: Exception) {}
        }
    }

    /**
     * [codec] is about to be stopped and released, which unmaps its output buffers: returns once the GL thread is
     * not reading one (≤ 1 s). Buffers of [codec] submitted later are skipped. Called on the decoder's release path.
     */
    fun retire(codec: MediaCodec) {
        retired = codec
        if (Looper.myLooper() == thread.looper) return
        val done = CountDownLatch(1)
        if (handler.post { done.countDown() }) done.await(1, TimeUnit.SECONDS)
    }

    fun release() {
        released = true
        val done = CountDownLatch(1)
        handler.post {
            try {
                if (display != EGL14.EGL_NO_DISPLAY) {
                    EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
                    EGL14.eglDestroySurface(display, eglSurface)
                    EGL14.eglDestroyContext(display, context)
                    EGL14.eglTerminate(display)
                }
            } catch (e: Exception) { Log.w(TAG, "YUV release: ${e.message}") }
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
            EGL14.EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT_KHR, EGL14.EGL_NONE)
        val configs = arrayOfNulls<EGLConfig>(1)
        val n = IntArray(1)
        check(EGL14.eglChooseConfig(display, attribs, 0, configs, 0, 1, n, 0) && n[0] > 0) { "eglChooseConfig (ES 3)" }
        context = EGL14.eglCreateContext(display, configs[0], EGL14.EGL_NO_CONTEXT,
            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, EGL14.EGL_NONE), 0)
        check(context != EGL14.EGL_NO_CONTEXT) { "eglCreateContext (ES 3)" }
        eglSurface = EGL14.eglCreateWindowSurface(display, configs[0], window, intArrayOf(EGL14.EGL_NONE), 0)
        check(EGL14.eglMakeCurrent(display, eglSurface, eglSurface, context)) { "eglMakeCurrent" }
        EGL14.eglSwapInterval(display, 0)
        program = buildProgram()
        GLES20.glGenTextures(RING, yTex, 0)
        GLES20.glGenTextures(RING, uvTex, 0)
        GLES20.glPixelStorei(GLES20.GL_UNPACK_ALIGNMENT, 1)
        choreographer = Choreographer.getInstance()
        Log.i(TAG, "YUV video output ready: view ${viewW}x$viewH, refresh period ${periodNs / 1000} us")
    }

    private fun readFormat(codec: MediaCodec, index: Int): Boolean {
        val f = codec.getOutputFormat(index)
        fun int(k: String, d: Int) = if (f.containsKey(k)) f.getInteger(k) else d
        val w = int(MediaFormat.KEY_WIDTH, 0); val h = int(MediaFormat.KEY_HEIGHT, 0)
        colorFormat = int(MediaFormat.KEY_COLOR_FORMAT, -1)
        stride = int(MediaFormat.KEY_STRIDE, w).coerceAtLeast(w)
        sliceH = int(MediaFormat.KEY_SLICE_HEIGHT, h).coerceAtLeast(h)
        cropW = if (f.containsKey("crop-right")) int("crop-right", w - 1) - int("crop-left", 0) + 1 else w
        cropH = if (f.containsKey("crop-bottom")) int("crop-bottom", h - 1) - int("crop-top", 0) + 1 else h
        fmtCodec = codec
        Log.i(TAG, "YUV output format: color-format $colorFormat, ${w}x$h, stride $stride, slice-height $sliceH, crop ${cropW}x$cropH")
        if (cropW != texW || cropH != texH) {
            texW = cropW; texH = cropH
            for (i in 0 until RING) {
                alloc(yTex[i], GLES20.GL_LUMINANCE, texW, texH)
                alloc(uvTex[i], GLES20.GL_LUMINANCE_ALPHA, texW / 2, texH / 2)
            }
            ringCount = 0
        }
        return colorFormat == COLOR_NV12
    }

    private fun alloc(tex: Int, fmt: Int, w: Int, h: Int) {
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, tex)
        GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, fmt, w, h, 0, fmt, GLES20.GL_UNSIGNED_BYTE, null)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
    }

    /** GL thread: copy the frame's planes into the next FIFO slot, release the codec buffer. */
    private fun upload(codec: MediaCodec, index: Int) {
        if (released || codec === retired) { try { codec.releaseOutputBuffer(index, false) } catch (_: Exception) {}; return }
        try {
            val ok = if (codec !== fmtCodec) readFormat(codec, index) else colorFormat == COLOR_NV12
            if (!ok) {
                if (!badFormatLogged) { badFormatLogged = true; Log.e(TAG, "YUV output: unsupported color-format $colorFormat") }
                verdict("fail: unsupported color-format $colorFormat")
                codec.releaseOutputBuffer(index, false); return
            }
            val buf = codec.getOutputBuffer(index) ?: run { codec.releaseOutputBuffer(index, false); return }
            val base = buf.position()
            if (buf.limit() - base < stride * sliceH + stride * (cropH / 2)) {
                // Not the layout we expect: re-read the format next time.
                fmtCodec = null; codec.releaseOutputBuffer(index, false); return
            }
            winAvailable++
            if (ringCount == RING) { ringRead = (ringRead + 1) % RING; ringCount--; winSkipped++ }
            val slot = (ringRead + ringCount) % RING
            val t0 = System.nanoTime()
            GLES20.glPixelStorei(GLES30.GL_UNPACK_ROW_LENGTH, stride)
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, yTex[slot])
            buf.position(base)
            GLES20.glTexSubImage2D(GLES20.GL_TEXTURE_2D, 0, 0, 0, texW, texH, GLES20.GL_LUMINANCE, GLES20.GL_UNSIGNED_BYTE, buf)
            GLES20.glPixelStorei(GLES30.GL_UNPACK_ROW_LENGTH, stride / 2)
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, uvTex[slot])
            buf.position(base + stride * sliceH)
            GLES20.glTexSubImage2D(GLES20.GL_TEXTURE_2D, 0, 0, 0, texW / 2, texH / 2, GLES20.GL_LUMINANCE_ALPHA, GLES20.GL_UNSIGNED_BYTE, buf)
            GLES20.glPixelStorei(GLES30.GL_UNPACK_ROW_LENGTH, 0)
            val dt = System.nanoTime() - t0
            winUploadNs += dt; if (dt > winUploadMaxNs) winUploadMaxNs = dt
            codec.releaseOutputBuffer(index, false)
            ringArrivalNs[slot] = System.nanoTime()
            ringCount++
            if (!callbackPosted) { callbackPosted = true; choreographer?.postFrameCallback(frameCallback) }
        } catch (e: IllegalStateException) {
            // Codec stopped/restarted meanwhile: its buffers are gone.
        } catch (e: Exception) {
            Log.w(TAG, "YUV upload: $e")
            try { codec.releaseOutputBuffer(index, false) } catch (_: Exception) {}
        }
    }

    private fun onVsync(frameTimeNanos: Long) {
        callbackPosted = false
        if (released || ringCount == 0) return
        val skip = (ringCount - 1 - maxBehind).coerceAtLeast(0)
        ringRead = (ringRead + skip) % RING; ringCount -= skip; winSkipped += skip
        val slot = ringRead
        ringRead = (ringRead + 1) % RING; ringCount--
        val t0 = System.nanoTime()
        draw(slot)
        val dt = System.nanoTime() - t0
        winDrawNs += dt; if (dt > winDrawMaxNs) winDrawMaxNs = dt
        if (lastDrawVsync != 0L) {
            val gap = ((frameTimeNanos - lastDrawVsync + periodNs / 2) / periodNs).toInt().coerceIn(1, 4)
            winGaps[gap - 1]++
        }
        lastDrawVsync = frameTimeNanos
        winDrawn++
        val waited = t0 - ringArrivalNs[slot]
        winWaitNs += waited; if (waited > winWaitMaxNs) winWaitMaxNs = waited
        if (ringCount > 0) { callbackPosted = true; choreographer?.postFrameCallback(frameCallback) }
        logWindow(t0)
    }

    private fun draw(slot: Int) {
        val va = texW.toFloat() / texH; val wa = viewW.toFloat() / viewH
        val (w, h) = if (wa > va) ((viewH * va).toInt() to viewH) else (viewW to (viewW / va).toInt())
        GLES20.glViewport(0, 0, viewW, viewH)
        GLES20.glClearColor(0f, 0f, 0f, 1f)
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
        GLES20.glViewport((viewW - w) / 2, (viewH - h) / 2, w, h)
        GLES20.glUseProgram(program)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, yTex[slot])
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "sY"), 0)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE1)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, uvTex[slot])
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "sUV"), 1)
        val pos = GLES20.glGetAttribLocation(program, "aPos")
        GLES20.glEnableVertexAttribArray(pos)
        GLES20.glVertexAttribPointer(pos, 2, GLES20.GL_FLOAT, false, 0, QUAD)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
        EGL14.eglSwapBuffers(display, eglSurface)
    }

    private fun logWindow(now: Long) {
        if (winStartNs == 0L) { winStartNs = now; return }
        val dt = now - winStartNs
        if (dt < 5_000_000_000L) return
        val s = dt / 1e9
        Log.i(TAG, "yuv pacing %.0fs: available %.1f/s drawn %.1f/s skipped %d, vsyncs between draws 1:%d 2:%d 3:%d 4+:%d, upload avg %.2f max %.2f ms, draw avg %.2f max %.2f ms, queued %d, wait avg %.1f max %.1f ms (behind %d)"
            .format(s, winAvailable / s, winDrawn / s, winSkipped, winGaps[0], winGaps[1], winGaps[2], winGaps[3],
                if (winAvailable > 0) winUploadNs / 1e6 / winAvailable else 0.0, winUploadMaxNs / 1e6,
                if (winDrawn > 0) winDrawNs / 1e6 / winDrawn else 0.0, winDrawMaxNs / 1e6, ringCount, if (winDrawn > 0) winWaitNs / 1e6 / winDrawn else 0.0, winWaitMaxNs / 1e6, maxBehind))
        lastDrawnPerS = winDrawn / s
        lastUploadMs = if (winAvailable > 0) winUploadNs / 1e6 / winAvailable else 0.0
        OutputChooser.yuvHealth(winAvailable / s, winDrawn / s)?.let { verdict(it) }
        lastWaitMs = if (winDrawn > 0) winWaitNs / 1e6 / winDrawn else 0.0
        winStartNs = now; winAvailable = 0; winDrawn = 0; winSkipped = 0; winGaps.fill(0); winWaitNs = 0; winWaitMaxNs = 0
        winUploadNs = 0; winUploadMaxNs = 0; winDrawNs = 0; winDrawMaxNs = 0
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
        val ok = IntArray(1); GLES20.glGetProgramiv(p, GLES20.GL_LINK_STATUS, ok, 0)
        check(ok[0] != 0) { "link: " + GLES20.glGetProgramInfoLog(p) }
        return p
    }

    companion object {
        private const val TAG = "VEYLITH"
        private const val RING = 3
        private const val MAX_BEHIND = 1
        /** MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420SemiPlanar (NV12). */
        private const val COLOR_NV12 = 21
        /** EGL_KHR_create_context: EGL_OPENGL_ES3_BIT_KHR. */
        private const val EGL_OPENGL_ES3_BIT_KHR = 0x40
        // Texture row 0 is the image's top row, so v is flipped.
        private const val VS = """
            attribute vec2 aPos;
            varying vec2 vUv;
            void main() {
                gl_Position = vec4(aPos, 0.0, 1.0);
                vUv = vec2((aPos.x + 1.0) * 0.5, (1.0 - aPos.y) * 0.5);
            }"""
        // BT.709 limited range (decoder reports color-standard 1, color-range 2).
        private const val FS = """
            precision mediump float;
            uniform sampler2D sY;
            uniform sampler2D sUV;
            varying vec2 vUv;
            void main() {
                float y = (texture2D(sY, vUv).r - 0.0627451) * 1.1643836;
                vec4 c = texture2D(sUV, vUv);
                float u = c.r - 0.5;
                float v = c.a - 0.5;
                gl_FragColor = vec4(y + 1.7927411 * v, y - 0.2132486 * u - 0.5329093 * v, y + 2.1124018 * u, 1.0);
            }"""
        private val QUAD = ByteBuffer.allocateDirect(8 * 4).order(ByteOrder.nativeOrder()).asFloatBuffer()
            .apply { put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f)); position(0) }
    }
}
