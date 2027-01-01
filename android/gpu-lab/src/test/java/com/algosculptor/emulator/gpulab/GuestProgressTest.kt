package com.algosculptor.emulator.gpulab

import org.junit.Assert.assertEquals
import org.junit.Test

class GuestProgressTest {
    @Test fun onlyConsecutivePresentedPicturesContributeIntervals() {
        val times = GuestProgress.FrameTimes()
        times.sample(0, 0)
        times.sample(1, 5000)
        times.sample(1, 5010)
        times.sample(4, 5200)
        assertEquals("frameSamples=0", times.report())
        times.sample(5, 5220)
        times.sample(6, 5250)
        assertEquals("frameSamples=2, medianMs=25, p95Ms=30", times.report())
        for (i in 1L..120L) times.sample(6 + i, 5250 + i * (i + 1) / 2)
        assertEquals("frameSamples=120, medianMs=60, p95Ms=114", times.report())
        times.reset()
        times.sample(127, 99999)
        assertEquals("frameSamples=0", times.report())
    }

    @Test fun directExecutionHasNoInferredInstructionRate() {
        val stats = GuestProgress.Stats(mips = 500.0, instructionsPerFrame = 7000, native = true)
        assertEquals("Native ARM", stats.lines(0).lines()[1])
    }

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
        val stats = GuestProgress.Stats("RUNNING", 671)
        assertEquals("", stats.lines(2999).lines()[2])
        assertEquals("Working on picture 672 · 3 s", stats.lines(3000).lines()[2])
        assertEquals("Working on picture 672 · 46 s", stats.lines(46_900).lines()[2])
    }

    @Test fun theLinesBelowThePictureSayTheSpeed() {
        val stats = GuestProgress.Stats("RUNNING", 716, 2500, 29.1, 5_000_000, 2, 2900)
        assertEquals("0.4 fps · 2,500 ms/picture · picture 716 · RUNNING\n" +
            "29.1 MIPS · 5.0 M inst/picture · game limit 30 fps · 2900 MB\n", stats.lines(0))
        // The last picture takes longer than those before: the old rate is over.
        assertEquals("0.1 fps · 10,000 ms/picture · picture 716 · RUNNING", stats.lines(10_000).lines()[0])
        assertEquals("-- fps · picture 0 · READY", GuestProgress.Stats().lines(0).lines()[0])
    }

    @Test fun aStoppedGameSaysWhy() {
        val stats = GuestProgress.Stats("WAITING", 716, stuck = true, rejection = "Capacity x2")
        assertEquals("Stopped at picture 717 for 100 s: Capacity x2", stats.lines(100_000).lines()[2])
        assertEquals("Left out: Capacity x2", stats.lines(0).lines()[2])
    }

    @Test fun anOldProcessorIsNamed() {
        val new = "processor : 0\nFeatures\t: fp asimd crc32 atomics asimdrdm\n"
        assertEquals(emptyList<String>(), CpuFeatures.missing(new))
        assertEquals(listOf("atomics", "asimdrdm"), CpuFeatures.missing(new + "Features\t: fp asimd crc32\n"))
        assertEquals(emptyList<String>(), CpuFeatures.missing(""))
    }

    @Test fun detailNamesRefusalsAndExperimentalRenderingOnlyWhenPresent() {
        assertEquals("65s · Draws 2 · Rejected 0 · Queued 1", GuestProgress.detail(65432, 2, 0, 1, "", false))
        assertEquals("1s · Draws 0 · Rejected 3 · Queued 0 · UnmodelledState/draw x3 · Experimental rendering",
            GuestProgress.detail(1000, 0, 3, 0, "UnmodelledState/draw x3", true))
        assertEquals(true, GuestProgress.detail(0, 0, 1, 0, "x".repeat(500), false).length < 140)
    }
}
