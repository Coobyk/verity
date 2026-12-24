package sh.coobyk.verity.ui

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Snackbar
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import sh.coobyk.verity.data.AuthState
import sh.coobyk.verity.data.Conversation

private sealed interface Destination {
    val depth: Int

    data object Credentials : Destination {
        override val depth = 0
    }

    data object Login : Destination {
        override val depth = 0
    }

    data object List : Destination {
        override val depth = 1
    }

    data object Settings : Destination {
        override val depth = 2
    }

    data class Chat(val conversation: Conversation) : Destination {
        override val depth = 2
    }
}

@Composable
fun VerityApp(vm: AppViewModel) {
    val ui by vm.ui.collectAsStateWithLifecycle()
    val auth by vm.auth.collectAsStateWithLifecycle()
    val conversation by vm.conversation.collectAsStateWithLifecycle()
    val settingsOpen by vm.showSettings.collectAsStateWithLifecycle()
    val needsCredentials by vm.needsCredentials.collectAsStateWithLifecycle()
    val snackbar = remember { SnackbarHostState() }

    LifecycleResumeEffect(Unit) {
        vm.onResume()
        onPauseOrDispose { }
    }

    LaunchedEffect(ui.status) {
        val message = ui.status
        if (message != null) {
            snackbar.showSnackbar(message)
            vm.clearStatus()
        }
    }

    Box(
        Modifier
            .fillMaxSize()
            .background(VerityBlack)
            .statusBarsPadding()
            .navigationBarsPadding(),
    ) {
        val destination: Destination = when {
            needsCredentials -> Destination.Credentials
            auth !is AuthState.Ready -> Destination.Login
            settingsOpen -> Destination.Settings
            conversation != null -> Destination.Chat(conversation!!)
            else -> Destination.List
        }

        AnimatedContent(
            targetState = destination,
            transitionSpec = {
                val forward = targetState.depth >= initialState.depth
                val enter = slideInHorizontally(tween(200)) { full ->
                    if (forward) full / 6 else -full / 6
                } + fadeIn(tween(200))
                val exit = slideOutHorizontally(tween(180)) { full ->
                    if (forward) -full / 6 else full / 6
                } + fadeOut(tween(160))
                enter togetherWith exit
            },
            label = "navigation",
        ) { target ->
            when (target) {
                is Destination.Credentials -> CredentialsScreen(vm)
                is Destination.Login -> LoginScreen(vm)
                is Destination.List -> ListScreen(vm)
                is Destination.Settings -> SettingsScreen(vm)
                is Destination.Chat -> ChatScreen(vm, target.conversation)
            }
        }

        SnackbarHost(
            hostState = snackbar,
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(12.dp),
        ) { data ->
            Snackbar(
                containerColor = ComposerFill,
                contentColor = MainText,
                shape = RoundedCornerShape(14.dp),
            ) {
                Text(data.visuals.message, color = MainText, fontSize = 13.sp)
            }
        }
    }
}
