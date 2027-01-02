package com.algosculptor.emulator.gpulab

import android.app.Activity
import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Outline
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.graphics.SurfaceTexture
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.SystemClock
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.view.ViewGroup
import android.view.ViewOutlineProvider
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.io.File
import java.text.NumberFormat
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Full emulator GUI for running Switch homebrew NROs and retail NSP packages.
 * Features a 16:9 Switch display viewport, speed and state below it, on-screen controls,
 * pause/resume lifecycle handling, and collapsible console diagnostics.
 */
class ProgramActivity : Activity() {
    companion object {
        private const val REQ_PROD_KEYS = 201
    }

    // Shader interpretation nests deeper than a default 1 MiB Java thread allows for.
    private val worker = Executors.newSingleThreadExecutor { Thread(null, it, "guest", 16L * 1024 * 1024) }
    private val directions = java.util.concurrent.atomic.AtomicInteger()
    private val pad = PadInput()
    private lateinit var inputText: TextView
    private var inputReport: JSONObject? = null
    private val isPaused = AtomicBoolean(false)
    private val isStopped = AtomicBoolean(false)
    private val pauseLock = Object()

    private val pendingSurface = java.util.concurrent.atomic.AtomicReference<Surface?>()
    private val surfaceNeedsUpdate = AtomicBoolean(false)

    private fun runWorkerTask(task: () -> Unit) {
        try {
            if (!worker.isShutdown && !worker.isTerminated) {
                worker.execute {
                    try {
                        task()
                    } catch (t: Throwable) {
                        AppLog.w("ProgramActivity", "Worker task failed: ${t.message}")
                    }
                }
            } else {
                Thread {
                    try {
                        task()
                    } catch (t: Throwable) {
                        AppLog.w("ProgramActivity", "Detached task failed: ${t.message}")
                    }
                }.start()
            }
        } catch (_: RejectedExecutionException) {
            Thread {
                try {
                    task()
                } catch (_: Throwable) {}
            }.start()
        }
    }

    private lateinit var ui: AppUi
    private lateinit var statusBadge: TextView
    private lateinit var titleText: TextView
    private lateinit var subtitleText: TextView
    private lateinit var gameSurfaceView: GameTextureView
    private lateinit var viewportView: GameViewportView
    private lateinit var statsView: StatsView
    private lateinit var pauseButton: Button
    private lateinit var stopButton: Button
    private lateinit var restartButton: Button
    private lateinit var controlsButton: Button
    private lateinit var logsButton: Button
    private lateinit var controllerLayout: LinearLayout
    private lateinit var logSectionLayout: LinearLayout
    private lateinit var output: TextView
    private lateinit var installKeysButton: Button

    private val store get() = (application as EmulatorApplication).library
    private var activeFile: File? = null
    private var activeId: String = ""
    private var activeMode: String = "static"
    private var activeTitle: String = ""

    private var currentInstructions: Long = 0
    private var currentPc: Long = 0
    private var currentCore: Int = 0
    private var currentMips: Double = 0.0
    private var currentFramesPresented: Long = 0
    private var currentStateStr: String = "loading"
    private var lastErrorStr: String = ""
    private var sessionFinished: Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        ui = AppUi(this)
        val id = intent.getStringExtra("entryId") ?: ""
        activeId = id
        val drift = id == "builtin:drift"
        // A game needs minutes to its first frame. Screen timeout would pause it.
        if (AppSettings.keepAwake(this)) window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        val landscape = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
        val rootLayout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(ui.background)
        }

        // --- Top Bar ---
        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(ui.dp(16), ui.dp(12), ui.dp(16), ui.dp(8))
        }

        val backButton = Button(this).apply {
            text = "❮ Library"
            textSize = 14f
            isAllCaps = false
            setTextColor(ui.accent)
            backgroundTintList = ColorStateList.valueOf(Color.rgb(228, 235, 227))
            setOnClickListener { finish() }
        }
        topBar.addView(backButton)

        val titleContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(12), 0, ui.dp(12), 0)
        }
        titleText = TextView(this).apply {
            text = "Loading program…"
            textSize = 18f
            typeface = Typeface.create("sans-serif-medium", Typeface.BOLD)
            setTextColor(ui.ink)
            isSingleLine = true
        }
        subtitleText = TextView(this).apply {
            text = "Initializing runtime…"
            textSize = 12f
            setTextColor(ui.muted)
            isSingleLine = true
        }
        titleContainer.addView(titleText)
        titleContainer.addView(subtitleText)
        topBar.addView(titleContainer, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))

        statusBadge = TextView(this).apply {
            text = "READY"
            textSize = 12f
            typeface = Typeface.MONOSPACE
            setPadding(ui.dp(10), ui.dp(4), ui.dp(10), ui.dp(4))
            setTextColor(Color.WHITE)
            background = GradientDrawable().apply {
                setColor(Color.rgb(44, 92, 66))
                cornerRadius = ui.dp(12).toFloat()
            }
        }
        topBar.addView(statusBadge)
        rootLayout.addView(topBar)

        // --- Viewport / Game Screen ---
        val viewportContainer = FrameLayout(this).apply {
            setPadding(ui.dp(16), ui.dp(4), ui.dp(16), ui.dp(4))
        }

        gameSurfaceView = GameTextureView(this).apply {
            surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                override fun onSurfaceTextureAvailable(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
                    val s = Surface(surfaceTexture)
                    pendingSurface.set(s)
                    surfaceNeedsUpdate.set(true)
                }
                override fun onSurfaceTextureSizeChanged(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
                    val s = Surface(surfaceTexture)
                    pendingSurface.set(s)
                    surfaceNeedsUpdate.set(true)
                }
                override fun onSurfaceTextureDestroyed(surfaceTexture: SurfaceTexture): Boolean {
                    pendingSurface.set(null)
                    surfaceNeedsUpdate.set(true)
                    return true
                }
                override fun onSurfaceTextureUpdated(surfaceTexture: SurfaceTexture) {}
            }
        }
        viewportContainer.addView(gameSurfaceView, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))

        viewportView = GameViewportView(this).apply {
            onResumeRequested = { resumeSession() }
            onGameTouch = { x, y -> pad.touch(x, y); showInput() }
            onGameTouchEnd = { pad.touchEnd() }
        }
        viewportContainer.addView(viewportView, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        rootLayout.addView(viewportContainer)

        statsView = StatsView(this).apply {
            setTextColor(ui.ink)
            setPadding(ui.dp(16), ui.dp(2), ui.dp(16), 0)
            visibility = if (drift) View.GONE else View.VISIBLE
        }
        rootLayout.addView(statsView)

        // --- In-Game Action Bar ---
        val actionBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(ui.dp(16), ui.dp(8), ui.dp(16), ui.dp(8))
        }

        pauseButton = Button(this).apply {
            text = "Pause"
            textSize = 13f
            isAllCaps = false
            setTextColor(Color.WHITE)
            backgroundTintList = ColorStateList.valueOf(ui.accent)
            setOnClickListener { togglePause() }
        }
        actionBar.addView(pauseButton, LinearLayout.LayoutParams(0, ui.dp(44), 1.2f))

        ui.space(actionBar, 8)

        stopButton = Button(this).apply {
            text = "Stop"
            textSize = 13f
            isAllCaps = false
            setTextColor(Color.rgb(180, 40, 40))
            backgroundTintList = ColorStateList.valueOf(Color.rgb(248, 224, 224))
            setOnClickListener { stopSession() }
        }
        actionBar.addView(stopButton, LinearLayout.LayoutParams(0, ui.dp(44), 1f))

        ui.space(actionBar, 8)

        restartButton = Button(this).apply {
            text = "Restart"
            textSize = 13f
            isAllCaps = false
            setTextColor(ui.ink)
            backgroundTintList = ColorStateList.valueOf(Color.rgb(228, 235, 227))
            setOnClickListener { restartSession() }
        }
        actionBar.addView(restartButton, LinearLayout.LayoutParams(0, ui.dp(44), 1f))

        ui.space(actionBar, 8)

        controlsButton = Button(this).apply {
            text = "Controls"
            textSize = 13f
            isAllCaps = false
            setTextColor(ui.ink)
            backgroundTintList = ColorStateList.valueOf(Color.rgb(228, 235, 227))
            setOnClickListener {
                val isVisible = controllerLayout.visibility == View.VISIBLE
                controllerLayout.visibility = if (isVisible) View.GONE else View.VISIBLE
                controlsButton.backgroundTintList = ColorStateList.valueOf(
                    if (!isVisible) Color.rgb(208, 225, 210) else Color.rgb(228, 235, 227)
                )
            }
        }
        actionBar.addView(controlsButton, LinearLayout.LayoutParams(0, ui.dp(44), 1.1f))

        ui.space(actionBar, 8)

        logsButton = Button(this).apply {
            text = "Logs"
            textSize = 13f
            isAllCaps = false
            setTextColor(ui.muted)
            backgroundTintList = ColorStateList.valueOf(Color.rgb(228, 235, 227))
            setOnClickListener {
                val isVisible = logSectionLayout.visibility == View.VISIBLE
                logSectionLayout.visibility = if (isVisible) View.GONE else View.VISIBLE
                logsButton.setTextColor(if (!isVisible) ui.accent else ui.muted)
            }
        }
        actionBar.addView(logsButton, LinearLayout.LayoutParams(0, ui.dp(44), 0.9f))
        if (drift) {
            actionBar.removeAllViews()
            restartButton.text = "Restart"
            actionBar.addView(pauseButton, LinearLayout.LayoutParams(0, ui.dp(52), 1f))
            ui.space(actionBar, 8)
            actionBar.addView(restartButton, LinearLayout.LayoutParams(0, ui.dp(52), 1f))
        }
        // Five in a row: the theme's padding would leave too little for the words.
        for (button in listOf(pauseButton, stopButton, restartButton, controlsButton, logsButton)) {
            button.setPadding(ui.dp(2), 0, ui.dp(2), 0)
            button.minWidth = 0
            button.minimumWidth = 0
            button.isSingleLine = true
        }
        rootLayout.addView(actionBar)

        // --- Scrollable Lower Area: Virtual Controller + Logs ---
        val scrollContent = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(16), 0, ui.dp(16), ui.dp(16))
        }

        // --- Virtual Controller Overlay ---
        controllerLayout = if (drift) LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(16), ui.dp(8), ui.dp(16), ui.dp(8))
            addView(ui.text("Hold to steer through the gaps", 14f, ui.muted))
            ui.space(this, 12)
            addView(LinearLayout(context).apply {
                orientation = LinearLayout.HORIZONTAL
                addView(createControllerButton("▲", ui.dp(80), 1f).apply { contentDescription = "Up" })
                ui.space(this, 12)
                addView(createControllerButton("▼", ui.dp(80), 1f).apply { contentDescription = "Down" })
            })
        } else buildControllerLayout()
        scrollContent.addView(controllerLayout)

        // --- Collapsible Logs Section ---
        logSectionLayout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
            setPadding(0, ui.dp(12), 0, 0)
        }

        installKeysButton = ui.button("Install prod.keys", true) {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE); type = "*/*"
            }, REQ_PROD_KEYS)
        }.apply { visibility = View.GONE }
        logSectionLayout.addView(installKeysButton)
        ui.space(logSectionLayout, 8)

        output = TextView(this).apply {
            text = "Waiting for guest output…"
            textSize = 12f
            typeface = Typeface.MONOSPACE
            setTextIsSelectable(true)
            setTextColor(ui.ink)
            setBackgroundColor(Color.rgb(238, 240, 235))
            setPadding(ui.dp(12), ui.dp(12), ui.dp(12), ui.dp(12))
        }
        logSectionLayout.addView(output)
        ui.space(logSectionLayout, 8)

        val logActions = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        val copyButton = Button(this).apply {
            text = "Copy output"
            textSize = 13f
            isAllCaps = false
            setTextColor(ui.accent)
            backgroundTintList = ColorStateList.valueOf(Color.rgb(228, 235, 227))
            setOnClickListener {
                getSystemService(ClipboardManager::class.java).setPrimaryClip(
                    ClipData.newPlainText("Homebrew output", output.text)
                )
            }
        }
        logActions.addView(copyButton, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        ui.space(logActions, 8)

        val shareButton = Button(this).apply {
            text = "Share logs"
            textSize = 13f
            isAllCaps = false
            setTextColor(ui.accent)
            backgroundTintList = ColorStateList.valueOf(Color.rgb(228, 235, 227))
            setOnClickListener { AppLog.showLogDialog(this@ProgramActivity) }
        }
        logActions.addView(shareButton, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        logSectionLayout.addView(logActions)

        scrollContent.addView(logSectionLayout)

        val scrollView = ScrollView(this).apply {
            isFillViewport = true
            addView(scrollContent)
        }
        rootLayout.addView(scrollView, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))

        ui.install(rootLayout)

        // Resolve entry and start execution
        store.find(id) { entry ->
            if (isDestroyed || isFinishing || isStopped.get()) return@find
            val title = entry?.title ?: "Program unavailable"
            activeTitle = title
            titleText.text = title
            val file = entry?.let { store.file(it) }
            if (entry == null || (entry.id != "builtin:drift" && (file == null || (entry.mode != "static" && entry.mode != "package")))) {
                subtitleText.text = "The imported file is unavailable."
                pauseButton.isEnabled = false
                stopButton.isEnabled = false
                restartButton.isEnabled = false
                updateStatusBadge("UNAVAILABLE", Color.rgb(180, 50, 50))
                AppLog.w("ProgramActivity", "File unavailable or unsupported mode: entry=$entry")
                return@find
            }
            activeFile = file
            activeMode = entry.mode
            launchSession(file, id, entry.title, entry.mode)
        }
    }

    private fun buildControllerLayout(): LinearLayout {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, ui.dp(8), 0, ui.dp(8))
        }

        // Shoulder row: ZL, L, -, +, R, ZR
        val shoulderRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, 0, 0, ui.dp(8))
        }
        shoulderRow.addView(createControllerButton("ZL", ui.dp(44), 1f))
        ui.space(shoulderRow, 4)
        shoulderRow.addView(createControllerButton("L", ui.dp(44), 1f))
        ui.space(shoulderRow, 12)
        shoulderRow.addView(createControllerButton("－", ui.dp(36), 0.8f))
        ui.space(shoulderRow, 8)
        shoulderRow.addView(createControllerButton("＋", ui.dp(36), 0.8f))
        ui.space(shoulderRow, 12)
        shoulderRow.addView(createControllerButton("R", ui.dp(44), 1f))
        ui.space(shoulderRow, 4)
        shoulderRow.addView(createControllerButton("ZR", ui.dp(44), 1f))
        root.addView(shoulderRow)

        // Main Pad: D-Pad on left, Action diamond on right
        val mainRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }

        // Left D-Pad container
        val dpadCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = android.view.Gravity.CENTER
        }
        dpadCol.addView(createControllerButton("▲", ui.dp(44), 0f, widthDp = 52))
        val dpadMid = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = android.view.Gravity.CENTER
        }
        dpadMid.addView(createControllerButton("◀", ui.dp(44), 0f, widthDp = 52))
        ui.space(dpadMid, 8)
        dpadMid.addView(createControllerButton("▶", ui.dp(44), 0f, widthDp = 52))
        dpadCol.addView(dpadMid)
        dpadCol.addView(createControllerButton("▼", ui.dp(44), 0f, widthDp = 52))
        mainRow.addView(dpadCol, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))

        // Center space / info
        val centerCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = android.view.Gravity.CENTER
        }
        inputText = TextView(this).apply {
            text = "SWITCH\nINPUT"
            textSize = 10f
            typeface = Typeface.MONOSPACE
            setTextColor(ui.muted)
            gravity = android.view.Gravity.CENTER
        }
        centerCol.addView(inputText)
        mainRow.addView(centerCol, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 0.6f))

        // Right ABXY diamond container (Nintendo Switch layout: X top, Y left, A right, B bottom)
        val abxyCol = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = android.view.Gravity.CENTER
        }
        abxyCol.addView(createControllerButton("X", ui.dp(44), 0f, widthDp = 52, accentColor = Color.rgb(52, 152, 219)))
        val abxyMid = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = android.view.Gravity.CENTER
        }
        abxyMid.addView(createControllerButton("Y", ui.dp(44), 0f, widthDp = 52, accentColor = Color.rgb(46, 204, 113)))
        ui.space(abxyMid, 8)
        abxyMid.addView(createControllerButton("A", ui.dp(44), 0f, widthDp = 52, accentColor = Color.rgb(231, 76, 60)))
        abxyCol.addView(abxyMid)
        abxyCol.addView(createControllerButton("B", ui.dp(44), 0f, widthDp = 52, accentColor = Color.rgb(241, 196, 15)))
        mainRow.addView(abxyCol, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))

        root.addView(mainRow)

        // Analog sticks with their click buttons
        val stickRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = android.view.Gravity.CENTER
            setPadding(0, ui.dp(12), 0, 0)
        }
        fun stick(left: Boolean) = StickView(this).apply {
            contentDescription = if (left) "Left stick" else "Right stick"
            onMove = { x, y -> pad.stick(left, x, y); showInput() }
            layoutParams = LinearLayout.LayoutParams(ui.dp(112), ui.dp(112))
        }
        stickRow.addView(stick(true))
        ui.space(stickRow, 12)
        stickRow.addView(createControllerButton("LS", ui.dp(40), 1f))
        ui.space(stickRow, 8)
        stickRow.addView(createControllerButton("RS", ui.dp(40), 1f))
        ui.space(stickRow, 12)
        stickRow.addView(stick(false))
        root.addView(stickRow)
        return root
    }

    private fun createControllerButton(
        label: String,
        heightDp: Int,
        weight: Float = 0f,
        widthDp: Int = 0,
        accentColor: Int? = null
    ): Button {
        return Button(this).apply {
            text = label
            textSize = 14f
            typeface = Typeface.DEFAULT_BOLD
            isAllCaps = false
            setTextColor(accentColor ?: ui.ink)
            background = GradientDrawable().apply {
                setColor(Color.rgb(226, 232, 224))
                cornerRadius = ui.dp(8).toFloat()
                setStroke(ui.dp(1), Color.rgb(205, 215, 203))
            }
            layoutParams = if (weight > 0) {
                LinearLayout.LayoutParams(0, heightDp, weight)
            } else {
                LinearLayout.LayoutParams(if (widthDp > 0) ui.dp(widthDp) else ViewGroup.LayoutParams.WRAP_CONTENT, heightDp)
            }
            val direction = when (label) { "▲" -> 1; "▼" -> 2; else -> 0 }
            val bit = PadInput.bit(label)
            setOnTouchListener { v, event ->
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        // A finger that slips a little must not scroll the page and cancel the press.
                        v.parent?.requestDisallowInterceptTouchEvent(true)
                        if (!isPaused.get()) { pad.button(v, bit, true); showInput() }
                        directions.getAndUpdate { it or direction }
                        v.isPressed = true
                        v.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                        true
                    }
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                        directions.getAndUpdate { it and direction.inv() }
                        pad.button(v, bit, false)
                        v.isPressed = false
                        true
                    }
                    else -> false
                }
            }
        }
    }

    private fun launchSession(file: File?, id: String, title: String, mode: String) {
        val drift = id == "builtin:drift"
        directions.set(0)
        pad.clear()
        inputReport = null
        isStopped.set(false)
        isPaused.set(false)
        sessionFinished = false
        installKeysButton.visibility = View.GONE
        pauseButton.isEnabled = true
        pauseButton.text = if (activeId == "builtin:drift") "Pause" else "Pause"
        stopButton.isEnabled = true
        restartButton.isEnabled = true
        updateStatusBadge("RUNNING", Color.rgb(44, 92, 66))
        subtitleText.text = "Executing $mode program…"
        output.text = ""

        viewportView.programTitle = title
        viewportView.isPaused = false
        viewportView.statusText = "RUNNING"
        currentFramesPresented = 0L
        viewportView.framesPresented = 0L
        viewportView.guestHeadline = ""
        viewportView.postInvalidate()
        statsView.show(GuestProgress.Stats(state = "RUNNING"), false)

        AppLog.i("ProgramActivity", "Starting program session: title='$title', mode=$mode, file=${file?.absolutePath}")

        if (worker.isShutdown || isFinishing || isDestroyed) {
            AppLog.w("ProgramActivity", "Session start ignored: activity is finishing")
            return
        }
        worker.execute {
            if (isStopped.get()) return@execute
            var result = JSONObject()
            var attachedSurface: Surface? = null
            keyboardShown = 0L
            keyboardAnswers.clear()
            val watch = CallWatch()
            val watcher = startWatch(watch, android.os.Process.myTid())
            try {
                // Opening a program resets native callbacks. Bind the latest surface
                // on this worker after start, before the first guest step.
                surfaceNeedsUpdate.set(true)
                if (!drift) {
                    try { android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_DISPLAY) }
                    catch (e: Exception) { AppLog.w("ProgramActivity", "Thread priority refused: ${e.message}") }
                    NativePrograms.setCacheFile(File(cacheDir, "pipelines").absolutePath)
                    AppLog.i("ProgramActivity", "Host probe: ${String(NativePrograms.probeHost(), Charsets.UTF_8)}")
                    AppLog.i("ProgramActivity", "Bench: ${String(NativePrograms.bench(), Charsets.UTF_8)}")
                }
                val failedBefore = AppSettings.nativeFailed(this) == AppSettings.version(this)
                val direct = AppSettings.nativeCode(this) && !failedBefore
                if (!drift && AppSettings.nativeCode(this) && failedBefore) {
                    AppLog.w("ProgramActivity", "Direct execution is off for this session: it showed no picture the last time")
                    runOnUiThread { Toast.makeText(this, "Running the slow way: running the game directly showed no picture last time.", Toast.LENGTH_LONG).show() }
                }
                result = JSONObject(String(if (drift) NativePrograms.startDrift() else NativePrograms.start(requireNotNull(file).absolutePath, AppSettings.experimentalRendering(this), AppSettings.deviceDrawing(this), direct, AppSettings.checkDrawing(this)), Charsets.UTF_8))
                result.optString("nativeBenchmark").takeIf { it.isNotEmpty() }?.let {
                    AppLog.i("ProgramActivity", "Native benchmark: $it")
                }
                AppLog.i("ProgramActivity", "NativePrograms.start returned: ok=${result.optBoolean("ok")}, state=${result.optString("state")}")
                if (result.optBoolean("ok")) {
                    store.recordLaunch(id)
                    val isPackage = result.optBoolean("package")
                    // Until the first call returns and tells. It might not.
                    watch.native = direct && isPackage
                    var lastShow = 0L
                    val progress = GuestProgress()
                    var activeMs = 0L
                    var lastLog = 0L
                    var lastInstructionCount = 0L
                    var lastRateTime = 0L
                    var currentMips = 0.0
                    var lastLoggedOutput = ""
                    var previousTick = android.os.SystemClock.elapsedRealtime()
                    val frameTimes = GuestProgress.FrameTimes()
                    var frameRateTime = 0L
                    var frameRateCount = 0L
                    var millisPerFrame = 0L
                    var lastPressTotal = 0L
                    var lastGot = 0
                    var lastState = ""
                    var lastHeadline = ""
                    var frameRateInstructions = 0L
                    var instructionsPerFrame = 0L
                    var frameRateShown = 0L
                    var guestMillisPerFrame = 0L
                    val hints = if (isPackage) SpeedHints(this) else null
                    speedHints = hints

                    while (!isStopped.get()) {
                        // Background / User Pause wait loop
                        while (isPaused.get() && !isStopped.get()) {
                            synchronized(pauseLock) {
                                try {
                                    pauseLock.wait(200)
                                } catch (_: InterruptedException) {
                                }
                                previousTick = android.os.SystemClock.elapsedRealtime()
                            }
                        }
                        if (isStopped.get()) break

                        // Dynamically attach/detach native surface on worker thread
                        if (surfaceNeedsUpdate.getAndSet(false)) {
                            val nextSurface = pendingSurface.get()
                            if (nextSurface != attachedSurface) {
                                frameTimes.reset()
                                frameRateTime = 0L
                                millisPerFrame = 0L
                                instructionsPerFrame = 0L
                                guestMillisPerFrame = 0L
                                attachedSurface = nextSurface
                                try {
                                    NativePrograms.setSurface(nextSurface)
                                    AppLog.i("ProgramActivity", "Surface updated on worker: ${if (nextSurface != null) "attached" else "cleared"}")
                                } catch (t: Throwable) {
                                    AppLog.w("ProgramActivity", "Failed updating surface on worker: ${t.message}")
                                }
                            }
                        }

                        if (drift && attachedSurface == null) {
                            Thread.sleep(16)
                            continue
                        }
                        watch.since = android.os.SystemClock.elapsedRealtime()
                        val stepBytes = if (drift) NativePrograms.stepDrift(directions.get()) else if (isPackage) { sendInput(); sendKeyboard(); NativePrograms.runPackage(1 shl 26, 100) }
                            else NativePrograms.step(4096)
                        result = JSONObject(String(stepBytes, Charsets.UTF_8))
                        watch.since = 0L
                        watch.native = result.optBoolean("native")
                        watch.pictures = result.optLong("framesQueued")
                        pad.returned()
                        if (isPackage) followKeyboard(result.optLong("keyboard"))
                        val state = result.optString("state")

                        val tick = android.os.SystemClock.elapsedRealtime()
                        activeMs += tick - previousTick
                        previousTick = tick
                        val now = activeMs
                        val instructions = result.optLong("instructions")
                        if (now - lastRateTime >= 400) {
                            val deltaInst = instructions - lastInstructionCount
                            val deltaTime = (now - lastRateTime).coerceAtLeast(1)
                            currentMips = (deltaInst.toDouble() / deltaTime) / 1000.0
                            lastInstructionCount = instructions
                            lastRateTime = now
                        }
                        result.put("mips", currentMips)
                        val queuedNow = result.optLong("framesQueued")
                        val presented = result.optLong("frames")
                        frameTimes.sample(presented, now)
                        if (presented > 0 && (frameRateTime == 0L || presented < frameRateCount)) {
                            frameRateTime = now
                            frameRateCount = presented
                            frameRateShown = result.optLong("shownAtNs")
                            frameRateInstructions = instructions
                        } else if (now - frameRateTime >= 5000 && presented > frameRateCount) {
                            val newFrames = presented - frameRateCount
                            millisPerFrame = (now - frameRateTime) / newFrames
                            instructionsPerFrame = (instructions - frameRateInstructions) / newFrames
                            val shownAt = result.optLong("shownAtNs")
                            guestMillisPerFrame = (shownAt - frameRateShown) / newFrames / 1_000_000
                            frameRateInstructions = instructions
                            frameRateShown = shownAt
                            frameRateTime = now
                            frameRateCount = presented
                        }
                        result.put("millisPerFrame", millisPerFrame)
                        result.put("instructionsPerFrame", instructionsPerFrame)
                        hints?.pictures(queuedNow, now)
                        val got = result.optInt("inputLast")
                        val total = result.optLong("inputPresses") + result.optLong("inputTouches")
                        if (got != 0 && (total != lastPressTotal || got != lastGot)) {
                            AppLog.i("ProgramActivity", "Game got ${PadInput.names(got)} at frame ${queuedNow - result.optLong("inputLastAge")}")
                            lastPressTotal = total
                            lastGot = got
                        }

                        val survey = result.optString("survey")
                        if (survey.isNotEmpty()) {
                            AppLog.survey(survey, result.optLong("frames"))
                        }

                        val guestOutput = result.optString("output").trim()
                        if (guestOutput.isNotEmpty() && guestOutput != lastLoggedOutput) {
                            AppLog.i("ProgramActivity", "Guest diagnostic output: $guestOutput")
                            lastLoggedOutput = guestOutput
                        }

                        val changed = state != lastState
                        val terminal = state != "running" && state != "waiting"
                        val logDue = now - lastLog >= 2500 || changed
                        if (now - lastShow >= 150 || logDue || terminal) {
                            val svc = result.optLong("svcCount")
                            val ipc = result.optLong("ipcCount")
                            val gpu = result.optLong("gpuSubmits")
                            val queued = result.optLong("framesQueued")
                            progress.sample(now, svc, ipc, gpu, queued)
                            val draws = result.optLong("gpuDraws")
                            val rejected = result.optLong("gpuRejected")
                            val pending = result.optLong("framesPending")
                            val headline = progress.headline(now, state, result.optLong("framesFailed"),
                                result.optLong("framesSkipped"), draws, rejected, pending)
                            result.put("guestHeadline", headline)
                            result.put("stuck", pending > 0 && progress.quietSeconds(now) >= 10)
                            result.put("memoryMb", residentMb())
                            result.put("guestDetail", GuestProgress.detail(now, draws, rejected, queued,
                                result.optString("rejection"), result.optBoolean("experimental")))
                            if (headline != lastHeadline && result.optLong("frames") == 0L) {
                                AppLog.i("ProgramActivity", "$headline · ${result.optString("guestDetail")}")
                                lastHeadline = headline
                            }
                            show(result)
                            lastShow = now
                        }
                        lastState = state

                        if (logDue || terminal) {
                            val pc = result.optLong("pc")
                            val opcode = result.optLong("opcode")
                            val disasm = result.optString("disasm")
                            val sp = result.optLong("sp")
                            val lr = result.optLong("lr")
                            val r0 = result.optLong("r0")
                            val r1 = result.optLong("r1")
                            val frames = result.optLong("frames")
                            val svcCount = result.optLong("svcCount")
                            val lastSvc = result.optInt("lastSvc")
                            val lastSvcPc = result.optLong("lastSvcPc")
                            val ipcCount = result.optLong("ipcCount")
                            val lastIpcCmd = result.optLong("lastIpcCmd")
                            val outSummary = if (guestOutput.isNotEmpty()) " output='${guestOutput.replace("\n", " ").take(120)}'" else ""
                            val disasmSummary = if (disasm.isNotEmpty()) " [op=0x${java.lang.Long.toHexString(opcode)}: $disasm], lr=0x${java.lang.Long.toHexString(lr)}, sp=0x${java.lang.Long.toHexString(sp)}, x0=0x${java.lang.Long.toHexString(r0)}, x1=0x${java.lang.Long.toHexString(r1)}" else ""
                            AppLog.i(
                                "ProgramActivity",
                                "Guest execution: state=$state, native=${result.optBoolean("native")}, nativeNs=${result.optLong("nativeNs")}, inst=$instructions, pc=0x${java.lang.Long.toHexString(pc)}$disasmSummary, mips=${String.format(Locale.US, "%.1f", currentMips)}, svcs=$svcCount(last=0x${Integer.toHexString(lastSvc)}@0x${java.lang.Long.toHexString(lastSvcPc)}), ipcs=$ipcCount(service=${result.optString("lastIpcService")},lastCmd=$lastIpcCmd), activeMs=$now, quietSeconds=${progress.quietSeconds(now)}, gpuSubmits=${result.optLong("gpuSubmits")}, draws=${result.optLong("gpuDraws")}, clears=${result.optLong("gpuClears")}, rejected=${result.optLong("gpuRejected")}, rejection='${result.optString("rejection")}', experimental=${result.optBoolean("experimental")}, assumptions='${result.optString("assumptions")}', timings='${result.optString("timings")}', device='${result.optString("deviceDraws")}', input='mapped=${result.optInt("inputMappings")} presses=${result.optLong("inputPresses")} touches=${result.optLong("inputTouches")} now=${PadInput.names(result.optInt("inputButtons"))}', memoryMb=${residentMb()} (${residentParts()}), msPerFrame=$millisPerFrame, ${frameTimes.report()}, guestMsPerFrame=$guestMillisPerFrame, instPerFrame=$instructionsPerFrame, swapInterval=${result.optInt("swapInterval")}, pending=${result.optLong("framesPending")}, frames=$frames, queued=${result.optLong("framesQueued")}, resolved=${result.optLong("framesResolved")}, submitted=${result.optLong("framesSubmitted")}, skipped=${result.optLong("framesSkipped")}, failed=${result.optLong("framesFailed")}, firstIssue=${result.optString("firstDisplayIssue")}$outSummary"
                            )
                            lastLog = now
                        }

                        if (state != "running" && state != "waiting") {
                            // Completed, faulted, or hit limit
                            break
                        }

                        if (drift) Thread.sleep(90)
                        if (state == "waiting") {
                            // Yield briefly to let guest scheduler time advance
                            try { Thread.sleep(16) } catch (_: InterruptedException) {}
                        }
                    }
                }
                if (isStopped.get()) result.put("state", "stopped")
                val finalState = result.optString("state")
                AppLog.i("ProgramActivity", "Session finished: state=$finalState, instructions=${result.optLong("instructions")}, error='${result.optString("error")}'")
                if (finalState == "faulted" || finalState == "error") {
                    runOnUiThread { AppLog.copyErrorExcerpt(this@ProgramActivity) }
                }
                store.recordResult(id, when (finalState) {
                    "exited" -> "Exited normally"
                    "stopped" -> "Session stopped"
                    "waiting" -> "Stopped while waiting for guest events"
                    else -> "Needs more runtime support"
                })
            } catch (e: Exception) {
                AppLog.e("ProgramActivity", "Error executing program: ${e.message}", e)
                result = JSONObject().put("state", "error").put("error", e.message ?: "Could not run this program.")
                runOnUiThread { AppLog.copyErrorExcerpt(this@ProgramActivity) }
            } finally {
                watcher.interrupt()
                if (attachedSurface != null) {
                    try { NativePrograms.setSurface(null) } catch (_: Throwable) {}
                    attachedSurface = null
                }
                NativePrograms.stop()
                speedHints?.close()
                speedHints = null
                runOnUiThread { hideKeyboard() }
            }
            show(result, finished = true)
        }
    }

    private fun startWatch(watch: CallWatch, tid: Int) = Thread({
        try {
            while (true) {
                Thread.sleep(CallWatch.TICK_MS)
                watch.overdue(android.os.SystemClock.elapsedRealtime())?.let { millis ->
                    val doing = String(NativePrograms.activity(), Charsets.UTF_8)
                    // State, user time and system time of the worker: whether it computes or waits.
                    val cpu = try {
                        File("/proc/self/task/$tid/stat").readText().substringAfterLast(')').trim().split(' ').let { "${it[0]} user=${it[11]} system=${it[12]}" }
                    } catch (_: Exception) { "unknown" }
                    AppLog.w("ProgramActivity", "Engine call is running for ${millis / 1000} s: $doing, thread=$cpu, native=${watch.native}")
                }
                if (watch.failed(CallWatch.TICK_MS, isPaused.get())) {
                    AppSettings.setNativeFailed(this, AppSettings.version(this))
                    AppLog.w("ProgramActivity", "Direct execution showed no picture for a minute. The next start uses the interpreter.")
                }
            }
        } catch (_: InterruptedException) {
        }
    }, "engine-watch").apply { isDaemon = true; start() }

    /** UI thread only: what the game knows of the latest presses, without waiting for its next frame. */
    private fun showInput() {
        if (!::inputText.isInitialized || activeId == "builtin:drift") return
        val report = inputReport
        val (text, busy) = PadInput.status(
            pad.unsent() or (report?.optInt("inputWaiting") ?: 0), report?.optInt("inputButtons") ?: 0,
            report?.optInt("inputLast") ?: 0, report?.optLong("inputLastAge") ?: 0L, report?.optLong("millisPerFrame") ?: 0L
        )
        inputText.text = text
        inputText.setTextColor(if (busy) ui.accent else ui.muted)
    }

    private class KeyboardAnswer(val id: Long, val text: String?)

    /** Worker thread only. */
    private var speedHints: SpeedHints? = null

    private val keyboardAnswers = java.util.concurrent.ConcurrentLinkedQueue<KeyboardAnswer>()
    /** Worker thread only: the question last shown, 0 for none. */
    private var keyboardShown = 0L
    /** UI thread only. */
    private var keyboardDialog: AlertDialog? = null

    /** Worker thread only: hands typed texts to the game's keyboard. */
    private fun sendKeyboard() {
        while (true) {
            val answer = keyboardAnswers.poll() ?: return
            val reply = JSONObject(String(NativePrograms.answerKeyboard(answer.id, answer.text?.toByteArray(Charsets.UTF_8)), Charsets.UTF_8))
            if (reply.optBoolean("ok")) {
                AppLog.i("ProgramActivity", "Keyboard ${if (answer.text == null) "closed" else "text sent"}")
            } else {
                AppLog.i("ProgramActivity", "Keyboard answer refused: ${reply.optString("error")}")
                val json = keyboardQuestion() ?: continue
                if (json.optLong("id") == answer.id) showKeyboard(KeyboardQuestion.parse(json, reply.optString("error"), answer.text))
            }
        }
    }

    private fun keyboardQuestion() =
        JSONObject(String(NativePrograms.keyboard(), Charsets.UTF_8)).takeIf { it.optBoolean("ok") }

    /** Worker thread only: opens or closes the dialog when the game's keyboard does. */
    private fun followKeyboard(id: Long) {
        if (id == keyboardShown) return
        keyboardShown = id
        val json = if (id != 0L) keyboardQuestion() else null
        if (json != null) {
            AppLog.i("ProgramActivity", "Game opened its keyboard: maxLength=${json.optInt("maxLength")}, minLength=${json.optInt("minLength")}")
            showKeyboard(KeyboardQuestion.parse(json))
        } else {
            runOnUiThread { hideKeyboard() }
        }
    }

    private fun hideKeyboard() {
        keyboardDialog?.dismiss()
        keyboardDialog = null
    }

    private fun showKeyboard(question: KeyboardQuestion) = runOnUiThread {
        hideKeyboard()
        if (isDestroyed || isFinishing || isStopped.get()) return@runOnUiThread
        pad.clear()
        val field = android.widget.EditText(this).apply {
            inputType = question.inputType
            filters = arrayOf(android.text.InputFilter.LengthFilter(question.maxLength))
            setText(question.text)
            setSelection(text.length)
        }
        val box = FrameLayout(this).apply {
            setPadding(ui.dp(20), 0, ui.dp(20), 0)
            addView(field)
        }
        fun answer(text: String?) {
            keyboardDialog = null
            keyboardAnswers.add(KeyboardAnswer(question.id, text))
        }
        keyboardDialog = AlertDialog.Builder(this)
            .setTitle(question.title)
            .setMessage(question.details)
            .setView(box)
            .setPositiveButton(question.okText) { _, _ -> answer(field.text.toString()) }
            .setNegativeButton("Cancel") { _, _ -> answer(null) }
            .setOnCancelListener { answer(null) }
            .create().apply {
                // A stray tap next to the dialog must not discard the text.
                setCanceledOnTouchOutside(false)
                window?.setSoftInputMode(android.view.WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE)
                show()
            }
        field.requestFocus()
    }

    /** Worker thread only: hands the state collected since the last call to the guest. */
    private fun sendInput() {
        for (state in pad.take()) {
            val touch = state.touch
            val accepted = NativePrograms.setInput(
                state.buttons, state.left.x, state.left.y, state.right.x, state.right.y,
                touch != null, touch?.x ?: 0, touch?.y ?: 0
            )
            if (!accepted) AppLog.w("ProgramActivity", "Controller input refused: $state")
        }
    }

    override fun dispatchKeyEvent(event: android.view.KeyEvent): Boolean {
        val gamepad = event.isFromSource(android.view.InputDevice.SOURCE_GAMEPAD) ||
            event.isFromSource(android.view.InputDevice.SOURCE_JOYSTICK)
        val bit = if (gamepad) PadInput.bitForKey(event.keyCode) else 0
        if (bit == 0 || isPaused.get() || activeId == "builtin:drift") return super.dispatchKeyEvent(event)
        if (event.repeatCount == 0) {
            pad.button("key${event.deviceId}:${event.keyCode}", bit, event.action == android.view.KeyEvent.ACTION_DOWN)
        }
        return true
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        if (!event.isFromSource(android.view.InputDevice.SOURCE_JOYSTICK) || event.actionMasked != MotionEvent.ACTION_MOVE ||
            isPaused.get()) return super.onGenericMotionEvent(event)
        // Android's y axes point down, the console's point up.
        pad.stick(true, event.getAxisValue(MotionEvent.AXIS_X), -event.getAxisValue(MotionEvent.AXIS_Y))
        pad.stick(false, event.getAxisValue(MotionEvent.AXIS_Z), -event.getAxisValue(MotionEvent.AXIS_RZ))
        fun axis(name: String, label: String, value: Float) {
            val source = "axis${event.deviceId}:$name"
            pad.button(source, PadInput.bit(label), value > 0.5f)
        }
        val hatX = event.getAxisValue(MotionEvent.AXIS_HAT_X)
        val hatY = event.getAxisValue(MotionEvent.AXIS_HAT_Y)
        axis("left", "◀", -hatX); axis("right", "▶", hatX)
        axis("up", "▲", -hatY); axis("down", "▼", hatY)
        axis("zl", "ZL", maxOf(event.getAxisValue(MotionEvent.AXIS_LTRIGGER), event.getAxisValue(MotionEvent.AXIS_BRAKE)))
        axis("zr", "ZR", maxOf(event.getAxisValue(MotionEvent.AXIS_RTRIGGER), event.getAxisValue(MotionEvent.AXIS_GAS)))
        return true
    }

    /** Memory in use by the app, or -1. Large games can get it killed by Android. */
    private fun residentMb(): Long = try {
        File("/proc/self/status").useLines { lines ->
            lines.firstOrNull { it.startsWith("VmRSS:") }?.filter(Char::isDigit)?.toLong()?.div(1024) ?: -1
        }
    } catch (_: Exception) { -1 }

    /** The parts of that: the app's own, files, and shared, which the game's memory is. */
    private fun residentParts(): String = try {
        File("/proc/self/status").useLines { lines ->
            lines.filter { it.startsWith("Rss") }.joinToString(" ") { line ->
                val kb = line.filter(Char::isDigit).toLongOrNull() ?: 0
                "${line.substringBefore(':').removePrefix("Rss").lowercase(Locale.US)}=${kb / 1024}"
            }
        }
    } catch (_: Exception) { "" }

    private fun show(value: JSONObject, finished: Boolean = false) {
        val state = value.optString("state")
        currentStateStr = state
        val error = value.optString("error")
        lastErrorStr = error
        val text = value.optString("output")
        currentInstructions = value.optLong("instructions")
        currentPc = value.optLong("pc", 0L)
        currentCore = value.optInt("core", 0)
        currentMips = value.optDouble("mips", currentMips)
        currentFramesPresented = value.optLong("frames", currentFramesPresented)
        sessionFinished = finished

        val needsKeys = error.contains("prod.keys") || error.contains("decryption keys")

        runOnUiThread {
            if (!isDestroyed && !isFinishing) {
                val label = when (state) {
                    "exited" -> "Exited normally"
                    "stopped" -> "Session stopped"
                    "waiting" -> "Waiting for guest events"
                    "running" -> if (value.optBoolean("native")) "Running · Native ARM" else "Running · ${NumberFormat.getNumberInstance(Locale.US).format(currentInstructions)} inst"
                    "limit" -> "Execution limit reached"
                    else -> if (error.isNotEmpty()) "Execution halted" else "Homebrew ready"
                }

                subtitleText.text = if (activeId == "builtin:drift" && error.isEmpty() && text.isNotEmpty()) {
                    text
                } else if (error.isEmpty()) label else "$label: $error"

                if (finished) {
                    pauseButton.isEnabled = false
                    stopButton.isEnabled = false
                    val (badgeText, badgeColor) = when (state) {
                        "exited" -> (if (activeId == "builtin:drift") "GAME OVER" else "EXITED") to Color.rgb(44, 92, 66)
                        "stopped" -> "STOPPED" to Color.rgb(100, 110, 105)
                        "waiting" -> "WAITING" to Color.rgb(41, 128, 185)
                        else -> "ERROR" to Color.rgb(192, 57, 43)
                    }
                    updateStatusBadge(badgeText, badgeColor)
                    if (needsKeys) {
                        installKeysButton.visibility = View.VISIBLE
                        logSectionLayout.visibility = View.VISIBLE
                    }
                } else if (isPaused.get()) {
                    updateStatusBadge("PAUSED", Color.rgb(211, 84, 0))
                } else if (state == "waiting") {
                    updateStatusBadge("WAITING", Color.rgb(41, 128, 185))
                } else {
                    updateStatusBadge("RUNNING", Color.rgb(44, 92, 66))
                }

                output.text = if (text.isEmpty() && finished) {
                    "No program output."
                } else if (value.optBoolean("outputTruncated")) {
                    "$text\n… Output truncated."
                } else {
                    text
                }

                if (::inputText.isInitialized && value.has("inputButtons")) {
                    inputReport = value
                    showInput()
                }
                statsView.show(GuestProgress.Stats(
                    statusBadge.text.toString(), currentFramesPresented, value.optLong("millisPerFrame"), currentMips,
                    value.optLong("instructionsPerFrame"), value.optInt("swapInterval"), value.optLong("memoryMb", -1),
                    value.optLong("gpuDraws"), value.optLong("gpuRejected"), value.optBoolean("stuck"), value.optString("rejection"),
                    native = value.optBoolean("native")
                ), !finished && !isPaused.get())
                viewportView.framesPresented = currentFramesPresented
                viewportView.guestHeadline = value.optString("guestHeadline")
                viewportView.isPaused = isPaused.get()
                viewportView.statusText = if (finished) state.uppercase() else if (isPaused.get()) "PAUSED" else state.uppercase()
                viewportView.postInvalidate()
            }
        }
    }

    private fun updateStatusBadge(text: String, color: Int) {
        statusBadge.text = text
        statusBadge.background = GradientDrawable().apply {
            setColor(color)
            cornerRadius = ui.dp(12).toFloat()
        }
    }

    private fun pauseSession() {
        directions.set(0)
        pad.clear()
        if (!isStopped.get() && !sessionFinished && !isPaused.getAndSet(true)) {
            AppLog.i("ProgramActivity", "Session paused")
            runOnUiThread {
                pauseButton.text = if (activeId == "builtin:drift") "Resume" else "Resume"
                pauseButton.backgroundTintList = ColorStateList.valueOf(Color.rgb(39, 174, 96))
                updateStatusBadge("PAUSED", Color.rgb(211, 84, 0))
                statsView.working(false)
                viewportView.isPaused = true
                viewportView.statusText = "PAUSED"
                viewportView.postInvalidate()
            }
        }
    }

    private fun resumeSession() {
        if (!isStopped.get() && !sessionFinished && isPaused.getAndSet(false)) {
            AppLog.i("ProgramActivity", "Session resumed")
            synchronized(pauseLock) {
                pauseLock.notifyAll()
            }
            runOnUiThread {
                pauseButton.text = if (activeId == "builtin:drift") "Pause" else "Pause"
                pauseButton.backgroundTintList = ColorStateList.valueOf(ui.accent)
                updateStatusBadge("RUNNING", Color.rgb(44, 92, 66))
                statsView.working(true)
                viewportView.isPaused = false
                viewportView.statusText = "RUNNING"
                viewportView.postInvalidate()
            }
        }
    }

    private fun togglePause() {
        if (isPaused.get()) {
            resumeSession()
        } else {
            pauseSession()
        }
    }

    private fun stopSession() {
        isStopped.set(true)
        isPaused.set(false)
        synchronized(pauseLock) {
            pauseLock.notifyAll()
        }
        pauseButton.isEnabled = false
        stopButton.isEnabled = false
        updateStatusBadge("STOPPED", Color.rgb(100, 110, 105))
        statsView.working(false)
        viewportView.isPaused = false
        viewportView.statusText = "STOPPED"
        viewportView.postInvalidate()
    }

    private fun restartSession() {
        stopSession()
        val file = activeFile
        restartButton.isEnabled = false
        // Let the previous worker stop before clearing its stop flag.
        worker.execute {
            runOnUiThread {
                if (!isDestroyed && !isFinishing && (file != null || activeId == "builtin:drift")) {
                    launchSession(file, activeId, activeTitle, activeMode)
                }
            }
        }
    }

    override fun onPause() {
        super.onPause()
        // Gracefully pause session when app is backgrounded; do NOT terminate or lose state!
        pauseSession()
    }

    override fun onResume() {
        super.onResume()
        // Keep paused status until the user explicitly resumes, updating UI to show Resume option
        if (isPaused.get()) {
            pauseButton.text = if (activeId == "builtin:drift") "Resume" else "Resume"
            pauseButton.backgroundTintList = ColorStateList.valueOf(Color.rgb(39, 174, 96))
            updateStatusBadge("PAUSED", Color.rgb(211, 84, 0))
            viewportView.isPaused = true
            viewportView.statusText = "PAUSED"
            viewportView.postInvalidate()
        }
    }

    override fun onDestroy() {
        stopSession()
        hideKeyboard()
        worker.shutdown()
        super.onDestroy()
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_PROD_KEYS && resultCode == RESULT_OK && data?.data != null) {
            val (ok, msg) = KeyManager.installFromUri(this, data.data!!, false)
            if (ok) {
                val f = activeFile
                if (f != null) {
                    launchSession(f, activeId, f.name, "package")
                }
            } else {
                AlertDialog.Builder(this)
                    .setTitle("Key Installation Failed")
                    .setMessage(msg)
                    .setPositiveButton("OK", null)
                    .show()
            }
        }
    }

    /**
     * 16:9 Aspect Ratio Native Vulkan Presentation View.
     * Backed by an ANativeWindow swapchain displaying real guest framebuffers.
     */
    class GameTextureView(context: Context) : TextureView(context) {
        init {
            outlineProvider = object : ViewOutlineProvider() {
                override fun getOutline(view: View, outline: Outline) {
                    outline.setRoundRect(0, 0, view.width, view.height, 24f)
                }
            }
            clipToOutline = true
        }

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val width = MeasureSpec.getSize(widthMeasureSpec)
            val heightFromWidth = (width * 9) / 16
            val heightMode = MeasureSpec.getMode(heightMeasureSpec)
            val heightSize = MeasureSpec.getSize(heightMeasureSpec)
            val finalHeight = if (heightMode == MeasureSpec.EXACTLY) {
                heightSize
            } else if (heightMode == MeasureSpec.AT_MOST) {
                minOf(heightFromWidth, heightSize)
            } else {
                heightFromWidth
            }
            setMeasuredDimension(width, finalHeight)
        }
    }

    /**
     * 16:9 Aspect Ratio Display Viewport Overlay.
     * Overlays bezel stroke, standby screen, and interactive Pause overlay
     * on top of the native Vulkan presentation swapchain.
     */
    class GameViewportView(context: Context) : View(context) {
        var onResumeRequested: (() -> Unit)? = null
        /** Finger position inside the game picture, 0 to 1 from the top left. */
        var onGameTouch: ((Float, Float) -> Unit)? = null
        var onGameTouchEnd: (() -> Unit)? = null

        var framesPresented: Long = 0
        var guestHeadline = ""
        var statusText: String = "READY"
        var isPaused: Boolean = false
        var programTitle: String = ""

        private val backgroundPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.rgb(10, 14, 20)
        }
        private val bezelPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            strokeWidth = 3f
            color = Color.rgb(31, 41, 55)
        }
        private val scanlinePaint = Paint().apply {
            color = Color.argb(18, 0, 0, 0)
            strokeWidth = 2f
        }
        private val gridPaint = Paint().apply {
            color = Color.argb(12, 52, 152, 219)
            strokeWidth = 1f
        }
        private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.rgb(230, 235, 240)
            typeface = Typeface.MONOSPACE
        }
        private val overlayPaint = Paint().apply {
            color = Color.argb(210, 5, 8, 14)
        }
        private val resumeBtnPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.rgb(39, 174, 96)
        }

        private val resumeRect = RectF()

        init {
            contentDescription = "Switch Emulator Display Viewport"
        }

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val width = MeasureSpec.getSize(widthMeasureSpec)
            val heightFromWidth = (width * 9) / 16
            val heightMode = MeasureSpec.getMode(heightMeasureSpec)
            val heightSize = MeasureSpec.getSize(heightMeasureSpec)
            val finalHeight = if (heightMode == MeasureSpec.EXACTLY) {
                heightSize
            } else if (heightMode == MeasureSpec.AT_MOST) {
                minOf(heightFromWidth, heightSize)
            } else {
                heightFromWidth
            }
            setMeasuredDimension(width, finalHeight)
        }

        override fun onDraw(canvas: Canvas) {
            super.onDraw(canvas)
            val w = width.toFloat()
            val h = height.toFloat()
            val cornerRadius = 24f

            val rect = RectF(0f, 0f, w, h)
            val path = Path().apply { addRoundRect(rect, cornerRadius, cornerRadius, Path.Direction.CW) }
            canvas.clipPath(path)

            // When no frames have presented yet, draw dark standby / boot background
            if (framesPresented == 0L || statusText == "READY" || statusText == "STOPPED") {
                canvas.drawRect(rect, backgroundPaint)

                // Subtle grid pattern
                val step = 40f
                var x = step
                while (x < w) {
                    canvas.drawLine(x, 0f, x, h, gridPaint)
                    x += step
                }
                var y = step
                while (y < h) {
                    canvas.drawLine(0f, y, w, y, gridPaint)
                    y += step
                }

                // Scanline effect
                var sY = 0f
                while (sY < h) {
                    canvas.drawLine(0f, sY, w, sY, scanlinePaint)
                    sY += 4f
                }

                // Central Ready / Standby / Boot text
                textPaint.textSize = h * 0.07f
                textPaint.typeface = Typeface.DEFAULT_BOLD
                val msg = if (statusText == "STOPPED") {
                    "SESSION STOPPED"
                } else if (isPaused) {
                    "SESSION PAUSED"
                } else if (guestHeadline.isNotEmpty()) {
                    guestHeadline
                } else {
                    "READY TO PLAY"
                }
                val msgW = textPaint.measureText(msg)
                canvas.drawText(msg, (w - msgW) / 2f, h * 0.52f, textPaint)
            }

            // Outer Bezel Stroke
            canvas.drawRoundRect(rect, cornerRadius, cornerRadius, bezelPaint)

            // Frosted Pause Overlay with Centered "▶ RESUME" Button
            if (isPaused) {
                canvas.drawRect(rect, overlayPaint)

                textPaint.textSize = h * 0.12f
                textPaint.typeface = Typeface.DEFAULT_BOLD
                val pauseTitle = "⏸  PAUSED"
                val pTitleW = textPaint.measureText(pauseTitle)
                canvas.drawText(pauseTitle, (w - pTitleW) / 2f, h * 0.40f, textPaint)

                // Large Glowing Resume Button
                val btnW = w * 0.44f
                val btnH = h * 0.22f
                val btnL = (w - btnW) / 2f
                val btnT = h * 0.52f
                resumeRect.set(btnL, btnT, btnL + btnW, btnT + btnH)

                canvas.drawRoundRect(resumeRect, 16f, 16f, resumeBtnPaint)

                textPaint.textSize = h * 0.085f
                val resumeText = "▶  RESUME"
                val rTextW = textPaint.measureText(resumeText)
                canvas.drawText(resumeText, btnL + (btnW - rTextW) / 2f, btnT + btnH * 0.64f, textPaint)
            }
        }

        override fun onTouchEvent(event: MotionEvent): Boolean {
            if (isPaused && event.action == MotionEvent.ACTION_UP) {
                performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                onResumeRequested?.invoke()
                return true
            }
            val touch = onGameTouch
            if (!isPaused && touch != null && width > 0 && height > 0) {
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> touch(event.x / width, event.y / height)
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> onGameTouchEnd?.invoke()
                }
                return true
            }
            return super.onTouchEvent(event)
        }
    }

    /** Round on-screen analog stick. Reports -1 to 1 with right and up positive. */
    class StickView(context: Context) : View(context) {
        var onMove: ((Float, Float) -> Unit)? = null
        private var knobX = 0f
        private var knobY = 0f
        private val base = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.rgb(226, 232, 224) }
        private val knob = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.rgb(120, 140, 126) }

        override fun onDraw(canvas: Canvas) {
            val r = minOf(width, height) / 2f
            canvas.drawCircle(width / 2f, height / 2f, r, base)
            canvas.drawCircle(width / 2f + knobX * r * 0.55f, height / 2f - knobY * r * 0.55f, r * 0.42f, knob)
        }

        override fun onTouchEvent(event: MotionEvent): Boolean {
            val r = minOf(width, height) / 2f
            if (r <= 0f) return false
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> {
                    parent?.requestDisallowInterceptTouchEvent(true)
                    val x = (event.x - width / 2f) / (r * 0.7f)
                    val y = (height / 2f - event.y) / (r * 0.7f)
                    val scale = 1f / maxOf(1f, kotlin.math.hypot(x, y))
                    move(x * scale, y * scale)
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> move(0f, 0f)
            }
            return true
        }

        private fun move(x: Float, y: Float) {
            knobX = x
            knobY = y
            onMove?.invoke(x, y)
            invalidate()
        }
    }
}
