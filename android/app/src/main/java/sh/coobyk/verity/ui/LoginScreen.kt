package sh.coobyk.verity.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.delay
import org.drinkless.tdlib.TdApi
import sh.coobyk.verity.data.AuthState

/**
 * First-run fallback when the build has no Telegram API credentials baked in.
 * The values are stored locally and used immediately.
 */
@Composable
fun CredentialsScreen(vm: AppViewModel) {
    val error by vm.credentialsError.collectAsStateWithLifecycle()
    val uriHandler = LocalUriHandler.current
    var apiId by remember { mutableStateOf("") }
    var apiHash by remember { mutableStateOf("") }

    Box(
        Modifier
            .fillMaxSize()
            .imePadding(),
        contentAlignment = Alignment.Center,
    ) {
        Column(
            Modifier
                .widthIn(max = 380.dp)
                .fillMaxWidth()
                .padding(horizontal = 28.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                "Verity",
                color = MainText,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
            )
            Spacer(Modifier.height(6.dp))
            Text(
                "Connect your Telegram API credentials",
                color = DimText,
                fontSize = 14.sp,
                textAlign = TextAlign.Center,
            )
            Spacer(Modifier.height(28.dp))

            LoginField(
                label = "API ID",
                placeholder = "1234567",
                value = apiId,
                onValueChange = { apiId = it.filter(Char::isDigit) },
                keyboardType = KeyboardType.Number,
                secret = false,
                enabled = true,
                imeAction = ImeAction.Next,
                onSubmit = {},
            )
            Spacer(Modifier.height(14.dp))
            LoginField(
                label = "API hash",
                placeholder = "32-character hex hash",
                value = apiHash,
                onValueChange = { apiHash = it.trim() },
                keyboardType = KeyboardType.Ascii,
                secret = false,
                enabled = true,
                imeAction = ImeAction.Done,
                autoFocus = false,
                onSubmit = {
                    if (apiId.isNotBlank() && apiHash.isNotBlank()) {
                        vm.saveCredentials(apiId, apiHash)
                    }
                },
            )

            val err = error
            if (err != null) {
                Spacer(Modifier.height(14.dp))
                ErrorCard(err)
            }
            Spacer(Modifier.height(14.dp))
            PrimaryButton(
                label = "Continue",
                busy = false,
                enabled = apiId.isNotBlank() && apiHash.isNotBlank(),
                onClick = { vm.saveCredentials(apiId, apiHash) },
            )
            Spacer(Modifier.height(8.dp))
            TextButton(onClick = { uriHandler.openUri("https://my.telegram.org") }) {
                Text(
                    "Open my.telegram.org",
                    color = MainText,
                    fontSize = 13.sp,
                )
            }
            Text(
                "Create an application under API development tools to get these. " +
                    "They stay on this device and are never uploaded.",
                color = DimText,
                fontSize = 12.sp,
                lineHeight = 17.sp,
                textAlign = TextAlign.Center,
            )
        }
    }
}

/** Telegram login via TDLib: phone → code → optional 2FA password. */
@Composable
fun LoginScreen(vm: AppViewModel) {
    val state by vm.auth.collectAsStateWithLifecycle()
    val error by vm.authError.collectAsStateWithLifecycle()
    val busy by vm.authBusy.collectAsStateWithLifecycle()
    val uriHandler = LocalUriHandler.current

    Box(
        Modifier
            .fillMaxSize()
            .imePadding(),
        contentAlignment = Alignment.Center,
    ) {
        Column(
            Modifier
                .widthIn(max = 380.dp)
                .fillMaxWidth()
                .padding(horizontal = 28.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                "Verity",
                color = MainText,
                fontSize = 28.sp,
                fontWeight = FontWeight.Bold,
            )
            Spacer(Modifier.height(6.dp))
            Text(
                subtitleFor(state),
                color = DimText,
                fontSize = 14.sp,
                textAlign = TextAlign.Center,
            )
            Spacer(Modifier.height(28.dp))

            val current = state
            when (current) {
                is AuthState.Initializing -> {
                    CircularProgressIndicator(
                        color = DimText,
                        modifier = Modifier.size(28.dp),
                        strokeWidth = 2.dp,
                    )
                }
                is AuthState.WaitPhone -> LoginStep(
                    label = "Phone number",
                    placeholder = "+1 555 123 4567",
                    keyboardType = KeyboardType.Phone,
                    secret = false,
                    busy = busy,
                    button = "Send code",
                    onSubmit = vm::submitPhone,
                )
                is AuthState.WaitCode -> CodeStep(
                    busy = busy,
                    info = current.info,
                    onSubmit = vm::submitCode,
                    onResend = vm::resendCode,
                )
                is AuthState.WaitPassword -> LoginStep(
                    label = "Two-step password",
                    placeholder = "Password",
                    hint = current.hint,
                    keyboardType = KeyboardType.Password,
                    secret = true,
                    busy = busy,
                    button = "Unlock",
                    onSubmit = vm::submitPassword,
                )
                is AuthState.ConfirmOtherDevice -> {
                    Column(horizontalAlignment = Alignment.CenterHorizontally) {
                        Text(
                            "Confirm this login in the Telegram app on another device.",
                            color = DimText,
                            fontSize = 14.sp,
                            textAlign = TextAlign.Center,
                        )
                        Spacer(Modifier.height(16.dp))
                        PrimaryButton(
                            label = "Open Telegram",
                            busy = false,
                            enabled = current.link.isNotBlank(),
                            onClick = {
                                runCatching { uriHandler.openUri(current.link) }
                            },
                        )
                    }
                }
                is AuthState.Ready -> {}
            }

            val err = error
            if (err != null) {
                Spacer(Modifier.height(16.dp))
                ErrorCard(err)
            }
        }
    }
}

private fun subtitleFor(state: AuthState): String = when (state) {
    is AuthState.Initializing -> "Connecting to Telegram…"
    is AuthState.WaitPhone -> "Sign in with your Telegram phone number"
    is AuthState.WaitCode -> "Enter the code Telegram sent you"
    is AuthState.WaitPassword -> "Your account has two-step verification"
    is AuthState.ConfirmOtherDevice -> "Check your other devices"
    is AuthState.Ready -> ""
}

@Composable
private fun ErrorCard(message: String) {
    Box(
        Modifier
            .fillMaxWidth()
            .background(ErrorRed.copy(alpha = 0.12f), RoundedCornerShape(12.dp))
            .padding(horizontal = 14.dp, vertical = 10.dp),
    ) {
        Text(
            message,
            color = ErrorRed,
            fontSize = 13.sp,
            textAlign = TextAlign.Center,
            modifier = Modifier.fillMaxWidth(),
        )
    }
}

@Composable
private fun CodeStep(
    busy: Boolean,
    info: TdApi.AuthenticationCodeInfo?,
    onSubmit: (String) -> Unit,
    onResend: () -> Unit,
) {
    var text by remember { mutableStateOf("") }
    var remaining by remember { mutableIntStateOf(info?.timeout ?: 0) }
    val canResend = info?.nextType != null

    LaunchedEffect(info) {
        remaining = info?.timeout ?: 0
    }
    LaunchedEffect(remaining > 0) {
        while (remaining > 0) {
            delay(1000)
            remaining--
        }
    }

    fun submit() {
        if (!busy && text.isNotBlank()) onSubmit(text)
    }

    LoginField(
        label = "Login code",
        placeholder = "Code",
        value = text,
        onValueChange = { text = it.filter(Char::isDigit).take(6) },
        keyboardType = KeyboardType.NumberPassword,
        secret = true,
        enabled = !busy,
        imeAction = ImeAction.Done,
        onSubmit = ::submit,
    )
    Spacer(Modifier.height(14.dp))
    PrimaryButton(
        label = "Verify",
        busy = busy,
        enabled = !busy && text.isNotBlank(),
        onClick = ::submit,
    )
    if (canResend) {
        Spacer(Modifier.height(6.dp))
        TextButton(
            onClick = {
                remaining = 60
                onResend()
            },
            enabled = !busy && remaining == 0,
            colors = ButtonDefaults.textButtonColors(
                contentColor = MainText,
                disabledContentColor = DimText,
            ),
        ) {
            Text(
                if (remaining > 0) "Resend code in ${remaining}s" else "Resend code",
                fontSize = 13.sp,
            )
        }
    }
}

@Composable
private fun LoginStep(
    label: String,
    placeholder: String,
    keyboardType: KeyboardType,
    secret: Boolean,
    busy: Boolean,
    button: String,
    onSubmit: (String) -> Unit,
    hint: String = "",
) {
    var text by remember { mutableStateOf("") }
    var reveal by remember { mutableStateOf(false) }

    fun submit() {
        if (!busy && text.isNotBlank()) onSubmit(text)
    }

    LoginField(
        label = label,
        placeholder = placeholder,
        value = text,
        onValueChange = { text = it },
        keyboardType = keyboardType,
        secret = secret && !reveal,
        enabled = !busy,
        imeAction = ImeAction.Done,
        onSubmit = ::submit,
        trailing = if (secret) {
            {
                TextButton(
                    onClick = { reveal = !reveal },
                    colors = ButtonDefaults.textButtonColors(contentColor = DimText),
                ) {
                    Text(if (reveal) "Hide" else "Show", fontSize = 12.sp)
                }
            }
        } else {
            null
        },
    )
    if (secret && hint.isNotBlank()) {
        Spacer(Modifier.height(8.dp))
        Text(
            "Hint: $hint",
            color = DimText,
            fontSize = 12.sp,
            modifier = Modifier.fillMaxWidth(),
            textAlign = TextAlign.Center,
        )
    }
    Spacer(Modifier.height(14.dp))
    PrimaryButton(
        label = button,
        busy = busy,
        enabled = !busy && text.isNotBlank(),
        onClick = ::submit,
    )
}

@Composable
private fun LoginField(
    label: String,
    placeholder: String,
    value: String,
    onValueChange: (String) -> Unit,
    keyboardType: KeyboardType,
    secret: Boolean,
    enabled: Boolean,
    imeAction: ImeAction,
    onSubmit: () -> Unit,
    autoFocus: Boolean = true,
    trailing: (@Composable () -> Unit)? = null,
) {
    val focusRequester = remember { FocusRequester() }
    LaunchedEffect(Unit) {
        if (autoFocus) runCatching { focusRequester.requestFocus() }
    }

    Column(Modifier.fillMaxWidth()) {
        Text(
            label.uppercase(),
            color = DimText,
            fontSize = 11.sp,
            fontWeight = FontWeight.SemiBold,
            letterSpacing = 1.4.sp,
            modifier = Modifier.padding(start = 18.dp, bottom = 6.dp),
        )
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(28.dp),
            color = ComposerFill,
            border = BorderStroke(0.5.dp, Hairline),
        ) {
            TextField(
                value = value,
                onValueChange = onValueChange,
                enabled = enabled,
                placeholder = { Text(placeholder, color = DimText, fontSize = 15.sp) },
                singleLine = true,
                modifier = Modifier.focusRequester(focusRequester),
                textStyle = LocalTextStyle.current.copy(
                    color = MainText,
                    fontSize = 15.sp,
                ),
                visualTransformation =
                    if (secret) PasswordVisualTransformation()
                    else VisualTransformation.None,
                trailingIcon = trailing,
                colors = TextFieldDefaults.colors(
                    focusedTextColor = MainText,
                    unfocusedTextColor = MainText,
                    disabledTextColor = DimText,
                    focusedContainerColor = Color.Transparent,
                    unfocusedContainerColor = Color.Transparent,
                    disabledContainerColor = Color.Transparent,
                    cursorColor = MainText,
                    focusedIndicatorColor = Color.Transparent,
                    unfocusedIndicatorColor = Color.Transparent,
                    disabledIndicatorColor = Color.Transparent,
                ),
                keyboardOptions = KeyboardOptions(
                    keyboardType = keyboardType,
                    imeAction = imeAction,
                ),
                keyboardActions = KeyboardActions(onDone = { onSubmit() }),
            )
        }
    }
}

@Composable
private fun PrimaryButton(
    label: String,
    busy: Boolean,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    Button(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(24.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = MainText,
            contentColor = VerityBlack,
            disabledContainerColor = ComposerFill,
            disabledContentColor = DimText,
        ),
        modifier = Modifier.fillMaxWidth(),
    ) {
        if (busy) {
            CircularProgressIndicator(
                color = VerityBlack,
                strokeWidth = 2.dp,
                modifier = Modifier.size(18.dp),
            )
        } else {
            Text(label, fontWeight = FontWeight.SemiBold)
        }
    }
}
