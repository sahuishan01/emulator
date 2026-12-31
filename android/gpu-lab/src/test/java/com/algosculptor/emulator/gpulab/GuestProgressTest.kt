package com.algosculptor.emulator.gpulab

import org.junit.Assert.assertEquals
import org.junit.Test

class GuestProgressTest {
    @Test fun quietComputationResumesWithoutClaimingDeadlock() {
        val progress = GuestProgress()
        progress.sample(17500, 3651, 391, 0, 0)
        progress.sample(30000, 3651, 391, 0, 0)
        assertEquals(12L, progress.quietSeconds(30000))
        assertEquals("GUEST SERVICES ACTIVE", progress.headline(30000, "running", 0, 0))
        progress.sample(32500, 3668, 397, 0, 0)
        assertEquals(0L, progress.quietSeconds(32500))
        assertEquals("NO NEW SYSTEM CALLS", progress.headline(62500, "running", 0, 0))
        progress.sample(63000, 3668, 397, 1, 0)
        assertEquals("GPU ACTIVE · NO DRAWS", progress.headline(63000, "running", 0, 0))
    }

    @Test fun distinguishesSetupRejectionRecoveryAndFenceWait() {
        val progress = GuestProgress()
        progress.sample(100, 1, 1, 1, 0)
        assertEquals("GPU SUBMIT REJECTED", progress.headline(100, "running", 0, 0, 0, 1))
        assertEquals("DRAW EXECUTED", progress.headline(100, "running", 0, 0, 1, 1))
        progress.sample(200, 2, 2, 2, 1)
        assertEquals("WAITING FOR GPU FENCE", progress.headline(200, "waiting", 0, 0, 1, 1, 1))
        assertEquals("FRAME QUEUED", progress.headline(200, "running", 0, 0, 1, 1))
    }

    @Test fun waitingSkippedAndTerminalStatesTakePrecedence() {
        val progress = GuestProgress()
        assertEquals("WAITING FOR GUEST EVENT", progress.headline(60000, "waiting", 0, 0))
        assertEquals("FRAME SKIPPED", progress.headline(60000, "running", 0, 1))
        assertEquals("DISPLAY FAILED", progress.headline(60000, "faulted", 1, 0))
        assertEquals("EXECUTION HALTED", progress.headline(60000, "faulted", 0, 0))
        assertEquals("PROGRAM EXITED", progress.headline(60000, "exited", 0, 0))
    }

    @Test fun aSlowPictureCountsItsSeconds() {
        assertEquals(null, GuestProgress.frameWait(2999, 671))
        assertEquals("Working on picture 672 · 3 s", GuestProgress.frameWait(3000, 671))
        assertEquals("Working on picture 672 · 46 s", GuestProgress.frameWait(46_900, 671))
    }

    @Test fun detailNamesRefusalsAndExperimentalRenderingOnlyWhenPresent() {
        assertEquals("65s · Draws 2 · Rejected 0 · Queued 1", GuestProgress.detail(65432, 2, 0, 1, "", false))
        assertEquals("1s · Draws 0 · Rejected 3 · Queued 0 · UnmodelledState/draw x3 · Experimental rendering",
            GuestProgress.detail(1000, 0, 3, 0, "UnmodelledState/draw x3", true))
        assertEquals(true, GuestProgress.detail(0, 0, 1, 0, "x".repeat(500), false).length < 140)
    }
}
