package com.algosculptor.emulator.gpulab

import android.content.Context
import android.graphics.Typeface
import android.os.SystemClock
import android.widget.TextView

/** Speed and state of the session, below the game picture so that it covers nothing. */
internal class StatsView(context: Context) : TextView(context) {
    private var stats = GuestProgress.Stats()
    private var frameAt = 0L
    private var working = false
    private var due = false
    private val tick = Runnable { due = false; write() }

    init {
        typeface = Typeface.MONOSPACE
        textSize = 11f
        // Always as high, or everything below would jump.
        setLines(3)
        maxLines = 3
        ellipsize = android.text.TextUtils.TruncateAt.END
    }

    /** [working] while another picture can still come. Changed states show at once, numbers twice a second. */
    fun show(next: GuestProgress.Stats, working: Boolean) {
        val now = SystemClock.elapsedRealtime()
        if (next.frames != stats.frames || working != this.working) frameAt = now
        val changed = working != this.working || next.state != stats.state
        stats = next
        this.working = working
        if (changed) {
            removeCallbacks(tick)
            due = false
            write()
        } else if (!due) {
            due = true
            postDelayed(tick, 500)
        }
    }

    /** The user paused, resumed or stopped the session. */
    fun working(on: Boolean) =
        show(stats.copy(state = if (on) "RUNNING" else "PAUSED"), on)

    private fun write() {
        val waited = if (working) SystemClock.elapsedRealtime() - frameAt else 0
        val next = stats.lines(waited)
        if (next != text.toString()) text = next
        // The engine says nothing until a picture is done, so its time counts on by itself.
        if (working && !due) {
            due = true
            postDelayed(tick, 1000)
        }
    }

    override fun onDetachedFromWindow() {
        removeCallbacks(tick)
        due = false
        super.onDetachedFromWindow()
    }
}
