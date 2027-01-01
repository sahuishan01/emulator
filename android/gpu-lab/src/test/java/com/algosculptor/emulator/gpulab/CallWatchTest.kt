package com.algosculptor.emulator.gpulab

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CallWatchTest {
    @Test fun aCallThatDoesNotReturnIsReportedLessAndLessOften() {
        val watch = CallWatch()
        assertEquals(null, watch.overdue(100_000))
        watch.since = 1000
        val said = (1..40).mapNotNull { watch.overdue(1000 + it * 2500L) }
        assertEquals(listOf(5000L, 10_000L, 20_000L, 40_000L, 80_000L), said)
        watch.since = 0
        assertEquals(null, watch.overdue(200_000))
        watch.since = 200_000
        assertEquals(null, watch.overdue(204_000))
        assertEquals(7500L, watch.overdue(207_500))
    }

    @Test fun onlyADirectSessionWithoutPicturesFailsAndOnlyOnce() {
        val watch = CallWatch()
        repeat(100) { assertFalse(watch.failed(2500, false)) }
        watch.native = true
        repeat(100) { assertFalse(watch.failed(2500, true)) }
        repeat(23) { assertFalse(watch.failed(2500, false)) }
        assertTrue(watch.failed(2500, false))
        assertFalse(watch.failed(2500, false))
        val shown = CallWatch().apply { native = true; pictures = 1 }
        repeat(100) { assertFalse(shown.failed(2500, false)) }
    }
}
