package sh.coobyk.verity.ui

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.activity.compose.PredictiveBackHandler
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.MutableTransitionState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.foundation.ExperimentalFoundationApi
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
import androidx.compose.ui.text.Placeholder
import androidx.compose.ui.text.PlaceholderVerticalAlign
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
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
import androidx.compose.material3.LocalTextStyle
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.withStyle
import org.drinkless.tdlib.TdApi
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import sh.coobyk.verity.data.ChatMessage
import sh.coobyk.verity.data.Conversation
import sh.coobyk.verity.data.ConversationKind
import sh.coobyk.verity.data.MsgBlock
import sh.coobyk.verity.data.Reaction
import sh.coobyk.verity.math.TypstBridge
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
    val sending by vm.sending.collectAsStateWithLifecycle()
    val me = ui.me

    // Streams gesture progress so App.kt can seek the nav transition;
    // completes → vm.back(), cancels → progress resets to -1f.
    PredictiveBackHandler { progress ->
        try {
            progress.collect { vm.backProgress.value = it.progress }
            vm.back()
        } finally {
            vm.backProgress.value = -1f
        }
    }

    // Centered max-width column like the desktop client.
    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
        Column(Modifier.widthIn(max = 680.dp).fillMaxSize().imePadding()) {
            // Header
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
                UserAvatar(ui.avatars[conv.id], conv.title, 36.dp)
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
                            conv.kind == ConversationKind.DM && !conv.available -> "Unavailable"
                            conv.subtitle.isNotBlank() -> conv.subtitle
                            else -> if (ui.connected) "Online" else "Offline"
                        },
                        color = if (typing) MainText else DimText,
                        fontSize = 13.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            HorizontalDivider(color = Hairline, thickness = 0.5.dp)

            // Messages
            val listState = rememberLazyListState()
            val pendingItem = pending
            val total = msgs.size + if (pendingItem != null) 1 else 0
            var prevSize by remember { mutableIntStateOf(0) }
            LaunchedEffect(total) {
                val wasEmpty = prevSize == 0
                prevSize = total
                if (total == 0) return@LaunchedEffect
                val firstVisible =
                    listState.layoutInfo.visibleItemsInfo.firstOrNull()?.index ?: 0
                when {
                    wasEmpty -> listState.scrollToItem(0)
                    firstVisible <= 2 -> listState.animateScrollToItem(0)
                }
            }
            // Baseline = newest id once history loads; only messages
            // newer than that (live arrivals, optimistic sends) get the
            // entrance animation — rows scrolled into view from history
            // render instantly, keeping scrolling cheap.
            var baseId by remember(conv.id) { mutableLongStateOf(Long.MIN_VALUE) }
            LaunchedEffect(conv.id, msgs.isNotEmpty()) {
                if (baseId == Long.MIN_VALUE && msgs.isNotEmpty()) {
                    baseId = msgs.last().id
                }
            }
            val played = remember(conv.id) { HashSet<Long>() }
            // reverseLayout anchors index 0 (newest) to the viewport bottom —
            // when the IME shrinks the viewport the tail stays glued above
            // the composer instead of sliding under it.
            LazyColumn(
                state = listState,
                reverseLayout = true,
                modifier = Modifier.weight(1f).fillMaxWidth(),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
            ) {
                items(
                    count = total,
                    key = { i ->
                        if (pendingItem != null && i == 0) {
                            "pending"
                        } else {
                            val offset = if (pendingItem != null) 1 else 0
                            msgs[msgs.size - 1 - (i - offset)].id
                        }
                    },
                    contentType = { i ->
                        if (pendingItem != null && i == 0) "pending" else "msg"
                    },
                ) { i ->
                    if (pendingItem != null && i == 0) {
                        PendingRow(
                            title = conv.title,
                            avatarPath = ui.avatars[conv.id],
                            blocks = pendingItem.blocks,
                            canStop = pendingItem.canStop,
                            onStop = { vm.stopPending() },
                        )
                    } else {
                        val offset = if (pendingItem != null) 1 else 0
                        val mIndex = msgs.size - 1 - (i - offset)
                        val m = msgs[mIndex]
                        val older = if (mIndex > 0) msgs[mIndex - 1] else null
                        val showDay = older == null || !sameDay(older.date, m.date)
                        val enter = m.id > baseId && played.add(m.id)
                        val row: @Composable () -> Unit = {
                            Column {
                                if (showDay) DayDivider(m.date)
                                MessageRow(
                                    m,
                                    mine = me != null && m.senderId == me,
                                    avatarPath = m.senderId?.let { ui.avatars[it] },
                                    onReaction = { vm.toggleReaction(m.id, it) },
                                )
                            }
                        }
                        if (enter) {
                            val appear = remember {
                                MutableTransitionState(false).apply { targetState = true }
                            }
                            AnimatedVisibility(
                                appear,
                                modifier = Modifier.animateItem(
                                    fadeInSpec = null,
                                    fadeOutSpec = null,
                                ),
                                enter =
                                    fadeIn(tween(220)) +
                                        slideInVertically(tween(220)) { it / 4 },
                                exit = fadeOut(),
                            ) {
                                row()
                            }
                        } else {
                            Box(
                                Modifier.animateItem(
                                    fadeInSpec = null,
                                    fadeOutSpec = null,
                                ),
                            ) {
                                row()
                            }
                        }
                    }
                }
            }

            Composer(
                enabled = conv.kind == ConversationKind.TOPIC || conv.available,
                sending = sending,
                onSend = { vm.send(it) },
            )
        }
    }
}

@Composable
private fun MessageRow(
    m: ChatMessage,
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
                Column { m.blocks.forEach { MessageBlock(it, 20.sp) } }
            }
            ReactionChips(m.reactions, onReaction)
        }
    } else {
        Row(Modifier.fillMaxWidth().padding(top = 6.dp, bottom = 6.dp)) {
            UserAvatar(avatarPath, m.sender, 30.dp)
            Column(Modifier.weight(1f).padding(start = 10.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        m.sender,
                        color = DimText,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    Spacer(Modifier.width(6.dp))
                    Text(formatTime(m.date), color = DimText, fontSize = 12.sp)
                }
                m.blocks.forEach {
                    MessageBlock(it, 21.sp, Modifier.padding(top = 2.dp))
                }
                ReactionChips(m.reactions, onReaction)
            }
        }
    }
}

@Composable
private fun PendingRow(
    title: String,
    avatarPath: String?,
    blocks: List<MsgBlock>,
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
private fun DayDivider(epochSec: Long) {
    val label = dayLabel(epochSec)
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

private fun sameDay(a: Long, b: Long): Boolean = try {
    localDate(a) == localDate(b)
} catch (_: Exception) {
    true
}

private fun localDate(epochSec: Long): LocalDate =
    Instant.ofEpochSecond(epochSec).atZone(ZoneId.systemDefault()).toLocalDate()

private fun dayLabel(epochSec: Long): String = try {
    val date = localDate(epochSec)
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
        reactions.forEach { r ->
            val shape = RoundedCornerShape(10.dp)
            Surface(
                shape = shape,
                color = if (r.chosen) ChosenChip else ComposerFill,
                border = BorderStroke(0.5.dp, if (r.chosen) ChosenChip else Hairline),
                modifier = Modifier
                    .clip(shape)
                    .then(if (r.emojiType) Modifier.clickable { onToggle(r) } else Modifier),
            ) {
                Row(
                    Modifier.padding(horizontal = 7.dp, vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(r.emoji, fontSize = 12.sp)
                    if (r.count > 1) {
                        Spacer(Modifier.width(3.dp))
                        Text(
                            "${r.count}",
                            color = if (r.chosen) MainText else DimText,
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
    b: MsgBlock,
    lineHeight: TextUnit,
    modifier: Modifier = Modifier,
) {
    when (b) {
        is MsgBlock.Text -> MessageText(b, lineHeight, modifier)
        is MsgBlock.Math -> MathView(b.tex, b.display, lineHeight)
    }
}

@Composable
private fun MessageText(
    block: MsgBlock.Text,
    lineHeight: TextUnit,
    modifier: Modifier = Modifier,
) {
    if (block.inlineMath.isEmpty()) {
        Text(
            remember(block.ft) { styled(block.ft) },
            color = MainText,
            fontSize = 15.sp,
            lineHeight = lineHeight,
            modifier = modifier,
        )
        return
    }
    val density = LocalDensity.current
    val bitmaps by produceState<Map<Int, ImageBitmap>>(
        emptyMap(),
        block,
        density.density,
    ) {
        value = withContext(Dispatchers.Default) {
            block.inlineMath.mapNotNull { m ->
                MathBitmaps.render(m.tex, false, density.density)
                    ?.let { m.offset to it.asImageBitmap() }
            }.toMap()
        }
    }
    if (bitmaps.size != block.inlineMath.size) {
        val fallback = remember(block) { inlineMathFallback(block) }
        Text(
            fallback,
            color = MainText,
            fontSize = 15.sp,
            lineHeight = lineHeight,
            modifier = modifier,
        )
        return
    }
    val annotated = remember(block, bitmaps) { styledWithMath(block, bitmaps) }
    val inline = remember(block, bitmaps, density) {
        block.inlineMath.associate { m ->
            val img = bitmaps.getValue(m.offset)
            val ratio = if (img.height > 0) img.width.toFloat() / img.height else 1f
            val h = 18.sp
            mathId(m.offset) to InlineTextContent(
                Placeholder(
                    width = h * ratio,
                    height = h,
                    placeholderVerticalAlign = PlaceholderVerticalAlign.TextCenter,
                ),
            ) {
                Image(
                    img,
                    contentDescription = m.tex,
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

private object MathBitmaps {
    val cache = LruCache<String, Bitmap>(64)

    fun render(tex: String, display: Boolean, density: Float): Bitmap? {
        val key = "${if (display) "d" else "i"}:$tex"
        cache.get(key)?.let { return it }
        return runCatching {
            TypstBridge.render(tex, display, density)
                ?.let { BitmapFactory.decodeByteArray(it, 0, it.size) }
        }.getOrNull()?.also { cache.put(key, it) }
    }
}

@Composable
private fun MathView(tex: String, display: Boolean, lineHeight: TextUnit) {
    val density = LocalDensity.current
    val key = "${if (display) "d" else "i"}:$tex"
    val bmp by produceState<Bitmap?>(
        MathBitmaps.cache.get(key),
        tex,
        display,
        density.density,
    ) {
        if (value == null) {
            value = withContext(Dispatchers.Default) {
                MathBitmaps.render(tex, display, density.density)
            }
        }
    }
    val b = bmp
    if (b == null) {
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
        val img = remember(b) { b.asImageBitmap() }
        if (display) {
            Box(
                Modifier.fillMaxWidth().padding(vertical = 4.dp),
                contentAlignment = Alignment.Center,
            ) {
                Image(
                    img,
                    contentDescription = tex,
                    modifier = Modifier.widthIn(max = 560.dp),
                )
            }
        } else {
            Image(
                img,
                contentDescription = tex,
                modifier = Modifier.height(with(density) { (lineHeight * 1.4f).toDp() }),
            )
        }
    }
}

@Composable
private fun Composer(
    enabled: Boolean,
    sending: Boolean,
    onSend: (String) -> Unit,
) {
    var text by remember { mutableStateOf("") }

    fun submit() {
        if (enabled && !sending && text.isNotBlank()) {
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
                enabled = enabled && text.isNotBlank() && !sending,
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

private fun formatTime(epochSec: Long): String = try {
    Instant.ofEpochSecond(epochSec)
        .atZone(ZoneId.systemDefault())
        .format(DateTimeFormatter.ofPattern("HH:mm"))
} catch (e: Exception) {
    ""
}

/** TDLib FormattedText -> AnnotatedString with real span styling. */
private fun styled(ft: TdApi.FormattedText): AnnotatedString =
    buildAnnotatedString {
        append(ft.text)
        applyEntitySpans(ft)
    }

/** Builds text with inline math images in place of placeholder chars. */
private fun styledWithMath(
    block: MsgBlock.Text,
    bitmaps: Map<Int, ImageBitmap>,
): AnnotatedString {
    val ft = block.ft
    val text = ft.text
    val math = block.inlineMath
        .filter { bitmaps.containsKey(it.offset) }
        .sortedBy { it.offset }
    return buildAnnotatedString {
        var cursor = 0
        for (m in math) {
            val idx = m.offset.coerceIn(0, text.length)
            if (idx > cursor) append(text.substring(cursor, idx))
            appendInlineContent(mathId(m.offset), m.tex)
            cursor = (idx + 1).coerceAtMost(text.length)
        }
        if (cursor < text.length) append(text.substring(cursor))
        applyEntitySpans(ft)
    }
}

/** Source-TeX fallback shown while a formula image is being rendered. */
private fun inlineMathFallback(block: MsgBlock.Text): AnnotatedString {
    val text = block.ft.text
    return buildAnnotatedString {
        var cursor = 0
        for (m in block.inlineMath.sortedBy { it.offset }) {
            val idx = m.offset.coerceIn(0, text.length)
            if (idx > cursor) append(text.substring(cursor, idx))
            withStyle(SpanStyle(fontFamily = FontFamily.Monospace)) {
                append(m.tex)
            }
            cursor = (idx + 1).coerceAtMost(text.length)
        }
        if (cursor < text.length) append(text.substring(cursor))
    }
}

private fun AnnotatedString.Builder.applyEntitySpans(ft: TdApi.FormattedText) {
    ft.entities?.forEach { e ->
        val start = e.offset.coerceIn(0, ft.text.length)
        val end = (e.offset + e.length).coerceIn(start, ft.text.length)
        if (end <= start) return@forEach
        when (val type = e.type) {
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
                    SpanStyle(
                        color = Color.Transparent,
                        background = BubbleFill,
                    ),
                    start,
                    end,
                )
            is TdApi.TextEntityTypeTextUrl -> addUrlLink(type.url, start, end)
            is TdApi.TextEntityTypeUrl ->
                addUrlLink(ft.text.substring(start, end), start, end)
            else -> {}
        }
    }
}

private fun AnnotatedString.Builder.addUrlLink(url: String, start: Int, end: Int) {
    if (url.isBlank()) return
    val style = SpanStyle(
        color = LinkBlue,
        textDecoration = TextDecoration.Underline,
    )
    addStyle(style, start, end)
    addLink(
        LinkAnnotation.Url(url, styles = TextLinkStyles(style = style)),
        start,
        end,
    )
}
