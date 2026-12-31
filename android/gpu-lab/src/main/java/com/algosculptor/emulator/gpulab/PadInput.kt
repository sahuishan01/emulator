package com.algosculptor.emulator.gpulab

/**
 * Controller and touch state, written by the UI thread and read by the guest worker.
 * One native call can last seconds, so every press and release since the last [take] is
 * kept, in order. The native side shows them to the game one after the other and long
 * enough to be seen.
 */
class PadInput {
    companion object {
        const val STICK_MAX = 0x7fff
        /** Labels of the on-screen buttons in the order of their Switch button bits. */
        private val LABELS = listOf("A", "B", "X", "Y", "LS", "RS", "L", "R", "ZL", "ZR", "＋", "－", "◀", "▲", "▶", "▼")

        /** Button bit for an on-screen label, 0 if it is not a Switch button. */
        fun bit(label: String): Int = LABELS.indexOf(label).let { if (it < 0) 0 else 1 shl it }

        private val CONTROLS = LABELS + listOf("LEFT STICK", "RIGHT STICK", "TOUCH")
        private const val LEFT = 1 shl 16
        private const val RIGHT = 1 shl 17
        private const val TOUCH = 1 shl 18
        /** Snapshots kept between two reads. Far more than the game accepts. */
        private const val MAX_STATES = 64

        /** Names of a mask of controls: the button bits, then left stick, right stick and touch. */
        fun names(controls: Int): String =
            CONTROLS.filterIndexed { index, _ -> controls ushr index and 1 != 0 }.joinToString(" ")

        /** What happened to the latest presses, and whether it is still under way. */
        fun status(waiting: Int, seen: Int, last: Int, age: Long, millisPerFrame: Long): Pair<String, Boolean> {
            val speed = if (millisPerFrame >= 100) "\n1 picture = ${(millisPerFrame + 50) / 1000}.${(millisPerFrame + 50) / 100 % 10} s" else ""
            return when {
                waiting != 0 -> "SENT, WAITING\n${names(waiting)}" to true
                seen != 0 -> "GAME SEES\n${names(seen)}" to true
                last != 0 -> "GAME GOT ${names(last)}\n$age pictures ago" to false
                else -> "SWITCH\nINPUT" to false
            }.let { (text, busy) -> text + speed to busy }
        }

        /** Android gamepad key to button bit, 0 if unknown. Letters match the printed letter. */
        fun bitForKey(keyCode: Int): Int = when (keyCode) {
            96 -> bit("A"); 97 -> bit("B"); 99 -> bit("X"); 100 -> bit("Y")
            102 -> bit("L"); 103 -> bit("R"); 104 -> bit("ZL"); 105 -> bit("ZR")
            106 -> bit("LS"); 107 -> bit("RS"); 108 -> bit("＋"); 109 -> bit("－")
            19 -> bit("▲"); 20 -> bit("▼"); 21 -> bit("◀"); 22 -> bit("▶")
            else -> 0
        }
    }

    data class Axis(val x: Int = 0, val y: Int = 0) {
        val centred get() = x == 0 && y == 0
    }

    data class State(
        val buttons: Int = 0,
        val left: Axis = Axis(),
        val right: Axis = Axis(),
        /** 0..65535 from the top left of the game picture. */
        val touch: Axis? = null,
    )

    private val held = linkedMapOf<Any, Int>()
    private var now = State()
    private val states = mutableListOf<State>()
    /** Controls pressed since the last [take], and those the running native call was given. */
    private var fresh = 0
    private var given = 0

    private fun controls(state: State) = state.buttons or (if (state.left.centred) 0 else LEFT) or
        (if (state.right.centred) 0 else RIGHT) or (if (state.touch == null) 0 else TOUCH)

    private fun update(state: State) {
        if (state == now) return
        val before = controls(now)
        val after = controls(state)
        fresh = fresh or (after and before.inv())
        val last = states.lastOrNull()
        if (last != null && (before == after || states.size >= MAX_STATES)) states.removeAt(states.lastIndex)
        // Movement extends the newest entry, which keeps the furthest position of a stick.
        states.add(
            if (last != null && before == after) {
                state.copy(left = further(last.left, state.left), right = further(last.right, state.right))
            } else state
        )
        now = state
    }

    private fun further(a: Axis, b: Axis): Axis {
        fun length(at: Axis) = at.x.toLong() * at.x + at.y.toLong() * at.y
        return if (length(a) > length(b)) a else b
    }

    /** [source] names one physical or on-screen control, so two of them can hold the same button. */
    @Synchronized fun button(source: Any, bits: Int, down: Boolean) {
        if (down) held[source] = bits else held.remove(source)
        update(now.copy(buttons = held.values.fold(0) { all, one -> all or one }))
    }

    /** Stick position from -1 to 1, right and up positive. Small offsets count as centred. */
    @Synchronized fun stick(isLeft: Boolean, x: Float, y: Float) {
        val length = kotlin.math.hypot(x, y)
        val scale = if (!length.isFinite() || length < 0.15f) 0f else STICK_MAX / maxOf(1f, length)
        val at = Axis((x * scale).toIntOrZero(), (y * scale).toIntOrZero())
        update(if (isLeft) now.copy(left = at) else now.copy(right = at))
    }

    /** Position inside the game picture from 0 to 1. */
    @Synchronized fun touch(x: Float, y: Float) {
        fun scale(value: Float) = (value.coerceIn(0f, 1f) * 65535f).toIntOrZero()
        update(now.copy(touch = Axis(scale(x), scale(y))))
    }

    @Synchronized fun touchEnd() = update(now.copy(touch = null))

    /** Every state since the last call, oldest first. The last one is the current state. */
    @Synchronized fun take(): List<State> {
        val taken = if (states.lastOrNull() == now) states.toList() else states + now
        states.clear()
        given = fresh
        fresh = 0
        return taken
    }

    /** The native call that got the last [take] returned. */
    @Synchronized fun returned() { given = 0 }

    /** Controls the guest has not been offered yet. */
    @Synchronized fun unsent(): Int = fresh or given

    @Synchronized fun clear() {
        held.clear()
        states.clear()
        now = State()
        fresh = 0
        given = 0
    }

    private fun Float.toIntOrZero() = if (isFinite()) toInt() else 0
}
