package social.waddle.android.feature.rooms

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import social.waddle.android.R
import social.waddle.android.theme.Waddle

/**
 * Asks for a room's password (XEP-0045 §7.2.1) after the room refused the
 * join. The field is masked; [wrongPassword] shows an inline error under
 * it when the password sent last time was refused.
 */
@Composable
fun RoomPasswordDialog(wrongPassword: Boolean, onSubmit: (password: String) -> Unit, onDismiss: () -> Unit) {
    var password by rememberSaveable { mutableStateOf("") }
    val submit = { if (password.isNotEmpty()) onSubmit(password) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = stringResource(R.string.room_password_title),
                modifier = Modifier.semantics { heading() },
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(Waddle.space.sm)) {
                Text(
                    text = stringResource(R.string.room_password_body),
                    style = MaterialTheme.typography.bodyMedium,
                    color = Waddle.colors.fgMuted,
                )
                RoomPasswordField(
                    password = password,
                    onPasswordChange = { password = it },
                    isError = wrongPassword,
                    onGo = submit,
                )
            }
        },
        confirmButton = {
            TextButton(
                onClick = submit,
                enabled = password.isNotEmpty(),
                modifier = Modifier.testTag(RoomPasswordTestTags.SUBMIT),
            ) {
                Text(text = stringResource(R.string.room_password_submit))
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(text = stringResource(R.string.action_cancel))
            }
        },
    )
}

/** The masked password field, with the wrong-password error when [isError]. */
@Composable
fun RoomPasswordField(
    password: String,
    onPasswordChange: (String) -> Unit,
    isError: Boolean,
    onGo: () -> Unit,
    enabled: Boolean = true,
) {
    OutlinedTextField(
        value = password,
        onValueChange = onPasswordChange,
        label = { Text(text = stringResource(R.string.room_password_label)) },
        singleLine = true,
        enabled = enabled,
        isError = isError,
        supportingText = if (isError) {
            { Text(text = stringResource(R.string.room_password_wrong)) }
        } else {
            null
        },
        visualTransformation = PasswordVisualTransformation(),
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, imeAction = ImeAction.Go),
        keyboardActions = KeyboardActions(onGo = { onGo() }),
        modifier = Modifier
            .fillMaxWidth()
            .testTag(RoomPasswordTestTags.FIELD),
    )
}

/** Semantics tags shared with instrumented tests. */
object RoomPasswordTestTags {
    const val FIELD = "room-password-field"
    const val SUBMIT = "room-password-submit"
}
