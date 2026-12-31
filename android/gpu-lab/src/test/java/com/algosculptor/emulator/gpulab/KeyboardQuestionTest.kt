package com.algosculptor.emulator.gpulab

import android.text.InputType
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyboardQuestionTest {
    private fun json() = JSONObject()
        .put("id", 3L).put("header", "Your name").put("sub", "Pick one").put("guide", "Name")
        .put("okText", "Done").put("text", "Tay").put("maxLength", 12).put("minLength", 1)

    @Test fun showsTheGamesOwnWordsAndLimits() {
        val question = KeyboardQuestion.parse(json())
        assertEquals(3L, question.id)
        assertEquals("Your name", question.title)
        assertEquals("Pick one\n1 to 12 characters", question.details)
        assertEquals("Done", question.okText)
        assertEquals("Tay", question.text)
        assertEquals(12, question.maxLength)
    }

    @Test fun fallsBackWhenTheGameGivesNoWords() {
        val question = KeyboardQuestion.parse(JSONObject().put("id", 1L).put("guide", "Name"))
        assertEquals("Name", question.title)
        assertEquals("OK", question.okText)
        assertEquals("Up to 500 characters", question.details)
        assertEquals("The game asks for text", KeyboardQuestion.parse(JSONObject()).title)
    }

    @Test fun aRefusedTextIsKeptWithTheReason() {
        val question = KeyboardQuestion.parse(json(), "The text is too short", "")
        assertEquals("", question.text)
        assertTrue(question.details.startsWith("The text is too short\n"))
        val confirm = KeyboardQuestion.parse(json().put("message", "Sure?").put("confirm", true))
        assertTrue(confirm.details.startsWith("Sure?\nPress the button again"))
    }

    @Test fun inputTypeFollowsTheKeyboardKind() {
        assertEquals(InputType.TYPE_CLASS_NUMBER, KeyboardQuestion.parse(json().put("numeric", true)).inputType)
        val password = KeyboardQuestion.parse(json().put("password", true)).inputType
        assertEquals(InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD, password)
    }
}
