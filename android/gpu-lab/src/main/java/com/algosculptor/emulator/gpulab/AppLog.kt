package com.algosculptor.emulator.gpulab

import android.app.Activity
import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.os.Build
import android.util.Log
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.io.BufferedReader
import java.io.File
import java.io.FileWriter
import java.io.InputStreamReader
import java.io.PrintWriter
import java.io.RandomAccessFile
import java.io.StringWriter
import java.text.SimpleDateFormat
import java.util.ArrayDeque
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors

/**
 * Thread-safe logging, crash-capture, and diagnostic export utility.
 * Captures in-memory and persistent logs so users can inspect and share logs when something goes wrong.
 */
object AppLog {
    private const val TAG = "Emulator"
    private const val MAX_MEMORY_LINES = 1000
    private const val MAX_LOG_FILE_BYTES = 512 * 1024L
    // Shared as one text extra: Android refuses transactions near 1 MiB, at two bytes per character.
    private const val MAX_RECENT_CHARS = 180 * 1024
    private const val MAX_EARLIER_CHARS = 60 * 1024

    private const val MAX_SURVEY_CHARS = 200 * 1024

    private val ringBuffer = ArrayDeque<String>()
    /** The last light survey, which is long and replaces the one before. */
    @Volatile private var lastSurvey = ""
    private val diskExecutor = Executors.newSingleThreadExecutor()
    private val timeFormat = SimpleDateFormat("yyyy-MM-dd HH:mm:ss.SSS", Locale.US)

    private var logDir: File? = null
    private var logFile: File? = null
    private var crashFile: File? = null
    /** End of the saved log when this app process started. */
    private var earlierEnd = 0L
    private var initialized = false

    fun init(app: Context) {
        if (initialized) return
        initialized = true

        val dir = File(app.filesDir, "logs").apply { mkdirs() }
        logDir = dir
        logFile = File(dir, "emulator.log")
        crashFile = File(dir, "last-crash.txt")

        // Rotate log file if it exceeds size limit
        try {
            if (logFile?.exists() == true && (logFile?.length() ?: 0L) > MAX_LOG_FILE_BYTES) {
                val old = File(dir, "emulator.log.old")
                old.delete()
                logFile?.renameTo(old)
                logFile = File(dir, "emulator.log")
            }
        } catch (_: Exception) { }
        earlierEnd = logFile?.length() ?: 0L

        // Setup global uncaught crash handler
        val previousHandler = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, throwable ->
            try {
                recordCrash(thread, throwable)
            } catch (_: Exception) { }
            previousHandler?.uncaughtException(thread, throwable)
        }

        i("System", "=== Emulator Started ===")
        try {
            val pInfo = app.packageManager.getPackageInfo(app.packageName, 0)
            val vName = pInfo.versionName
            val vCode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) pInfo.longVersionCode else @Suppress("DEPRECATION") pInfo.versionCode.toLong()
            i("System", "App Version: $vName (code $vCode)")
        } catch (_: Exception) { }
        i("System", "Device: ${Build.MANUFACTURER} ${Build.MODEL} (${Build.DEVICE})")
        i("System", "Hardware: ${Build.HARDWARE}, SoC: ${if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) Build.SOC_MODEL else "unknown"}")
        i("System", "Android: ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})")
        i("System", "Supported ABIs: ${Build.SUPPORTED_ABIS.joinToString(", ")}")
    }

    private fun append(level: String, tag: String, message: String, tr: Throwable? = null) {
        val timestamp = timeFormat.format(Date())
        val trace = tr?.let {
            val sw = StringWriter()
            it.printStackTrace(PrintWriter(sw))
            "\n" + sw.toString().trimEnd()
        } ?: ""
        val entry = "[$timestamp] [$level] [$tag] $message$trace"

        synchronized(ringBuffer) {
            if (ringBuffer.size >= MAX_MEMORY_LINES) {
                ringBuffer.pollFirst()
            }
            ringBuffer.addLast(entry)
        }

        diskExecutor.execute {
            try {
                logFile?.let { file ->
                    FileWriter(file, true).use { writer ->
                        writer.append(entry).append('\n')
                    }
                }
            } catch (_: Exception) { }
        }
    }

    /** The next [lines] of a survey. The first ones of another start over. */
    fun survey(lines: String, picture: Long) {
        if (lines.startsWith("begin")) {
            lastSurvey = "Taken at ${timeFormat.format(Date())}, before picture $picture\n"
            i("Survey", "Light survey at picture $picture")
        }
        if (lastSurvey.length + lines.length <= MAX_SURVEY_CHARS) lastSurvey += lines
    }

    fun d(tag: String, message: String) {
        Log.d(tag, message)
        append("DEBUG", tag, message)
    }

    fun i(tag: String, message: String) {
        Log.i(tag, message)
        append("INFO", tag, message)
    }

    fun w(tag: String, message: String, tr: Throwable? = null) {
        if (tr != null) Log.w(tag, message, tr) else Log.w(tag, message)
        append("WARN", tag, message, tr)
    }

    fun e(tag: String, message: String, tr: Throwable? = null) {
        if (tr != null) Log.e(tag, message, tr) else Log.e(tag, message)
        append("ERROR", tag, message, tr)
    }

    private fun recordCrash(thread: Thread, throwable: Throwable) {
        val sw = StringWriter()
        val pw = PrintWriter(sw)
        throwable.printStackTrace(pw)
        val stackTrace = sw.toString()

        val text = buildString {
            append("=== FATAL UNCAUGHT EXCEPTION ===\n")
            append("Timestamp: ${timeFormat.format(Date())}\n")
            append("Thread: ${thread.name} (id: ${thread.id})\n")
            append("Exception: ${throwable.javaClass.name}: ${throwable.message}\n\n")
            append(stackTrace)
        }

        e("CrashHandler", "Uncaught crash on thread ${thread.name}: ${throwable.message}", throwable)

        try {
            crashFile?.let { file ->
                file.writeText(text, Charsets.UTF_8)
            }
        } catch (_: Exception) { }
    }

    private fun collectLogcat(): String = try {
        val process = Runtime.getRuntime().exec(arrayOf("logcat", "-d", "-v", "time", "-t", "200", "-s", "Emulator:V", "AndroidRuntime:E", "*:S"))
        BufferedReader(InputStreamReader(process.inputStream)).use { reader ->
            val sb = java.lang.StringBuilder()
            var line = reader.readLine()
            while (line != null) {
                sb.append(line).append('\n')
                line = reader.readLine()
            }
            sb.toString()
        }
    } catch (_: Exception) {
        "Logcat capture unavailable."
    }

    /** The newest whole [lines] that fit in [maxChars], in their original order. */
    internal fun newestLines(lines: List<String>, maxChars: Int): List<String> {
        var left = maxChars
        return lines.takeLastWhile { line ->
            left -= line.length + 1
            left >= 0
        }
    }

    private fun earlierLog(): String = try {
        val current = logFile?.takeIf { earlierEnd > 0L }
        val file = current ?: logDir?.let { File(it, "emulator.log.old") }?.takeIf { it.exists() }
        if (file == null) "" else {
            val end = if (current != null) earlierEnd else file.length()
            val start = (end - MAX_EARLIER_CHARS).coerceAtLeast(0L)
            val bytes = ByteArray((end - start).toInt())
            RandomAccessFile(file, "r").use { it.seek(start); it.readFully(bytes) }
            val text = String(bytes, Charsets.UTF_8)
            // A cut in the middle of the file leaves a partial first line.
            if (start > 0L) text.substringAfter('\n', "") else text
        }
    } catch (_: Exception) { "" }

    fun buildDiagnosticLog(context: Context): String = buildString {
        append("=== EMULATOR DIAGNOSTIC & LOG REPORT ===\n")
        append("Captured at: ${timeFormat.format(Date())}\n")
        try {
            val pInfo = context.packageManager.getPackageInfo(context.packageName, 0)
            val vName = pInfo.versionName
            val vCode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) pInfo.longVersionCode else @Suppress("DEPRECATION") pInfo.versionCode.toLong()
            append("App Version: $vName (code $vCode)\n")
        } catch (_: Exception) { }
        append("Device: ${Build.MANUFACTURER} ${Build.MODEL} (${Build.DEVICE})\n")
        append("Hardware: ${Build.HARDWARE}, SoC: ${if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) Build.SOC_MODEL else "unknown"}\n")
        append("Android OS: ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})\n")
        append("Supported ABIs: ${Build.SUPPORTED_ABIS.joinToString(", ")}\n")
        val rt = Runtime.getRuntime()
        append("JVM Memory: free=${rt.freeMemory() / 1024} KiB, total=${rt.totalMemory() / 1024} KiB, max=${rt.maxMemory() / 1024} KiB\n\n")

        // Crash history if present
        try {
            if (crashFile?.exists() == true) {
                val crashText = crashFile?.readText(Charsets.UTF_8) ?: ""
                val lastMod = crashFile?.lastModified() ?: 0L
                val lastModStr = if (lastMod > 0L) timeFormat.format(Date(lastMod)) else "unknown"
                if (crashText.isNotEmpty()) {
                    append("--- HISTORICAL CRASH REPORT (prior session: $lastModStr) ---\n")
                    append("Note: The following crash occurred in a previous run. If the current session started after this timestamp, it is running normally.\n")
                    append(crashText.trimEnd())
                    append("\n\n")
                }
            }
        } catch (_: Exception) { }

        // Saved lines from before this app start, so a forgotten report is not lost
        val earlier = earlierLog()
        if (earlier.isNotEmpty()) {
            append("--- EARLIER APP RUNS (saved log) ---\n")
            append(earlier)
            append("\n")
        }

        if (lastSurvey.isNotEmpty()) {
            append("--- LIGHT SURVEY (last one) ---\n")
            append(lastSurvey.trimEnd())
            append("\n\n")
        }

        // In-memory event logs
        append("--- RECENT EVENT LOGS ---\n")
        val memoryLines = synchronized(ringBuffer) { ringBuffer.toList() }
        if (memoryLines.isEmpty()) {
            append("(No recorded event logs)\n")
        } else {
            val kept = newestLines(memoryLines, MAX_RECENT_CHARS)
            if (kept.size < memoryLines.size) append("(${memoryLines.size - kept.size} older lines left out)\n")
            kept.forEach { append(it).append('\n') }
        }
        append("\n")

        // Native / System logcat
        append("--- SYSTEM LOGCAT (recent) ---\n")
        append(collectLogcat().trimEnd())
        append("\n=== END OF REPORT ===\n")
    }

    /** Compact error excerpt that fits Android's clipboard (Binder ~1 MB limit, many IMEs truncate far lower). */
    fun buildErrorExcerpt(context: Context, maxLines: Int = 120, maxChars: Int = 48 * 1024): String {
        val header = buildString {
            append("=== EMULATOR ERROR EXCERPT ===\n")
            append("Captured at: ${timeFormat.format(Date())}\n")
            try {
                val pInfo = context.packageManager.getPackageInfo(context.packageName, 0)
                val vCode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) pInfo.longVersionCode else @Suppress("DEPRECATION") pInfo.versionCode.toLong()
                append("App Version: ${pInfo.versionName} (code $vCode)\n")
            } catch (_: Exception) { }
            append("Device: ${Build.MANUFACTURER} ${Build.MODEL}, Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})\n")
        }
        val lines = synchronized(ringBuffer) { ringBuffer.toList() }.takeLast(maxLines)
        // Keep the newest lines (the fault) when trimming to the char budget.
        val kept = ArrayDeque<String>()
        var budget = maxChars - header.length - 64
        for (line in lines.asReversed()) {
            if (line.length + 1 > budget) break
            budget -= line.length + 1
            kept.addFirst(line)
        }
        return buildString {
            append(header)
            append("--- LAST ${kept.size} EVENT LOG LINES ---\n")
            kept.forEach { append(it).append('\n') }
            append("=== END OF EXCERPT ===\n")
        }
    }

    fun copyErrorExcerpt(activity: Activity, toast: Boolean = true) {
        try {
            val text = buildErrorExcerpt(activity)
            activity.getSystemService(ClipboardManager::class.java)
                .setPrimaryClip(ClipData.newPlainText("Emulator error excerpt", text))
            if (toast) Toast.makeText(activity, "Error excerpt copied (${text.length / 1024} KiB)", Toast.LENGTH_SHORT).show()
        } catch (e: Exception) {
            w("AppLog", "Could not copy error excerpt: ${e.message}")
        }
    }

    fun shareLogs(activity: Activity) {
        val report = buildDiagnosticLog(activity)
        val intent = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_SUBJECT, "Emulator Logs - ${Build.MODEL}")
            putExtra(Intent.EXTRA_TEXT, report)
        }
        activity.startActivity(Intent.createChooser(intent, "Share emulator logs"))
    }

    fun showLogDialog(activity: Activity) {
        val report = buildDiagnosticLog(activity)
        val ui = AppUi(activity)
        val dp = { v: Int -> (v * activity.resources.displayMetrics.density).toInt() }

        val root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(16), dp(16), dp(16))
        }

        if (crashFile?.exists() == true) {
            val clearCrashButton = Button(activity).apply {
                text = "🗑 Clear Saved Crash Log"
                textSize = 12f
                isAllCaps = false
                setTextColor(Color.rgb(180, 40, 40))
                setOnClickListener {
                    try {
                        crashFile?.delete()
                        Toast.makeText(activity, "Saved crash log cleared", Toast.LENGTH_SHORT).show()
                        isEnabled = false
                        text = "Saved Crash Log Cleared"
                    } catch (_: Exception) {}
                }
            }
            root.addView(clearCrashButton)
            val spacer = View(activity).apply {
                layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(8))
            }
            root.addView(spacer)
        }

        val textView = TextView(activity).apply {
            text = report
            textSize = 12f
            typeface = Typeface.MONOSPACE
            setTextColor(ui.ink)
            setTextIsSelectable(true)
        }

        val scroll = ScrollView(activity).apply {
            addView(textView)
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(340))
        }
        root.addView(scroll)

        AlertDialog.Builder(activity)
            .setTitle("Emulator Runtime Logs")
            .setView(root)
            .setPositiveButton("Share logs") { _, _ ->
                shareLogs(activity)
            }
            .setNeutralButton("Copy to clipboard") { _, _ ->
                val cm = activity.getSystemService(ClipboardManager::class.java)
                cm.setPrimaryClip(ClipData.newPlainText("Emulator logs", report))
                Toast.makeText(activity, "Logs copied to clipboard", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("Copy error tail") { _, _ ->
                copyErrorExcerpt(activity)
            }
            .show()
    }
}
