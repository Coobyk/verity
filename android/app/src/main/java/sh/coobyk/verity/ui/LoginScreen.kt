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
import sh.coobyk.verity.data.TdRepository

/**
 * Telegram login via TDLib: phone → code → optional 2FA password.
 * Driven entirely by the repo's auth state machine; styling matches the
 * rest of the app (pure black, pill inputs, inverted pill button).
 */
@Composable
fun LoginScreen(vm: AppViewModel) {
    val state by vm.authState.collectAsStateWithLifecycle()
    val error by vm.authError.collectAsStateWithLifecycle()
    val busy by vm.authBusy.collectAsStateWithLifecycle()
    val codeInfo by vm.codeInfo.collectAsStateWithLifecycle()
    val otherLink by vm.otherDeviceLink.collectAsStateWithLifecycle()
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

            when (state) {
                is TdRepository.AuthState.Starting -> {
                    CircularProgressIndicator(
                        color = DimText,
                        modifier = Modifier.size(28.dp),
                        strokeWidth = 2.dp,
                    )
                }
                is TdRepository.AuthState.WaitPhone -> LoginStep(
                    label = "Phone number",
                    placeholder = "+1 555 123 4567",
                    keyboardType = KeyboardType.Phone,
                    secret = false,
                    busy = busy,
                    button = "Send code",
                    onSubmit = vm::sendPhone,
                )
                is TdRepository.AuthState.WaitCode -> CodeStep(
                    busy = busy,
                    info = codeInfo,
                    onSubmit = vm::sendCode,
                    onResend = vm::resendCode,
                )
                is TdRepository.AuthState.WaitPassword -> LoginStep(
                    label = "Two-step password",
                    placeholder = "Password",
                    keyboardType = KeyboardType.Password,
                    secret = true,
                    busy = busy,
                    button = "Unlock",
                    onSubmit = vm::sendPassword,
                )
                is TdRepository.AuthState.WaitOtherDevice -> {
                    Column(horizontalAlignment = Alignment.CenterHorizontally) {
                        Text(
                            "Confirm this login in the Telegram app on another device.",
                            color = DimText,
                            fontSize = 14.sp,
                            textAlign = TextAlign.Center,
                        )
                        if (!otherLink.isNullOrBlank()) {
                            Spacer(Modifier.height(16.dp))
                            Button(
                                onClick = { uriHandler.openUri(otherLink!!) },
                                shape = RoundedCornerShape(24.dp),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = MainText,
                                    contentColor = VerityBlack,
                                ),
                            ) {
                                Text("Open Telegram", fontWeight = FontWeight.SemiBold)
                            }
                        }
                    }
                }
                is TdRepository.AuthState.Ready -> {}
            }

            val err = error
            if (err != null) {
                Spacer(Modifier.height(16.dp))
                Box(
                    Modifier
                        .fillMaxWidth()
                        .background(
                            ErrorRed.copy(alpha = 0.12f),
                            RoundedCornerShape(12.dp),
                        )
                        .padding(horizontal = 14.dp, vertical = 10.dp),
                ) {
                    Text(
                        err,
                        color = ErrorRed,
                        fontSize = 13.sp,
                        textAlign = TextAlign.Center,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            }
        }
    }
}

private fun subtitleFor(state: TdRepository.AuthState): String = when (state) {
    is TdRepository.AuthState.Starting -> "Connecting to Telegram…"
    is TdRepository.AuthState.WaitPhone -> "Sign in with your Telegram phone number"
    is TdRepository.AuthState.WaitCode -> "Enter the code Telegram sent you"
    is TdRepository.AuthState.WaitPassword -> "Your account has two-step verification"
    is TdRepository.AuthState.WaitOtherDevice -> "Check your other devices"
    is TdRepository.AuthState.Ready -> ""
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
        onValueChange = { text = it.filter { c -> c.isDigit() }.take(6) },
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
            onClick = onResend,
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
    trailing: (@Composable () -> Unit)? = null,
) {
    val focusRequester = remember { FocusRequester() }
    LaunchedEffect(Unit) {
        runCatching { focusRequester.requestFocus() }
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
