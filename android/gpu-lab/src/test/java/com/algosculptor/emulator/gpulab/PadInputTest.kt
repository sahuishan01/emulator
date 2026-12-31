package com.algosculptor.emulator.gpulab

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PadInputTest {
    @Test fun labelsAndKeysUseSwitchButtonBits() {
        val order = listOf("A", "B", "X", "Y", "LS", "RS", "L", "R", "ZL", "ZR", "＋", "－", "◀", "▲", "▶", "▼")
        order.forEachIndexed { index, label -> assertEquals(label, 1 shl index, PadInput.bit(label)) }
        assertEquals(0, PadInput.bit("Home"))
        assertEquals("A ▼", PadInput.names(PadInput.bit("▼") or PadInput.bit("A")))
        assertEquals(PadInput.bit("A"), PadInput.bitForKey(android.view.KeyEvent.KEYCODE_BUTTON_A))
        assertEquals(PadInput.bit("ZR"), PadInput.bitForKey(android.view.KeyEvent.KEYCODE_BUTTON_R2))
        assertEquals(PadInput.bit("＋"), PadInput.bitForKey(android.view.KeyEvent.KEYCODE_BUTTON_START))
        assertEquals(PadInput.bit("▼"), PadInput.bitForKey(android.view.KeyEvent.KEYCODE_DPAD_DOWN))
        assertEquals(0, PadInput.bitForKey(android.view.KeyEvent.KEYCODE_BACK))
    }

    private fun PadInput.buttons() = take().map { it.buttons }

    @Test fun tapsBetweenTwoReadsAreDeliveredOnceAndInOrder() {
        val pad = PadInput()
        for (bit in listOf(PadInput.bit("▼"), PadInput.bit("A"))) {
            pad.button("screen$bit", bit, true)
            pad.button("screen$bit", bit, false)
        }
        assertEquals(PadInput.bit("▼") or PadInput.bit("A"), pad.unsent())
        assertEquals(listOf(PadInput.bit("▼"), 0, PadInput.bit("A"), 0), pad.buttons())
        assertEquals("the native call still runs", "A ▼", PadInput.names(pad.unsent()))
        pad.returned()
        assertEquals(0, pad.unsent())
        assertEquals(listOf(0), pad.buttons())
        pad.button("screen", 1, true)
        pad.button("gamepad", 1, true)
        pad.button("screen", 1, false)
        assertEquals("still held by the other control", listOf(1), pad.buttons())
        pad.clear()
        assertEquals(listOf(PadInput.State()), pad.take())
        repeat(500) { pad.button("screen", 1, it % 2 == 0) }
        val many = pad.take()
        assertEquals(64, many.size)
        assertEquals(0, many.last().buttons)
    }

    @Test fun sticksAreBoundedAndKeepShortFlicks() {
        val pad = PadInput()
        pad.stick(true, 0f, 0.5f)
        pad.stick(true, 0f, 1f)
        pad.stick(true, 0f, 0.4f)
        pad.stick(true, 0f, 0f)
        val flick = pad.take().map { it.left }
        assertEquals(PadInput.Axis(0, PadInput.STICK_MAX), flick.maxByOrNull { it.y })
        assertEquals(PadInput.Axis(), flick.last())
        assertEquals(listOf(PadInput.Axis()), pad.take().map { it.left })
        pad.stick(false, 3f, -4f)
        assertEquals(PadInput.Axis(19660, -26213), pad.take().single().right)
        pad.stick(false, 0.1f, 0.05f)
        assertEquals(PadInput.Axis(), pad.take().single().right)
        pad.stick(true, Float.NaN, 0f)
        assertEquals(PadInput.Axis(), pad.take().single().left)
    }

    @Test fun touchIsClampedAndAQuickTapSurvives() {
        val pad = PadInput()
        pad.touch(0.5f, 2f)
        pad.touchEnd()
        val states = pad.take()
        assertEquals(PadInput.Axis(32767, 65535), states[0].touch)
        assertNull(states[1].touch)
    }

    @Test fun aLongDragWithAReleaseKeepsBothEnds() {
        val pad = PadInput()
        pad.stick(true, 1f, 0f)
        repeat(300) { pad.stick(true, 1f - it / 400f, 0f) }
        pad.stick(true, 0f, 0f)
        pad.button("a", 1, true)
        pad.button("a", 1, false)
        val states = pad.take()
        assertEquals(PadInput.STICK_MAX, states.first().left.x)
        assertEquals(listOf(0, 1, 0), states.takeLast(3).map { it.buttons })
        assertEquals(PadInput.Axis(), states[states.size - 3].left)
    }

    @Test fun statusSaysWhereAPressIs() {
        assertEquals("SENT, WAITING\nA" to true, PadInput.status(1, 2, 2, 0, 0))
        assertEquals("GAME SEES\nB\n1 picture = 1.6 s" to true, PadInput.status(0, 2, 2, 0, 1580))
        assertEquals("GAME GOT ▼\n4 pictures ago" to false, PadInput.status(0, 0, PadInput.bit("▼"), 4, 40))
        assertEquals("SWITCH\nINPUT" to false, PadInput.status(0, 0, 0, 0, 0))
        assertEquals("LEFT STICK TOUCH", PadInput.names(1 shl 16 or (1 shl 18)))
    }
}
