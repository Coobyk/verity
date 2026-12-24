package sh.coobyk.verity.data

import org.drinkless.tdlib.TdApi

/** A bot DM shown in the main list. */
data class DirectChat(
    val chatId: Long,
    val userId: Long,
    val name: String,
    val username: String,
    val available: Boolean,
    val unread: Int = 0,
    val preview: String = "",
    val lastDate: Long = 0L,
)

/** Inline LaTeX stored at [offset] inside a text block's string. */
data class InlineMath(val offset: Int, val tex: String)

sealed interface Block {
    data class Text(
        val formatted: TdApi.FormattedText,
        val math: List<InlineMath> = emptyList(),
    ) : Block

    data class Math(val tex: String, val display: Boolean) : Block
}

data class Reaction(
    val emoji: String,
    val count: Int,
    val chosen: Boolean,
    /** Only standard emoji reactions can be toggled by this client. */
    val emojiOnly: Boolean = true,
)

data class ChatMessage(
    val id: Long,
    val date: Long,
    val sender: String,
    val senderId: Long?,
    val blocks: List<Block>,
    val reactions: List<Reaction> = emptyList(),
)

/** A streamed, not-yet-final bot reply (`UpdatePendingMessage`). */
data class PendingReply(
    val draftId: Long,
    val blocks: List<Block>,
    val canStop: Boolean,
)

data class Conversation(
    val chatId: Long,
    val userId: Long,
    val title: String,
    val subtitle: String = "",
    val available: Boolean = true,
)

data class Account(
    val id: Long,
    val name: String,
    val username: String?,
)
