package com.algosculptor.emulator.gpulab

/**
 * Watches the engine from another thread. A call that does not return cannot report anything,
 * and a session without any picture should not start the same way again.
 */
internal class CallWatch {
    /** When the running call began, or 0 between calls. Written by the worker. */
    @Volatile var since = 0L
    @Volatile var native = false
    @Volatile var pictures = 0L
    private var said = 0L
    private var reportAt = FIRST_MS
    private var withoutPicture = 0L

    /** How long the running call has taken, when that should go to the log: after 5, 10, 20, 40 s. */
    fun overdue(now: Long): Long? {
        val start = since
        if (start != said) { said = start; reportAt = FIRST_MS }
        if (start == 0L || now - start < reportAt) return null
        while (reportAt <= now - start) reportAt *= 2
        return now - start
    }
    /** True once, when a directly running game had [LIMIT_MS] and showed nothing. */
    fun failed(elapsed: Long, paused: Boolean): Boolean {
        if (!native || paused || pictures > 0 || withoutPicture >= LIMIT_MS) return false
        withoutPicture += elapsed
        return withoutPicture >= LIMIT_MS
    }
    companion object {
        const val TICK_MS = 2500L
        const val FIRST_MS = 5000L
        const val LIMIT_MS = 60_000L
    }
}
