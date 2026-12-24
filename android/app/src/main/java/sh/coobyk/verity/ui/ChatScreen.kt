package sh.coobyk.verity.ui

import android.graphics.Bitmap
import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.MutableTransitionState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.InlineTextContent
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.appendInlineContent
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.Placeholder
import androidx.compose.ui.text.PlaceholderVerticalAlign
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.drinkless.tdlib.TdApi
import sh.coobyk.verity.data.Block
import sh.coobyk.verity.data.ChatMessage
import sh.coobyk.verity.data.Conversation
import sh.coobyk.verity.data.Reaction
import sh.coobyk.verity.math.MathRender
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.time.format.DateTimeFormatter

@OptIn(ExperimentalFoundationApi::class)
@Composable
fun ChatScreen(vm: AppViewModel, conv: Conversation) {
    val ui by vm.ui.collectAsStateWithLifecycle()
    val msgs by vm.messages.collectAsStateWithLifecycle()
    val pending by vm.pending.collectAsStateWithLifecycle()
    val typing by vm.typing.collectAsStateWithLifecycle()
    val me = ui.account?.id

    BackHandler { vm.back() }

    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
        Column(
            Modifier
                .widthIn(max = 680.dp)
                .fillMaxSize()
                .imePadding(),
        ) {
            Row(
                Modifier
                    .fillMaxWidth()
                    .padding(start = 4.dp, end = 8.dp, top = 4.dp, bottom = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                IconButton(onClick = { vm.back() }) {
                    Icon(
                        Icons.AutoMirrored.Filled.ArrowBack,
                        contentDescription = "Back",
                        tint = MainText,
                    )
                }
                UserAvatar(ui.avatars[conv.userId], conv.title, 36.dp)
                Column(Modifier.weight(1f).padding(start = 10.dp)) {
                    Text(
                        conv.title,
                        color = MainText,
                        fontSize = 17.sp,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        when {
                            typing -> "typing…"
                            !conv.available -> "Unavailable"
                            conv.subtitle.isNotBlank() -> conv.subtitle
                            ui.connected -> "Online"
                            else -> "Offline"
                        },
                        color = if (typing) MainText else DimText,
                        fontSize = 13.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            HorizontalDivider(color = Hairline, thickness = 0.5.dp)

            val listState = rememberLazyListState()
            val pendingItem = pending
            val total = msgs.size + if (pendingItem != null) 1 else 0
            var previousTotal by remember { mutableIntStateOf(0) }
            LaunchedEffect(total) {
                val wasEmpty = previousTotal == 0
                previousTotal = total
                if (total == 0) return@LaunchedEffect
                val firstVisible =
                    listState.layoutInfo.visibleItemsInfo.firstOrNull()?.index ?: 0
                when {
                    wasEmpty -> listState.scrollToItem(0)
                    firstVisible <= 2 -> listState.animateScrollToItem(0)
                }
            }

            var baseId by remember(conv.chatId) { mutableLongStateOf(Long.MIN_VALUE) }
            LaunchedEffect(conv.chatId, msgs.isNotEmpty()) {
                if (baseId == Long.MIN_VALUE && msgs.isNotEmpty()) {
                    baseId = msgs.last().id
                }
            }
            val played = remember(conv.chatId) { HashSet<Long>() }

            // reverseLayout anchors index 0 (newest) to the bottom so the tail
            // stays above the keyboard when the IME shrinks the viewport.
            LazyColumn(
                state = listState,
                reverseLayout = true,
                modifier = Modifier.weight(1f).fillMaxWidth(),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
            ) {
                items(
                    count = total,
                    key = { index ->
                        if (pendingItem != null && index == 0) {
                            "pending"
                        } else {
                            val offset = if (pendingItem != null) 1 else 0
                            msgs[msgs.size - 1 - (index - offset)].id
                        }
                    },
                    contentType = { index ->
                        if (pendingItem != null && index == 0) "pending" else "message"
                    },
                ) { index ->
                    if (pendingItem != null && index == 0) {
                        PendingRow(
                            title = conv.title,
                            avatarPath = ui.avatars[conv.userId],
                            blocks = pendingItem.blocks,
                            canStop = pendingItem.canStop,
                            onStop = { vm.stopPending() },
                        )
                    } else {
                        val offset = if (pendingItem != null) 1 else 0
                        val messageIndex = msgs.size - 1 - (index - offset)
                        val message = msgs[messageIndex]
                        val older = if (messageIndex > 0) msgs[messageIndex - 1] else null
                        val showDay = older == null || !sameDay(older.date, message.date)
                        val animateIn = message.id > baseId && played.add(message.id)
                        val row: @Composable () -> Unit = {
                            Column {
                                if (showDay) DayDivider(message.date)
                                MessageRow(
                                    message = message,
                                    mine = me != null && message.senderId == me,
                                    avatarPath = message.senderId?.let { ui.avatars[it] },
                                    onReaction = { vm.toggleReaction(message.id, it) },
                                )
                            }
                        }
                        if (animateIn) {
                            val appear = remember {
                                MutableTransitionState(false).apply { targetState = true }
                            }
                            AnimatedVisibility(
                                appear,
                                modifier = Modifier.animateItem(
                                    fadeInSpec = null,
                                    fadeOutSpec = null,
                                ),
                                enter = fadeIn(tween(220)) +
                                    slideInVertically(tween(220)) { it / 4 },
                                exit = fadeOut(),
                            ) {
                                row()
                            }
                        } else {
                            Box(Modifier.animateItem(fadeInSpec = null, fadeOutSpec = null)) {
                                row()
                            }
                        }
                    }
                }
            }

            Composer(
                enabled = conv.available,
                onSend = { vm.send(it) },
            )
        }
    }
}

@Composable
private fun MessageRow(
    message: ChatMessage,
    mine: Boolean,
    avatarPath: String?,
    onReaction: (Reaction) -> Unit,
) {
    if (mine) {
        Column(Modifier.fillMaxWidth(), horizontalAlignment = Alignment.End) {
            Box(
                Modifier
                    .padding(start = 56.dp, top = 2.dp, bottom = 2.dp)
                    .clip(RoundedCornerShape(20.dp))
                    .background(BubbleFill)
                    .padding(horizontal = 14.dp, vertical = 9.dp),
            ) {
                Column { message.blocks.forEach { MessageBlock(it, 20.sp) } }
            }
            ReactionChips(message.reactions, onReaction)
        }
    } else {
        Row(Modifier.fillMaxWidth().padding(top = 6.dp, bottom = 6.dp)) {
            UserAvatar(avatarPath, message.sender, 30.dp)
            Column(Modifier.weight(1f).padding(start = 10.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        message.sender,
                        color = DimText,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    Spacer(Modifier.width(6.dp))
                    Text(formatTime(message.date), color = DimText, fontSize = 12.sp)
                }
                message.blocks.forEach {
                    MessageBlock(it, 21.sp, Modifier.padding(top = 2.dp))
                }
                ReactionChips(message.reactions, onReaction)
            }
        }
    }
}

@Composable
private fun PendingRow(
    title: String,
    avatarPath: String?,
    blocks: List<Block>,
    canStop: Boolean,
    onStop: () -> Unit,
) {
    Row(Modifier.fillMaxWidth().padding(top = 6.dp, bottom = 6.dp)) {
        UserAvatar(avatarPath, title, 30.dp)
        Column(Modifier.weight(1f).padding(start = 10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    title,
                    color = DimText,
                    fontSize = 12.sp,
                    fontWeight = FontWeight.Medium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Spacer(Modifier.width(6.dp))
                Text(
                    "writing…",
                    color = DimText,
                    fontSize = 12.sp,
                    fontStyle = FontStyle.Italic,
                )
            }
            blocks.forEach {
                MessageBlock(it, 21.sp, Modifier.padding(top = 2.dp))
            }
            if (canStop) {
                Surface(
                    onClick = onStop,
                    shape = RoundedCornerShape(10.dp),
                    color = ComposerFill,
                    border = BorderStroke(0.5.dp, Hairline),
                    modifier = Modifier.padding(top = 8.dp),
                ) {
                    Text(
                        "Stop generating",
                        color = DimText,
                        fontSize = 12.sp,
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun DayDivider(epochSeconds: Long) {
    val label = dayLabel(epochSeconds)
    if (label.isBlank()) return
    Row(
        Modifier.fillMaxWidth().padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        HorizontalDivider(Modifier.weight(1f), color = Hairline, thickness = 0.5.dp)
        Text(
            label,
            color = DimText,
            fontSize = 11.sp,
            fontWeight = FontWeight.Medium,
            modifier = Modifier.padding(horizontal = 10.dp),
        )
        HorizontalDivider(Modifier.weight(1f), color = Hairline, thickness = 0.5.dp)
    }
}

@Composable
private fun ReactionChips(
    reactions: List<Reaction>,
    onToggle: (Reaction) -> Unit,
) {
    if (reactions.isEmpty()) return
    Row(
        Modifier.padding(top = 4.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        reactions.forEach { reaction ->
            val shape = RoundedCornerShape(10.dp)
            Surface(
                shape = shape,
                color = if (reaction.chosen) ChosenChip else ComposerFill,
                border = BorderStroke(
                    0.5.dp,
                    if (reaction.chosen) ChosenChip else Hairline,
                ),
                modifier = Modifier
                    .clip(shape)
                    .then(
                        if (reaction.emojiOnly) {
                            Modifier.clickable { onToggle(reaction) }
                        } else {
                            Modifier
                        },
                    ),
            ) {
                Row(
                    Modifier.padding(horizontal = 7.dp, vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(reaction.emoji, fontSize = 12.sp)
                    if (reaction.count > 1) {
                        Spacer(Modifier.width(3.dp))
                        Text(
                            reaction.count.toString(),
                            color = if (reaction.chosen) MainText else DimText,
                            fontSize = 11.sp,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun MessageBlock(
    block: Block,
    lineHeight: TextUnit,
    modifier: Modifier = Modifier,
) {
    when (block) {
        is Block.Text -> MessageText(block, lineHeight, modifier)
        is Block.Math -> MathView(block.tex, block.display, lineHeight)
    }
}

@Composable
private fun MessageText(
    block: Block.Text,
    lineHeight: TextUnit,
    modifier: Modifier = Modifier,
) {
    if (block.math.isEmpty()) {
        Text(
            remember(block.formatted) { styled(block.formatted) },
            color = MainText,
            fontSize = 15.sp,
            lineHeight = lineHeight,
            modifier = modifier,
        )
        return
    }

    val density = LocalDensity.current
    val bitmaps by produceState<Map<Int, ImageBitmap>>(
        initialValue = emptyMap(),
        block,
        density.density,
    ) {
        value = withContext(Dispatchers.Default) {
            block.math.mapNotNull { item ->
                MathRender.bitmap(item.tex, display = false, density = density.density)
                    ?.let { item.offset to it.asImageBitmap() }
            }.toMap()
        }
    }
    if (bitmaps.size != block.math.size) {
        Text(
            remember(block) { mathFallback(block) },
            color = MainText,
            fontSize = 15.sp,
            lineHeight = lineHeight,
            modifier = modifier,
        )
        return
    }

    val annotated = remember(block, bitmaps) { styledWithMath(block, bitmaps) }
    val inline = remember(block, bitmaps) {
        block.math.associate { item ->
            val image = bitmaps.getValue(item.offset)
            val ratio = if (image.height > 0) {
                image.width.toFloat() / image.height
            } else {
                1f
            }
            val height = 18.sp
            mathId(item.offset) to InlineTextContent(
                Placeholder(
                    width = height * ratio,
                    height = height,
                    placeholderVerticalAlign = PlaceholderVerticalAlign.TextCenter,
                ),
            ) {
                Image(
                    image,
                    contentDescription = item.tex,
                    modifier = Modifier.fillMaxSize(),
                    contentScale = ContentScale.Fit,
                )
            }
        }
    }
    Text(
        annotated,
        inlineContent = inline,
        color = MainText,
        fontSize = 15.sp,
        lineHeight = lineHeight,
        modifier = modifier,
    )
}

private fun mathId(offset: Int): String = "math_$offset"

@Composable
private fun MathView(tex: String, display: Boolean, lineHeight: TextUnit) {
    val density = LocalDensity.current
    val bitmap by produceState<Bitmap?>(
        initialValue = null,
        tex,
        display,
        density.density,
    ) {
        value = withContext(Dispatchers.Default) {
            MathRender.bitmap(tex, display, density.density)
        }
    }
    val image = bitmap
    if (image == null) {
        Text(
            buildAnnotatedString {
                withStyle(SpanStyle(fontFamily = FontFamily.Monospace)) {
                    append(tex)
                }
            },
            color = MainText,
            fontSize = 13.5.sp,
        )
    } else {
        val rendered = remember(image) { image.asImageBitmap() }
        if (display) {
            Box(
                Modifier.fillMaxWidth().padding(vertical = 4.dp),
                contentAlignment = Alignment.Center,
            ) {
                Image(
                    rendered,
                    contentDescription = tex,
                    modifier = Modifier.widthIn(max = 560.dp),
                )
            }
        } else {
            Image(
                rendered,
                contentDescription = tex,
                modifier = Modifier.height(with(density) { (lineHeight * 1.4f).toDp() }),
            )
        }
    }
}

@Composable
private fun Composer(
    enabled: Boolean,
    onSend: (String) -> Unit,
) {
    var text by remember { mutableStateOf("") }

    fun submit() {
        if (enabled && text.isNotBlank()) {
            onSend(text)
            text = ""
        }
    }

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 12.dp, vertical = 10.dp),
        shape = RoundedCornerShape(28.dp),
        color = ComposerFill,
        border = BorderStroke(0.5.dp, Hairline),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            TextField(
                value = text,
                onValueChange = { text = it },
                modifier = Modifier.weight(1f),
                enabled = enabled,
                placeholder = {
                    Text(
                        if (enabled) "Message…" else "Unavailable",
                        color = DimText,
                        fontSize = 15.sp,
                    )
                },
                maxLines = 4,
                textStyle = LocalTextStyle.current.copy(
                    color = MainText,
                    fontSize = 15.sp,
                ),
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
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                keyboardActions = KeyboardActions(onSend = { submit() }),
            )
            IconButton(
                onClick = { submit() },
                enabled = enabled && text.isNotBlank(),
            ) {
                Icon(
                    Icons.AutoMirrored.Filled.Send,
                    contentDescription = "Send",
                    tint = if (enabled && text.isNotBlank()) MainText else DimText,
                )
            }
        }
    }
}

private fun sameDay(a: Long, b: Long): Boolean = try {
    localDate(a) == localDate(b)
} catch (_: Exception) {
    true
}

private fun localDate(epochSeconds: Long): LocalDate =
    Instant.ofEpochSecond(epochSeconds).atZone(ZoneId.systemDefault()).toLocalDate()

private fun formatTime(epochSeconds: Long): String = try {
    Instant.ofEpochSecond(epochSeconds)
        .atZone(ZoneId.systemDefault())
        .format(DateTimeFormatter.ofPattern("HH:mm"))
} catch (_: Exception) {
    ""
}

private fun dayLabel(epochSeconds: Long): String = try {
    val date = localDate(epochSeconds)
    val today = LocalDate.now()
    when {
        date == today -> "Today"
        date == today.minusDays(1) -> "Yesterday"
        date.year == today.year -> date.format(DateTimeFormatter.ofPattern("MMMM d"))
        else -> date.format(DateTimeFormatter.ofPattern("MMMM d, yyyy"))
    }
} catch (_: Exception) {
    ""
}

private fun styled(formatted: TdApi.FormattedText): AnnotatedString =
    buildAnnotatedString {
        append(formatted.text)
        applyEntitySpans(formatted)
    }

private fun styledWithMath(
    block: Block.Text,
    bitmaps: Map<Int, ImageBitmap>,
): AnnotatedString {
    val formatted = block.formatted
    val text = formatted.text
    val math = block.math
        .filter { bitmaps.containsKey(it.offset) }
        .sortedBy { it.offset }
    return buildAnnotatedString {
        var cursor = 0
        for (item in math) {
            val at = item.offset.coerceIn(0, text.length)
            if (at > cursor) append(text.substring(cursor, at))
            appendInlineContent(mathId(item.offset), item.tex)
            cursor = (at + 1).coerceAtMost(text.length)
        }
        if (cursor < text.length) append(text.substring(cursor))
        applyEntitySpans(formatted)
    }
}

private fun mathFallback(block: Block.Text): AnnotatedString {
    val text = block.formatted.text
    return buildAnnotatedString {
        var cursor = 0
        for (item in block.math.sortedBy { it.offset }) {
            val at = item.offset.coerceIn(0, text.length)
            if (at > cursor) append(text.substring(cursor, at))
            withStyle(SpanStyle(fontFamily = FontFamily.Monospace)) {
                append(item.tex)
            }
            cursor = (at + 1).coerceAtMost(text.length)
        }
        if (cursor < text.length) append(text.substring(cursor))
    }
}

private fun AnnotatedString.Builder.applyEntitySpans(formatted: TdApi.FormattedText) {
    formatted.entities?.forEach { entity ->
        val start = entity.offset.coerceIn(0, formatted.text.length)
        val end = (entity.offset + entity.length).coerceIn(start, formatted.text.length)
        if (end <= start) return@forEach
        when (val type = entity.type) {
            is TdApi.TextEntityTypeBold ->
                addStyle(SpanStyle(fontWeight = FontWeight.Bold), start, end)
            is TdApi.TextEntityTypeItalic ->
                addStyle(SpanStyle(fontStyle = FontStyle.Italic), start, end)
            is TdApi.TextEntityTypeUnderline ->
                addStyle(SpanStyle(textDecoration = TextDecoration.Underline), start, end)
            is TdApi.TextEntityTypeStrikethrough ->
                addStyle(SpanStyle(textDecoration = TextDecoration.LineThrough), start, end)
            is TdApi.TextEntityTypeCode,
            is TdApi.TextEntityTypePre,
            is TdApi.TextEntityTypePreCode
            -> addStyle(
                SpanStyle(
                    fontFamily = FontFamily.Monospace,
                    fontSize = 13.5.sp,
                    background = CodeFill,
                ),
                start,
                end,
            )
            is TdApi.TextEntityTypeSpoiler ->
                addStyle(
                    SpanStyle(color = Color.Transparent, background = BubbleFill),
                    start,
                    end,
                )
            is TdApi.TextEntityTypeTextUrl -> addUrlLink(type.url, start, end)
            is TdApi.TextEntityTypeUrl ->
                addUrlLink(formatted.text.substring(start, end), start, end)
            else -> {}
        }
    }
}

private fun AnnotatedString.Builder.addUrlLink(url: String, start: Int, end: Int) {
    if (url.isBlank()) return
    val style = SpanStyle(color = LinkBlue, textDecoration = TextDecoration.Underline)
    addStyle(style, start, end)
    addLink(
        LinkAnnotation.Url(url, styles = TextLinkStyles(style = style)),
        start,
        end,
    )
}
