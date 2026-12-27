package dev.veylith.tv

import android.content.Context
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.io.IOException

/** Persistent settings and per-host pins (SharedPreferences "gs"). */
class Prefs(ctx: Context) {
    private val p = ctx.getSharedPreferences("gs", Context.MODE_PRIVATE)

    var host: String
        get() = p.getString("host", "") ?: ""
        set(v) = p.edit().putString("host", v).apply()

    /** Pinned host certificate fingerprint (64 hex digits) for [host], or null when not paired. */
    fun pinned(host: String): String? = p.getString("pin.$host", null)
    fun hostName(host: String): String? = p.getString("name.$host", null)
    fun pin(host: String, fpHex: String, name: String?) =
        p.edit().putString("pin.$host", fpHex).putString("name.$host", name ?: host).apply()
    fun forget(host: String) = p.edit().remove("pin.$host").remove("name.$host").remove("mac.$host").apply()
    /** Every host address this device is paired with ("192.168.1.5", "100.101.102.103", "host:port"). */
    fun pairedHosts(): List<String> = p.all.keys.filter { it.startsWith("pin.") }.map { it.removePrefix("pin.") }.sorted()

    /** Smooth motion, opt-in per game (library id). */
    fun smooth(gameId: String?): Boolean = gameId != null && p.getBoolean("smooth.$gameId", false)
    fun setSmooth(gameId: String?, on: Boolean) { if (gameId != null) p.edit().putBoolean("smooth.$gameId", on).apply() }

    var width: Int get() = p.getInt("width", 1920); set(v) = p.edit().putInt("width", v).apply()
    var height: Int get() = p.getInt("height", 1080); set(v) = p.edit().putInt("height", v).apply()
    var fps: Int get() = p.getInt("fps", 60); set(v) = p.edit().putInt("fps", v).apply()
    var bitrateKbps: Int get() = p.getInt("bitrate", 20_000); set(v) = p.edit().putInt("bitrate", v).apply()
    /** Automatic bitrate: [bitrateKbps] is the maximum; the PC lowers it while frames are lost (LAUNCH adaptive_bitrate). */
    var autoBitrate: Boolean get() = p.getBoolean("autoBitrate", true); set(v) = p.edit().putBoolean("autoBitrate", v).apply()
    /** Controller vibration (RUMBLE from the PC), where the controller has motors Android can drive. */
    /** Desktop stream: monitor bar at the top shown (true) or folded to a small tab. */
    var monitorBar: Boolean get() = p.getBoolean("monitorBar", true); set(v) = p.edit().putBoolean("monitorBar", v).apply()
    var rumble: Boolean get() = p.getBoolean("rumble", true); set(v) = p.edit().putBoolean("rumble", v).apply()
    /** The PC's MAC address (HELLO_OK), for Wake-on-LAN. */
    fun mac(host: String): String? = p.getString("mac.$host", null)
    fun setMac(host: String, mac: String) { p.edit().putString("mac.$host", mac).apply() }
    /** "auto" (HEVC when a hardware decoder exists, else H.264) or "h264". */
    var codec: String get() = p.getString("codec", "auto") ?: "auto"; set(v) = p.edit().putString("codec", v).apply()
    /** "auto" (default, [OutputChooser]), "direct" (decoder -> TV video plane), "graphics" (decoder -> SurfaceTexture
     *  -> OpenGL, GlVideoRenderer) or "yuv" (decoder -> ByteBuffer NV12 -> texture upload -> OpenGL, YuvVideoRenderer). */
    var videoOutput: String get() = p.getString("videoOutput", "auto") ?: "auto"; set(v) = p.edit().putString("videoOutput", v).apply()
    /** Graphics 60 fps: show the newest frame at once ("low delay", may skip a frame) instead of keeping one waiting. */
    var yuvLowDelay: Boolean get() = p.getBoolean("yuvLowDelay", false); set(v) = p.edit().putBoolean("yuvLowDelay", v).apply()
    /** Where the sound plays: "both" (default, as before), "tv" (this device only; muted on the PC) or "pc". */
    var audioOutput: String get() = p.getString("audioOutput", "both") ?: "both"; set(v) = p.edit().putString("audioOutput", v).apply()
    /** Result of running "yuv" on this device: "" (never), "ok", or "fail: reason" (then "auto" uses Direct). */
    var yuvVerdict: String get() = p.getString("yuvVerdict", "") ?: ""; set(v) = p.edit().putString("yuvVerdict", v).apply()
    /** Output chosen by the Settings test (OutputProbe), used by "auto"; null = not tested. */
    var measuredOutput: String? get() = p.getString("measuredOutput", null); set(v) = p.edit().putString("measuredOutput", v).apply()

    /** The output a stream uses now ([override] = launch extra). */
    fun resolveOutput(ctx: Context, override: String?): String = OutputChooser.choose(
        override, videoOutput, ctx.packageManager.hasSystemFeature(android.content.pm.PackageManager.FEATURE_LEANBACK),
        OutputChooser.isMediaTek(VideoDecoder.hardwareDecoderName()), yuvVerdict, measuredOutput)

    companion object {
        val RESOLUTIONS = listOf(1280 to 720, 1920 to 1080, 2560 to 1440, 3840 to 2160)
        val FPS = listOf(30, 60, 120)
        val BITRATES = listOf(5_000, 10_000, 15_000, 20_000, 30_000, 40_000, 50_000, 80_000)
        val CODECS = listOf("auto", "h264")
        val VIDEO_OUTPUTS = listOf("auto", "direct", "graphics", "yuv")
        val AUDIO_OUTPUTS = listOf("both", "tv", "pc")
    }
}

/**
 * Process-wide state of the secure (v1) connection, shared by the library, pairing and stream screens:
 * one control connection at a time, plus the media keys of the current session.
 */
object HostSession {
    private const val TAG = "VEYLITH"
    private val main = Handler(Looper.getMainLooper())

    @Volatile var client: ControlClient? = null; private set
    @Volatile var hostName: String = ""
    /** Host as entered/pinned ("ip" or "ip:port"). */
    @Volatile var hostKey: String = ""
    /** Last SESSION we know of (from LAUNCH or a push). */
    @Volatile var session: SessionInfo? = null
    @Volatile var gameId: String? = null
    @Volatile var gameTitle: String = ""
    @Volatile private var channel: MediaChannel? = null

    private val uiListeners = java.util.concurrent.CopyOnWriteArrayList<(SessionInfo) -> Unit>()

    /** The host listed "client_stats" in HELLO_OK (accepts CLIENT_STATS). */
    @Volatile var clientStatsSupported = false
    private val statsSender = java.util.concurrent.Executors.newSingleThreadExecutor { r -> Thread(r, "veylith-client-stats").apply { isDaemon = true } }

    /** Sends CLIENT_STATS (PROTOCOL.md) for the running session if the host accepts it. Any thread; never blocks. */
    fun sendClientStats(body: Map<String, Any?>) {
        val c = client ?: return
        if (!clientStatsSupported) return
        statsSender.execute { try { c.send(Msg("CLIENT_STATS", body = body)) } catch (_: Exception) {} }
    }

    /** Sends the current bitrate and sound route to a running session (no-op without one). Any thread. */
    fun adjustRunning(kbps: Int, audio: String) {
        val c = client ?: return
        val st = session?.state ?: return
        if (st != SessionInfo.STREAMING && st != SessionInfo.LAUNCHING && st != SessionInfo.RECONNECTING) return
        Thread({
            try {
                c.request(ControlProtocol.adjust(kbps, audio), 5_000)
                Log.i(TAG, "ADJUST sent: $kbps kbit/s, audio $audio")
            } catch (e: Exception) {
                Log.w(TAG, "ADJUST failed: $e")
            }
        }, "veylith-adjust").start()
    }

    /** Desktop sessions: ask the host to stream monitor [index]; the host pushes the new SESSION. */
    fun selectMonitor(index: Int) {
        val c = client ?: return
        Thread({
            try {
                c.request(ControlProtocol.adjustMonitor(index), 5_000)
                Log.i(TAG, "ADJUST sent: monitor $index")
            } catch (e: Exception) {
                Log.w(TAG, "monitor switch failed: $e")
            }
        }, "veylith-monitor").start()
    }

    /** Listener called on the main thread for SESSION pushes. */
    fun addListener(l: (SessionInfo) -> Unit) { uiListeners.add(l) }
    fun removeListener(l: (SessionInfo) -> Unit) { uiListeners.remove(l) }

    sealed class ConnectResult {
        class Ready(val hostName: String) : ConnectResult()
        /** Host not pinned: the connection stays open for pairing. */
        object NeedsPairing : ConnectResult()
        class FingerprintChanged(val expected: String, val actual: String) : ConnectResult()
    }

    /** Blocking. Opens TLS, enforces the pin, sends HELLO. */
    fun connect(ctx: Context, host: String): ConnectResult {
        disconnect()
        val prefs = Prefs(ctx)
        val colon = host.lastIndexOf(':')
        val port = if (colon > 0) host.substring(colon + 1).toIntOrNull() else null
        val c = ControlClient.connect(if (port != null) host.substring(0, colon) else host, port ?: ControlProtocol.PORT)
        hostKey = host
        val fp = Hex.of(c.hostFingerprint)
        val pinned = prefs.pinned(host)
        if (pinned != null && !pinned.equals(fp, ignoreCase = true)) {
            c.close()
            Log.e(TAG, "HOST FINGERPRINT CHANGED for $host: pinned ${pinned.take(16)}, got ${fp.take(16)}")
            return ConnectResult.FingerprintChanged(pinned, fp)
        }
        attach(c)
        if (pinned == null) return ConnectResult.NeedsPairing
        return ConnectResult.Ready(hello(ctx, c))
    }

    private fun attach(c: ControlClient) {
        client = c
        c.sessionListeners.add { s -> onPush(s) }
    }

    fun hello(ctx: Context, c: ControlClient): String {
        val prefs = Prefs(ctx)
        val (mw, mh, mf) = displayMax(ctx)
        val codecs = if (prefs.codec == "auto" && VideoDecoder.hasHardwareDecoder(MediaFormat.MIMETYPE_VIDEO_HEVC))
            listOf("h264", "hevc") else listOf("h264")
        val r = c.request(ControlProtocol.hello("Android TV (${Build.MANUFACTURER} ${Build.MODEL})", codecs, mw, mh, mf))
        if (r.type != "HELLO_OK") throw IOException("expected HELLO_OK, got ${r.type}")
        hostName = r.str("host_name") ?: c.host
        val mac = r.str("mac")
        mac?.let { if (hostKey.isNotEmpty()) Prefs(ctx).setMac(hostKey, it) }
        r.str("tailscale")?.let { learnTailscale(Prefs(ctx), c, it, mac) }
        clientStatsSupported = r.list("features")?.contains("client_stats") == true
        c.keepAlive = true
        Log.i(TAG, "HELLO_OK host=$hostName protocol=${r.int("protocol")} codecs=$codecs max=${mw}x$mh@$mf")
        return hostName
    }

    /**
     * The host reported its Tailscale address: pair that address too, with the key this connection
     * was just verified against, so the same PC shows up and connects over Tailscale away from home.
     * The pin still has to match on every connection there; an address already pinned to another
     * key is left alone.
     */
    private fun learnTailscale(prefs: Prefs, c: ControlClient, ip: String, mac: String?) {
        if (hostKey.isEmpty() || !ip.matches(Regex("""\d{1,3}(\.\d{1,3}){3}"""))) return
        val colon = hostKey.lastIndexOf(':')
        val alias = if (colon > 0) ip + hostKey.substring(colon) else ip
        if (alias == hostKey) return
        val fp = Hex.of(c.hostFingerprint)
        val existing = prefs.pinned(alias)
        if (existing != null && !existing.equals(fp, ignoreCase = true)) return
        if (existing == null) Log.i(TAG, "learned Tailscale address $alias for $hostName")
        prefs.pin(alias, fp, hostName)
        mac?.let { prefs.setMac(alias, it) }
    }

    /** Pairs on the open connection; on success pins the host and sends HELLO. Blocking. */
    fun pair(ctx: Context, pin: Int, onRound: (Int) -> Unit): String {
        val c = client ?: throw IOException("not connected")
        val name = c.pair(pin, onRound) ?: c.host
        Prefs(ctx).pin(hostKey, Hex.of(c.hostFingerprint), name)
        Log.i(TAG, "paired with $name, pinned ${Hex.of(c.hostFingerprint).take(16)}")
        return hello(ctx, c)
    }

    private fun onPush(s: SessionInfo) {
        val cur = session
        session = if (cur != null && !s.complete && s.state != SessionInfo.IDLE) {
            // Pushes carry the full info today; keep the key if one ever does not.
            SessionInfo(s.state, cur.sessionId, cur.mediaPort, cur.key, cur.codec, cur.width, cur.height, cur.fps, s.error, s.monitors ?: cur.monitors, s.monitor ?: cur.monitor)
        } else s
        if (s.state == SessionInfo.IDLE) { channel = null }
        main.post { uiListeners.forEach { it(s) } }
    }

    /** Called with the reply to LAUNCH. */
    fun onLaunched(s: SessionInfo, id: String, title: String) {
        session = s; gameId = id; gameTitle = title
    }

    /** Media keys for the current session; the C2H sequence continues across stream screens. */
    @Synchronized
    fun mediaChannel(): MediaChannel? {
        val s = session ?: return null
        if (!s.complete) return null
        val ch = channel
        if (ch != null && ch.sessionId == s.sessionId && ch.key.contentEquals(s.key)) return ch
        // A session we did not start in this process (resumed after a restart) may have seen our sequence numbers.
        val resumed = s.state != SessionInfo.PREPARING
        return MediaChannel.forSession(s.sessionId!!, s.key!!, resumed).also {
            channel = it
            Log.i(TAG, "media channel session=${s.sessionId} first seq=${it.sealer.next}")
        }
    }

    fun disconnect() {
        client?.close()
        client = null
    }

    private fun displayMax(ctx: Context): Triple<Int, Int, Int> {
        val dm = ctx.getSystemService(android.hardware.display.DisplayManager::class.java)
        val modes = dm?.getDisplay(android.view.Display.DEFAULT_DISPLAY)?.supportedModes ?: return Triple(1920, 1080, 60)
        val w = modes.maxOf { maxOf(it.physicalWidth, it.physicalHeight) }
        val h = modes.maxOf { minOf(it.physicalWidth, it.physicalHeight) }
        val f = modes.maxOf { it.refreshRate }.toInt().coerceAtLeast(30)
        return Triple(w, h, f)
    }
}
