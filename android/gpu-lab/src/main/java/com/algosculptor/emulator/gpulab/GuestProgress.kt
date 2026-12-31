package com.algosculptor.emulator.gpulab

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

    companion object {
        /** States in which another picture can still come. */
        val WORKING = setOf("RUNNING", "WAITING")

        /** What to show over the last picture, if the next one takes long. */
        fun frameWait(waitedMs: Long, frames: Long): String? =
            if (waitedMs < 3000) null
            else "Working on picture ${frames + 1} · ${waitedMs / 1000} s"

        /** One line for the viewport: counts first, then why work was refused and what the picture relies on. */
        fun detail(activeMs: Long, draws: Long, rejected: Long, queued: Long,
                   rejection: String, experimental: Boolean): String = buildString {
            append("${activeMs / 1000}s · Draws $draws · Rejected $rejected · Queued $queued")
            if (rejection.isNotEmpty()) append(" · ${rejection.take(80)}")
            if (experimental) append(" · Experimental rendering")
        }
    }
}
