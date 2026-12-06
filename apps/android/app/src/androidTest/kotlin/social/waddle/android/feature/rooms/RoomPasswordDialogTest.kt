package social.waddle.android.feature.rooms

import androidx.activity.ComponentActivity
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTextInput
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import social.waddle.android.client.prefs.ThemeMode
import social.waddle.android.theme.WaddleTheme

/** The room password prompt on a real device: masked field, Join, and the wrong-password error. */
@RunWith(AndroidJUnit4::class)
class RoomPasswordDialogTest {
    @get:Rule
    val composeRule = createAndroidComposeRule<ComponentActivity>()

    @Test
    fun passwordIsMaskedAndSubmitted() {
        val submitted = mutableListOf<String>()
        composeRule.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordDialog(wrongPassword = false, onSubmit = { submitted += it }, onDismiss = {})
            }
        }

        composeRule.onNodeWithTag(RoomPasswordTestTags.SUBMIT).assertIsNotEnabled()
        composeRule.onNodeWithTag(RoomPasswordTestTags.FIELD).performTextInput("hunter2")
        composeRule.onNodeWithText("hunter2").assertDoesNotExist()
        composeRule.onNodeWithTag(RoomPasswordTestTags.SUBMIT).assertIsEnabled().performClick()

        composeRule.runOnIdle { assertEquals(listOf("hunter2"), submitted) }
    }

    @Test
    fun wrongPasswordShowsInlineError() {
        composeRule.setContent {
            WaddleTheme(themeMode = ThemeMode.DAYLIGHT) {
                RoomPasswordDialog(wrongPassword = true, onSubmit = {}, onDismiss = {})
            }
        }

        composeRule.onNodeWithText("That password was not accepted.").assertExists()
    }
}
