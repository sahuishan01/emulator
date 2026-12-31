package com.algosculptor.emulator.gpulab

import android.text.InputType
import org.json.JSONObject

/** What the game's software keyboard asks for. The typed text itself is never logged. */
internal data class KeyboardQuestion(
    val id: Long,
    val title: String,
    val details: String,
    val okText: String,
    val text: String,
    val maxLength: Int,
    val inputType: Int
) {
    companion object {
        /** [problem] is why the last answer to the same question was refused. */
        fun parse(json: JSONObject, problem: String = "", typed: String? = null): KeyboardQuestion {
            fun text(name: String) = json.optString(name).trim()
            val numeric = json.optBoolean("numeric")
            val password = json.optBoolean("password")
            val type = when {
                numeric && password -> InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD
                numeric -> InputType.TYPE_CLASS_NUMBER
                password -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
                json.optBoolean("multiLine") -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
                else -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            }
            val limit = json.optInt("maxLength", 500)
            val least = json.optInt("minLength")
            val length = if (least > 0) "$least to $limit characters" else "Up to $limit characters"
            return KeyboardQuestion(
                id = json.optLong("id"),
                title = text("header").ifEmpty { text("guide") }.ifEmpty { "The game asks for text" },
                details = listOf(problem, text("message"),
                    if (json.optBoolean("confirm")) "Press the button again to keep this text." else "",
                    text("sub"), length).filter(String::isNotEmpty).joinToString("\n"),
                okText = text("okText").ifEmpty { "OK" },
                text = typed ?: json.optString("text"),
                maxLength = limit,
                inputType = type
            )
        }
    }
}
