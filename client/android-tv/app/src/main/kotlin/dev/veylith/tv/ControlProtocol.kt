package dev.veylith.tv

import java.io.DataInputStream
import java.io.EOFException
import java.io.IOException
import java.io.OutputStream
import java.util.Base64

/**
 * Control-channel messages and framing (PROTOCOL.md "Production session protocol v1" §1/§3/§5; wire-compatible
 * with crates/session-security/src/framing.rs): a frame is `u32 length (big-endian)` + one UTF-8 JSON object
 * `{"type": "...", "id"?: u64, ...fields}`, length ≤ 1 MiB (checked before allocating). Requests carry `id` and
 * replies echo it; host pushes (`SESSION` state changes) and pairing round messages have no id. Binary fields are
 * standard padded base64. Unknown fields are ignored.
 */
class Msg(val type: String, val id: Long? = null, val body: Map<String, Any?> = emptyMap()) {
    fun str(k: String): String? = body[k] as? String
    fun long(k: String): Long? = (body[k] as? Number)?.let { if (it is Double) null else it.toLong() }
    fun int(k: String): Int? = long(k)?.let { if (it in Int.MIN_VALUE..Int.MAX_VALUE) it.toInt() else null }
    fun bool(k: String): Boolean? = body[k] as? Boolean
    @Suppress("UNCHECKED_CAST") fun list(k: String): List<Any?>? = body[k] as? List<Any?>
    fun bytes(k: String): ByteArray? = str(k)?.let { try { Base64.getDecoder().decode(it) } catch (_: IllegalArgumentException) { null } }

    fun withId(newId: Long?) = Msg(type, newId, body)

    /** JSON object with `type` (and `id` when present). */
    fun toJson(): String {
        val m = LinkedHashMap<String, Any?>(body)
        m["type"] = type
        if (id != null) m["id"] = id else m.remove("id")
        return Json.stringify(m)
    }

    override fun toString(): String = "Msg($type id=$id ${body.keys})"

    companion object {
        fun b64(b: ByteArray): String = Base64.getEncoder().encodeToString(b)
    }
}

class FramingException(msg: String) : IOException(msg)

object ControlProtocol {
    const val MAX_FRAME_LEN = 1 shl 20
    const val PORT = 48100

    fun encode(m: Msg): ByteArray {
        val json = m.toJson().toByteArray(Charsets.UTF_8)
        if (json.size > MAX_FRAME_LEN) throw FramingException("message is ${json.size} bytes, limit $MAX_FRAME_LEN")
        val out = ByteArray(4 + json.size)
        out[0] = (json.size ushr 24).toByte(); out[1] = (json.size ushr 16).toByte()
        out[2] = (json.size ushr 8).toByte(); out[3] = json.size.toByte()
        System.arraycopy(json, 0, out, 4, json.size)
        return out
    }

    /** One write call per frame so concurrent writers (serialised by the caller) never interleave. */
    fun write(out: OutputStream, m: Msg) { out.write(encode(m)); out.flush() }

    /** Reads one frame; null on a clean EOF at a frame boundary. */
    fun readPayload(input: DataInputStream): ByteArray? {
        val b0 = input.read()
        if (b0 < 0) return null
        val len = (b0.toLong() shl 24) or (input.readUnsignedByte().toLong() shl 16) or
            (input.readUnsignedByte().toLong() shl 8) or input.readUnsignedByte().toLong()
        if (len > MAX_FRAME_LEN) throw FramingException("frame length $len exceeds limit $MAX_FRAME_LEN")
        val buf = ByteArray(len.toInt())
        try { input.readFully(buf) } catch (e: EOFException) { throw FramingException("truncated frame") }
        return buf
    }

    fun decode(payload: ByteArray): Msg {
        if (payload.size > MAX_FRAME_LEN) throw FramingException("frame too large")
        val v = try { Json.parse(String(payload, Charsets.UTF_8)) } catch (e: Json.ParseException) {
            throw FramingException("invalid JSON: ${e.message}")
        }
        @Suppress("UNCHECKED_CAST")
        val obj = (v as? Map<String, Any?>)?.let { LinkedHashMap(it) } ?: throw FramingException("frame is not a JSON object")
        val idV = obj.remove("id")
        val id = when (idV) {
            null -> null
            is Long -> if (idV >= 0) idV else throw FramingException("\"id\" is not an unsigned integer")
            else -> throw FramingException("\"id\" is not an unsigned integer")
        }
        val type = obj.remove("type") as? String ?: throw FramingException("missing or non-string \"type\"")
        return Msg(type, id, obj)
    }

    fun read(input: DataInputStream): Msg? = readPayload(input)?.let { decode(it) }

    // ---- request builders (field names = framing.rs)

    fun hello(clientName: String, codecs: List<String>, maxW: Int, maxH: Int, maxFps: Int) = Msg("HELLO", body = mapOf(
        "client_name" to clientName, "codecs" to codecs, "max_width" to maxW, "max_height" to maxH,
        "max_fps" to maxFps, "audio" to audioCodecs, "features" to listOf("fec")))

    /** "opus" only if this device can decode it (it is in Android since 5.0; checked anyway). */
    private val audioCodecs: List<String> by lazy {
        val opus = try {
            android.media.MediaCodecList(android.media.MediaCodecList.REGULAR_CODECS).codecInfos
                .any { !it.isEncoder && it.supportedTypes.any { t -> t.equals("audio/opus", true) } }
        } catch (_: Throwable) { false }
        if (opus) listOf("pcm", "opus") else listOf("pcm")
    }

    fun library() = Msg("LIBRARY")
    fun artwork(gameId: String, kind: String) = Msg("ARTWORK", body = mapOf("game_id" to gameId, "kind" to kind))
    /** [audio]: where the sound plays, "tv" (here only; muted on the PC), "pc" (not streamed) or "both". */
    fun launch(gameId: String, w: Int, h: Int, fps: Int, kbps: Int, audio: String = "both", adaptive: Boolean = false) = Msg("LAUNCH", body = mapOf(
        "game_id" to gameId, "width" to w, "height" to h, "fps" to fps, "bitrate_kbps" to kbps, "audio" to audio,
        "adaptive_bitrate" to adaptive))
    fun stop() = Msg("STOP")
    /** [action]: "shutdown", "restart" or "sleep" (host must allow it in its dashboard). */
    fun power(action: String) = Msg("POWER", body = mapOf("action" to action))
    /** Changes the running session's bitrate and sound route without restarting the game (PROTOCOL.md ADJUST). */
    fun adjust(kbps: Int, audio: String) = Msg("ADJUST", body = mapOf("bitrate_kbps" to kbps, "audio" to audio))
    /** Desktop sessions: show monitor [index] (0-based, left to right; SESSION `monitors`). */
    fun adjustMonitor(index: Int) = Msg("ADJUST", body = mapOf("monitor" to index))
    fun speedTest() = Msg("SPEEDTEST")
    fun ping(t: Long) = Msg("PING", body = mapOf("t" to t))
    fun pairRequest(name: String) = Msg("PAIR_REQUEST", body = mapOf("name" to name))
}

/** Parsed `SESSION` (reply to LAUNCH/STOP, or host push). */
class SessionInfo(
    val state: String,
    val sessionId: Long?,
    val mediaPort: Int?,
    val key: ByteArray?,
    val codec: String?,
    val width: Int?,
    val height: Int?,
    val fps: Int?,
    val error: String?,
    /** Desktop sessions: number of the PC's monitors (left to right) and the streamed one (0-based). */
    val monitors: Int? = null,
    val monitor: Int? = null,
) {
    /** Has everything needed to open the media channel. */
    val complete get() = sessionId != null && mediaPort != null && key?.size == 16

    companion object {
        const val IDLE = "Idle"
        const val PREPARING = "PreparingDisplay"
        const val LAUNCHING = "LaunchingGame"
        const val STREAMING = "Streaming"
        const val RECONNECTING = "Reconnecting"
        const val STOPPING = "Stopping"
        const val ERROR = "Error"

        fun parse(m: Msg): SessionInfo? {
            if (m.type != "SESSION") return null
            val state = m.str("state") ?: return null
            val sid = m.long("session_id")?.takeIf { it in 0..0xFFFFFFFFL }
            val port = m.int("media_port")?.takeIf { it in 1..65535 }
            return SessionInfo(state, sid, port, m.bytes("key_b64"), m.str("codec"), m.int("width"), m.int("height"),
                m.int("fps"), m.str("error"), m.int("monitors"), m.int("monitor"))
        }

        /** Human-readable status line for a state. */
        fun describe(state: String): String = when (state) {
            PREPARING -> "Preparing display..."
            LAUNCHING -> "Launching game..."
            STREAMING -> "Streaming"
            RECONNECTING -> "Reconnecting..."
            STOPPING -> "Stopping..."
            IDLE -> "Idle"
            ERROR -> "Error"
            else -> state
        }
    }
}

/** One `LIBRARY` entry. */
class GameInfo(val id: String, val title: String, val source: String, val hasCover: Boolean, val hasHero: Boolean,
               val hasLogo: Boolean, val lastPlayed: Long?, val artRev: String = "") {
    companion object {
        fun parseLibrary(m: Msg): List<GameInfo> {
            if (m.type != "LIBRARY") throw FramingException("expected LIBRARY, got ${m.type}")
            val games = m.list("games") ?: throw FramingException("LIBRARY without games")
            return games.mapNotNull { g ->
                @Suppress("UNCHECKED_CAST") val o = g as? Map<String, Any?> ?: return@mapNotNull null
                val id = o["id"] as? String ?: return@mapNotNull null
                GameInfo(id, o["title"] as? String ?: id, o["source"] as? String ?: "",
                    o["has_cover"] == true, o["has_hero"] == true, o["has_logo"] == true,
                    (o["last_played"] as? Long), o["art_rev"] as? String ?: "")
            }
        }
    }
}
