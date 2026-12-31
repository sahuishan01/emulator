package com.algosculptor.emulator.gpulab

import org.junit.Assert.assertEquals
import org.junit.Test

class AppLogTest {
    @Test fun keepsNewestWholeLinesInOrder() {
        val lines = listOf("aaaa", "bbb", "cc")
        assertEquals(lines, AppLog.newestLines(lines, 12))
        assertEquals(listOf("bbb", "cc"), AppLog.newestLines(lines, 11))
        assertEquals(listOf("cc"), AppLog.newestLines(lines, 3))
        assertEquals(emptyList<String>(), AppLog.newestLines(lines, 2))
    }
}
