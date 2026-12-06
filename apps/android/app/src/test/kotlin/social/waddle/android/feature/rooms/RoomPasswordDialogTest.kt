package social.waddle.android.feature.rooms

import android.app.Application
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTextInput
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config
import social.waddle.android.client.prefs.ThemeMode
import social.waddle.android.theme.WaddleTheme

/** The room password prompt: masked input, a submit only with something typed, an inline wrong-password error. */
@RunWith(AndroidJUnit4::class)
@Config(sdk = [35], qualifiers = "w411dp-h891dp-xxhdpi", application = Application::class)
class RoomPasswordDialogTest {
    @get:Rule
    val compose = createComposeRule()

    @Test
    fun `typing a password enables Join and submits it`() {
        val submitted = mutableListOf<String>()
        compose.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordDialog(wrongPassword = false, onSubmit = { submitted += it }, onDismiss = {})
            }
        }

        compose.onNodeWithTag(RoomPasswordTestTags.SUBMIT).assertIsNotEnabled()
        compose.onNodeWithTag(RoomPasswordTestTags.FIELD).performTextInput("hunter2")
        // Masked: the typed characters are not shown as text.
        compose.onNodeWithText("hunter2").assertDoesNotExist()
        compose.onNodeWithTag(RoomPasswordTestTags.SUBMIT).assertIsEnabled().performClick()

        compose.runOnIdle { assertEquals(listOf("hunter2"), submitted) }
    }

    @Test
    fun `a refused password shows the inline error`() {
        compose.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordDialog(wrongPassword = true, onSubmit = {}, onDismiss = {})
            }
        }

        compose.onNodeWithText("That password was not accepted.").assertExists()
    }

    @Test
    fun `no error is shown before a password has been refused`() {
        compose.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordDialog(wrongPassword = false, onSubmit = {}, onDismiss = {})
            }
        }

        compose.onNodeWithText("That password was not accepted.").assertDoesNotExist()
    }
}
