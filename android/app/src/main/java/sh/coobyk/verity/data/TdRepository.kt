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
import org.drinkless.tdlib.TdApi
import org.drinkless.tdlib.Client
import sh.coobyk.verity.BuildConfig
import java.io.File
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/* ---------------------------------------------------------------------------
 * UI-facing models — identical to what the Compose screens already consume
 * (previously fed by the `verity serve` HTTP bridge; now fed by TDLib).
 * ------------------------------------------------------------------------- */

data class Topic(val id: Long, val title: String)

data class DirectChat(
    val userId: Long,
    val chatId: Long,
    val name: String,
    val label: String,
    val available: Boolean,
    val unread: Int = 0,
    val lastPreview: String = "",
    val lastDate: Long = 0L,
)

data class InlineMath(val offset: Int, val tex: String)

sealed interface MsgBlock {
    data class Text(
        val ft: TdApi.FormattedText,
        val inlineMath: List<InlineMath> = emptyList(),
    ) : MsgBlock
    data class Math(val tex: String, val display: Boolean) : MsgBlock
}

data class Reaction(
    val emoji: String,
    val count: Int,
    val chosen: Boolean,
    /** Only standard-emoji reactions can be toggled by the client. */
    val emojiType: Boolean = true,
)

data class ChatMessage(
    val id: Long,
    val date: Long, // epoch seconds
    val sender: String,
    val senderId: Long?,
    val blocks: List<MsgBlock>,
    val reactions: List<Reaction> = emptyList(),
)

/** A streamed/incomplete bot reply (`UpdatePendingMessage`). */
data class PendingMessage(
    val draftId: Long,
    val blocks: List<MsgBlock>,
    val canStop: Boolean,
)

enum class ConversationKind { TOPIC, DM }

data class Conversation(
    val kind: ConversationKind,
    val id: Long,
    val title: String,
    val subtitle: String = "",
    val available: Boolean = true,
    /** TDLib chat id; differs from [id] (user id) for some private chats. */
    val chatId: Long = id,
)

class TdException(val code: Int, message: String) : Exception(message)

private const val INLINE_MATH_PLACEHOLDER = '\uFFFC'

/**
 * Data layer over TDLib (`libtdjni` + the generated `TdApi` classes, vendored
 * under `org/drinkless`). Owns the single `Client`, the auth state machine and
 * caches of chats/users. All flows are safe to collect on the main thread —
 * TDLib delivers callbacks on its own handler thread and StateFlow marshals
 * the hand-off for free.
 */
class TdRepository(context: Context) {

    sealed interface AuthState {
        /** Client created, waiting for TDLib to ask for parameters/phone. */
        data object Starting : AuthState
        data object WaitPhone : AuthState
        data object WaitCode : AuthState
        data object WaitPassword : AuthState
        /** QR/link confirmation on another device. */
        data object WaitOtherDevice : AuthState
        data object Ready : AuthState
    }

    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    // -- Flows the ViewModel exposes -----------------------------------------

    val authState = MutableStateFlow<AuthState>(AuthState.Starting)
    /** Transient error during login (bad code etc). */
    val authError = MutableStateFlow<String?>(null)
    /** True while an auth request is in flight. */
    val authBusy = MutableStateFlow(false)
    /** Code delivery info for the current `WaitCode` step (timeout, type). */
    val codeInfo = MutableStateFlow<TdApi.AuthenticationCodeInfo?>(null)
    /** `tg://` link offered by `WaitOtherDeviceConfirmation`. */
    val otherDeviceLink = MutableStateFlow<String?>(null)

    /** TDLib connection to Telegram reached `ConnectionStateReady`. */
    val connected = MutableStateFlow(false)
    val me = MutableStateFlow<Long?>(null)
    val meName = MutableStateFlow<String?>(null)
    val meHandle = MutableStateFlow<String?>(null)

    val topics = MutableStateFlow<List<Topic>>(emptyList())
    val dms = MutableStateFlow<List<DirectChat>>(emptyList())

    /** Messages of the currently open conversation, oldest first. */
    val messages = MutableStateFlow<List<ChatMessage>>(emptyList())

    /** Streamed draft of the bot's next reply in the open conversation. */
    val pending = MutableStateFlow<PendingMessage?>(null)

    /** True while the bot is typing in the open conversation. */
    val typing = MutableStateFlow(false)

    /** True while a chat-list refresh is in flight (pull-to-refresh). */
    val loading = MutableStateFlow(false)

    /** One-shot status string surfaced as a snackbar. */
    val status = MutableStateFlow<String?>(null)

    // -- TDLib state ----------------------------------------------------------

    @Volatile
    private var client: Client? = null

    /** chatId -> Chat (populated by UpdateNewChat + GetChat). */
    private val chats = ConcurrentHashMap<Long, TdApi.Chat>()

    /** userId -> User. */
    private val users = ConcurrentHashMap<Long, TdApi.User>()

    /** forumTopicId -> forum supergroup chatId. */
    private val topicChat = ConcurrentHashMap<Long, Long>()

    /** forumTopicId -> a real message id inside the thread. */
    private val topicMsgId = ConcurrentHashMap<Long, Long>()

    /** userId -> local path of the downloaded small profile photo. */
    val avatars = MutableStateFlow<Map<Long, String>>(emptyMap())

    /** fileId -> userId, so UpdateFile completions find their owner. */
    private val avatarFileToUser = ConcurrentHashMap<Int, Long>()

    private fun cacheUser(u: TdApi.User) {
        users[u.id] = u
        val f = u.profilePhoto?.small ?: return
        avatarFileToUser[f.id] = u.id
        if (f.local.isDownloadingCompleted && f.local.path.isNotEmpty()) {
            avatars.update { it + (u.id to f.local.path) }
        } else {
            scope.launch {
                runCatching {
                    exec(TdApi.DownloadFile(f.id, 16, 0, 0, false))
                }
            }
        }
    }

    private class OpenConv(
        val chatId: Long,
        val topicId: Long,
        val msgId: Long,
    )

    @Volatile
    private var openConv: OpenConv? = null

    private val refreshing = AtomicBoolean(false)

    @Volatile
    private var refreshAgain = false

    private var refreshScheduled: Job? = null
    private var pendingTimeout: Job? = null
    private var typingTimeout: Job? = null
    private var pendingPeriodSec = 30L

    init {
        // The vendored Client.java loads `tdjni` itself in a static block; do it
        // here too so a missing .so degrades into an error instead of a crash.
        val libOk = runCatching { System.loadLibrary("tdjni") }
            .onFailure { Log.w(TAG, "libtdjni not loaded", it) }
            .isSuccess
        if (libOk) {
            runCatching { Client.execute(TdApi.SetLogVerbosityLevel(1)) }
            newClient()
        } else {
            authError.value = "TDLib native library (libtdjni) is missing"
        }
    }

    /* ---- Client + update dispatch ----------------------------------------- */

    private fun newClient() {
        client = Client.create(
            { obj -> onUpdate(obj) },
            { t -> Log.w(TAG, "update handler exception", t) },
            { t -> Log.w(TAG, "default exception handler", t) },
        )
    }

    private fun onUpdate(obj: TdApi.Object) {
        when (obj.constructor) {
            TdApi.UpdateAuthorizationState.CONSTRUCTOR ->
                onAuthState((obj as TdApi.UpdateAuthorizationState).authorizationState)

            TdApi.UpdateNewChat.CONSTRUCTOR -> {
                val chat = (obj as TdApi.UpdateNewChat).chat
                chats[chat.id] = chat
                scheduleRefresh()
            }

            TdApi.UpdateChatTitle.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateChatTitle
                chats[u.chatId]?.let { it.title = u.title }
                scheduleRefresh()
            }

            TdApi.UpdateChatPosition.CONSTRUCTOR -> {
                // A chat entered/left the main list.
                val u = obj as TdApi.UpdateChatPosition
                if (u.position.list.constructor == TdApi.ChatListMain.CONSTRUCTOR) {
                    scheduleRefresh()
                }
            }

            TdApi.UpdateChatLastMessage.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateChatLastMessage
                chats[u.chatId]?.let { it.lastMessage = u.lastMessage }
                scheduleRefresh()
            }

            TdApi.UpdateChatReadInbox.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateChatReadInbox
                chats[u.chatId]?.let { it.unreadCount = u.unreadCount }
                scheduleRefresh()
            }

            TdApi.UpdateChatPermissions.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateChatPermissions
                chats[u.chatId]?.let { it.permissions = u.permissions }
                scheduleRefresh()
            }

            TdApi.UpdateUser.CONSTRUCTOR -> {
                cacheUser((obj as TdApi.UpdateUser).user)
                scheduleRefresh()
            }

            TdApi.UpdateFile.CONSTRUCTOR -> {
                val f = (obj as TdApi.UpdateFile).file
                val uid = avatarFileToUser[f.id]
                if (uid != null && f.local.isDownloadingCompleted &&
                    f.local.path.isNotEmpty()
                ) {
                    avatars.update { it + (uid to f.local.path) }
                }
            }

            TdApi.UpdateNewMessage.CONSTRUCTOR ->
                onNewMessage((obj as TdApi.UpdateNewMessage).message)

            TdApi.UpdateMessageSendSucceeded.CONSTRUCTOR ->
                onSendSucceeded(obj as TdApi.UpdateMessageSendSucceeded)

            TdApi.UpdateMessageSendFailed.CONSTRUCTOR ->
                onSendFailed(obj as TdApi.UpdateMessageSendFailed)

            TdApi.UpdatePendingMessage.CONSTRUCTOR ->
                onPendingMessage(obj as TdApi.UpdatePendingMessage)

            TdApi.UpdateStopMessageDraft.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateStopMessageDraft
                val open = openConv
                if (open != null && open.chatId == u.chatId &&
                    pending.value?.draftId == u.draftId
                ) {
                    clearPending()
                }
            }

            TdApi.UpdateChatAction.CONSTRUCTOR ->
                onChatAction(obj as TdApi.UpdateChatAction)

            TdApi.UpdateMessageContent.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateMessageContent
                val open = openConv
                if (open != null && u.chatId == open.chatId) {
                    scope.launch {
                        val newBlocks = contentBlocks(u.chatId, u.messageId, u.newContent)
                        messages.update { list ->
                            list.map {
                                if (it.id == u.messageId) it.copy(blocks = newBlocks) else it
                            }
                        }
                    }
                }
            }

            TdApi.UpdateMessageInteractionInfo.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateMessageInteractionInfo
                val open = openConv
                if (open != null && u.chatId == open.chatId) {
                    val reactions = toReactions(u.interactionInfo)
                    messages.update { list ->
                        list.map {
                            if (it.id == u.messageId) it.copy(reactions = reactions)
                            else it
                        }
                    }
                }
            }

            TdApi.UpdateDeleteMessages.CONSTRUCTOR -> {
                val u = obj as TdApi.UpdateDeleteMessages
                val open = openConv
                if (open != null && u.chatId == open.chatId) {
                    val gone = u.messageIds.toSet()
                    messages.update { list -> list.filterNot { it.id in gone } }
                }
                scheduleRefresh()
            }

            TdApi.UpdateConnectionState.CONSTRUCTOR -> {
                val st = (obj as TdApi.UpdateConnectionState).state
                connected.value = st is TdApi.ConnectionStateReady
            }

            else -> {}
        }
    }

    /* ---- Auth state machine ------------------------------------------------ */

    private fun onAuthState(state: TdApi.AuthorizationState) {
        when (state.constructor) {
            TdApi.AuthorizationStateWaitTdlibParameters.CONSTRUCTOR -> sendParameters()
            TdApi.AuthorizationStateWaitPhoneNumber.CONSTRUCTOR -> {
                otherDeviceLink.value = null
                codeInfo.value = null
                setStep(AuthState.WaitPhone)
            }
            TdApi.AuthorizationStateWaitCode.CONSTRUCTOR -> {
                codeInfo.value = (state as TdApi.AuthorizationStateWaitCode).codeInfo
                setStep(AuthState.WaitCode)
            }
            TdApi.AuthorizationStateWaitPassword.CONSTRUCTOR -> {
                codeInfo.value = null
                setStep(AuthState.WaitPassword)
            }
            TdApi.AuthorizationStateWaitOtherDeviceConfirmation.CONSTRUCTOR -> {
                otherDeviceLink.value =
                    (state as TdApi.AuthorizationStateWaitOtherDeviceConfirmation).link
                setStep(AuthState.WaitOtherDevice)
            }
            TdApi.AuthorizationStateReady.CONSTRUCTOR -> scope.launch { onReady() }
            TdApi.AuthorizationStateLoggingOut.CONSTRUCTOR,
            TdApi.AuthorizationStateClosing.CONSTRUCTOR
            -> {
                resetState()
                authState.value = AuthState.Starting
            }
            TdApi.AuthorizationStateClosed.CONSTRUCTOR -> {
                // Session DB is wiped; a fresh client restarts the auth flow.
                resetState()
                authState.value = AuthState.Starting
                newClient()
            }
            else ->
                // WaitEmailAddress / WaitEmailCode / WaitRegistration and friends:
                // not part of the phone-code flow we support; tell the user.
                status.value = "Telegram asks for ${state.javaClass.simpleName} — " +
                    "finish logging in on another device"
        }
    }

    private fun setStep(step: AuthState) {
        authError.value = null
        authBusy.value = false
        authState.value = step
    }

    private fun sendParameters() {
        val dir = File(appContext.filesDir, "td").apply { mkdirs() }.absolutePath
        client?.send(
            TdApi.SetTdlibParameters(
                false, dir, dir, ByteArray(0),
                true, true, true, false,
                BuildConfig.TDLIB_API_ID, BuildConfig.TDLIB_API_HASH,
                Locale.getDefault().language.ifBlank { "en" },
                "${Build.MANUFACTURER} ${Build.MODEL}".trim(),
                "Android ${Build.VERSION.RELEASE}",
                BuildConfig.VERSION_NAME,
            ),
        ) { obj ->
            if (obj is TdApi.Error) {
                authError.value = "TDLib params: ${obj.message}"
            }
        }
    }

    private suspend fun onReady() {
        authState.value = AuthState.Ready
        authBusy.value = false
        authError.value = null
        codeInfo.value = null
        otherDeviceLink.value = null
        runCatching {
            val user = exec(TdApi.GetMe())
            me.value = user.id
            meName.value = displayName(user)
            meHandle.value = user.usernames?.activeUsernames?.firstOrNull()
        }
        loadPendingPeriod()
        refreshChats()
    }

    private fun resetState() {
        pendingTimeout?.cancel()
        typingTimeout?.cancel()
        openConv = null
        chats.clear()
        users.clear()
        topicChat.clear()
        topicMsgId.clear()
        avatarFileToUser.clear()
        topics.value = emptyList()
        dms.value = emptyList()
        messages.value = emptyList()
        pending.value = null
        typing.value = false
        avatars.value = emptyMap()
        connected.value = false
        loading.value = false
        me.value = null
        meName.value = null
        meHandle.value = null
        pendingPeriodSec = 30L
    }

    fun sendPhone(phone: String) = authCall {
        val normalized = phone.trim().filter { it.isDigit() || it == '+' }
        exec(TdApi.SetAuthenticationPhoneNumber(normalized, null))
    }

    fun sendCode(code: String) = authCall {
        exec(TdApi.CheckAuthenticationCode(code.trim()))
    }

    fun resendCode() = authCall {
        exec(TdApi.ResendAuthenticationCode(null))
    }

    fun sendPassword(password: String) = authCall {
        exec(TdApi.CheckAuthenticationPassword(password))
    }

    fun logout() {
        resetState()
        scope.launch {
            runCatching { exec(TdApi.LogOut()) }
                .onFailure { status.value = it.message }
        }
    }

    private fun authCall(block: suspend () -> Unit) {
        if (authBusy.value) return
        authError.value = null
        authBusy.value = true
        scope.launch {
            try {
                block()
            } catch (e: Exception) {
                authError.value = friendlyAuthError(e)
            } finally {
                authBusy.value = false
            }
        }
    }

    private fun friendlyAuthError(e: Exception): String {
        val code = (e as? TdException)?.code ?: 0
        val msg = e.message.orEmpty()
        return when {
            msg.startsWith("PHONE_NUMBER_INVALID") ->
                "That phone number doesn't look right."
            msg.startsWith("PHONE_NUMBER_BANNED") ->
                "This phone number is banned from Telegram."
            msg.startsWith("PHONE_CODE_INVALID") -> "That code isn't right."
            msg.startsWith("PHONE_CODE_EXPIRED") ->
                "That code expired. Request a new one."
            msg.startsWith("PHONE_CODE_EMPTY") -> "Enter the code Telegram sent you."
            msg.startsWith("PASSWORD_HASH_INVALID") -> "That password isn't right."
            msg.startsWith("API_ID_INVALID") ->
                "Telegram rejected the API credentials. Check tdlib.apiId/apiHash."
            code == 420 -> {
                val secs = Regex("\\d+").find(msg)?.value
                if (secs != null) "Too many attempts. Try again in ${secs}s."
                else "Too many attempts. Try again later."
            }
            msg.isBlank() -> "Something went wrong. Try again."
            else -> msg
        }
    }

    /* ---- Chat listing ------------------------------------------------------ */

    fun refreshChats(showSpinner: Boolean = true) {
        if (authState.value != AuthState.Ready) return
        if (!refreshing.compareAndSet(false, true)) {
            refreshAgain = true
            return
        }
        loading.value = showSpinner
        scope.launch {
            try {
                val ids = exec(TdApi.GetChats(TdApi.ChatListMain(), 200)).chatIds
                val dmRows = ArrayList<DirectChat>()
                val topicRows = ArrayList<Topic>()
                for (id in ids) {
                    val chat = chats[id]
                        ?: runCatching { exec(TdApi.GetChat(id)) }.getOrNull()
                            ?.also { chats[id] = it }
                        ?: continue
                    when (val type = chat.type) {
                        is TdApi.ChatTypePrivate -> {
                            val user = users[type.userId]
                                ?: runCatching { exec(TdApi.GetUser(type.userId)) }
                                    .getOrNull()?.also { cacheUser(it) }
                            if (user != null && user.type is TdApi.UserTypeBot) {
                                dmRows += DirectChat(
                                    userId = type.userId,
                                    chatId = chat.id,
                                    name = chat.title.ifBlank { displayName(user) },
                                    label = usernameLabel(user),
                                    available = chat.permissions.canSendBasicMessages,
                                    unread = chat.unreadCount,
                                    lastPreview = previewOf(chat.lastMessage),
                                    lastDate = chat.lastMessage?.date?.toLong() ?: 0L,
                                )
                            }
                        }
                        is TdApi.ChatTypeSupergroup -> {
                            if (!type.isChannel) {
                                loadTopics(chat.id, topicRows)
                            }
                        }
                        else -> {}
                    }
                }
                dms.value = dmRows.sortedBy { it.name.lowercase() }
                topics.value = topicRows
            } catch (e: Exception) {
                if (dms.value.isEmpty()) status.value = e.message ?: "Can't load chats"
            } finally {
                refreshing.set(false)
                loading.value = false
                if (refreshAgain) {
                    refreshAgain = false
                    refreshChats(showSpinner)
                }
            }
        }
    }

    private suspend fun loadTopics(chatId: Long, out: MutableList<Topic>) {
        // A non-forum group fails with an Error — swallowed by runCatching.
        val res = runCatching {
            exec(TdApi.GetForumTopics(chatId, "", 0, 0L, 0, 100))
        }.getOrNull() ?: return
        for (t in res.topics) {
            val info = t.info
            val tid = info.forumTopicId.toLong()
            topicChat[tid] = chatId
            t.lastMessage?.let { topicMsgId[tid] = it.id }
            out += Topic(id = tid, title = info.name)
        }
    }

    /** Debounced refresh — coalesces bursts of position/title/user updates. */
    private fun scheduleRefresh() {
        if (authState.value != AuthState.Ready) return
        if (refreshScheduled?.isActive == true) return
        refreshScheduled = scope.launch {
            delay(600)
            refreshChats(showSpinner = false)
        }
    }

    private suspend fun loadPendingPeriod() {
        val opt = runCatching {
            exec(TdApi.GetOption("pending_text_message_period"))
        }.getOrNull()
        if (opt is TdApi.OptionValueInteger && opt.value > 0) {
            pendingPeriodSec = opt.value.coerceIn(5, 300)
        }
    }

    private fun previewOf(m: TdApi.Message?): String {
        if (m == null) return ""
        val raw = when (val c = m.content) {
            is TdApi.MessageText -> c.text.text
            is TdApi.MessageRichMessage -> richPlainText(c.message)
            is TdApi.MessagePhoto -> c.caption.text.ifBlank { "[photo]" }
            is TdApi.MessageVideo -> c.caption.text.ifBlank { "[video]" }
            is TdApi.MessageDocument -> c.caption.text.ifBlank {
                c.document.fileName.ifBlank { "[file]" }
            }
            is TdApi.MessageVoiceNote -> c.caption.text.ifBlank { "[voice]" }
            is TdApi.MessageSticker -> "[sticker ${c.sticker.emoji}]"
            is TdApi.MessageAnimatedEmoji -> c.emoji
            else -> "[${c.javaClass.simpleName.removePrefix("Message").lowercase()}]"
        }
        return raw.replace(Regex("\\s+"), " ").trim().take(160)
    }

    private fun richPlainText(rm: TdApi.RichMessage): String =
        rm.blocks.joinToString(" ") { b ->
            when (b) {
                is TdApi.PageBlockTitle -> richTextPlain(b.title)
                is TdApi.PageBlockHeader -> richTextPlain(b.header)
                is TdApi.PageBlockSubheader -> richTextPlain(b.subheader)
                is TdApi.PageBlockKicker -> richTextPlain(b.kicker)
                is TdApi.PageBlockFooter -> richTextPlain(b.footer)
                is TdApi.PageBlockSectionHeading -> richTextPlain(b.text)
                is TdApi.PageBlockParagraph -> richTextPlain(b.text)
                is TdApi.PageBlockThinking -> richTextPlain(b.text)
                is TdApi.PageBlockPreformatted -> richTextPlain(b.text)
                is TdApi.PageBlockPullQuote -> richTextPlain(b.text)
                is TdApi.PageBlockMathematicalExpression -> b.expression
                is TdApi.PageBlockList -> b.items.joinToString(" ") { item ->
                    item.blocks.filterIsInstance<TdApi.PageBlockParagraph>()
                        .joinToString(" ") { richTextPlain(it.text) }
                }
                is TdApi.PageBlockBlockQuote ->
                    b.blocks.filterIsInstance<TdApi.PageBlockParagraph>()
                        .joinToString(" ") { richTextPlain(it.text) }
                else -> ""
            }
        }.trim()

    private fun richTextPlain(rt: TdApi.RichText?): String = when (rt) {
        null -> ""
        is TdApi.RichTextPlain -> rt.text
        is TdApi.RichTexts -> rt.texts.joinToString("") { richTextPlain(it) }
        is TdApi.RichTextMathematicalExpression -> rt.expression
        is TdApi.RichTextCustomEmoji -> rt.alternativeText
        else -> {
            val t = try {
                rt.javaClass.getField("text").get(rt) as? TdApi.RichText
            } catch (_: Exception) {
                null
            }
            richTextPlain(t)
        }
    }

    /* ---- Open conversation ------------------------------------------------- */

    fun openChat(conv: Conversation) {
        val open = when (conv.kind) {
            ConversationKind.DM -> OpenConv(conv.chatId, 0L, 0L)
            ConversationKind.TOPIC -> {
                val chatId = topicChat[conv.id]
                if (chatId == null) {
                    status.value = "Can't find that topic's group — refresh the list"
                    refreshChats()
                    return
                }
                OpenConv(chatId, conv.id, topicMsgId[conv.id] ?: 0L)
            }
        }
        openConv = open
        messages.value = emptyList()
        clearPending()
        typing.value = false
        scope.launch {
            runCatching { exec(TdApi.OpenChat(open.chatId)) }
            loadHistory(open)
        }
    }

    fun closeChat() {
        val open = openConv
        openConv = null
        messages.value = emptyList()
        clearPending()
        typing.value = false
        if (open != null) {
            scope.launch { runCatching { exec(TdApi.CloseChat(open.chatId)) } }
        }
    }

    private suspend fun loadHistory(open: OpenConv) {
        // TDLib serves history from its local DB first — a single call
        // can return just the last message while the rest is still
        // fetching. Page backward (offset=0 re-includes fromMessageId,
        // so drop it on later pages) until we're satisfied.
        val all = ArrayList<TdApi.Message>()
        try {
            var from = 0L
            var idle = 0
            while (all.size < 200 && openConv === open) {
                val page = if (open.topicId != 0L) {
                    // GetMessageThreadHistory wants a message id inside
                    // the thread, not the forumTopicId.
                    if (open.msgId == 0L) break
                    exec(
                        TdApi.GetMessageThreadHistory(
                            open.chatId, open.msgId, from, 0, 100,
                        ),
                    ).messages
                } else {
                    exec(
                        TdApi.GetChatHistory(open.chatId, from, 0, 100, false),
                    ).messages
                }
                if (page.isEmpty()) break
                val fresh = if (from == 0L) page.toList() else page.drop(1)
                if (fresh.isEmpty()) {
                    // The page held only fromMessageId; the server fetch may
                    // still be in flight. Retry a couple of times, then stop.
                    if (++idle >= 4) break
                    delay(400)
                    continue
                }
                idle = 0
                all += fresh
                from = page.last().id
            }
        } catch (e: Exception) {
            if (openConv === open) status.value = e.message ?: "Can't load history"
            return
        }
        val rows = all.map { toChatMessage(it) }
        if (openConv === open) {
            // Merge instead of replace: a live message may have arrived while
            // we were paging, and replacing would drop it.
            messages.update { existing ->
                val byId = LinkedHashMap<Long, ChatMessage>()
                rows.forEach { byId[it.id] = it }
                existing.forEach { byId.putIfAbsent(it.id, it) }
                byId.values.sortedBy(sortKey)
            }
            val ids = rows.map { it.id }.filter { it > 0 }.toLongArray()
            if (ids.isNotEmpty()) {
                runCatching {
                    exec(TdApi.ViewMessages(open.chatId, ids, null, true))
                }
            }
        }
    }

    private fun onNewMessage(m: TdApi.Message) {
        val inThread = (m.topicId as? TdApi.MessageTopicForum)?.forumTopicId?.toLong() ?: 0L
        // Any incoming message invalidates a pending (streamed) reply in the thread.
        clearPendingFor(m.chatId, inThread)
        val open = openConv
        if (open != null && m.chatId == open.chatId &&
            (open.topicId == 0L || inThread == open.topicId)
        ) {
            typing.value = false
            scope.launch {
                val row = toChatMessage(m)
                messages.update { list ->
                    if (list.any { it.id == row.id }) list
                    else (list + row).sortedBy(sortKey)
                }
                if (row.id > 0) {
                    runCatching {
                        exec(
                            TdApi.ViewMessages(
                                open.chatId, longArrayOf(row.id), null, true,
                            ),
                        )
                    }
                }
            }
        }
        scheduleRefresh()
    }

    private fun onSendSucceeded(u: TdApi.UpdateMessageSendSucceeded) {
        val open = openConv
        if (open != null && u.message.chatId == open.chatId) {
            scope.launch {
                val row = toChatMessage(u.message)
                messages.update { list ->
                    val rest = list.filterNot { it.id == u.oldMessageId || it.id == row.id }
                    (rest + row).sortedBy(sortKey)
                }
            }
        }
        scheduleRefresh()
    }

    private fun onSendFailed(u: TdApi.UpdateMessageSendFailed) {
        val open = openConv
        if (open != null && u.message.chatId == open.chatId) {
            messages.update { list -> list.filterNot { it.id == u.oldMessageId } }
        }
        status.value = "Message not sent: ${u.error.message.ifBlank { "unknown error" }}"
        scheduleRefresh()
    }

    private fun onPendingMessage(u: TdApi.UpdatePendingMessage) {
        val open = openConv ?: return
        if (u.chatId != open.chatId) return
        val thread = u.forumTopicId.toLong()
        if (open.topicId != 0L && thread != open.topicId) return
        scope.launch {
            val blocks = contentBlocksForPending(u.content)
            if (openConv !== open) return@launch
            pending.value = PendingMessage(
                draftId = u.draftId,
                blocks = blocks,
                canStop = u.canStop,
            )
            schedulePendingTimeout(open.chatId, thread, u.draftId)
        }
    }

    private fun schedulePendingTimeout(chatId: Long, threadId: Long, draftId: Long) {
        pendingTimeout?.cancel()
        pendingTimeout = scope.launch {
            delay(pendingPeriodSec * 1000L)
            val open = openConv
            if (open != null && open.chatId == chatId &&
                (open.topicId == 0L || open.topicId == threadId) &&
                pending.value?.draftId == draftId
            ) {
                clearPending()
            }
        }
    }

    private fun clearPendingFor(chatId: Long, threadId: Long) {
        val open = openConv ?: return
        if (open.chatId == chatId &&
            (open.topicId == 0L || open.topicId == threadId)
        ) {
            clearPending()
        }
    }

    private fun clearPending() {
        pendingTimeout?.cancel()
        pendingTimeout = null
        pending.value = null
    }

    /** Stops the bot's streamed reply, if the server allows it. */
    fun stopPending() {
        val open = openConv ?: return
        val p = pending.value ?: return
        clearPending()
        scope.launch {
            runCatching {
                exec(
                    TdApi.StopPendingMessage(
                        open.chatId,
                        if (open.topicId == 0L) null
                        else TdApi.MessageTopicForum(open.topicId.toInt()),
                        p.draftId,
                    ),
                )
            }.onFailure { status.value = it.message ?: "Couldn't stop generation" }
        }
    }

    private fun onChatAction(u: TdApi.UpdateChatAction) {
        val open = openConv ?: return
        if (u.chatId != open.chatId) return
        val thread = (u.topicId as? TdApi.MessageTopicForum)?.forumTopicId?.toLong() ?: 0L
        if (open.topicId != 0L && thread != open.topicId) return
        val senderId = (u.senderId as? TdApi.MessageSenderUser)?.userId
        val isBot = senderId != null && senderId != me.value
        val typingNow = isBot && u.action is TdApi.ChatActionTyping
        typing.value = typingNow
        typingTimeout?.cancel()
        if (typingNow) {
            typingTimeout = scope.launch {
                delay(6000)
                typing.value = false
            }
        }
    }

    /* ---- Sending ----------------------------------------------------------- */

    /**
     * Sends [text] into the open conversation. [optimistic] is appended first;
     * on success it's replaced by the real message (UpdateNewMessage for our
     * own message may arrive first — deduped by id either way).
     */
    suspend fun send(text: String, optimistic: ChatMessage) {
        val open = openConv ?: return
        messages.update { it + optimistic }
        val content = TdApi.InputMessageText(TdApi.FormattedText(text, null), null, false)
        val sent = try {
            exec(TdSend.message(open.chatId, open.topicId, content))
        } catch (e: Exception) {
            messages.update { list -> list.filterNot { it.id == optimistic.id } }
            status.value = e.message ?: "Send failed"
            return
        }
        val row = toChatMessage(sent)
        messages.update { list ->
            (list.filterNot { it.id == optimistic.id || it.id == row.id } + row)
                .sortedBy(sortKey)
        }
    }

    /** Single home for the SendMessage call — topic routing lives here. */
    private object TdSend {
        fun message(
            chatId: Long,
            threadId: Long,
            content: TdApi.InputMessageContent,
        ): TdApi.SendMessage =
            TdApi.SendMessage(
                chatId,
                if (threadId == 0L) null else TdApi.MessageTopicForum(threadId.toInt()),
                null, null, null, content,
            )
    }

    /* ---- Request plumbing -------------------------------------------------- */

    private suspend fun <T : TdApi.Object> exec(fn: TdApi.Function<T>): T =
        suspendCancellableCoroutine { cont ->
            val c = client
            if (c == null) {
                cont.resumeWithException(TdException(0, "TDLib not ready"))
            } else {
                c.send(fn) { obj ->
                    if (obj is TdApi.Error) {
                        cont.resumeWithException(TdException(obj.code, obj.message))
                    } else {
                        @Suppress("UNCHECKED_CAST")
                        cont.resume(obj as T)
                    }
                }
            }
        }

    private suspend fun toChatMessage(m: TdApi.Message): ChatMessage {
        var senderId: Long? = null
        var sender = "?"
        when (val s = m.senderId) {
            is TdApi.MessageSenderUser -> {
                senderId = s.userId
                val u = users[s.userId]
                    ?: runCatching { exec(TdApi.GetUser(s.userId)) }
                        .getOrNull()?.also { cacheUser(it) }
                sender = u?.let { displayName(it) } ?: "user ${s.userId}"
            }
            is TdApi.MessageSenderChat -> {
                val c = chats[s.chatId]
                    ?: runCatching { exec(TdApi.GetChat(s.chatId)) }
                        .getOrNull()?.also { chats[it.id] = it }
                sender = c?.title ?: "chat ${s.chatId}"
            }
        }
        return ChatMessage(
            id = m.id,
            date = m.date.toLong(),
            sender = sender,
            senderId = senderId,
            blocks = contentBlocks(m.chatId, m.id, m.content),
            reactions = toReactions(m.interactionInfo),
        )
    }

    private fun toReactions(info: TdApi.MessageInteractionInfo?): List<Reaction> =
        info?.reactions?.reactions.orEmpty().mapNotNull { r ->
            if (r.totalCount <= 0) {
                null
            } else {
                val emojiType = r.type is TdApi.ReactionTypeEmoji
                Reaction(
                    emoji = when (val t = r.type) {
                        is TdApi.ReactionTypeEmoji -> t.emoji
                        is TdApi.ReactionTypeCustomEmoji -> "✨"
                        else -> "⭐" // paid
                    },
                    count = r.totalCount,
                    chosen = r.isChosen,
                    emojiType = emojiType,
                )
            }
        }

    /** Adds/removes a standard-emoji reaction, optimistically. */
    fun toggleReaction(messageId: Long, r: Reaction) {
        if (!r.emojiType) return
        val open = openConv ?: return
        messages.update { list ->
            list.map { m ->
                if (m.id != messageId) {
                    m
                } else {
                    var found = false
                    val updated = m.reactions.mapNotNull { existing ->
                        if (existing.emoji != r.emoji) {
                            existing
                        } else {
                            found = true
                            val count = existing.count + if (existing.chosen) -1 else 1
                            if (count <= 0) null
                            else existing.copy(count = count, chosen = !existing.chosen)
                        }
                    }.let { list ->
                        if (!found && !r.chosen) {
                            list + Reaction(r.emoji, 1, true)
                        } else {
                            list
                        }
                    }
                    m.copy(reactions = updated)
                }
            }
        }
        scope.launch {
            val type = TdApi.ReactionTypeEmoji(r.emoji)
            runCatching {
                if (r.chosen) {
                    exec<TdApi.Ok>(
                        TdApi.RemoveMessageReaction(open.chatId, messageId, type),
                    )
                } else {
                    exec<TdApi.Ok>(
                        TdApi.AddMessageReaction(
                            open.chatId, messageId, type, false, true,
                        ),
                    )
                }
            }.onFailure {
                status.value = it.message ?: "Reaction failed"
                // Roll back to the server's view.
                runCatching {
                    val m = exec(TdApi.GetMessage(open.chatId, messageId))
                    val reactions = toReactions(m.interactionInfo)
                    messages.update { list ->
                        list.map {
                            if (it.id == messageId) it.copy(reactions = reactions) else it
                        }
                    }
                }
            }
        }
    }

    private suspend fun contentBlocksForPending(content: TdApi.MessageContent): List<MsgBlock> =
        when (val c = content) {
            is TdApi.MessageText -> textOnly(c.text)
            is TdApi.MessageRichMessage -> richToBlocks(c.message)
            else -> textOnly(
                plain("[${c.javaClass.simpleName.removePrefix("Message")}]"),
            )
        }

    private suspend fun contentBlocks(
        chatId: Long,
        messageId: Long,
        content: TdApi.MessageContent,
    ): List<MsgBlock> =
        when (val c = content) {
            is TdApi.MessageText -> textOnly(c.text)
            is TdApi.MessageRichMessage -> {
                var rm = c.message
                if (!rm.isFull && messageId > 0) {
                    rm = runCatching {
                        exec(TdApi.GetFullRichMessage(chatId, messageId))
                    }.getOrNull() ?: rm
                }
                richToBlocks(rm)
            }
            is TdApi.MessagePhoto -> textOnly(orCaption(c.caption, "[photo]"))
            is TdApi.MessageVideo -> textOnly(orCaption(c.caption, "[video]"))
            is TdApi.MessageDocument -> textOnly(
                orCaption(c.caption, c.document.fileName.ifBlank { "[file]" }),
            )
            is TdApi.MessageVoiceNote -> textOnly(orCaption(c.caption, "[voice]"))
            else -> textOnly(plain(
                when (c) {
                    is TdApi.MessageSticker -> "[sticker ${c.sticker.emoji}]"
                    is TdApi.MessageAnimatedEmoji -> c.emoji
                    is TdApi.MessagePoll -> "[poll]"
                    else -> "[${c.javaClass.simpleName.removePrefix("Message")}]"
                },
            ))
        }

    private fun textOnly(ft: TdApi.FormattedText) = listOf(MsgBlock.Text(ft))

    private fun orCaption(ft: TdApi.FormattedText, fallback: String): TdApi.FormattedText =
        if (ft.text.isBlank()) plain(fallback) else ft

    private fun plain(s: String) = TdApi.FormattedText(s, null)

    /* ---- RichMessage (PageBlock[]) -> FormattedText ------------------------ */

    private class Flatten {
        val sb = StringBuilder()
        val entities = mutableListOf<TdApi.TextEntity>()
        val inlineMath = mutableListOf<InlineMath>()
        val blocks = mutableListOf<MsgBlock>()

        /** Emits the pending text run as a Text block and resets the builder. */
        fun flush() {
            val (ft, math) = resultPair()
            if (ft.text.isNotBlank()) blocks += MsgBlock.Text(ft, math)
            sb.clear()
            entities.clear()
            inlineMath.clear()
        }

        fun span(type: TdApi.TextEntityType, body: () -> Unit) {
            val start = sb.length
            body()
            if (sb.length > start) {
                entities += TdApi.TextEntity(start, sb.length - start, type)
            }
        }

        fun rich(rt: TdApi.RichText?) {
            when (rt) {
                null -> Unit
                is TdApi.RichTextPlain -> sb.append(rt.text)
                is TdApi.RichTexts -> rt.texts.forEach { rich(it) }
                is TdApi.RichTextBold -> span(TdApi.TextEntityTypeBold()) { rich(rt.text) }
                is TdApi.RichTextItalic -> span(TdApi.TextEntityTypeItalic()) { rich(rt.text) }
                is TdApi.RichTextUnderline ->
                    span(TdApi.TextEntityTypeUnderline()) { rich(rt.text) }
                is TdApi.RichTextStrikethrough ->
                    span(TdApi.TextEntityTypeStrikethrough()) { rich(rt.text) }
                is TdApi.RichTextFixed -> span(TdApi.TextEntityTypeCode()) { rich(rt.text) }
                is TdApi.RichTextSpoiler ->
                    span(TdApi.TextEntityTypeSpoiler()) { rich(rt.text) }
                is TdApi.RichTextUrl ->
                    span(TdApi.TextEntityTypeTextUrl(rt.url)) { rich(rt.text) }
                is TdApi.RichTextEmailAddress ->
                    span(TdApi.TextEntityTypeTextUrl("mailto:${rt.emailAddress}")) {
                        rich(rt.text)
                    }
                is TdApi.RichTextPhoneNumber ->
                    span(TdApi.TextEntityTypeTextUrl("tel:${rt.phoneNumber}")) {
                        rich(rt.text)
                    }
                is TdApi.RichTextAnchorLink ->
                    if (rt.url.isNotBlank()) {
                        span(TdApi.TextEntityTypeTextUrl(rt.url)) { rich(rt.text) }
                    } else {
                        rich(rt.text)
                    }
                is TdApi.RichTextCustomEmoji -> sb.append(rt.alternativeText)
                is TdApi.RichTextMathematicalExpression -> {
                    // Keep inline math inside the text flow; the UI swaps the
                    // placeholder for a rendered image.
                    inlineMath += InlineMath(sb.length, rt.expression)
                    sb.append(INLINE_MATH_PLACEHOLDER)
                }
                is TdApi.RichTextIcon -> Unit
                is TdApi.RichTextAnchor -> Unit
                is TdApi.RichTextButton -> rich(rt.button.text)
                is TdApi.RichTextDateTime -> rich(rt.text)
                // mention / hashtag / cashtag / botcommand / card / ton /
                // sub / super / marked / diff / reference / mentionname —
                // children carry the visible text; styling is cosmetic.
                else -> richField(rt)
            }
        }

        /** Recurses into a wrapper's `text` child without extra styling. */
        private fun richField(rt: TdApi.RichText) {
            val t = try {
                rt.javaClass.getField("text").get(rt) as? TdApi.RichText
            } catch (_: Exception) {
                null
            }
            if (t != null) rich(t)
        }

        fun block(b: TdApi.PageBlock, depth: Int = 0) {
            val nl = if (depth == 0) "\n\n" else "\n"
            when (b) {
                is TdApi.PageBlockTitle ->
                    span(TdApi.TextEntityTypeBold()) { rich(b.title) }.also { br(nl) }
                is TdApi.PageBlockHeader ->
                    span(TdApi.TextEntityTypeBold()) { rich(b.header) }.also { br(nl) }
                is TdApi.PageBlockSubheader -> rich(b.subheader).also { br(nl) }
                is TdApi.PageBlockKicker -> rich(b.kicker).also { br(nl) }
                is TdApi.PageBlockFooter ->
                    span(TdApi.TextEntityTypeItalic()) { rich(b.footer) }
                        .also { br(nl) }
                is TdApi.PageBlockSectionHeading ->
                    span(TdApi.TextEntityTypeBold()) { rich(b.text) }.also { br(nl) }
                is TdApi.PageBlockParagraph -> rich(b.text).also { br(nl) }
                is TdApi.PageBlockThinking ->
                    span(TdApi.TextEntityTypeItalic()) { rich(b.text) }
                        .also { br(nl) }
                is TdApi.PageBlockPreformatted ->
                    span(TdApi.TextEntityTypePre()) { rich(b.text) }.also { br(nl) }
                is TdApi.PageBlockMathematicalExpression -> {
                    flush()
                    blocks += MsgBlock.Math(b.expression, display = true)
                }
                is TdApi.PageBlockBlockQuote -> {
                    b.blocks.forEach { block(it, depth + 1) }
                    b.credit?.let {
                        span(TdApi.TextEntityTypeItalic()) {
                            sb.append("— ")
                            rich(it)
                        }
                        br("\n")
                    }
                    br("\n")
                }
                is TdApi.PageBlockPullQuote -> pullQuote(b.text, b.credit, nl)
                is TdApi.PageBlockExpandableBlockQuote ->
                    pullQuote(b.text, b.credit, nl)
                is TdApi.PageBlockList -> {
                    b.items.forEach { item ->
                        sb.append(
                            if (item.label.isBlank()) "• " else "${item.label} ",
                        )
                        item.blocks.forEach { block(it, depth + 1) }
                        br("\n")
                    }
                    br("\n")
                }
                is TdApi.PageBlockDetails -> {
                    span(TdApi.TextEntityTypeBold()) { rich(b.header) }
                    br("\n")
                    b.blocks.forEach { block(it, depth + 1) }
                    br("\n")
                }
                is TdApi.PageBlockTable -> {
                    b.cells.forEach { row ->
                        row.forEachIndexed { i, cell ->
                            if (i > 0) sb.append("  |  ")
                            rich(cell.text)
                        }
                        br("\n")
                    }
                    b.caption?.let { rich(it); br("\n") }
                    br("\n")
                }
                is TdApi.PageBlockDivider -> sb.append("———").also { br(nl) }
                is TdApi.PageBlockCover -> {
                    block(b.cover, depth + 1)
                    br(nl)
                }
                is TdApi.PageBlockCollage, is TdApi.PageBlockSlideshow -> {
                    val blocks = when (b) {
                        is TdApi.PageBlockCollage -> b.blocks
                        else -> (b as TdApi.PageBlockSlideshow).blocks
                    }
                    blocks.forEach { block(it, depth + 1) }
                    br("\n")
                }
                is TdApi.PageBlockRelatedArticles -> {
                    rich(b.header).also { br("\n") }
                }
                else -> sb.append(mediaLabel(b)).also { br(nl) }
            }
        }

        private fun pullQuote(
            text: TdApi.RichText?, credit: TdApi.RichText?, nl: String,
        ) {
            rich(text)
            credit?.let {
                br("\n")
                span(TdApi.TextEntityTypeItalic()) {
                    sb.append("— ")
                    rich(it)
                }
            }
            br(nl)
        }

        private fun mediaLabel(b: TdApi.PageBlock): String =
            "[${b.javaClass.simpleName.removePrefix("PageBlock").lowercase()}]"

        private fun br(s: String) {
            sb.append(s)
        }

        fun resultPair(): Pair<TdApi.FormattedText, List<InlineMath>> {
            val raw = sb.toString()
            var end = raw.length
            while (end > 0 && raw[end - 1] == '\n') end--
            val out = StringBuilder(end)
            // Map raw index -> output index so entity/inline-math offsets stay
            // valid when runs of 3+ newlines collapse into a paragraph break.
            val map = IntArray(end + 1)
            var i = 0
            while (i < end) {
                if (raw[i] == '\n' && i + 2 < end &&
                    raw[i + 1] == '\n' && raw[i + 2] == '\n'
                ) {
                    val outStart = out.length
                    out.append("\n\n")
                    var j = i
                    while (j < end && raw[j] == '\n') {
                        map[j] = outStart + 2
                        j++
                    }
                    map[j] = out.length
                    i = j
                } else {
                    map[i] = out.length
                    out.append(raw[i])
                    i++
                }
            }
            map[end] = out.length

            val adjusted = entities.mapNotNull { e ->
                val start = e.offset.coerceIn(0, end)
                val stop = (e.offset + e.length).coerceIn(start, end)
                val newStart = map[start]
                val newStop = map[stop]
                if (newStop > newStart) {
                    TdApi.TextEntity(newStart, newStop - newStart, e.type)
                } else {
                    null
                }
            }
            val math = inlineMath.mapNotNull { m ->
                val idx = m.offset.coerceIn(0, end)
                if (raw.getOrNull(idx) == INLINE_MATH_PLACEHOLDER) {
                    m.copy(offset = map[idx])
                } else {
                    null
                }
            }
            return TdApi.FormattedText(out.toString(), adjusted.toTypedArray()) to math
        }
    }

    private fun richToBlocks(rm: TdApi.RichMessage): List<MsgBlock> {
        val f = Flatten()
        rm.blocks.forEach { f.block(it) }
        f.flush()
        return f.blocks
    }

    private fun displayName(u: TdApi.User): String =
        listOf(u.firstName, u.lastName)
            .filter { it.isNotBlank() }
            .joinToString(" ")
            .ifBlank { "user ${u.id}" }

    private fun usernameLabel(u: TdApi.User): String {
        // INTEGRATION: `User.usernames` exists in TdApi 1.8.x. For older API
        // use `u.username` instead.
        val handle = u.usernames?.activeUsernames?.firstOrNull()
        return if (handle.isNullOrBlank()) "bot" else "@$handle"
    }

    fun clearStatus() {
        status.value = null
    }

    private companion object {
        const val TAG = "TdRepository"

        /** Optimistic rows have negative ids — keep them pinned to the end. */
        val sortKey: (ChatMessage) -> Long = { if (it.id < 0) Long.MAX_VALUE else it.id }
    }
}
