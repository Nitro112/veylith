package dev.veylith.tv

/** Thread-safe latency accumulator with a resettable window plus run totals. Values in microseconds (or milli-units). */
class LatStat {
    private var wSum = 0L; private var wCount = 0L; private var wMax = Long.MIN_VALUE
    private var tSum = 0L; private var tCount = 0L; private var tMax = Long.MIN_VALUE; private var tMin = Long.MAX_VALUE
    // A second window for CLIENT_STATS reports (independent of the 5 s log window).
    private var rSum = 0L; private var rCount = 0L; private var rMax = Long.MIN_VALUE

    class Summary(val count: Long, val avg: Double, val max: Double, val min: Double)

    @Synchronized fun add(v: Long) {
        wSum += v; wCount++; if (v > wMax) wMax = v
        tSum += v; tCount++; if (v > tMax) tMax = v; if (v < tMin) tMin = v
        rSum += v; rCount++; if (v > rMax) rMax = v
    }

    /** Report window since the last call (raw units), reset; null if nothing was added. Returns (avg, max). */
    @Synchronized fun drainReport(): Pair<Long, Long>? {
        val r = if (rCount == 0L) null else (rSum / rCount) to rMax
        rSum = 0; rCount = 0; rMax = Long.MIN_VALUE
        return r
    }

    @Synchronized fun resetAll() {
        wSum = 0; wCount = 0; wMax = Long.MIN_VALUE
        tSum = 0; tCount = 0; tMax = Long.MIN_VALUE; tMin = Long.MAX_VALUE
    }

    /** Window since the last call; resets the window. Values divided by [scale] (1000 = µs -> ms). */
    @Synchronized fun drainWindow(scale: Double = 1000.0): Summary {
        val s = if (wCount == 0L) Summary(0, 0.0, 0.0, 0.0) else Summary(wCount, wSum.toDouble() / wCount / scale, wMax / scale, 0.0)
        wSum = 0; wCount = 0; wMax = Long.MIN_VALUE
        return s
    }

    @Synchronized fun total(scale: Double = 1000.0): Summary =
        if (tCount == 0L) Summary(0, 0.0, 0.0, 0.0) else Summary(tCount, tSum.toDouble() / tCount / scale, tMax / scale, tMin / scale)
}
