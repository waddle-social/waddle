package social.waddle.android.feature.rooms

import android.app.Application
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performTextInput
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config
import social.waddle.android.client.prefs.ThemeMode
import social.waddle.android.theme.WaddleTheme

/**
 * The masked password field and its wrong-password error. The dialog window
 * around it is covered on a device (androidTest), because a Robolectric
 * dialog window never reports idle.
 */
@RunWith(AndroidJUnit4::class)
@Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi", application = Application::class)
class RoomPasswordDialogTest {
    @get:Rule
    val compose = createComposeRule()

    @Test
    fun `typed characters reach the callback`() {
        val typed = mutableListOf<String>()
        compose.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordField(password = "", onPasswordChange = { typed += it }, isError = false, onGo = {})
            }
        }

        compose.onNodeWithTag(RoomPasswordTestTags.FIELD).performTextInput("hunter2")

        compose.runOnIdle { assertEquals(listOf("hunter2"), typed) }
    }

    @Test
    fun `a refused password shows the inline error`() {
        compose.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordField(password = "", onPasswordChange = {}, isError = true, onGo = {})
            }
        }

        compose.onNodeWithText("That password was not accepted.").assertExists()
    }

    @Test
    fun `no error is shown before a password has been refused`() {
        compose.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordField(password = "", onPasswordChange = {}, isError = false, onGo = {})
            }
        }

        compose.onNodeWithText("That password was not accepted.").assertDoesNotExist()
    }
}

