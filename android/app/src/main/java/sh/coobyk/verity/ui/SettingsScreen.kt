package sh.coobyk.verity.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import sh.coobyk.verity.BuildConfig

@Composable
fun SettingsScreen(vm: AppViewModel) {
    val ui by vm.ui.collectAsStateWithLifecycle()
    var confirmLogout by remember { mutableStateOf(false) }

    BackHandler { vm.closeSettings() }

    Column(Modifier.fillMaxSize()) {
        Row(
            Modifier
                .fillMaxWidth()
                .padding(start = 4.dp, end = 8.dp, top = 4.dp, bottom = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            IconButton(onClick = { vm.closeSettings() }) {
                Icon(
                    Icons.AutoMirrored.Filled.ArrowBack,
                    contentDescription = "Back",
                    tint = MainText,
                )
            }
            Text(
                "Settings",
                color = MainText,
                fontSize = 17.sp,
                fontWeight = FontWeight.SemiBold,
            )
        }
        HorizontalDivider(color = Hairline, thickness = 0.5.dp)

        Column(Modifier.padding(horizontal = 20.dp, vertical = 16.dp)) {
            SectionLabel("ACCOUNT")
            Spacer(Modifier.height(12.dp))
            InfoRow("Name", ui.account?.name ?: "—")
            Spacer(Modifier.height(8.dp))
            InfoRow(
                "Username",
                ui.account?.username?.let { "@$it" } ?: "—",
            )
            Spacer(Modifier.height(8.dp))
            InfoRow(
                "Connection",
                if (ui.connected) "Connected" else "Offline",
                valueColor = if (ui.connected) MainText else ErrorRed,
            )
            Spacer(Modifier.height(20.dp))

            SectionLabel("APP")
            Spacer(Modifier.height(12.dp))
            InfoRow("Version", BuildConfig.VERSION_NAME)
            Spacer(Modifier.height(8.dp))
            InfoRow(
                "API ID",
                if (BuildConfig.TDLIB_API_ID > 0) {
                    BuildConfig.TDLIB_API_ID.toString()
                } else {
                    "Configured in app"
                },
            )
            Spacer(Modifier.height(12.dp))
            Text(
                "Signed in to Telegram directly via TDLib. The session lives " +
                    "in the TDLib database on this device — no bridge needed.",
                color = DimText,
                fontSize = 13.sp,
                lineHeight = 18.sp,
            )
            Spacer(Modifier.height(24.dp))

            Button(
                onClick = { confirmLogout = true },
                shape = RoundedCornerShape(24.dp),
                colors = ButtonDefaults.buttonColors(
                    containerColor = MainText,
                    contentColor = VerityBlack,
                ),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text("Log out", fontWeight = FontWeight.SemiBold)
            }
        }
    }

    if (confirmLogout) {
        AlertDialog(
            onDismissRequest = { confirmLogout = false },
            containerColor = ComposerFill,
            title = { Text("Log out of Telegram?", color = MainText) },
            text = {
                Text(
                    "The local Verity session is removed. You'll need to sign in " +
                        "with your phone number again.",
                    color = DimText,
                )
            },
            confirmButton = {
                TextButton(onClick = {
                    confirmLogout = false
                    vm.logout()
                }) {
                    Text("Log out", color = ErrorRed, fontWeight = FontWeight.SemiBold)
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmLogout = false }) {
                    Text("Cancel", color = MainText)
                }
            },
        )
    }
}

@Composable
private fun SectionLabel(text: String) {
    Text(
        text,
        color = DimText,
        fontSize = 12.sp,
        fontWeight = FontWeight.SemiBold,
        letterSpacing = 1.5.sp,
    )
}

@Composable
private fun InfoRow(
    label: String,
    value: String,
    valueColor: Color = MainText,
) {
    Row(Modifier.fillMaxWidth()) {
        Text(
            label,
            color = DimText,
            fontSize = 14.sp,
            modifier = Modifier.weight(0.35f),
        )
        Text(
            value,
            color = valueColor,
            fontSize = 14.sp,
            modifier = Modifier.weight(0.65f),
        )
    }
}
