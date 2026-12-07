//! Dynamic per-bot turn coordination.
//!
//! The coordinator coalesces rapid-fire DM messages into one agent turn.
//! The first message starts immediately; a message landing while a reply
//! is still being generated cancels that unsent generation and starts a
//! quiet-window timer. While the owner is typing, that window is longer,
//! so one thought split across several Telegram messages still arrives as
//! one coherent prompt.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;

/// Quiet window after an interrupted generation when the owner is not typing.
pub const INTERRUPT_DELAY: Duration = Duration::from_secs(5);
/// Maximum quiet window after an interrupted generation while the owner types.
pub const TYPING_DELAY: Duration = Duration::from_secs(10);
/// How often the typing state is re-polled while waiting for quiet.
pub const TYPING_POLL: Duration = Duration::from_millis(250);

/// Timing knobs for the coalescing coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelayPolicy {
    /// Quiet window used when the owner is not typing.
    pub interrupt_delay: Duration,
    /// Maximum quiet window used while the owner is typing.
    pub typing_delay: Duration,
    /// Typing-state polling interval.
    pub typing_poll: Duration,
}

impl Default for DelayPolicy {
    fn default() -> Self {
        Self {
            interrupt_delay: INTERRUPT_DELAY,
            typing_delay: TYPING_DELAY,
            typing_poll: TYPING_POLL,
        }
    }
}

/// One incoming owner message waiting to be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMsg {
    pub message_id: i64,
    pub chat_id: i64,
    pub text: String,
    /// Whether this message is likely to need real tool/delegation work.
    /// Kept per message so a coalesced chat burst is not reclassified as
    /// work merely because its prompt representation contains newlines.
    pub work_lane: bool,
}

/// What happened to a newly pushed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// No cancellable generation was active, so the message is eligible to
    /// run with zero coalescing delay. This is also used when a reply is
    /// already being sent: the message queues for the next immediate turn.
    StartedImmediate,
    /// A not-yet-sent generation was interrupted (or an already armed
    /// interruption delay was extended), so the quiet-window timer applies.
    InterruptedGenerating,
}

#[derive(Debug)]
struct Inner {
    pending: VecDeque<PendingMsg>,
    generating: bool,
    sending: bool,
    delay_armed: bool,
    last_msg_at: Option<Instant>,
    cancel_tx: Option<watch::Sender<bool>>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            generating: false,
            sending: false,
            delay_armed: false,
            last_msg_at: None,
            cancel_tx: None,
        }
    }
}

/// Coordinates the single conversational lane for one bot.
#[derive(Debug, Clone)]
pub struct BotTurnCoordinator {
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
    policy: DelayPolicy,
}

impl BotTurnCoordinator {
    pub fn new(policy: DelayPolicy) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            notify: Arc::new(Notify::new()),
            policy,
        }
    }

    /// Queue one incoming owner message.
    ///
    /// A message arriving while generation is still unsent cancels that
    /// generation and arms (or resets) the quiet-window timer. Once
    /// [`Self::mark_sending`] has been called the reply is already crossing
    /// the wire, so the message instead waits for the next immediate turn.
    pub fn push(&self, msg: PendingMsg) -> PushOutcome {
        self.push_tracked(msg).0
    }

    /// Like [`Self::push`], but also reports whether the message had to
    /// wait behind an occupied lane before its turn could start. The flag
    /// is sampled under the same lock as the queue insert, so it cannot
    /// race a lane opening or closing around the push itself.
    pub fn push_tracked(&self, msg: PendingMsg) -> (PushOutcome, bool) {
        let mut inner = self.lock_inner();
        // `generating` covers both the unsent-draft window and the
        // reply-on-the-wire window; `delay_armed` means an interrupted
        // batch is still sitting out its quiet window. Either way the new
        // message cannot start until the lane frees.
        let queued = inner.generating || inner.delay_armed;
        inner.pending.push_back(msg);

        let outcome = if inner.generating && !inner.sending {
            if let Some(cancel_tx) = &inner.cancel_tx {
                let _ = cancel_tx.send(true);
            }
            inner.delay_armed = true;
            inner.last_msg_at = Some(Instant::now());
            PushOutcome::InterruptedGenerating
        } else if inner.delay_armed {
            // The interrupted turn may already have finished its cleanup, but
            // messages landing during the quiet window still reset that window.
            inner.last_msg_at = Some(Instant::now());
            PushOutcome::InterruptedGenerating
        } else {
            PushOutcome::StartedImmediate
        };

        drop(inner);
        self.notify.notify_one();
        (outcome, queued)
    }

    /// Mark the active reply as being sent to Telegram.
    ///
    /// After this point new messages no longer cancel the active turn; they
    /// queue for the next turn and start immediately once this one finishes.
    pub fn mark_sending(&self) {
        self.lock_inner().sending = true;
    }

    /// Wait for the next coalesced batch and start its generation lane.
    ///
    /// The returned cancel receiver is flipped to `true` if a newer message
    /// interrupts this batch before [`Self::mark_sending`] is called.
    pub async fn next_batch<F>(&self, is_typing: F) -> (Vec<PendingMsg>, watch::Receiver<bool>)
    where
        F: Fn() -> bool,
    {
        loop {
            enum Step {
                Return((Vec<PendingMsg>, watch::Receiver<bool>)),
                WaitForNotify,
                Delayed {
                    since_last: Duration,
                    last_msg_at: Instant,
                },
            }

            let step = {
                let mut inner = self.lock_inner();
                if inner.pending.is_empty() || inner.generating {
                    Step::WaitForNotify
                } else if !inner.delay_armed {
                    Step::Return(Self::start_batch(&mut inner))
                } else {
                    let last_msg_at = inner
                        .last_msg_at
                        .expect("armed interruption delay has a last message instant");
                    Step::Delayed {
                        since_last: last_msg_at.elapsed(),
                        last_msg_at,
                    }
                }
            };

            match step {
                Step::Return(batch) => return batch,
                Step::WaitForNotify => {
                    self.notify.notified().await;
                }
                Step::Delayed {
                    since_last,
                    last_msg_at,
                } => {
                    let typing = is_typing();
                    let quiet_elapsed = since_last >= self.policy.typing_delay
                        || (!typing && since_last >= self.policy.interrupt_delay);

                    if quiet_elapsed {
                        let mut inner = self.lock_inner();
                        // A message may have landed between sampling the state
                        // and taking this lock. Revalidate the exact instant so
                        // its timer reset can never be overwritten by a stale
                        // quiet-window decision.
                        if !inner.pending.is_empty()
                            && !inner.generating
                            && inner.delay_armed
                            && inner.last_msg_at == Some(last_msg_at)
                        {
                            return Self::start_batch(&mut inner);
                        }
                        continue;
                    }

                    let target = if typing {
                        self.policy.typing_delay
                    } else {
                        self.policy.interrupt_delay
                    };
                    let remaining = target.saturating_sub(since_last);
                    let wait = remaining.min(self.policy.typing_poll);
                    tokio::select! {
                        _ = self.notify.notified() => {}
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
    }

    /// Put an interrupted turn's messages back at the front of the queue.
    ///
    /// `msgs` must be in the chronological order in which they arrived; newer
    /// messages already queued remain behind them.
    pub fn requeue_interrupted(&self, msgs: Vec<PendingMsg>) {
        if msgs.is_empty() {
            return;
        }

        let mut inner = self.lock_inner();
        let mut requeued: VecDeque<PendingMsg> = msgs.into_iter().collect();
        requeued.append(&mut inner.pending);
        inner.pending = requeued;
        drop(inner);
        self.notify.notify_one();
    }

    /// Cancel the active generation lane if its reply has not started sending.
    /// Returns true when a cancellable turn was signalled.
    pub fn cancel_active(&self) -> bool {
        let inner = self.lock_inner();
        if inner.generating && !inner.sending {
            if let Some(cancel_tx) = &inner.cancel_tx {
                let _ = cancel_tx.send(true);
            }
            true
        } else {
            false
        }
    }

    /// Finish the active generation/sending lane.
    pub fn finish_turn(&self) {
        let mut inner = self.lock_inner();
        inner.generating = false;
        inner.sending = false;
        inner.cancel_tx = None;
        drop(inner);
        self.notify.notify_one();
    }

    fn start_batch(inner: &mut Inner) -> (Vec<PendingMsg>, watch::Receiver<bool>) {
        let batch = inner.pending.drain(..).collect();
        inner.generating = true;
        inner.sending = false;
        inner.delay_armed = false;
        inner.last_msg_at = None;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        inner.cancel_tx = Some(cancel_tx);
        (batch, cancel_rx)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("turn coordinator mutex poisoned")
    }
}

/// Combine one or more coalesced messages into the reply target and prompt.
///
/// The returned ids are those of the newest message, so the eventual reply is
/// attached to the end of the combined burst. Texts are joined with newlines
/// in chronological order. An empty input is outside the coordinator's
/// contract and yields zeroed ids with empty text.
pub fn combine_messages(msgs: &[PendingMsg]) -> (i64, i64, String) {
    let Some(last) = msgs.last() else {
        return (0, 0, String::new());
    };

    let text = msgs
        .iter()
        .map(|msg| msg.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (last.message_id, last.chat_id, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::time::advance;

    fn msg(id: i64, text: &str) -> PendingMsg {
        PendingMsg {
            message_id: id,
            chat_id: 42,
            text: text.to_string(),
            work_lane: false,
        }
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_message_while_idle_starts_with_zero_delay() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        assert_eq!(coord.push(msg(1, "first")), PushOutcome::StartedImmediate);

        let waiting = coord.clone();
        let handle = tokio::spawn(async move { waiting.next_batch(|| false).await });
        settle().await;
        assert!(handle.is_finished());

        let (batch, cancel_rx) = handle.await.unwrap();
        assert_eq!(batch, vec![msg(1, "first")]);
        assert!(!*cancel_rx.borrow());
    }

    #[tokio::test(start_paused = true)]
    async fn interrupting_message_cancels_and_coalesces_after_five_seconds() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        coord.push(msg(1, "first"));
        let (first_batch, first_cancel) = coord.next_batch(|| false).await;
        assert_eq!(first_batch, vec![msg(1, "first")]);

        assert_eq!(
            coord.push(msg(2, "second")),
            PushOutcome::InterruptedGenerating
        );
        assert!(*first_cancel.borrow());
        coord.requeue_interrupted(first_batch);
        coord.finish_turn();

        let waiting = coord.clone();
        let handle = tokio::spawn(async move { waiting.next_batch(|| false).await });
        settle().await;
        assert!(!handle.is_finished());

        advance(Duration::from_secs(4)).await;
        settle().await;
        assert!(!handle.is_finished(), "batch must not fire after only 4s");

        advance(Duration::from_secs(1)).await;
        settle().await;
        assert!(
            handle.is_finished(),
            "batch must fire exactly once 5s elapsed"
        );

        let (batch, cancel_rx) = handle.await.unwrap();
        assert_eq!(batch, vec![msg(1, "first"), msg(2, "second")]);
        assert!(!*cancel_rx.borrow());
    }

    #[tokio::test(start_paused = true)]
    async fn typing_owner_extends_interruption_delay_to_ten_seconds() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        coord.push(msg(1, "first"));
        let (first_batch, first_cancel) = coord.next_batch(|| false).await;
        coord.push(msg(2, "second"));
        assert!(*first_cancel.borrow());
        coord.requeue_interrupted(first_batch);
        coord.finish_turn();

        let waiting = coord.clone();
        let handle = tokio::spawn(async move { waiting.next_batch(|| true).await });
        settle().await;

        advance(Duration::from_secs(5)).await;
        settle().await;
        assert!(
            !handle.is_finished(),
            "typing must suppress the 5s deadline"
        );

        advance(Duration::from_secs(4)).await;
        settle().await;
        assert!(!handle.is_finished(), "typing wait must not fire at 9s");

        advance(Duration::from_secs(1)).await;
        settle().await;
        assert!(handle.is_finished(), "typing wait must fire at 10s");

        let (batch, _) = handle.await.unwrap();
        assert_eq!(batch, vec![msg(1, "first"), msg(2, "second")]);
    }

    #[tokio::test(start_paused = true)]
    async fn typing_stop_after_five_seconds_fires_promptly() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        coord.push(msg(1, "first"));
        let (first_batch, _) = coord.next_batch(|| false).await;
        coord.push(msg(2, "second"));
        coord.requeue_interrupted(first_batch);
        coord.finish_turn();

        let typing = Arc::new(AtomicBool::new(true));
        let typing_in_turn = typing.clone();
        let waiting = coord.clone();
        let handle = tokio::spawn(async move {
            waiting
                .next_batch(move || typing_in_turn.load(Ordering::SeqCst))
                .await
        });
        settle().await;

        advance(Duration::from_secs(6)).await;
        settle().await;
        assert!(!handle.is_finished());

        typing.store(false, Ordering::SeqCst);
        advance(Duration::from_millis(249)).await;
        settle().await;
        assert!(
            !handle.is_finished(),
            "the next 250ms typing poll has not happened yet"
        );

        advance(Duration::from_millis(1)).await;
        settle().await;
        assert!(
            handle.is_finished(),
            "once typing stops after the 5s mark, the next poll fires"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn message_during_delay_resets_timer_and_coalesces_everything() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        coord.push(msg(1, "first"));
        let (first_batch, _) = coord.next_batch(|| false).await;
        coord.push(msg(2, "second"));
        coord.requeue_interrupted(first_batch);
        coord.finish_turn();

        let waiting = coord.clone();
        let handle = tokio::spawn(async move { waiting.next_batch(|| false).await });
        settle().await;

        advance(Duration::from_secs(3)).await;
        settle().await;
        assert_eq!(
            coord.push(msg(3, "third")),
            PushOutcome::InterruptedGenerating
        );

        advance(Duration::from_secs(4)).await;
        settle().await;
        assert!(
            !handle.is_finished(),
            "the reset timer must not fire 7s after the interruption"
        );

        advance(Duration::from_secs(1)).await;
        settle().await;
        assert!(
            handle.is_finished(),
            "the reset timer must fire 8s after the interruption"
        );

        let (batch, _) = handle.await.unwrap();
        assert_eq!(
            batch,
            vec![msg(1, "first"), msg(2, "second"), msg(3, "third")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn message_after_mark_sending_does_not_cancel_and_starts_immediately() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        coord.push(msg(1, "first"));
        let (_, first_cancel) = coord.next_batch(|| false).await;

        coord.mark_sending();
        assert_eq!(coord.push(msg(2, "second")), PushOutcome::StartedImmediate);
        assert!(
            !*first_cancel.borrow(),
            "a reply already being sent must not be cancelled"
        );

        let waiting = coord.clone();
        let handle = tokio::spawn(async move { waiting.next_batch(|| false).await });
        settle().await;
        assert!(
            !handle.is_finished(),
            "the single conversational lane stays occupied until finish_turn"
        );

        coord.finish_turn();
        settle().await;
        assert!(
            handle.is_finished(),
            "the queued message starts with zero delay after finish_turn"
        );

        let (batch, cancel_rx) = handle.await.unwrap();
        assert_eq!(batch, vec![msg(2, "second")]);
        assert!(!*cancel_rx.borrow());
    }

    #[tokio::test]
    async fn push_tracked_flags_only_messages_that_wait_behind_a_busy_lane() {
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        // Idle lane: the message can start immediately — no queue mark.
        assert_eq!(
            coord.push_tracked(msg(1, "first")),
            (PushOutcome::StartedImmediate, false)
        );
        // A batch is now generating: the next message must wait.
        let (_, cancel_rx) = coord.next_batch(|| false).await;
        assert_eq!(
            coord.push_tracked(msg(2, "second")),
            (PushOutcome::InterruptedGenerating, true)
        );
        assert!(*cancel_rx.borrow());
        assert_eq!(
            coord.push_tracked(msg(3, "third")),
            (PushOutcome::InterruptedGenerating, true),
            "the armed quiet window still counts as queued"
        );

        // Reply already on the wire: still queued, but no cancellation.
        let coord = BotTurnCoordinator::new(DelayPolicy::default());
        coord.push(msg(1, "first"));
        let _ = coord.next_batch(|| false).await;
        coord.mark_sending();
        assert_eq!(
            coord.push_tracked(msg(2, "second")),
            (PushOutcome::StartedImmediate, true)
        );
    }

    #[test]
    fn combine_messages_uses_newest_ids_and_newline_joined_text() {
        let one = msg(7, "single");
        assert_eq!(
            combine_messages(&[one.clone()]),
            (7, 42, "single".to_string())
        );

        let batch = [msg(1, "first"), msg(2, "second"), msg(3, "third")];
        assert_eq!(
            combine_messages(&batch),
            (3, 42, "first\nsecond\nthird".to_string())
        );
    }
}
