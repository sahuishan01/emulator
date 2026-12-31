package com.algosculptor.emulator.gpulab

import android.view.Surface

/** Each upload/session is confined to the calling worker thread. */
object NativePrograms {
    init { System.loadLibrary("emulator_gpu_lab") }
    external fun inspect(path: String): ByteArray
    /**
     * [experimental] lets a package render with unconfirmed assumptions, which its reports name.
     * [device] draws on the phone's graphics chip where it can; everything else stays on the CPU.
     */
    external fun start(path: String, experimental: Boolean, device: Boolean): ByteArray
    /** Packages only. Returns after [millis], [budget] instructions, a queued frame or a state change. */
    external fun runPackage(budget: Int, millis: Int): ByteArray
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
