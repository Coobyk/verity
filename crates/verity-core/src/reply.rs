//! Reply shaping: quoted-message context, multi-bubble splitting, and
//! native Telegram draft streaming.
//!
//! The bridge owns turn lifecycle; this module owns the pure formatting
//! pieces plus a small background draft renderer. Draft input chunks are
//! agent text deltas in arrival order — the streamer concatenates them,
//! hides control markers, throttles Bot API calls, and never surfaces a
//! streaming failure as a turn failure.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use tokio::sync::mpsc::{error::TryRecvError, UnboundedReceiver};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::debug;

use crate::botapi::{BotApi, InputRichMessage, Message};

const MAX_QUOTED_CHARS: usize = 600;
const MAX_BUBBLES: usize = 6;
const DRAFT_THROTTLE: Duration = Duration::from_millis(400);
const DRAFT_TICK: Duration = Duration::from_millis(100);
const DRAFT_PREVIEW_CHARS: usize = 4_000;
const RICH_DRAFT_PREVIEW_CHARS: usize = 16_000;

static NEXT_DRAFT_ID: AtomicI64 = AtomicI64::new(1);

/// Format the message being replied to as a compact prompt prefix.
///
/// Telegram carries two related but distinct pieces: `quote` is the exact
/// highlighted fragment, while `reply_to_message` is the whole earlier
/// message. A non-empty highlight wins because that is what the user pointed
/// at; when it differs from the full text, the full text is included as
/// context. Media-only replies degrade to a bracketed placeholder.
pub fn format_quoted_context(msg: &Message) -> Option<String> {
    let highlight = quote_text(msg).map(str::to_string);
    let replied = msg.reply_to_message.as_deref();

    if highlight.is_none() && replied.is_none() {
        return None;
    }

    let sender = replied
        .map(sender_label)
        .unwrap_or_else(|| "earlier message".to_string());
    let full_text = replied.and_then(message_text);
    let quoted = match highlight {
        Some(h) => h,
        None => replied.and_then(message_content_or_placeholder)?,
    };

    let quoted = truncate_chars(&quoted, MAX_QUOTED_CHARS);
    if let (Some(full), Some(highlight_text)) = (full_text, quote_text(msg)) {
        if full.trim() != highlight_text.trim() {
            let full = truncate_chars(full, MAX_QUOTED_CHARS);
            return Some(format!(
                "[Replying to {sender}: \"{quoted}\" (partial highlight of \"{full}\")]"
            ));
        }
    }

    Some(format!("[Replying to {sender}: \"{quoted}\"]"))
}

fn quote_text(msg: &Message) -> Option<&str> {
    msg.quote
        .as_ref()
        .map(|q| q.text.trim())
        .filter(|t| !t.is_empty())
}

fn sender_label(msg: &Message) -> String {
    let Some(user) = &msg.from else {
        return "earlier message".into();
    };
    if user.is_bot {
        return "bot".into();
    }
    if !user.first_name.trim().is_empty() {
        return user.first_name.trim().to_string();
    }
    if let Some(username) = user.username.as_deref().map(str::trim) {
        if !username.is_empty() {
            return format!("@{}", username.trim_start_matches('@'));
        }
    }
    "earlier message".into()
}

fn message_text(msg: &Message) -> Option<&str> {
    msg.text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| {
            msg.caption
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
        })
}

fn message_content_or_placeholder(msg: &Message) -> Option<String> {
    if let Some(text) = message_text(msg) {
        return Some(text.to_string());
    }
    if msg.voice.is_some() {
        return Some("[voice note]".into());
    }
    if msg.photo.is_some() {
        return Some("[photo]".into());
    }
    if let Some(doc) = &msg.document {
        return Some(match doc.file_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => format!("[document: {name}]"),
            _ => "[document]".into(),
        });
    }
    if let Some(audio) = &msg.audio {
        return Some(match audio.file_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => format!("[audio: {name}]"),
            _ => "[audio]".into(),
        });
    }
    Some("[message]".into())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed_len = out.trim_end().len();
        out.truncate(trimmed_len);
        out.push('…');
    }
    out
}

/// Split a final reply at `:::split:::` markers.
///
/// Markers are case-insensitive and may contain whitespace around the verb.
/// Empty bubbles are dropped. More than six requested bubbles are folded into
/// the last bubble with paragraph breaks so a runaway agent cannot flood the
/// chat with dozens of messages.
pub fn split_bubbles(text: &str) -> Vec<String> {
    let mut bubbles = Vec::new();
    let mut segment_start = 0;
    let mut cursor = 0;

    while let Some((start, end, inner)) = next_complete_marker(text, cursor) {
        if inner.trim().eq_ignore_ascii_case("split") {
            push_bubble(&mut bubbles, &text[segment_start..start]);
            segment_start = end;
        }
        cursor = end;
    }
    push_bubble(&mut bubbles, &text[segment_start..]);

    if bubbles.len() > MAX_BUBBLES {
        let overflow = bubbles.split_off(MAX_BUBBLES - 1);
        bubbles.push(overflow.join("\n\n"));
    }
    bubbles
}

fn push_bubble(bubbles: &mut Vec<String>, segment: &str) {
    let segment = segment.trim();
    if !segment.is_empty() {
        bubbles.push(segment.to_string());
    }
}

fn next_complete_marker(s: &str, from: usize) -> Option<(usize, usize, &str)> {
    let start = from + s.get(from..)?.find(":::")?;
    let inner_start = start + 3;
    let inner_end = inner_start + s.get(inner_start..)?.find(":::")?;
    Some((start, inner_end + 3, &s[inner_start..inner_end]))
}

/// Remove Verity control markers from a live preview.
///
/// Complete markers vanish, except `:::split:::` which becomes exactly one
/// paragraph break. A trailing half-typed marker truncates the preview at its
/// opener, so text like `:::rememb` never flashes while the agent is still
/// typing it. Trailing one- or two-colon prefixes of an opener are hidden too.
pub fn sanitize_stream_preview(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0;

    while let Some((start, end, inner)) = next_complete_marker(raw, cursor) {
        out.push_str(&raw[cursor..start]);
        let verb = inner.trim().split_whitespace().next().unwrap_or("");
        if verb.eq_ignore_ascii_case("split") {
            trim_ascii_whitespace_end(&mut out);
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            cursor = skip_ascii_whitespace(raw, end);
        } else if marker_owns_line(raw, start, end) {
            trim_horizontal_whitespace_end(&mut out);
            let after_marker_line = skip_through_one_newline(raw, end);
            if after_marker_line == raw.len() && out.ends_with('\n') {
                out.pop();
                if out.ends_with('\r') {
                    out.pop();
                }
            }
            cursor = after_marker_line;
        } else {
            cursor = end;
        }
    }

    let tail = &raw[cursor..];
    let visible_tail = match tail.find(":::") {
        Some(open) => &tail[..open],
        None => tail,
    };
    out.push_str(visible_tail);
    strip_trailing_partial_marker_opener(&mut out);
    out
}

fn trim_ascii_whitespace_end(s: &mut String) {
    let len = s.trim_end().len();
    s.truncate(len);
}

fn trim_horizontal_whitespace_end(s: &mut String) {
    let len = s.trim_end_matches([' ', '\t', '\r']).len();
    s.truncate(len);
}

fn skip_ascii_whitespace(s: &str, mut pos: usize) -> usize {
    while let Some(ch) = s.get(pos..).and_then(|tail| tail.chars().next()) {
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn skip_through_one_newline(s: &str, mut pos: usize) -> usize {
    while let Some(ch) = s.get(pos..).and_then(|tail| tail.chars().next()) {
        match ch {
            ' ' | '\t' | '\r' => pos += ch.len_utf8(),
            '\n' => return pos + 1,
            _ => return pos,
        }
    }
    pos
}

fn marker_owns_line(s: &str, start: usize, end: usize) -> bool {
    let line_start = s[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let before_is_blank = s[line_start..start]
        .chars()
        .all(|c| matches!(c, ' ' | '\t' | '\r'));
    if !before_is_blank {
        return false;
    }

    let mut pos = end;
    while let Some(ch) = s.get(pos..).and_then(|tail| tail.chars().next()) {
        match ch {
            ' ' | '\t' | '\r' => pos += ch.len_utf8(),
            '\n' => return true,
            _ => return false,
        }
    }
    true
}

fn strip_trailing_partial_marker_opener(out: &mut String) {
    let trailing_colons = out.bytes().rev().take_while(|b| *b == b':').count();
    if matches!(trailing_colons, 1 | 2) {
        out.truncate(out.len() - trailing_colons);
    }
}

/// Native Telegram streaming mode selected by `stream_replies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMode {
    Off,
    Draft,
    RichDraft,
}

impl StreamMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "draft" => Self::Draft,
            "rich_draft" | "rich" => Self::RichDraft,
            _ => Self::Off,
        }
    }

    fn preview_chars(self) -> usize {
        match self {
            Self::Off | Self::Draft => DRAFT_PREVIEW_CHARS,
            Self::RichDraft => RICH_DRAFT_PREVIEW_CHARS,
        }
    }
}

/// Background native-draft renderer for one turn.
///
/// Construct with [`DraftStreamer::start`], send agent text deltas into the
/// paired channel, then call [`DraftStreamer::stop`] before posting the final
/// bubble(s). In `Off` mode no task is spawned. Telegram draft failures only
/// disable streaming for that turn; they are logged and swallowed.
pub struct DraftStreamer {
    draft_id: i64,
    task: Option<JoinHandle<()>>,
}

impl DraftStreamer {
    /// Start streaming chunks from `rx` into Telegram draft `draft_id`.
    /// Each received string is treated as a delta and appended to the live
    /// reply text.
    pub fn start(
        api: BotApi,
        chat_id: i64,
        mode: StreamMode,
        rx: UnboundedReceiver<String>,
    ) -> Self {
        let draft_id = allocate_draft_id();
        let task = (mode != StreamMode::Off)
            .then(|| tokio::spawn(stream_drafts(api, chat_id, draft_id, mode, rx)));
        Self { draft_id, task }
    }

    /// The positive monotonic draft id used for this stream.
    pub fn draft_id(&self) -> i64 {
        self.draft_id
    }

    /// Stop the preview task before final messages are sent.
    pub async fn stop(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

fn allocate_draft_id() -> i64 {
    let mut current = NEXT_DRAFT_ID.load(Ordering::Relaxed);
    loop {
        if current <= 0 {
            current = 1;
        }
        let next = if current >= i64::MAX { 1 } else { current + 1 };
        match NEXT_DRAFT_ID.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(id) => return id,
            Err(actual) => current = actual,
        }
    }
}

async fn stream_drafts(
    api: BotApi,
    chat_id: i64,
    draft_id: i64,
    mode: StreamMode,
    mut rx: UnboundedReceiver<String>,
) {
    let mut raw = String::new();
    let mut last_sent_preview: Option<String> = None;
    let mut last_sent_at: Option<Instant> = None;
    let mut closed = false;
    let mut ticker = tokio::time::interval(DRAFT_TICK);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_chunk = rx.recv(), if !closed => {
                match maybe_chunk {
                    Some(chunk) => raw.push_str(&chunk),
                    None => closed = true,
                }
            }
            _ = ticker.tick() => {}
        }

        loop {
            match rx.try_recv() {
                Ok(chunk) => raw.push_str(&chunk),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }

        let mut preview = sanitize_stream_preview(&raw);
        clamp_chars(&mut preview, mode.preview_chars());
        let visible_changed = last_sent_preview.as_deref() != Some(preview.as_str());
        let throttle_elapsed = last_sent_at.map_or(true, |at| at.elapsed() >= DRAFT_THROTTLE);
        if !preview.trim().is_empty() && visible_changed && throttle_elapsed {
            let sent = match mode {
                StreamMode::Draft => {
                    api.send_message_draft(chat_id, draft_id, &preview, true)
                        .await
                }
                StreamMode::RichDraft => {
                    api.send_rich_message_draft(
                        chat_id,
                        draft_id,
                        InputRichMessage::markdown(preview.as_str()),
                        true,
                    )
                    .await
                }
                StreamMode::Off => unreachable!("off streams do not spawn"),
            };
            if let Err(e) = sent {
                debug!(
                    error = %e,
                    chat_id,
                    draft_id,
                    "telegram draft streaming unavailable; disabling for this turn"
                );
                break;
            }
            last_sent_preview = Some(preview);
            last_sent_at = Some(Instant::now());
        }

        if closed {
            break;
        }
    }
}

fn clamp_chars(s: &mut String, max_chars: usize) {
    if s.chars().count() <= max_chars {
        return;
    }
    let byte_end = s
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    s.truncate(byte_end);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::botapi::{Chat, Document, PhotoSize, TextQuote, User, Voice};

    fn chat() -> Chat {
        Chat {
            id: 42,
            kind: "private".into(),
            title: None,
        }
    }

    fn user(first_name: &str, username: Option<&str>, is_bot: bool) -> User {
        User {
            id: 7,
            is_bot,
            first_name: first_name.into(),
            username: username.map(str::to_string),
        }
    }

    fn message(text: Option<&str>) -> Message {
        Message {
            message_id: 1,
            from: Some(user("Ada", Some("ada"), false)),
            chat: chat(),
            date: 0,
            text: text.map(str::to_string),
            caption: None,
            photo: None,
            document: None,
            voice: None,
            audio: None,
            quote: None,
            reply_to_message: None,
        }
    }

    fn replying_to(replied: Message) -> Message {
        let mut msg = message(Some("current message"));
        msg.reply_to_message = Some(Box::new(replied));
        msg
    }

    #[test]
    fn quoted_context_full_reply() {
        let replied = message(Some("remember this"));
        let msg = replying_to(replied);
        assert_eq!(
            format_quoted_context(&msg),
            Some("[Replying to Ada: \"remember this\"]".into())
        );
    }

    #[test]
    fn quoted_context_partial_text_quote() {
        let replied = message(Some("alpha beta gamma"));
        let mut msg = replying_to(replied);
        msg.quote = Some(TextQuote {
            text: "beta".into(),
        });
        assert_eq!(
            format_quoted_context(&msg),
            Some("[Replying to Ada: \"beta\" (partial highlight of \"alpha beta gamma\")]".into())
        );
    }

    #[test]
    fn quoted_context_caption_reply() {
        let mut replied = message(None);
        replied.caption = Some("caption text".into());
        let msg = replying_to(replied);
        assert_eq!(
            format_quoted_context(&msg),
            Some("[Replying to Ada: \"caption text\"]".into())
        );
    }

    #[test]
    fn quoted_context_media_placeholders() {
        let mut voice = message(None);
        voice.voice = Some(Voice {
            file_id: "v".into(),
            duration: 1,
            mime_type: None,
            file_size: None,
        });
        assert_eq!(
            format_quoted_context(&replying_to(voice)),
            Some("[Replying to Ada: \"[voice note]\"]".into())
        );

        let mut photo = message(None);
        photo.photo = Some(vec![PhotoSize {
            file_id: "p".into(),
            width: 1,
            height: 1,
            file_size: None,
        }]);
        assert_eq!(
            format_quoted_context(&replying_to(photo)),
            Some("[Replying to Ada: \"[photo]\"]".into())
        );

        let mut doc = message(None);
        doc.document = Some(Document {
            file_id: "d".into(),
            file_name: Some("report.pdf".into()),
            mime_type: None,
            file_size: None,
        });
        assert_eq!(
            format_quoted_context(&replying_to(doc)),
            Some("[Replying to Ada: \"[document: report.pdf]\"]".into())
        );
    }

    #[test]
    fn quoted_context_truncates_on_char_boundary() {
        let mut long = "a".repeat(MAX_QUOTED_CHARS - 1);
        long.push('🦀');
        long.push_str(&"b".repeat(20));
        let replied = message(Some(&long));
        let msg = replying_to(replied);

        let mut expected = "a".repeat(MAX_QUOTED_CHARS - 1);
        expected.push('🦀');
        expected.push('…');
        assert_eq!(
            format_quoted_context(&msg),
            Some(format!("[Replying to Ada: \"{expected}\"]"))
        );
    }

    #[test]
    fn quoted_context_bot_and_no_reply() {
        let mut replied = message(Some("bot said this"));
        replied.from = Some(user("Verity", Some("veritybot"), true));
        assert_eq!(
            format_quoted_context(&replying_to(replied)),
            Some("[Replying to bot: \"bot said this\"]".into())
        );

        let mut username_only = message(Some("username fallback"));
        username_only.from = Some(user("", Some("ada"), false));
        assert_eq!(
            format_quoted_context(&replying_to(username_only)),
            Some("[Replying to @ada: \"username fallback\"]".into())
        );

        let plain = message(Some("hello"));
        assert_eq!(format_quoted_context(&plain), None);
    }

    #[test]
    fn split_bubbles_no_marker_and_blank() {
        assert_eq!(split_bubbles("hello"), vec!["hello"]);
        assert!(split_bubbles("  \n\t ").is_empty());
    }

    #[test]
    fn split_bubbles_two_and_three_bubbles() {
        assert_eq!(
            split_bubbles("one:::split:::two\n::: SPLIT :::\nthree"),
            vec!["one", "two", "three"]
        );
    }

    #[test]
    fn split_bubbles_trims_and_skips_empty_segments() {
        assert_eq!(
            split_bubbles(" :::split::: one :::split::: :::split::: two :::split::: "),
            vec!["one", "two"]
        );
    }

    #[test]
    fn split_bubbles_caps_overflow_into_last_bubble() {
        let input = (1..=8)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(":::split:::");
        let bubbles = split_bubbles(&input);
        assert_eq!(bubbles.len(), MAX_BUBBLES);
        assert_eq!(bubbles[..5], ["s1", "s2", "s3", "s4", "s5"]);
        assert_eq!(bubbles[5], "s6\n\ns7\n\ns8");
    }

    #[test]
    fn sanitize_preview_strips_complete_hidden_marker() {
        assert_eq!(
            sanitize_stream_preview("hello\n:::remember key = value:::\nworld"),
            "hello\nworld"
        );
    }

    #[test]
    fn sanitize_preview_removes_end_marker_line_cleanly() {
        assert_eq!(sanitize_stream_preview("hello\n:::restart:::\n"), "hello");
    }

    #[test]
    fn sanitize_preview_turns_split_into_paragraph_break() {
        assert_eq!(
            sanitize_stream_preview("one\n:::split:::\ntwo"),
            "one\n\ntwo"
        );
        assert_eq!(
            sanitize_stream_preview("one ::: SPLIT ::: two"),
            "one\n\ntwo"
        );
    }

    #[test]
    fn sanitize_preview_hides_trailing_incomplete_marker() {
        assert_eq!(
            sanitize_stream_preview("partial answer :::rememb"),
            "partial answer "
        );
        assert_eq!(
            sanitize_stream_preview("partial answer ::"),
            "partial answer "
        );
    }

    #[test]
    fn stream_mode_parse() {
        assert_eq!(StreamMode::parse("off"), StreamMode::Off);
        assert_eq!(StreamMode::parse("draft"), StreamMode::Draft);
        assert_eq!(StreamMode::parse("rich_draft"), StreamMode::RichDraft);
        assert_eq!(StreamMode::parse("rich"), StreamMode::RichDraft);
        assert_eq!(StreamMode::parse("something-else"), StreamMode::Off);
    }

    #[test]
    fn draft_ids_are_positive_and_monotonic() {
        let (_tx1, rx1) = tokio::sync::mpsc::unbounded_channel();
        let (_tx2, rx2) = tokio::sync::mpsc::unbounded_channel();
        let a = DraftStreamer::start(BotApi::new("test-token"), 1, StreamMode::Off, rx1);
        let b = DraftStreamer::start(BotApi::new("test-token"), 1, StreamMode::Off, rx2);
        assert!(a.draft_id() > 0);
        assert!(b.draft_id() > a.draft_id());
    }
}
