package com.algosculptor.emulator.gpulab

import android.view.Surface

/** What the engine is built for. Keep in step with tools/build_android_engine.py. */
internal object CpuFeatures {
    private val NEEDED = listOf("atomics", "asimdrdm", "crc32")
    fun require() {
        if (android.os.Build.SUPPORTED_ABIS.firstOrNull() != "arm64-v8a") return
        val missing = missing(try { java.io.File("/proc/cpuinfo").readText() } catch (_: Exception) { "" })
        if (missing.isNotEmpty()) throw UnsupportedOperationException("This phone's processor is too old: no ${missing.joinToString()}")
    }
    /** What some core lacks. Nothing if the text does not say. */
    fun missing(cpuinfo: String): List<String> {
        val cores = cpuinfo.lines().filter { it.startsWith("Features") }.map { it.substringAfter(':').trim().split(' ') }
        return NEEDED.filter { need -> cores.any { need !in it } }
    }
}

/** Each upload/session is confined to the calling worker thread. */
object NativePrograms {
    init { CpuFeatures.require(); System.loadLibrary("emulator_gpu_lab") }
    /** What the phone allows for running guest code directly, as `name=value` pairs. */
    external fun probeHost(): ByteArray
    external fun bench(): ByteArray
    /** Where compiled graphics pipelines are kept between runs. Before [start], same thread. */
    external fun setCacheFile(path: String)
    external fun inspect(path: String): ByteArray
    /**
     * [experimental] lets a package render with unconfirmed assumptions, which its reports name.
     * [device] draws on the phone's graphics chip where it can; everything else stays on the CPU.
     * [native] lets the phone's processor run the game's code itself instead of the interpreter.
     * [checks] also draws some things on the CPU to compare. Without [experimental] that always happens.
     */
    external fun start(path: String, experimental: Boolean, device: Boolean, native: Boolean, checks: Boolean): ByteArray
    /** Packages only. Returns after [millis], [budget] instructions, a queued frame or a state change. */
    external fun runPackage(budget: Int, millis: Int): ByteArray
    /** What the worker does inside the engine right now. Any thread may ask, also during a call. */
    external fun activity(): ByteArray
    /**
     * Packages only: controller and touch state for the next [runPackage]. See [PadInput.State].
     * Returns false, without any change, when a value is out of range.
     */
    external fun setInput(
        buttons: Int, leftX: Int, leftY: Int, rightX: Int, rightY: Int,
        touching: Boolean, touchX: Int, touchY: Int
    ): Boolean
    /** Packages only: the question of the game's keyboard, see [KeyboardQuestion]. */
    external fun keyboard(): ByteArray
    /** Answers question [id] with UTF-8 [text], or closes the keyboard with null. */
    external fun answerKeyboard(id: Long, text: ByteArray?): ByteArray
    external fun setSurface(surface: Surface?)
    external fun startDrift(): ByteArray
    external fun stepDrift(buttons: Int): ByteArray
    external fun step(budget: Int): ByteArray
    external fun stop()
}
