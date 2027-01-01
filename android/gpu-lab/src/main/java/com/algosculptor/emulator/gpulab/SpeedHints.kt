package com.algosculptor.emulator.gpulab

import android.content.Context
import android.os.PerformanceHintManager
import android.os.Process

/**
 * Tells Android how long each picture took against the goal, so that it gives
 * the emulator fast cores. Worker thread only; phones may have no such service.
 */
internal class SpeedHints(context: Context) {
    private val session = try {
        context.getSystemService(PerformanceHintManager::class.java)
            ?.createHintSession(intArrayOf(Process.myTid()), GOAL_NS)
    } catch (e: Exception) {
        AppLog.w("SpeedHints", "No speed hints: ${e.message}")
        null
    }
    private var lastCount = 0L
    private var lastAt = 0L

    init { AppLog.i("SpeedHints", "Speed hints ${if (session != null) "on" else "unavailable"}") }

    fun pictures(count: Long, atMs: Long) {
        if (count == lastCount) return
        val each = (atMs - lastAt) * 1_000_000 / (count - lastCount)
        lastCount = count
        lastAt = atMs
        // Android refuses zero.
        if (each > 0) session?.reportActualWorkDuration(each)
    }

    fun close() { session?.close() }

    private companion object { const val GOAL_NS = 25_000_000L }
}
