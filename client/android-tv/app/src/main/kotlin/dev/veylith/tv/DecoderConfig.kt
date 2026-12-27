package dev.veylith.tv

/**
 * Developer-selectable decoder configuration (intent extras on MainActivity/StreamActivity, no rebuild needed):
 *   --es decoder <codec name>     force a specific MediaCodec (default: auto, best hw first, automatic fallback)
 *   --ei formatTier N             force one configure() format tier 0..4 (default: -1 = try 0..4 until one works)
 *   --ez noSurface true           decode to ByteBuffer output (no rendering) to measure pure decode time
 *   --es pts seq|real|const       presentationTimeUs fed to the codec: counter / real wall-clock µs / always 0
 *   --ez frameRate true           set KEY_FRAME_RATE (60) in the input format (default: omitted)
 *   --es release render|ts        releaseOutputBuffer(idx,true) or (default) releaseOutputBuffer(idx, System.nanoTime()):
 *                                 a timestamped frame lets SurfaceFlinger drop a stale one when a newer is due
 *   --es trail none|sc|aud       append a start code / access-unit delimiter after each frame so the decoder can detect the end of the AU
 *                                 without waiting for the next frame (tests the "decoder holds one frame" hypothesis)
 *   --ei codecs N                 HELLO codec bitmask override (default: H.264 + HEVC if a hw HEVC decoder exists)
 *   --ei audioTarget MS / audioCap MS / audioTrackFrames N   audio experiments (see AudioPlayer)
 *   --ez vdecLowLatency true      add MediaTek's "vdec-lowlatency"=1 to every format tier (experiment, off by default;
 *                                 key from moonlight-android MediaCodecHelper.setDecoderLowLatencyOptions: MTK's ACodec
 *                                 passes it to the decoder as OMX.MTK.index.param.video.LowLatencyDecode; moonlight
 *                                 notes it stops output on a Xiaomi MITV4 decoder)
 *   --es output direct|graphics|yuv   video output for this launch only, overriding Settings (default: Settings);
 *                                 yuv = experimental ByteBuffer decode + YUV texture upload (YuvVideoRenderer)
 *   --ei yuvBehind 0|1            Graphics 60 fps queue for this launch: 0 = newest frame first (low delay),
 *                                 1 = keep one frame waiting (default; Settings "Graphics 60 fps delay")
 */
data class DecoderConfig(
    val decoder: String? = null,
    val formatTier: Int = -1,
    val noSurface: Boolean = false,
    val ptsMode: String = "seq",
    val frameRate: Boolean = false,
    val release: String = "ts",
    val trail: String = "aud",
    val codecs: Int = -1,
    val audioTargetMs: Int = -1,
    val audioCapMs: Int = -1,
    val audioTrackFrames: Int = -1,
    val vdecLowLatency: Boolean = false,
    val output: String? = null,
    /** Graphics 60 fps queue depth for this launch (0 or 1), -1 = Settings. */
    val yuvBehind: Int = -1,
) {
    fun describe() = "decoder=${decoder ?: "auto"} tier=${if (formatTier < 0) "auto" else formatTier.toString()} " +
        "noSurface=$noSurface trail=$trail pts=$ptsMode frameRate=$frameRate release=$release" +
        (if (vdecLowLatency) " vdecLowLatency" else "") + (output?.let { " output=$it" } ?: "") + (if (yuvBehind >= 0) " yuvBehind=$yuvBehind" else "")

    companion object {
        val EXTRAS = listOf("decoder", "formatTier", "noSurface", "pts", "frameRate", "release", "trail", "codecs",
            "audioTarget", "audioCap", "audioTrackFrames", "vdecLowLatency", "output", "yuvBehind")

        /** [get] reads an extra as a string (null if absent); lets this stay free of Android types. */
        fun parse(get: (String) -> String?): DecoderConfig {
            fun int(k: String, d: Int) = get(k)?.toIntOrNull() ?: d
            fun bool(k: String) = get(k)?.lowercase() in setOf("true", "1", "yes")
            val pts = get("pts")?.lowercase()?.takeIf { it in setOf("seq", "real", "const") } ?: "seq"
            val rel = get("release")?.lowercase()?.takeIf { it in setOf("render", "ts") } ?: "ts"
            val trail = get("trail")?.lowercase()?.takeIf { it in setOf("none", "sc", "aud") } ?: "aud"
            return DecoderConfig(trail = trail,
                decoder = get("decoder")?.takeIf { it.isNotBlank() },
                formatTier = int("formatTier", -1), noSurface = bool("noSurface"), ptsMode = pts,
                frameRate = bool("frameRate"), release = rel, codecs = int("codecs", -1),
                audioTargetMs = int("audioTarget", -1), audioCapMs = int("audioCap", -1),
                audioTrackFrames = int("audioTrackFrames", -1),
                vdecLowLatency = bool("vdecLowLatency"),
                output = get("output")?.lowercase()?.takeIf { it in setOf("direct", "graphics", "yuv") },
                yuvBehind = int("yuvBehind", -1).takeIf { it in 0..1 } ?: -1,
            )
        }
    }
}
