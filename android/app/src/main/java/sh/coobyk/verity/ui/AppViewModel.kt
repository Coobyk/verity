package sh.coobyk.verity.ui

import android.app.Application
import android.content.Context
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import sh.coobyk.verity.BuildConfig
import sh.coobyk.verity.data.Account
import sh.coobyk.verity.data.AuthState
import sh.coobyk.verity.data.ChatMessage
import sh.coobyk.verity.data.Conversation
import sh.coobyk.verity.data.DirectChat
import sh.coobyk.verity.data.PendingReply
import sh.coobyk.verity.data.Reaction
import sh.coobyk.verity.data.TdClient

/**
 * Bridges [TdClient]'s flows to the Compose screens and owns navigation
 * state. The client is created lazily once Telegram API credentials exist.
 */
class AppViewModel(app: Application) : AndroidViewModel(app) {

    data class UiState(
        val account: Account? = null,
        val chats: List<DirectChat> = emptyList(),
        val connected: Boolean = false,
        val loadingChats: Boolean = false,
        val avatars: Map<Long, String> = emptyMap(),
        val status: String? = null,
    )

    val ui = MutableStateFlow(UiState())

    val auth = MutableStateFlow<AuthState>(AuthState.Initializing)
    val authError = MutableStateFlow<String?>(null)
    val authBusy = MutableStateFlow(false)

    /** True until an API ID/hash is available (built in or entered in the app). */
    val needsCredentials = MutableStateFlow(false)
    val credentialsError = MutableStateFlow<String?>(null)

    val conversation = MutableStateFlow<Conversation?>(null)
    val messages = MutableStateFlow<List<ChatMessage>>(emptyList())
    val pending = MutableStateFlow<PendingReply?>(null)
    val typing = MutableStateFlow(false)
    val showSettings = MutableStateFlow(false)

    private val prefs =
        app.getSharedPreferences("verity", Context.MODE_PRIVATE)
    val pinned =
        MutableStateFlow(prefs.getStringSet("pinned", emptySet()).orEmpty())

    private var client: TdClient? = null

    init {
        val credentials = loadCredentials()
        if (credentials == null) {
            needsCredentials.value = true
        } else {
            startClient(credentials)
        }
    }

    private fun loadCredentials(): Pair<Int, String>? {
        val id = BuildConfig.TDLIB_API_ID.takeIf { it > 0 }
            ?: prefs.getInt("api_id", 0).takeIf { it > 0 }
        val hash = BuildConfig.TDLIB_API_HASH.takeIf { it.isNotBlank() }
            ?: prefs.getString("api_hash", null)?.takeIf { it.isNotBlank() }
        return if (id != null && hash != null) id to hash else null
    }

    fun saveCredentials(apiIdText: String, apiHashText: String) {
        val id = apiIdText.trim().toIntOrNull()
        val hash = apiHashText.trim()
        when {
            id == null || id <= 0 -> {
                credentialsError.value = "API ID must be a positive number."
                return
            }
            !hash.matches(Regex("[0-9a-fA-F]{32}")) -> {
                credentialsError.value = "API hash should be 32 hexadecimal characters."
                return
            }
        }
        prefs.edit().putInt("api_id", id).putString("api_hash", hash).apply()
        credentialsError.value = null
        needsCredentials.value = false
        startClient(id to hash)
    }

    private fun startClient(credentials: Pair<Int, String>) {
        val created = TdClient(getApplication(), credentials.first, credentials.second)
        client = created

        viewModelScope.launch { created.auth.collect { auth.value = it } }
        viewModelScope.launch { created.authError.collect { authError.value = it } }
        viewModelScope.launch { created.authBusy.collect { authBusy.value = it } }
        viewModelScope.launch {
            created.account.collect { value -> ui.update { it.copy(account = value) } }
        }
        viewModelScope.launch {
            created.chats.collect { value -> ui.update { it.copy(chats = value) } }
        }
        viewModelScope.launch {
            created.connected.collect { value -> ui.update { it.copy(connected = value) } }
        }
        viewModelScope.launch {
            created.loadingChats.collect { value ->
                ui.update { it.copy(loadingChats = value) }
            }
        }
        viewModelScope.launch {
            created.avatars.collect { value -> ui.update { it.copy(avatars = value) } }
        }
        viewModelScope.launch {
            created.status.collect { value ->
                if (value != null) {
                    ui.update { it.copy(status = value) }
                    created.clearStatus()
                }
            }
        }
        viewModelScope.launch { created.messages.collect { messages.value = it } }
        viewModelScope.launch { created.pending.collect { pending.value = it } }
        viewModelScope.launch { created.typing.collect { typing.value = it } }
    }

    fun togglePin(key: String) {
        pinned.update { current ->
            (if (key in current) current - key else current + key).also { updated ->
                prefs.edit().putStringSet("pinned", updated).apply()
            }
        }
    }

    fun open(chat: DirectChat) {
        conversation.value = Conversation(
            chatId = chat.chatId,
            userId = chat.userId,
            title = chat.name,
            subtitle = if (chat.username.isBlank()) "" else "@${chat.username}",
            available = chat.available,
        )
        client?.openChat(chat.chatId)
    }

    fun back() {
        conversation.value = null
        client?.closeChat()
    }

    fun openSettings() {
        showSettings.value = true
    }

    fun closeSettings() {
        showSettings.value = false
    }

    fun onResume() {
        client?.refreshChats(showSpinner = false)
    }

    fun refresh() {
        client?.refreshChats(showSpinner = true)
    }

    fun clearStatus() {
        ui.update { it.copy(status = null) }
    }

    /* ---- Auth -------------------------------------------------------------- */

    fun submitPhone(phone: String) = client?.submitPhone(phone)
    fun submitCode(code: String) = client?.submitCode(code)
    fun resendCode() = client?.resendCode()
    fun submitPassword(password: String) = client?.submitPassword(password)

    fun logout() {
        client?.logout()
        showSettings.value = false
        conversation.value = null
        messages.value = emptyList()
        pending.value = null
    }

    /* ---- Messaging --------------------------------------------------------- */

    fun send(text: String) {
        if (conversation.value == null) return
        client?.send(text)
    }

    fun toggleReaction(messageId: Long, reaction: Reaction) {
        if (conversation.value == null) return
        client?.toggleReaction(messageId, reaction)
    }

    fun stopPending() {
        client?.stopPending()
    }
}
