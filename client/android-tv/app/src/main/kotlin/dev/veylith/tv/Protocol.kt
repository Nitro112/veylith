package dev.veylith.tv

/** Dev stream v0 wire format (PROTOCOL.md). Big-endian, pure Kotlin, no Android deps. */
object Protocol {
    /** Fixed client UDP port; the host may probe it (`veylith-host stream --client`). */
    const val CLIENT_PORT = 48101
    const val DEFAULT_PORT = 48100
    const val MAGIC = 0x4753
    const val VERSION = 0
    const val HEADER_LEN = 4

    const val TYPE_HELLO = 0x01
    const val TYPE_IDR_REQUEST = 0x02
    const val TYPE_PING = 0x03
    const val TYPE_INPUT_GAMEPAD = 0x04
    const val TYPE_INPUT_MOUSE = 0x05
    const val TYPE_INPUT_KEY = 0x06
    const val MAX_KEY_EVENTS = 8
    const val MAX_HELD_KEYS = 16
    const val TYPE_VIDEO = 0x10
    /** VIDEO_FEC parity (PROTOCOL.md): VIDEO header with u16 parity_count at 14, then u32 total length. */
    const val TYPE_VIDEO_FEC = 0x16
    const val VIDEO_FEC_HEADER_LEN = 28
    const val TYPE_STREAM_INFO = 0x11
    const val TYPE_PONG = 0x12
    const val TYPE_SPEEDTEST = 0x20
    const val TYPE_SPEEDTEST_END = 0x21

    const val VIDEO_HEADER_LEN = 24
    const val MAX_FRAGMENT_PAYLOAD = 1376 // host MAX_DATAGRAM 1400 − 24-byte VIDEO header
    const val FLAG_KEYFRAME = 0x01
    const val FLAG_SPS_PPS = 0x02
    const val CODEC_H264 = 1
    const val CODEC_HEVC = 2

    const val STREAM_INFO_LEN = HEADER_LEN + 2 + 2 + 1 + 1 + 4
    const val INPUT_GAMEPAD_LEN = 22
    const val MAX_PADS = 4
    const val PONG_LEN = HEADER_LEN + 8 + 8

    fun u8(b: ByteArray, o: Int): Int = b[o].toInt() and 0xFF
    fun u16(b: ByteArray, o: Int): Int = (u8(b, o) shl 8) or u8(b, o + 1)
    fun u32(b: ByteArray, o: Int): Long =
        (u16(b, o).toLong() shl 16) or u16(b, o + 2).toLong()
    fun u64(b: ByteArray, o: Int): Long = (u32(b, o) shl 32) or u32(b, o + 4)

    private fun put16(b: ByteArray, o: Int, v: Int) {
        b[o] = (v ushr 8).toByte(); b[o + 1] = v.toByte()
    }
    private fun put32(b: ByteArray, o: Int, v: Long) {
        put16(b, o, (v ushr 16).toInt() and 0xFFFF); put16(b, o + 2, v.toInt() and 0xFFFF)
    }
    private fun put64(b: ByteArray, o: Int, v: Long) {
        put32(b, o, (v ushr 32) and 0xFFFFFFFFL); put32(b, o + 4, v and 0xFFFFFFFFL)
    }

    internal fun header(type: Int, bodyLen: Int): ByteArray {
        val b = ByteArray(HEADER_LEN + bodyLen)
        put16(b, 0, MAGIC); b[2] = VERSION.toByte(); b[3] = type.toByte()
        return b
    }

    fun buildHello(maxWidth: Int, maxHeight: Int, maxFps: Int, codecs: Int): ByteArray {
        val b = header(TYPE_HELLO, 6)
        put16(b, 4, maxWidth); put16(b, 6, maxHeight)
        b[8] = maxFps.toByte(); b[9] = codecs.toByte()
        return b
    }

    fun buildIdrRequest(lastGoodFrameId: Long): ByteArray {
        val b = header(TYPE_IDR_REQUEST, 4)
        put32(b, 4, lastGoodFrameId and 0xFFFFFFFFL)
        return b
    }

    fun buildPing(clientTimeUs: Long): ByteArray {
        val b = header(TYPE_PING, 8)
        put64(b, 4, clientTimeUs)
        return b
    }

    /**
     * INPUT_GAMEPAD (22 bytes): pad u8@4, flags u8@5 (bit0 connected), seq u32@6, buttons u16@10,
     * LT u8@12, RT u8@13, LX/LY/RX/RY i16@14/16/18/20 (up = positive). Values are masked/clamped to range.
     */
    fun buildInputGamepad(
        pad: Int, connected: Boolean, seq: Long, buttons: Int, lt: Int, rt: Int,
        lx: Int, ly: Int, rx: Int, ry: Int,
    ): ByteArray {
        val b = header(TYPE_INPUT_GAMEPAD, INPUT_GAMEPAD_LEN - HEADER_LEN)
        b[4] = pad.coerceIn(0, 3).toByte()
        b[5] = if (connected) 1 else 0
        put32(b, 6, seq and 0xFFFFFFFFL)
        put16(b, 10, buttons and 0xFFFF)
        b[12] = lt.coerceIn(0, 255).toByte(); b[13] = rt.coerceIn(0, 255).toByte()
        put16(b, 14, lx.coerceIn(-32768, 32767) and 0xFFFF)
        put16(b, 16, ly.coerceIn(-32768, 32767) and 0xFFFF)
        put16(b, 18, rx.coerceIn(-32768, 32767) and 0xFFFF)
        put16(b, 20, ry.coerceIn(-32768, 32767) and 0xFFFF)
        return b
    }

    /** INPUT_MOUSE (17 bytes): seq u32@4, dx i16@8, dy i16@10, buttons u8@12, wheel i16@13, hwheel i16@15. */
    fun buildInputMouse(seq: Long, dx: Int, dy: Int, buttons: Int, wheel: Int, hwheel: Int): ByteArray {
        val b = header(TYPE_INPUT_MOUSE, 13)
        put32(b, 4, seq and 0xFFFFFFFFL)
        put16(b, 8, dx.coerceIn(-32768, 32767) and 0xFFFF)
        put16(b, 10, dy.coerceIn(-32768, 32767) and 0xFFFF)
        b[12] = (buttons and 0x1F).toByte()
        put16(b, 13, wheel.coerceIn(-32768, 32767) and 0xFFFF)
        put16(b, 15, hwheel.coerceIn(-32768, 32767) and 0xFFFF)
        return b
    }

    /** INPUT_KEY: last_seq u32, n u8, n × (code u16, flags u8 bit0 down), m u8, m × code u16 (newest ≤ 8 / ≤ 16 kept). */
    fun buildInputKey(lastSeq: Long, events: List<Pair<Int, Boolean>>, held: List<Int>): ByteArray {
        val ev = events.takeLast(MAX_KEY_EVENTS)
        val hd = held.take(MAX_HELD_KEYS)
        val b = header(TYPE_INPUT_KEY, 4 + 1 + ev.size * 3 + 1 + hd.size * 2)
        put32(b, 4, lastSeq and 0xFFFFFFFFL)
        var o = 8
        b[o++] = ev.size.toByte()
        for ((code, down) in ev) { put16(b, o, code and 0xFFFF); b[o + 2] = if (down) 1 else 0; o += 3 }
        b[o++] = hd.size.toByte()
        for (code in hd) { put16(b, o, code and 0xFFFF); o += 2 }
        return b
    }

    /** Returns the message type, or -1 when magic/version/length are wrong. */
    fun parseHeader(b: ByteArray, len: Int): Int {
        if (len < HEADER_LEN) return -1
        if (u16(b, 0) != MAGIC || u8(b, 2) != VERSION) return -1
        return u8(b, 3)
    }

    class StreamInfo(
        val width: Int, val height: Int, val fps: Int, val codec: Int, val bitrateKbps: Long,
    )

    fun parseStreamInfo(b: ByteArray, len: Int): StreamInfo? {
        if (parseHeader(b, len) != TYPE_STREAM_INFO || len < STREAM_INFO_LEN) return null
        return StreamInfo(u16(b, 4), u16(b, 6), u8(b, 8), u8(b, 9), u32(b, 10))
    }

    const val TYPE_AUDIO = 0x13
    const val AUDIO_HEADER_LEN = 24
    const val AUDIO_CODEC_PCM_S16LE = 0
    /** One Opus packet per datagram (PROTOCOL.md AUDIO codec 1); decoded by [OpusDecoder]. */
    const val AUDIO_CODEC_OPUS = 1

    /** Parsed AUDIO datagram. [pcm] is a copy of the payload (frames * channels * 2 bytes, s16le interleaved). */
    class AudioPacket(
        val sequence: Long, val hostTimeUs: Long, val channels: Int, val sampleRate: Int,
        val frames: Int, val pcm: ByteArray, val codec: Int = AUDIO_CODEC_PCM_S16LE,
    )

    /** Returns null for anything malformed (wrong type, unknown codec, channels not 1/2, zero frames, length mismatch). */
    fun parseAudio(b: ByteArray, len: Int): AudioPacket? {
        if (len < AUDIO_HEADER_LEN || len > b.size || parseHeader(b, len) != TYPE_AUDIO) return null
        val codec = u8(b, 16)
        if (codec != AUDIO_CODEC_PCM_S16LE && codec != AUDIO_CODEC_OPUS) return null
        val channels = u8(b, 17)
        if (channels != 1 && channels != 2) return null
        val rate = u16(b, 18) * 100
        if (rate <= 0) return null
        val frames = u16(b, 20)
        if (frames == 0) return null
        if (codec == AUDIO_CODEC_PCM_S16LE && len - AUDIO_HEADER_LEN != frames * channels * 2) return null
        if (codec == AUDIO_CODEC_OPUS && len <= AUDIO_HEADER_LEN) return null
        return AudioPacket(u32(b, 4), u64(b, 8), channels, rate, frames,
            b.copyOfRange(AUDIO_HEADER_LEN, len), codec)
    }

    /** Returns (client_time_us, host_time_us) or null. */
    const val TYPE_RUMBLE = 0x14

    /** RUMBLE (host → client): pad, large motor, small motor (0-255), or null. */
    fun parseRumble(b: ByteArray, len: Int): IntArray? {
        if (parseHeader(b, len) != TYPE_RUMBLE || len < HEADER_LEN + 7) return null
        return intArrayOf(b[4].toInt() and 0xFF, b[5].toInt() and 0xFF, b[6].toInt() and 0xFF)
    }

    const val TYPE_HOST_STATS = 0x15

    /** HOST_STATS (host → client, once a second): what the PC sees (PROTOCOL.md). */
    class HostStats(val gameFps: Double, val streamFps: Double, val bitrateKbps: Long, val maxKbps: Long,
                    val sentKbps: Long, val encodeAvgMs: Double, val encodeMaxMs: Double, val adaptive: Boolean)

    fun parseHostStats(b: ByteArray, len: Int): HostStats? {
        if (parseHeader(b, len) != TYPE_HOST_STATS || len < HEADER_LEN + 21) return null
        return HostStats(u16(b, 4) / 10.0, u16(b, 6) / 10.0, u32(b, 8), u32(b, 12), u32(b, 16),
            u16(b, 20) / 10.0, u16(b, 22) / 10.0, (b[24].toInt() and 1) != 0)
    }

    const val TYPE_INPUT_TEXT = 0x07

    /** INPUT_TEXT: seq u32, len u8, UTF-8 (≤ 200 bytes, cut at a character boundary). */
    fun buildInputText(seq: Long, text: String): ByteArray {
        var bytes = text.toByteArray(Charsets.UTF_8)
        if (bytes.size > 200) {
            var n = 200
            while (n > 0 && (bytes[n].toInt() and 0xC0) == 0x80) n--
            bytes = bytes.copyOf(n)
        }
        val b = header(TYPE_INPUT_TEXT, 5 + bytes.size)
        put32(b, 4, seq and 0xFFFFFFFFL)
        b[8] = bytes.size.toByte()
        System.arraycopy(bytes, 0, b, 9, bytes.size)
        return b
    }

    fun parsePong(b: ByteArray, len: Int): LongArray? {
        if (parseHeader(b, len) != TYPE_PONG || len < PONG_LEN) return null
        return longArrayOf(u64(b, 4), u64(b, 12))
    }
}
