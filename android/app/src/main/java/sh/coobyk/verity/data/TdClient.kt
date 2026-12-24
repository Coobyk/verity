package sh.coobyk.verity.data

import android.content.Context
import android.os.Build
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import org.drinkless.tdlib.Client
import org.drinkless.tdlib.TdApi
import sh.coobyk.verity.BuildConfig
import java.io.File
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/** A TDLib error surfaced as a Kotlin exception. */
class TdException(val code: Int, message: String) : Exception(message)

sealed interface AuthState {
    data object Initializing : AuthState
    data object WaitPhone : AuthState
    data class WaitCode(val info: TdApi.AuthenticationCodeInfo?) : AuthState
    data class WaitPassword(val hint: String) : AuthState
    data class ConfirmOtherDevice(val link: String) : AuthState
    data object Ready : AuthState
}

/**
 * Owns the single TDLib client and translates its callback-driven API into
 * StateFlows for the UI. Everything is update-driven; there is no polling.
 */
class TdClient(
    context: Context,
    private val apiId: Int,
    private val apiHash: String,
) {
    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    val auth = MutableStateFlow<AuthState>(AuthState.Initializing)
    val authError = MutableStateFlow<String?>(null)
    val authBusy = MutableStateFlow(false)

    val connected = MutableStateFlow(false)
    val account = MutableStateFlow<Account?>(null)

    val chats = MutableStateFlow<List<DirectChat>>(emptyList())
    val loadingChats = MutableStateFlow(false)

    val messages = MutableStateFlow<List<ChatMessage>>(emptyList())
    val pending = MutableStateFlow<PendingReply?>(null)
    val typing = MutableStateFlow(false)

    /** userId -> local path of the downloaded profile photo. */
    val avatars = MutableStateFlow<Map<Long, String>>(emptyMap())

    /** One-shot status message for the snackbar. */
    val status = MutableStateFlow<String?>(null)

    @Volatile
    private var client: Client? = null

    private val chatCache = ConcurrentHashMap<Long, TdApi.Chat>()
    private val userCache = ConcurrentHashMap<Long, TdApi.User>()
    private val avatarFileOwner = ConcurrentHashMap<Int, Long>()

    private class OpenChat(val chatId: Long)

    @Volatile
    private var openChat: OpenChat? = null

    private val refreshing = AtomicBoolean(false)
    @Volatile
    private var refreshAgain = false
    private var scheduledRefresh: Job? = null
    private var pendingTimeout: Job? = null
    private var typingTimeout: Job? = null
    private var pendingPeriodSeconds = 30L
    private var optimisticId = 0L

    init {
        val loaded = runCatching { System.loadLibrary("tdjni") }
            .onFailure { Log.w(TAG, "tdjni could not be loaded", it) }
            .isSuccess
        if (!loaded) {
            authError.value = "TDLib native library is missing on this device."
        } else {
            runCatching { Client.execute(TdApi.SetLogVerbosityLevel(1)) }
            createClient()
        }
    }

    /* ---- Client + update pump --------------------------------------------- */

    private fun createClient() {
        client = Client.create(
            { update -> safely { onUpdate(update) } },
            { error -> Log.w(TAG, "update handler failed", error) },
            { error -> Log.w(TAG, "result handler failed", error) },
        )
    }

    private fun safely(block: () -> Unit) {
        try {
            block()
        } catch (error: Throwable) {
            Log.e(TAG, "update handling failed", error)
        }
    }

    private fun onUpdate(update: TdApi.Object) {
        when (update.constructor) {
            TdApi.UpdateAuthorizationState.CONSTRUCTOR ->
                onAuthState((update as TdApi.UpdateAuthorizationState).authorizationState)

            TdApi.UpdateConnectionState.CONSTRUCTOR -> {
                val state = (update as TdApi.UpdateConnectionState).state
                connected.value = state is TdApi.ConnectionStateReady
            }

            TdApi.UpdateNewChat.CONSTRUCTOR -> {
                val chat = (update as TdApi.UpdateNewChat).chat
                chatCache[chat.id] = chat
                scheduleRefresh()
            }

            TdApi.UpdateChatTitle.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateChatTitle
                chatCache[changed.chatId]?.let { it.title = changed.title }
                scheduleRefresh()
            }

            TdApi.UpdateChatPosition.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateChatPosition
                if (changed.position.list.constructor == TdApi.ChatListMain.CONSTRUCTOR) {
                    scheduleRefresh()
                }
            }

            TdApi.UpdateChatLastMessage.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateChatLastMessage
                chatCache[changed.chatId]?.let { it.lastMessage = changed.lastMessage }
                scheduleRefresh()
            }

            TdApi.UpdateChatReadInbox.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateChatReadInbox
                chatCache[changed.chatId]?.let { it.unreadCount = changed.unreadCount }
                scheduleRefresh()
            }

            TdApi.UpdateChatPermissions.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateChatPermissions
                chatCache[changed.chatId]?.let { it.permissions = changed.permissions }
                scheduleRefresh()
            }

            TdApi.UpdateUser.CONSTRUCTOR -> {
                cacheUser((update as TdApi.UpdateUser).user)
                scheduleRefresh()
            }

            TdApi.UpdateFile.CONSTRUCTOR -> {
                val file = (update as TdApi.UpdateFile).file
                val owner = avatarFileOwner[file.id] ?: return
                if (file.local.isDownloadingCompleted && file.local.path.isNotEmpty()) {
                    avatars.update { it + (owner to file.local.path) }
                }
            }

            TdApi.UpdateNewMessage.CONSTRUCTOR ->
                onNewMessage((update as TdApi.UpdateNewMessage).message)

            TdApi.UpdateMessageSendSucceeded.CONSTRUCTOR ->
                onSendSucceeded(update as TdApi.UpdateMessageSendSucceeded)

            TdApi.UpdateMessageSendFailed.CONSTRUCTOR ->
                onSendFailed(update as TdApi.UpdateMessageSendFailed)

            TdApi.UpdatePendingMessage.CONSTRUCTOR ->
                onPendingMessage(update as TdApi.UpdatePendingMessage)

            TdApi.UpdateStopMessageDraft.CONSTRUCTOR -> {
                val stopped = update as TdApi.UpdateStopMessageDraft
                if (openChat?.chatId == stopped.chatId &&
                    pending.value?.draftId == stopped.draftId
                ) {
                    clearPending()
                }
            }

            TdApi.UpdateChatAction.CONSTRUCTOR ->
                onChatAction(update as TdApi.UpdateChatAction)

            TdApi.UpdateMessageContent.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateMessageContent
                if (openChat?.chatId == changed.chatId) {
                    scope.launch {
                        val blocks = contentBlocks(
                            changed.chatId, changed.messageId, changed.newContent,
                        )
                        messages.update { list ->
                            list.map {
                                if (it.id == changed.messageId) it.copy(blocks = blocks)
                                else it
                            }
                        }
                    }
                }
            }

            TdApi.UpdateMessageInteractionInfo.CONSTRUCTOR -> {
                val changed = update as TdApi.UpdateMessageInteractionInfo
                if (openChat?.chatId == changed.chatId) {
                    val reactions = toReactions(changed.interactionInfo)
                    messages.update { list ->
                        list.map {
                            if (it.id == changed.messageId) it.copy(reactions = reactions)
                            else it
                        }
                    }
                }
            }

            TdApi.UpdateDeleteMessages.CONSTRUCTOR -> {
                val deleted = update as TdApi.UpdateDeleteMessages
                if (openChat?.chatId == deleted.chatId) {
                    val gone = deleted.messageIds.toSet()
                    messages.update { list -> list.filterNot { it.id in gone } }
                }
                scheduleRefresh()
            }
        }
    }

    /* ---- Authorization ----------------------------------------------------- */

    private fun onAuthState(state: TdApi.AuthorizationState) {
        when (state.constructor) {
            TdApi.AuthorizationStateWaitTdlibParameters.CONSTRUCTOR -> sendParameters()
            TdApi.AuthorizationStateWaitPhoneNumber.CONSTRUCTOR ->
                setAuth(AuthState.WaitPhone)
            TdApi.AuthorizationStateWaitCode.CONSTRUCTOR -> {
                val info = (state as TdApi.AuthorizationStateWaitCode).codeInfo
                setAuth(AuthState.WaitCode(info))
            }
            TdApi.AuthorizationStateWaitPassword.CONSTRUCTOR -> {
                val hint = (state as TdApi.AuthorizationStateWaitPassword).passwordHint
                setAuth(AuthState.WaitPassword(hint ?: ""))
            }
            TdApi.AuthorizationStateWaitOtherDeviceConfirmation.CONSTRUCTOR -> {
                val link = (state as TdApi.AuthorizationStateWaitOtherDeviceConfirmation).link
                setAuth(AuthState.ConfirmOtherDevice(link))
            }
            TdApi.AuthorizationStateReady.CONSTRUCTOR -> scope.launch { onReady() }
            TdApi.AuthorizationStateLoggingOut.CONSTRUCTOR,
            TdApi.AuthorizationStateClosing.CONSTRUCTOR -> {
                resetSession()
                auth.value = AuthState.Initializing
            }
            TdApi.AuthorizationStateClosed.CONSTRUCTOR -> {
                resetSession()
                auth.value = AuthState.Initializing
                createClient()
            }
            else -> status.value =
                "Telegram asks for ${state.javaClass.simpleName.removePrefix("AuthorizationState")}"
        }
    }

    private fun setAuth(next: AuthState) {
        authError.value = null
        authBusy.value = false
        auth.value = next
    }

    private fun sendParameters() {
        val dir = File(appContext.filesDir, "td").apply { mkdirs() }.absolutePath
        client?.send(
            TdApi.SetTdlibParameters(
                false,
                dir,
                dir,
                ByteArray(0),
                true,
                true,
                true,
                false,
                apiId,
                apiHash,
                Locale.getDefault().language.ifBlank { "en" },
                "${Build.MANUFACTURER} ${Build.MODEL}".trim(),
                "Android ${Build.VERSION.RELEASE}",
                BuildConfig.VERSION_NAME,
            ),
        ) { result ->
            if (result is TdApi.Error) {
                authError.value = "Telegram rejected the API credentials: ${result.message}"
            }
        }
    }

    private suspend fun onReady() {
        auth.value = AuthState.Ready
        authBusy.value = false
        authError.value = null
        runCatching {
            val user = exec(TdApi.GetMe())
            account.value = Account(
                id = user.id,
                name = displayName(user),
                username = user.usernames?.activeUsernames?.firstOrNull(),
            )
        }
        loadPendingPeriod()
        refreshChats(showSpinner = true)
    }

    private fun resetSession() {
        pendingTimeout?.cancel()
        typingTimeout?.cancel()
        openChat = null
        chatCache.clear()
        userCache.clear()
        avatarFileOwner.clear()
        chats.value = emptyList()
        messages.value = emptyList()
        pending.value = null
        typing.value = false
        avatars.value = emptyMap()
        connected.value = false
        account.value = null
        loadingChats.value = false
        pendingPeriodSeconds = 30L
    }

    fun submitPhone(phone: String) = authCall {
        val normalized = phone.trim().filter { it.isDigit() || it == '+' }
        exec(TdApi.SetAuthenticationPhoneNumber(normalized, null))
    }

    fun submitCode(code: String) = authCall {
        exec(TdApi.CheckAuthenticationCode(code.trim()))
    }

    fun resendCode() = authCall {
        exec(TdApi.ResendAuthenticationCode(null))
    }

    fun submitPassword(password: String) = authCall {
        exec(TdApi.CheckAuthenticationPassword(password))
    }

    fun logout() {
        resetSession()
        scope.launch {
            runCatching { exec(TdApi.LogOut()) }
                .onFailure { status.value = it.message ?: "Logout failed" }
        }
    }

    private fun authCall(block: suspend () -> Unit) {
        if (authBusy.value) return
        authError.value = null
        authBusy.value = true
        scope.launch {
            try {
                block()
            } catch (error: Exception) {
                authError.value = friendlyAuthError(error)
            } finally {
                authBusy.value = false
            }
        }
    }

    private fun friendlyAuthError(error: Exception): String {
        val code = (error as? TdException)?.code ?: 0
        val message = error.message.orEmpty()
        return when {
            message.startsWith("PHONE_NUMBER_INVALID") ->
                "That phone number doesn't look right."
            message.startsWith("PHONE_NUMBER_BANNED") ->
                "This phone number is banned from Telegram."
            message.startsWith("PHONE_CODE_INVALID") -> "That code isn't right."
            message.startsWith("PHONE_CODE_EXPIRED") ->
                "That code expired. Request a new one."
            message.startsWith("PHONE_CODE_EMPTY") ->
                "Enter the code Telegram sent you."
            message.startsWith("PASSWORD_HASH_INVALID") -> "That password isn't right."
            message.startsWith("API_ID_INVALID") ->
                "Telegram rejected the API credentials. Check the API ID and hash."
            code == 420 -> {
                val seconds = Regex("\\d+").find(message)?.value
                if (seconds != null) "Too many attempts. Try again in ${seconds}s."
                else "Too many attempts. Try again later."
            }
            message.isBlank() -> "Something went wrong. Try again."
            else -> message
        }
    }

    /* ---- Chat list --------------------------------------------------------- */

    fun refreshChats(showSpinner: Boolean = true) {
        if (auth.value != AuthState.Ready) return
        if (!refreshing.compareAndSet(false, true)) {
            refreshAgain = true
            return
        }
        if (showSpinner) loadingChats.value = true
        scope.launch {
            try {
                val ids = exec(TdApi.GetChats(TdApi.ChatListMain(), 200)).chatIds
                val rows = ArrayList<DirectChat>()
                for (chatId in ids) {
                    val chat = chatCache[chatId]
                        ?: runCatching { exec(TdApi.GetChat(chatId)) }.getOrNull()
                            ?.also { chatCache[it.id] = it }
                        ?: continue
                    val type = chat.type as? TdApi.ChatTypePrivate ?: continue
                    val user = userCache[type.userId]
                        ?: runCatching { exec(TdApi.GetUser(type.userId)) }.getOrNull()
                            ?.also { cacheUser(it) }
                        ?: continue
                    if (user.type !is TdApi.UserTypeBot) continue
                    rows += DirectChat(
                        chatId = chat.id,
                        userId = type.userId,
                        name = chat.title.ifBlank { displayName(user) },
                        username = user.usernames?.activeUsernames?.firstOrNull().orEmpty(),
                        available = chat.permissions?.canSendBasicMessages ?: true,
                        unread = chat.unreadCount,
                        preview = RichContent.preview(chat.lastMessage),
                        lastDate = chat.lastMessage?.date?.toLong() ?: 0L,
                    )
                }
                chats.value = rows.sortedBy { it.name.lowercase() }
            } catch (error: Exception) {
                if (chats.value.isEmpty()) {
                    status.value = error.message ?: "Couldn't load chats"
                }
            } finally {
                refreshing.set(false)
                loadingChats.value = false
                if (refreshAgain) {
                    refreshAgain = false
                    refreshChats(showSpinner)
                }
            }
        }
    }

    private fun scheduleRefresh() {
        if (auth.value != AuthState.Ready) return
        if (scheduledRefresh?.isActive == true) return
        scheduledRefresh = scope.launch {
            delay(600)
            refreshChats(showSpinner = false)
        }
    }

    private suspend fun loadPendingPeriod() {
        val option = runCatching {
            exec(TdApi.GetOption("pending_text_message_period"))
        }.getOrNull()
        if (option is TdApi.OptionValueInteger && option.value > 0) {
            pendingPeriodSeconds = option.value.coerceIn(5, 300)
        }
    }

    /* ---- Open chat + history ---------------------------------------------- */

    fun openChat(chatId: Long) {
        val open = OpenChat(chatId)
        openChat = open
        messages.value = emptyList()
        clearPending()
        typing.value = false
        scope.launch {
            runCatching { exec(TdApi.OpenChat(chatId)) }
            loadHistory(open)
        }
    }

    fun closeChat() {
        val open = openChat
        openChat = null
        messages.value = emptyList()
        clearPending()
        typing.value = false
        if (open != null) {
            scope.launch { runCatching { exec(TdApi.CloseChat(open.chatId)) } }
        }
    }

    private suspend fun loadHistory(open: OpenChat) {
        val all = ArrayList<TdApi.Message>()
        try {
            var fromMessageId = 0L
            var idleRetries = 0
            while (all.size < 200 && openChat === open) {
                val page = exec(
                    TdApi.GetChatHistory(open.chatId, fromMessageId, 0, 100, false),
                ).messages
                if (page.isEmpty()) {
                    // An empty page can mean TDLib is still fetching the rest
                    // from the server. Retry a couple of times at the start.
                    if (fromMessageId == 0L && ++idleRetries < 3) {
                        delay(400)
                        continue
                    }
                    break
                }
                val fresh = if (fromMessageId == 0L) page.toList() else page.drop(1)
                if (fresh.isEmpty()) {
                    if (++idleRetries >= 4) break
                    delay(400)
                    continue
                }
                idleRetries = 0
                all += fresh
                fromMessageId = page.last().id
            }
        } catch (error: Exception) {
            if (openChat === open) {
                status.value = error.message ?: "Couldn't load history"
            }
            return
        }

        val rows = all.map { toChatMessage(it) }
        if (openChat === open) {
            messages.update { current ->
                val merged = LinkedHashMap<Long, ChatMessage>()
                rows.forEach { merged[it.id] = it }
                current.forEach { merged.putIfAbsent(it.id, it) }
                merged.values.sortedBy(sortKey)
            }
            val ids = rows.map { it.id }.filter { it > 0 }.toLongArray()
            if (ids.isNotEmpty()) {
                runCatching { exec(TdApi.ViewMessages(open.chatId, ids, null, true)) }
            }
        }
    }

    private fun onNewMessage(message: TdApi.Message) {
        clearPendingFor(message.chatId)
        val open = openChat
        if (open != null && message.chatId == open.chatId) {
            typing.value = false
            scope.launch {
                val row = toChatMessage(message)
                messages.update { list ->
                    if (list.any { it.id == row.id }) list
                    else (list + row).sortedBy(sortKey)
                }
                if (row.id > 0) {
                    runCatching {
                        exec(TdApi.ViewMessages(open.chatId, longArrayOf(row.id), null, true))
                    }
                }
            }
        }
        scheduleRefresh()
    }

    private fun onSendSucceeded(update: TdApi.UpdateMessageSendSucceeded) {
        val open = openChat
        if (open != null && update.message.chatId == open.chatId) {
            scope.launch {
                val row = toChatMessage(update.message)
                messages.update { list ->
                    val rest = list.filterNot {
                        it.id == update.oldMessageId || it.id == row.id
                    }
                    (rest + row).sortedBy(sortKey)
                }
            }
        }
        scheduleRefresh()
    }

    private fun onSendFailed(update: TdApi.UpdateMessageSendFailed) {
        val open = openChat
        if (open != null && update.message.chatId == open.chatId) {
            messages.update { list -> list.filterNot { it.id == update.oldMessageId } }
        }
        status.value = "Message not sent: ${update.error.message.ifBlank { "unknown error" }}"
        scheduleRefresh()
    }

    /* ---- Sending ----------------------------------------------------------- */

    fun send(text: String) {
        val trimmed = text.trim()
        if (trimmed.isEmpty()) return
        val open = openChat ?: return
        val optimistic = ChatMessage(
            id = --optimisticId,
            date = System.currentTimeMillis() / 1000,
            sender = account.value?.name ?: "You",
            senderId = account.value?.id,
            blocks = listOf(
                Block.Text(TdApi.FormattedText(trimmed, null)),
            ),
        )
        messages.update { it + optimistic }
        scope.launch {
            val content = TdApi.InputMessageText(
                TdApi.FormattedText(trimmed, null), null, false,
            )
            val sent = try {
                exec(
                    TdApi.SendMessage(
                        open.chatId, null, null, null, null, content,
                    ),
                )
            } catch (error: Exception) {
                messages.update { list -> list.filterNot { it.id == optimistic.id } }
                status.value = error.message ?: "Couldn't send message"
                return@launch
            }
            val row = toChatMessage(sent)
            messages.update { list ->
                val rest = list.filterNot {
                    it.id == optimistic.id || it.id == row.id
                }
                (rest + row).sortedBy(sortKey)
            }
        }
    }

    fun toggleReaction(messageId: Long, reaction: Reaction) {
        if (!reaction.emojiOnly) return
        val open = openChat ?: return
        messages.update { list ->
            list.map { message ->
                if (message.id != messageId) return@map message
                var found = false
                val updated = message.reactions.mapNotNull { existing ->
                    if (existing.emoji != reaction.emoji) {
                        existing
                    } else {
                        found = true
                        val count = existing.count + if (existing.chosen) -1 else 1
                        if (count <= 0) null
                        else existing.copy(count = count, chosen = !existing.chosen)
                    }
                }.let { updatedList ->
                    if (!found && !reaction.chosen) {
                        updatedList + Reaction(reaction.emoji, 1, chosen = true)
                    } else {
                        updatedList
                    }
                }
                message.copy(reactions = updated)
            }
        }
        scope.launch {
            val type = TdApi.ReactionTypeEmoji(reaction.emoji)
            runCatching {
                if (reaction.chosen) {
                    exec<TdApi.Ok>(
                        TdApi.RemoveMessageReaction(open.chatId, messageId, type),
                    )
                } else {
                    exec<TdApi.Ok>(
                        TdApi.AddMessageReaction(open.chatId, messageId, type, false, true),
                    )
                }
            }.onFailure { error ->
                status.value = error.message ?: "Reaction failed"
                runCatching {
                    val message = exec(TdApi.GetMessage(open.chatId, messageId))
                    val reactions = toReactions(message.interactionInfo)
                    messages.update { list ->
                        list.map {
                            if (it.id == messageId) it.copy(reactions = reactions) else it
                        }
                    }
                }
            }
        }
    }

    /* ---- Streaming drafts + typing ---------------------------------------- */

    private fun onPendingMessage(update: TdApi.UpdatePendingMessage) {
        val open = openChat ?: return
        if (update.chatId != open.chatId) return
        scope.launch {
            val blocks = contentBlocksForPending(update.content)
            if (openChat !== open) return@launch
            pending.value = PendingReply(
                draftId = update.draftId,
                blocks = blocks,
                canStop = update.canStop,
            )
            pendingTimeout?.cancel()
            pendingTimeout = scope.launch {
                delay(pendingPeriodSeconds * 1000L)
                if (openChat === open && pending.value?.draftId == update.draftId) {
                    clearPending()
                }
            }
        }
    }

    private fun clearPendingFor(chatId: Long) {
        if (openChat?.chatId == chatId) clearPending()
    }

    private fun clearPending() {
        pendingTimeout?.cancel()
        pendingTimeout = null
        pending.value = null
    }

    fun stopPending() {
        val open = openChat ?: return
        val current = pending.value ?: return
        clearPending()
        scope.launch {
            runCatching {
                exec(TdApi.StopPendingMessage(open.chatId, null, current.draftId))
            }.onFailure { status.value = it.message ?: "Couldn't stop generation" }
        }
    }

    fun clearStatus() {
        status.value = null
    }

    private fun onChatAction(update: TdApi.UpdateChatAction) {
        val open = openChat ?: return
        if (update.chatId != open.chatId) return
        val senderId = (update.senderId as? TdApi.MessageSenderUser)?.userId
        val fromBot = senderId != null && senderId != account.value?.id
        val isTyping = fromBot && update.action is TdApi.ChatActionTyping
        typing.value = isTyping
        typingTimeout?.cancel()
        if (isTyping) {
            typingTimeout = scope.launch {
                delay(6000)
                typing.value = false
            }
        }
    }

    /* ---- Message conversion ------------------------------------------------ */

    private suspend fun toChatMessage(message: TdApi.Message): ChatMessage {
        var senderId: Long? = null
        var sender = "?"
        when (val source = message.senderId) {
            is TdApi.MessageSenderUser -> {
                senderId = source.userId
                val user = userCache[source.userId]
                    ?: runCatching { exec(TdApi.GetUser(source.userId)) }.getOrNull()
                        ?.also { cacheUser(it) }
                sender = user?.let { displayName(it) } ?: "user ${source.userId}"
            }
            is TdApi.MessageSenderChat -> {
                val chat = chatCache[source.chatId]
                    ?: runCatching { exec(TdApi.GetChat(source.chatId)) }.getOrNull()
                        ?.also { chatCache[it.id] = it }
                sender = chat?.title ?: "chat ${source.chatId}"
            }
        }
        return ChatMessage(
            id = message.id,
            date = message.date.toLong(),
            sender = sender,
            senderId = senderId,
            blocks = contentBlocks(message.chatId, message.id, message.content),
            reactions = toReactions(message.interactionInfo),
        )
    }

    private suspend fun contentBlocks(
        chatId: Long,
        messageId: Long,
        content: TdApi.MessageContent,
    ): List<Block> =
        when (val value = content) {
            is TdApi.MessageText ->
                listOf(Block.Text(value.text))
            is TdApi.MessageRichMessage -> {
                var rich = value.message
                if (!rich.isFull && messageId > 0) {
                    rich = runCatching {
                        exec(TdApi.GetFullRichMessage(chatId, messageId))
                    }.getOrNull() ?: rich
                }
                RichContent.flatten(rich)
            }
            is TdApi.MessagePhoto ->
                caption(value.caption, "[photo]")
            is TdApi.MessageVideo ->
                caption(value.caption, "[video]")
            is TdApi.MessageDocument ->
                caption(value.caption, value.document.fileName.ifBlank { "[file]" })
            is TdApi.MessageVoiceNote ->
                caption(value.caption, "[voice]")
            is TdApi.MessageAnimation ->
                caption(value.caption, "[animation]")
            else -> listOf(
                Block.Text(
                    TdApi.FormattedText(
                        when (value) {
                            is TdApi.MessageSticker -> "[sticker ${value.sticker.emoji}]"
                            is TdApi.MessageAnimatedEmoji -> value.emoji
                            is TdApi.MessagePoll -> "[poll]"
                            else -> "[${value.javaClass.simpleName.removePrefix("Message")}]"
                        },
                        null,
                    ),
                ),
            )
        }

    private suspend fun contentBlocksForPending(content: TdApi.MessageContent): List<Block> =
        when (val value = content) {
            is TdApi.MessageText -> listOf(Block.Text(value.text))
            is TdApi.MessageRichMessage -> RichContent.flatten(value.message)
            else -> listOf(
                Block.Text(
                    TdApi.FormattedText(
                        "[${value.javaClass.simpleName.removePrefix("Message")}]",
                        null,
                    ),
                ),
            )
        }

    private fun caption(caption: TdApi.FormattedText, fallback: String): List<Block> =
        listOf(Block.Text(if (caption.text.isBlank()) TdApi.FormattedText(fallback, null) else caption))

    private fun toReactions(info: TdApi.MessageInteractionInfo?): List<Reaction> =
        info?.reactions?.reactions.orEmpty().mapNotNull { reaction ->
            if (reaction.totalCount <= 0) {
                null
            } else {
                Reaction(
                    emoji = when (val type = reaction.type) {
                        is TdApi.ReactionTypeEmoji -> type.emoji
                        is TdApi.ReactionTypeCustomEmoji -> "✨"
                        else -> "⭐"
                    },
                    count = reaction.totalCount,
                    chosen = reaction.isChosen,
                    emojiOnly = reaction.type is TdApi.ReactionTypeEmoji,
                )
            }
        }

    /* ---- Caches, avatars, helpers ----------------------------------------- */

    private fun cacheUser(user: TdApi.User) {
        userCache[user.id] = user
        val photo = user.profilePhoto?.small ?: return
        avatarFileOwner[photo.id] = user.id
        if (photo.local.isDownloadingCompleted && photo.local.path.isNotEmpty()) {
            avatars.update { it + (user.id to photo.local.path) }
        } else if (photo.local.canBeDownloaded && !photo.local.isDownloadingActive) {
            scope.launch {
                runCatching { exec(TdApi.DownloadFile(photo.id, 16, 0, 0, false)) }
            }
        }
    }

    private fun displayName(user: TdApi.User): String =
        listOf(user.firstName, user.lastName)
            .filter { it.isNotBlank() }
            .joinToString(" ")
            .ifBlank { "user ${user.id}" }

    private suspend fun <T : TdApi.Object> exec(query: TdApi.Function<T>): T =
        suspendCancellableCoroutine { continuation ->
            val current = client
            if (current == null) {
                continuation.resumeWithException(TdException(0, "TDLib is not ready"))
            } else {
                current.send(query) { result ->
                    if (!continuation.isActive) return@send
                    if (result is TdApi.Error) {
                        continuation.resumeWithException(TdException(result.code, result.message))
                    } else {
                        @Suppress("UNCHECKED_CAST")
                        continuation.resume(result as T)
                    }
                }
            }
        }

    private companion object {
        const val TAG = "VerityTd"
        val sortKey: (ChatMessage) -> Long = { if (it.id < 0) Long.MAX_VALUE else it.id }
    }
}
