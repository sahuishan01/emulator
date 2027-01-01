package com.algosculptor.emulator.gpulab

import java.util.Locale

/** A quiet interval is evidence about observable calls, never proof of a CPU loop. */
internal class GuestProgress {
    private var activityAt = 0L
    private var lastSvc = 0L
    private var lastIpc = 0L
    private var lastGpu = 0L
    private var lastQueue = 0L

    fun sample(activeMs: Long, svc: Long, ipc: Long, gpu: Long, queued: Long) {
        if (svc != lastSvc || ipc != lastIpc || gpu != lastGpu || queued != lastQueue) {
            activityAt = activeMs
        }
        lastSvc = svc
        lastIpc = ipc
        lastGpu = gpu
        lastQueue = queued
    }

    fun quietSeconds(activeMs: Long) = (activeMs - activityAt).coerceAtLeast(0) / 1000

    fun headline(activeMs: Long, state: String, failed: Long, skipped: Long,
                 draws: Long = 0, rejected: Long = 0, pending: Long = 0): String = when {
        failed > 0 -> "DISPLAY FAILED"
        state == "faulted" || state == "error" -> "EXECUTION HALTED"
        state == "limit" -> "EXECUTION LIMIT"
        state == "exited" -> "PROGRAM EXITED"
        pending > 0 -> "WAITING FOR GPU FENCE"
        rejected > 0 && draws == 0L && lastQueue == 0L -> "GPU SUBMIT REJECTED"
        state == "waiting" -> "WAITING FOR GUEST EVENT"
        skipped > 0 -> "FRAME SKIPPED"
        quietSeconds(activeMs) >= 30 -> "NO NEW SYSTEM CALLS"
        lastQueue > 0 -> "FRAME QUEUED"
        draws > 0 -> "DRAW EXECUTED"
        lastGpu > 0 -> "GPU ACTIVE · NO DRAWS"
        lastIpc > 0 -> "GUEST SERVICES ACTIVE"
        else -> "EXECUTING GUEST CODE"
    }

    /** Intervals observed by the session worker between consecutive presentations.
     * A batch of several pictures has no individual timestamps. Skip that gap.
     */
    class FrameTimes {
        private val samples = LongArray(120)
        private var next = 0
        private var count = 0
        private var frame = 0L
        private var at = 0L

        fun reset() {
            frame = 0
            count = 0
            next = 0
        }

        fun sample(presented: Long, activeMs: Long) {
            if (presented == frame) return
            if (presented < frame || activeMs < at) reset()
            if (frame > 0 && presented == frame + 1) {
                samples[next] = activeMs - at
                next = (next + 1) % samples.size
                count = minOf(count + 1, samples.size)
            }
            frame = presented
            at = activeMs
        }

        fun report(): String {
            if (count == 0) return "frameSamples=0"
            val sorted = samples.copyOf(count).apply { sort() }
            val median = (sorted[(count - 1) / 2] + sorted[count / 2]) / 2
            val p95 = sorted[(95 * count - 1) / 100]
            return "frameSamples=$count, medianMs=$median, p95Ms=$p95"
        }
    }

    /** What the lines below the game picture say. */
    data class Stats(
        val state: String = "READY", val frames: Long = 0, val millisPerFrame: Long = 0,
        val mips: Double = 0.0, val instructionsPerFrame: Long = 0, val swapInterval: Int = 0,
        val memoryMb: Long = -1, val draws: Long = 0, val rejected: Long = 0,
        /** The game waits for graphics work that is not done, and nothing else happens. */
        val stuck: Boolean = false, val rejection: String = "", val native: Boolean = false
    ) {
        /** Three lines. [waitedMs] is the time since the last picture, 0 if none is to come. */
        fun lines(waitedMs: Long): String {
            // A rate measured earlier is not true any more once one picture takes longer.
            val each = if (millisPerFrame > 0) maxOf(millisPerFrame, waitedMs) else 0
            val speed = if (each > 0) String.format(Locale.US, "%.1f fps · %,d ms/picture", 1000.0 / each, each) else "-- fps"
            val last = when {
                waitedMs >= 3000 && stuck -> "Stopped at picture ${frames + 1} for ${waitedMs / 1000} s: " +
                    rejection.ifEmpty { "graphics work never finished" }.take(120)
                waitedMs >= 3000 -> "Working on picture ${frames + 1} · ${waitedMs / 1000} s"
                rejection.isNotEmpty() -> "Left out: ${rejection.take(120)}"
                else -> ""
            }
            return buildString {
                append("$speed · picture $frames · $state\n")
                append(if (native) "Native ARM" else String.format(Locale.US, "%.1f MIPS", mips))
                if (!native && instructionsPerFrame > 0) append(String.format(Locale.US, " · %.1f M inst/picture", instructionsPerFrame / 1e6))
                if (swapInterval > 0) append(" · game limit ${60 / swapInterval} fps")
                if (memoryMb > 0) append(" · $memoryMb MB")
                append("\n$last")
            }
        }
    }

    companion object {
        /** States in which another picture can still come. */
        val WORKING = setOf("RUNNING", "WAITING")

        /** One line for the log: counts first, then why work was refused and what the picture relies on. */
        fun detail(activeMs: Long, draws: Long, rejected: Long, queued: Long,
                   rejection: String, experimental: Boolean): String = buildString {
            append("${activeMs / 1000}s · Draws $draws · Rejected $rejected · Queued $queued")
            if (rejection.isNotEmpty()) append(" · ${rejection.take(80)}")
            if (experimental) append(" · Experimental rendering")
        }
    }
}
