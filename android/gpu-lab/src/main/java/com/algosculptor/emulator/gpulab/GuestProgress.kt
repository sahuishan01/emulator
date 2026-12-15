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

    fun headline(activeMs: Long, state: String, failed: Long, skipped: Long): String = when {
        failed > 0 -> "DISPLAY FAILED"
        state == "faulted" || state == "error" -> "EXECUTION HALTED"
        state == "limit" -> "EXECUTION LIMIT"
        state == "exited" -> "PROGRAM EXITED"
        state == "waiting" -> "WAITING FOR GUEST EVENT"
        skipped > 0 -> "FRAME SKIPPED"
        quietSeconds(activeMs) >= 30 -> "NO NEW SYSTEM CALLS"
        lastGpu > 0 -> "GPU WORK SUBMITTED"
        lastIpc > 0 -> "GUEST SERVICES ACTIVE"
        else -> "EXECUTING GUEST CODE"
    }
}
