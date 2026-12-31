package com.algosculptor.emulator.gpulab

import android.app.Activity
import android.app.Instrumentation
import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.view.Surface
import android.view.TextureView
import android.view.ViewGroup
import org.json.JSONObject
import java.io.File

/** Run with am instrument -e mode vi-scanout on a dedicated test device. */
internal fun Instrumentation.runScanoutQa() {
    val file = File(targetContext.cacheDir, "vi-scanout.nro")
    var activity: Activity? = null
    var surface: Surface? = null
    val status = Bundle()
    val result = runCatching {
        context.assets.open(file.name).use { source -> file.outputStream().use { source.copyTo(it) } }
        val host = startActivitySync(Intent(targetContext, HomeActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        activity = host
        fun bind(): TextureView {
            lateinit var view: TextureView
            runOnMainSync {
                view = TextureView(host)
                host.setContentView(view, ViewGroup.LayoutParams(256, 256))
            }
            for (i in 1..100) {
                runOnMainSync { if (view.isAvailable) surface = Surface(view.surfaceTexture!!) }
                if (surface != null) break
                Thread.sleep(30)
            }
            NativePrograms.setSurface(checkNotNull(surface))
            return view
        }
        fun unbind() {
            NativePrograms.setSurface(null)
            surface?.release()
            surface = null
        }
        fun start() = check(JSONObject(String(NativePrograms.start(file.path, false, false))).getBoolean("ok"))
        fun step(n: Int) = JSONObject(String(NativePrograms.step(n)))
        fun verify(view: TextureView, expected: List<Int>) {
            var samples = emptyList<Int>()
            for (i in 1..50) {
                runOnMainSync {
                    view.getBitmap(2, 2)?.let { image ->
                        samples = List(4) { image.getPixel(it % 2, it / 2) }
                        image.recycle()
                    }
                }
                if (samples == expected) return
                Thread.sleep(40)
            }
            error("Unexpected surface pixels $samples")
        }
        val draw = File(targetContext.cacheDir, "nv-draw.nro")
        try {
            context.assets.open(draw.name).use { source -> draw.outputStream().use { source.copyTo(it) } }
            check(JSONObject(String(NativePrograms.start(draw.path, true, true))).getBoolean("ok"))
            var offscreen = step(4096)
            while (offscreen.optString("state") == "running" && offscreen.getLong("instructions") < 16384) {
                offscreen = step(4096)
            }
            check(offscreen.getString("state") == "exited" && offscreen.getLong("gpuSubmits") == 2L &&
                offscreen.getLong("framesQueued") == 0L && offscreen.getString("lastIpcService").isNotBlank()) { offscreen }
        } finally {
            NativePrograms.stop()
            draw.delete()
        }
        start()
        val detached = step(4096)
        check(detached.getLong("gpuSubmits") == 0L && detached.getInt("frames") == 0 && detached.getInt("framesSkipped") == 2) { detached }
        NativePrograms.stop()
        start()
        val first = bind()
        var report = step(32)
        while (report.getString("state") == "running" && report.getInt("frames") == 0 &&
            report.getInt("instructions") < 4096) report = step(32)
        check(report.getInt("frames") == 1) { report }
        verify(first, listOf(Color.RED, Color.GREEN, Color.BLUE, Color.WHITE))
        unbind()
        val second = bind()
        val end = step(4096)
        check(end.getString("state") == "exited" && end.getInt("frames") == 2 &&
            end.getInt("framesFailed") == 0 && end.getInt("framesSkipped") == 0) { end }
        verify(second, listOf(Color.BLUE, Color.WHITE, Color.RED, Color.GREEN))
        unbind()
    }
    NativePrograms.stop()
    surface?.release()
    activity?.let { runOnMainSync { it.finish() } }
    file.delete()
    status.putString("stream", result.exceptionOrNull()?.stackTraceToString()
        ?: "Verified offscreen GPU counts, reset, two skipped frames and exact pixels before and after surface replacement")
    finish(if (result.isSuccess) Activity.RESULT_OK else Activity.RESULT_CANCELED, status)
}
