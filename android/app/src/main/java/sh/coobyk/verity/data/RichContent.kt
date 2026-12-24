package sh.coobyk.verity.data

import org.drinkless.tdlib.TdApi

internal const val INLINE_MATH_PLACEHOLDER = '\uFFFC'

/**
 * Converts Telegram rich content (PageBlock trees, inline math, captions)
 * into the flat block model the chat UI renders.
 */
object RichContent {

    fun flatten(message: TdApi.RichMessage): List<Block> {
        val flatten = Flatten()
        message.blocks.forEach { flatten.block(it) }
        flatten.flush()
        return flatten.blocks
    }

    /** One-line preview used by the bot list. */
    fun preview(message: TdApi.Message?): String {
        if (message == null) return ""
        val raw = when (val content = message.content) {
            is TdApi.MessageText -> content.text.text
            is TdApi.MessageRichMessage -> plainRich(content.message)
            is TdApi.MessagePhoto -> content.caption.text.ifBlank { "[photo]" }
            is TdApi.MessageVideo -> content.caption.text.ifBlank { "[video]" }
            is TdApi.MessageDocument -> content.caption.text.ifBlank {
                content.document.fileName.ifBlank { "[file]" }
            }
            is TdApi.MessageVoiceNote -> content.caption.text.ifBlank { "[voice]" }
            is TdApi.MessageAnimation -> content.caption.text.ifBlank { "[animation]" }
            is TdApi.MessageSticker -> "[sticker ${content.sticker.emoji}]"
            is TdApi.MessageAnimatedEmoji -> content.emoji
            is TdApi.MessagePoll -> "[poll]"
            else -> "[${content.javaClass.simpleName.removePrefix("Message").lowercase()}]"
        }
        return raw.replace(Regex("\\s+"), " ").trim().take(160)
    }

    private fun plainRich(message: TdApi.RichMessage): String =
        message.blocks.joinToString(" ") { pageBlockPlain(it) }.trim()

    private fun pageBlockPlain(block: TdApi.PageBlock): String = when (block) {
        is TdApi.PageBlockTitle -> richTextPlain(block.title)
        is TdApi.PageBlockHeader -> richTextPlain(block.header)
        is TdApi.PageBlockSubheader -> richTextPlain(block.subheader)
        is TdApi.PageBlockKicker -> richTextPlain(block.kicker)
        is TdApi.PageBlockFooter -> richTextPlain(block.footer)
        is TdApi.PageBlockSectionHeading -> richTextPlain(block.text)
        is TdApi.PageBlockParagraph -> richTextPlain(block.text)
        is TdApi.PageBlockThinking -> richTextPlain(block.text)
        is TdApi.PageBlockPreformatted -> richTextPlain(block.text)
        is TdApi.PageBlockPullQuote -> richTextPlain(block.text)
        is TdApi.PageBlockMathematicalExpression -> block.expression
        is TdApi.PageBlockList -> block.items.joinToString(" ") { item ->
            item.blocks.filterIsInstance<TdApi.PageBlockParagraph>()
                .joinToString(" ") { richTextPlain(it.text) }
        }
        is TdApi.PageBlockBlockQuote -> block.blocks
            .filterIsInstance<TdApi.PageBlockParagraph>()
            .joinToString(" ") { richTextPlain(it.text) }
        is TdApi.PageBlockDetails -> richTextPlain(block.header)
        else -> ""
    }

    private fun richTextPlain(text: TdApi.RichText?): String = when (text) {
        null -> ""
        is TdApi.RichTextPlain -> text.text
        is TdApi.RichTexts -> text.texts.joinToString("") { richTextPlain(it) }
        is TdApi.RichTextMathematicalExpression -> text.expression
        is TdApi.RichTextCustomEmoji -> text.alternativeText
        else -> {
            val child = runCatching {
                text.javaClass.getField("text").get(text) as? TdApi.RichText
            }.getOrNull()
            richTextPlain(child)
        }
    }

    private class Flatten {
        private val text = StringBuilder()
        private val entities = mutableListOf<TdApi.TextEntity>()
        private val inlineMath = mutableListOf<InlineMath>()
        val blocks = mutableListOf<Block>()

        fun flush() {
            val (formatted, math) = build()
            if (formatted.text.isNotBlank()) {
                blocks += Block.Text(formatted, math)
            }
            text.clear()
            entities.clear()
            inlineMath.clear()
        }

        private fun span(type: TdApi.TextEntityType, body: () -> Unit) {
            val start = text.length
            body()
            if (text.length > start) {
                entities += TdApi.TextEntity(start, text.length - start, type)
            }
        }

        private fun lineBreak(line: String) {
            text.append(line)
        }

        fun rich(rich: TdApi.RichText?) {
            when (rich) {
                null -> Unit
                is TdApi.RichTextPlain -> text.append(rich.text)
                is TdApi.RichTexts -> rich.texts.forEach { rich(it) }
                is TdApi.RichTextBold ->
                    span(TdApi.TextEntityTypeBold()) { rich(rich.text) }
                is TdApi.RichTextItalic ->
                    span(TdApi.TextEntityTypeItalic()) { rich(rich.text) }
                is TdApi.RichTextUnderline ->
                    span(TdApi.TextEntityTypeUnderline()) { rich(rich.text) }
                is TdApi.RichTextStrikethrough ->
                    span(TdApi.TextEntityTypeStrikethrough()) { rich(rich.text) }
                is TdApi.RichTextFixed ->
                    span(TdApi.TextEntityTypeCode()) { rich(rich.text) }
                is TdApi.RichTextSpoiler ->
                    span(TdApi.TextEntityTypeSpoiler()) { rich(rich.text) }
                is TdApi.RichTextUrl ->
                    span(TdApi.TextEntityTypeTextUrl(rich.url)) { rich(rich.text) }
                is TdApi.RichTextEmailAddress ->
                    span(TdApi.TextEntityTypeTextUrl("mailto:${rich.emailAddress}")) {
                        rich(rich.text)
                    }
                is TdApi.RichTextPhoneNumber ->
                    span(TdApi.TextEntityTypeTextUrl("tel:${rich.phoneNumber}")) {
                        rich(rich.text)
                    }
                is TdApi.RichTextAnchorLink ->
                    if (rich.url.isNotBlank()) {
                        span(TdApi.TextEntityTypeTextUrl(rich.url)) { rich(rich.text) }
                    } else {
                        rich(rich.text)
                    }
                is TdApi.RichTextCustomEmoji -> text.append(rich.alternativeText)
                is TdApi.RichTextMathematicalExpression -> {
                    inlineMath += InlineMath(text.length, rich.expression)
                    text.append(INLINE_MATH_PLACEHOLDER)
                }
                is TdApi.RichTextIcon -> Unit
                is TdApi.RichTextAnchor -> Unit
                is TdApi.RichTextButton -> rich(rich.button.text)
                is TdApi.RichTextDateTime -> rich(rich.text)
                else -> {
                    val child = runCatching {
                        rich.javaClass.getField("text").get(rich) as? TdApi.RichText
                    }.getOrNull()
                    rich(child)
                }
            }
        }

        fun block(block: TdApi.PageBlock, depth: Int = 0) {
            val nl = if (depth == 0) "\n\n" else "\n"
            when (block) {
                is TdApi.PageBlockTitle ->
                    span(TdApi.TextEntityTypeBold()) { rich(block.title) }
                        .also { lineBreak(nl) }
                is TdApi.PageBlockHeader ->
                    span(TdApi.TextEntityTypeBold()) { rich(block.header) }
                        .also { lineBreak(nl) }
                is TdApi.PageBlockSubheader -> rich(block.subheader).also { lineBreak(nl) }
                is TdApi.PageBlockKicker -> rich(block.kicker).also { lineBreak(nl) }
                is TdApi.PageBlockFooter ->
                    span(TdApi.TextEntityTypeItalic()) { rich(block.footer) }
                        .also { lineBreak(nl) }
                is TdApi.PageBlockSectionHeading ->
                    span(TdApi.TextEntityTypeBold()) { rich(block.text) }
                        .also { lineBreak(nl) }
                is TdApi.PageBlockParagraph -> rich(block.text).also { lineBreak(nl) }
                is TdApi.PageBlockThinking ->
                    span(TdApi.TextEntityTypeItalic()) { rich(block.text) }
                        .also { lineBreak(nl) }
                is TdApi.PageBlockPreformatted ->
                    span(TdApi.TextEntityTypePre()) { rich(block.text) }
                        .also { lineBreak(nl) }
                is TdApi.PageBlockMathematicalExpression -> {
                    flush()
                    blocks += Block.Math(block.expression, display = true)
                }
                is TdApi.PageBlockBlockQuote -> {
                    block.blocks.forEach { block(it, depth + 1) }
                    block.credit?.let {
                        span(TdApi.TextEntityTypeItalic()) {
                            text.append("— ")
                            rich(it)
                        }
                        lineBreak("\n")
                    }
                    lineBreak("\n")
                }
                is TdApi.PageBlockPullQuote ->
                    quote(block.text, block.credit, nl)
                is TdApi.PageBlockExpandableBlockQuote ->
                    quote(block.text, block.credit, nl)
                is TdApi.PageBlockList -> {
                    block.items.forEach { item ->
                        text.append(if (item.label.isBlank()) "• " else "${item.label} ")
                        item.blocks.forEach { block(it, depth + 1) }
                        lineBreak("\n")
                    }
                    lineBreak("\n")
                }
                is TdApi.PageBlockDetails -> {
                    span(TdApi.TextEntityTypeBold()) { rich(block.header) }
                    lineBreak("\n")
                    block.blocks.forEach { block(it, depth + 1) }
                    lineBreak("\n")
                }
                is TdApi.PageBlockTable -> {
                    block.cells.forEach { row ->
                        row.forEachIndexed { index, cell ->
                            if (index > 0) text.append("  |  ")
                            rich(cell.text)
                        }
                        lineBreak("\n")
                    }
                    block.caption?.let {
                        rich(it)
                        lineBreak("\n")
                    }
                    lineBreak("\n")
                }
                is TdApi.PageBlockDivider -> text.append("———").also { lineBreak(nl) }
                is TdApi.PageBlockCover -> {
                    block(block.cover, depth + 1)
                    lineBreak(nl)
                }
                is TdApi.PageBlockCollage -> {
                    block.blocks.forEach { block(it, depth + 1) }
                    lineBreak("\n")
                }
                is TdApi.PageBlockSlideshow -> {
                    block.blocks.forEach { block(it, depth + 1) }
                    lineBreak("\n")
                }
                is TdApi.PageBlockRelatedArticles -> {
                    rich(block.header)
                    lineBreak("\n")
                }
                else -> text.append("[${block.javaClass.simpleName.removePrefix("PageBlock").lowercase()}]")
                    .also { lineBreak(nl) }
            }
        }

        private fun quote(
            body: TdApi.RichText?,
            credit: TdApi.RichText?,
            nl: String,
        ) {
            rich(body)
            if (credit != null) {
                lineBreak("\n")
                span(TdApi.TextEntityTypeItalic()) {
                    text.append("— ")
                    rich(credit)
                }
            }
            lineBreak(nl)
        }

        /**
         * Collapses trailing newlines and runs of 3+ newlines into a single
         * paragraph break while remapping entity/inline-math offsets to the
         * resulting string.
         */
        private fun build(): Pair<TdApi.FormattedText, List<InlineMath>> {
            val raw = text.toString()
            var end = raw.length
            while (end > 0 && raw[end - 1] == '\n') end--

            val out = StringBuilder(end)
            val offsetMap = IntArray(end + 1)
            var index = 0
            while (index < end) {
                if (raw[index] == '\n' && index + 2 < end &&
                    raw[index + 1] == '\n' && raw[index + 2] == '\n'
                ) {
                    val outStart = out.length
                    out.append("\n\n")
                    var next = index
                    while (next < end && raw[next] == '\n') {
                        offsetMap[next] = outStart + 2
                        next++
                    }
                    offsetMap[next] = out.length
                    index = next
                } else {
                    offsetMap[index] = out.length
                    out.append(raw[index])
                    index++
                }
            }
            offsetMap[end] = out.length

            val mappedEntities = entities.mapNotNull { entity ->
                val start = entity.offset.coerceIn(0, end)
                val stop = (entity.offset + entity.length).coerceIn(start, end)
                val mappedStart = offsetMap[start]
                val mappedStop = offsetMap[stop]
                if (mappedStop > mappedStart) {
                    TdApi.TextEntity(mappedStart, mappedStop - mappedStart, entity.type)
                } else {
                    null
                }
            }
            val mappedMath = inlineMath.mapNotNull { math ->
                val at = math.offset.coerceIn(0, end)
                if (raw.getOrNull(at) == INLINE_MATH_PLACEHOLDER) {
                    math.copy(offset = offsetMap[at])
                } else {
                    null
                }
            }

            return TdApi.FormattedText(out.toString(), mappedEntities.toTypedArray()) to mappedMath
        }
    }
}
