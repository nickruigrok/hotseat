//! A byte budget several queues share, so together they hold at most so
//! many bytes however their messages are spread, and the queues that hold
//! them: the host and the guest each keep one budget for a Seat's CDP
//! sessions ([`MAX_CDP_QUEUED_BYTES`](crate::MAX_CDP_QUEUED_BYTES)), and a
//! queue for each session.
//!
//! A queue closes and drops what it holds in one step
//! ([`BudgetedSender::close_and_clear`]), so its bytes are back in the
//! budget before the next message is charged, whoever reads it and
//! whenever that reader runs again. When a message doesn't fit,
//! [`charge_evicting`] makes room by closing the queue that holds the most:
//! the session that fell behind goes, not the one that happened to be next.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

/// Bytes held across queues, up to a limit.
#[derive(Debug)]
pub struct ByteBudget {
    used: AtomicUsize,
    limit: usize,
}

impl ByteBudget {
    /// A budget of `limit` bytes, none of them held.
    #[must_use]
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicUsize::new(0),
            limit,
        })
    }

    /// Holds `text`'s bytes until the returned message drops, or hands
    /// `text` back when they don't fit beside what is already held.
    ///
    /// # Errors
    ///
    /// `text` itself, untouched, when it doesn't fit.
    pub fn charge(self: &Arc<Self>, text: String) -> Result<Budgeted, String> {
        let bytes = text.len();
        let fits = self
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&total| total <= self.limit)
            });
        match fits {
            Ok(_) => Ok(Budgeted {
                text,
                bytes,
                budget: Arc::clone(self),
            }),
            Err(_) => Err(text),
        }
    }

    /// The bytes held now.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

/// A message whose bytes a [`ByteBudget`] holds until it drops, however it
/// goes: taken from its queue, or dropped with it.
#[derive(Debug)]
pub struct Budgeted {
    text: String,
    /// What was charged: `text` is empty once taken.
    bytes: usize,
    budget: Arc<ByteBudget>,
}

impl Budgeted {
    /// The message, its bytes given back.
    #[must_use]
    pub fn into_text(mut self) -> String {
        std::mem::take(&mut self.text)
    }

    /// The bytes it holds of its budget.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }
}

impl Drop for Budgeted {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// What a [`BudgetedReceiver`] takes from its queue.
#[derive(Debug)]
pub enum Received {
    /// The next message.
    Message(Budgeted),
    /// The queue closed, and why, if its sender said.
    Closed(Option<String>),
}

/// What a closed queue's receiver hears after its messages, once.
#[derive(Debug, Default)]
enum Farewell {
    /// Nothing: the queue closed silently, or this was heard already.
    #[default]
    Silence,
    /// Why it closed, if the sender said.
    Reason(Option<String>),
}

#[derive(Debug, Default)]
struct QueueState {
    messages: VecDeque<Budgeted>,
    /// The bytes `messages` hold.
    queued_bytes: usize,
    closed: bool,
    /// What the receiver hears once it took the messages before it.
    farewell: Farewell,
    /// The receiver, waiting for the next message.
    waker: Option<Waker>,
}

#[derive(Debug)]
struct Queue {
    state: Mutex<QueueState>,
    max_messages: usize,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes the queue unless it is already, telling the receiver
    /// `farewell`, and drops what it holds if `clear`.
    fn shut(&self, farewell: Farewell, clear: bool) {
        let (dropped, waker) = {
            let mut state = self.lock();
            if !state.closed {
                state.closed = true;
                state.farewell = farewell;
            }
            let dropped = if clear {
                state.queued_bytes = 0;
                std::mem::take(&mut state.messages)
            } else {
                VecDeque::new()
            };
            (dropped, state.waker.take())
        };
        // The bytes go back here, before the caller does anything else.
        drop(dropped);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll_recv(&self, cx: &Context<'_>) -> Poll<Option<Received>> {
        let mut state = self.lock();
        if let Some(message) = state.messages.pop_front() {
            state.queued_bytes -= message.len();
            return Poll::Ready(Some(Received::Message(message)));
        }
        if state.closed {
            return Poll::Ready(match std::mem::take(&mut state.farewell) {
                Farewell::Silence => None,
                Farewell::Reason(reason) => Some(Received::Closed(reason)),
            });
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// A queue of up to `max_messages` budgeted messages for one reader.
#[must_use]
pub fn budgeted_queue(max_messages: usize) -> (BudgetedSender, BudgetedReceiver) {
    let queue = Arc::new(Queue {
        state: Mutex::new(QueueState::default()),
        max_messages,
    });
    (BudgetedSender(Arc::clone(&queue)), BudgetedReceiver(queue))
}

/// The end of a budgeted queue that fills it. Dropping it closes the
/// queue: the receiver takes what is in it, then nothing.
#[derive(Debug)]
pub struct BudgetedSender(Arc<Queue>);

impl BudgetedSender {
    /// Whether the queue is open with room for another message.
    #[must_use]
    pub fn has_room(&self) -> bool {
        let state = self.0.lock();
        !state.closed && state.messages.len() < self.0.max_messages
    }

    /// Queues `message`, or drops it, giving its bytes back, when the queue
    /// is closed or full.
    ///
    /// # Errors
    ///
    /// When it was dropped.
    pub fn push(&self, message: Budgeted) -> Result<(), Rejected> {
        let waker = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(Rejected::Closed);
            }
            if state.messages.len() >= self.0.max_messages {
                return Err(Rejected::Full);
            }
            state.queued_bytes += message.len();
            state.messages.push_back(message);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// The bytes waiting in the queue.
    #[must_use]
    pub fn queued_bytes(&self) -> usize {
        self.0.lock().queued_bytes
    }

    /// Whether the queue closed, from either end.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.0.lock().closed
    }

    /// Closes the queue: the receiver takes what is in it, then hears
    /// `reason`.
    pub fn end(&self, reason: Option<String>) {
        self.0.shut(Farewell::Reason(reason), false);
    }

    /// Closes the queue and drops what it holds now, giving every byte
    /// back before this returns: the receiver hears `reason` next.
    pub fn close_and_clear(&self, reason: Option<String>) {
        self.0.shut(Farewell::Reason(reason), true);
    }
}

impl Drop for BudgetedSender {
    /// Closes the queue silently, unless it closed already: the receiver
    /// takes what is in it, then nothing.
    fn drop(&mut self) {
        self.0.shut(Farewell::Silence, false);
    }
}

/// Why [`BudgetedSender::push`] dropped a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// The queue holds its most messages.
    Full,
    /// The queue closed.
    Closed,
}

/// The end of a budgeted queue that reads it. Dropping it closes the
/// queue and drops what it holds.
#[derive(Debug)]
pub struct BudgetedReceiver(Arc<Queue>);

impl BudgetedReceiver {
    /// The next message, then why the queue closed, once, if its sender
    /// said; `None` after that.
    pub async fn recv(&mut self) -> Option<Received> {
        poll_fn(|cx| self.0.poll_recv(cx)).await
    }
}

impl Drop for BudgetedReceiver {
    fn drop(&mut self) {
        self.0.shut(Farewell::Silence, true);
    }
}

/// The queue of `queues` holding the most bytes, if any holds some: on a
/// tie, `target` if it is among them, else the lowest key.
pub fn largest_queue<'a, K: Copy + Ord + 'a>(
    queues: impl IntoIterator<Item = (K, &'a BudgetedSender)>,
    target: K,
) -> Option<K> {
    queues
        .into_iter()
        .map(|(key, queue)| (queue.queued_bytes(), key == target, std::cmp::Reverse(key)))
        .filter(|&(bytes, ..)| bytes > 0)
        .max()
        .map(|(.., std::cmp::Reverse(key))| key)
}

/// Charges `text` to `budget` for the queue `target`. While it doesn't fit,
/// `evict_largest` closes and clears the queue holding the most bytes
/// ([`largest_queue`]) and names it, and the charge is tried again.
///
/// `None` when `target` must close instead: `text` alone exceeds the
/// budget's limit, `target` was the largest itself, or no queue held
/// anything to give back.
pub fn charge_evicting<K: PartialEq>(
    budget: &Arc<ByteBudget>,
    mut text: String,
    target: &K,
    mut evict_largest: impl FnMut() -> Option<K>,
) -> Option<Budgeted> {
    if text.len() > budget.limit {
        return None;
    }
    loop {
        match budget.charge(text) {
            Ok(message) => return Some(message),
            Err(back) => text = back,
        }
        match evict_largest() {
            Some(evicted) if evicted != *target => {}
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_hold_their_bytes_until_taken_or_dropped() {
        let budget = ByteBudget::new(10);
        let four = budget.charge("abcd".to_owned()).expect("fits");
        let six = budget.charge("efghij".to_owned()).expect("fits");
        assert_eq!(budget.used(), 10);
        // A message that doesn't fit comes back whole, holding nothing.
        assert_eq!(budget.charge("k".to_owned()).err().as_deref(), Some("k"));
        assert_eq!(budget.used(), 10);

        assert_eq!(four.into_text(), "abcd");
        assert_eq!(budget.used(), 6);
        drop(six);
        assert_eq!(budget.used(), 0);
        assert!(budget.charge("x".repeat(10)).is_ok());
        assert_eq!(
            budget.used(),
            0,
            "a message dropped at once gives back its bytes"
        );
    }

    #[test]
    fn a_message_larger_than_the_whole_budget_never_fits() {
        let budget = ByteBudget::new(3);
        assert!(budget.charge("abcd".to_owned()).is_err());
        assert!(budget.charge(String::new()).is_ok());
        assert_eq!(budget.used(), 0);
    }

    fn poll(receiver: &mut BudgetedReceiver) -> Poll<Option<Received>> {
        let mut recv = std::pin::pin!(receiver.recv());
        recv.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    }

    fn text(polled: Poll<Option<Received>>) -> String {
        match polled {
            Poll::Ready(Some(Received::Message(message))) => message.into_text(),
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[test]
    fn a_queue_hands_its_messages_then_why_it_closed_once() {
        let budget = ByteBudget::new(10);
        let (sender, mut receiver) = budgeted_queue(2);
        assert!(poll(&mut receiver).is_pending());
        for text in ["ab", "cde"] {
            let message = budget.charge(text.to_owned()).expect("fits");
            sender.push(message).expect("queued");
        }
        assert!(!sender.has_room());
        let third = budget.charge("f".to_owned()).expect("fits");
        assert_eq!(sender.push(third), Err(Rejected::Full));
        assert_eq!((sender.queued_bytes(), budget.used()), (5, 5));

        assert_eq!(text(poll(&mut receiver)), "ab");
        assert_eq!((sender.queued_bytes(), budget.used()), (3, 3));
        sender.end(Some("done".to_owned()));
        assert_eq!(text(poll(&mut receiver)), "cde");
        assert!(matches!(
            poll(&mut receiver),
            Poll::Ready(Some(Received::Closed(Some(reason)))) if reason == "done"
        ));
        assert!(matches!(poll(&mut receiver), Poll::Ready(None)));

        // A queue whose sender goes hands what it holds, then nothing.
        let (sender, mut receiver) = budgeted_queue(2);
        sender
            .push(budget.charge("g".to_owned()).expect("fits"))
            .expect("queued");
        drop(sender);
        assert_eq!(text(poll(&mut receiver)), "g");
        assert!(matches!(poll(&mut receiver), Poll::Ready(None)));
    }

    #[test]
    fn closing_and_clearing_gives_every_byte_back_at_once() {
        let budget = ByteBudget::new(10);
        let (sender, mut receiver) = budgeted_queue(4);
        for text in ["abcd", "efgh"] {
            sender
                .push(budget.charge(text.to_owned()).expect("fits"))
                .expect("queued");
        }
        sender.close_and_clear(Some("fell behind".to_owned()));
        assert_eq!((sender.queued_bytes(), budget.used()), (0, 0));
        let late = budget.charge("i".to_owned()).expect("fits");
        assert_eq!(sender.push(late), Err(Rejected::Closed));
        assert_eq!(budget.used(), 0);
        assert!(matches!(
            poll(&mut receiver),
            Poll::Ready(Some(Received::Closed(Some(reason)))) if reason == "fell behind"
        ));

        // A receiver that goes does the same.
        let (sender, receiver) = budgeted_queue(4);
        sender
            .push(budget.charge("abcd".to_owned()).expect("fits"))
            .expect("queued");
        drop(receiver);
        assert!(sender.is_closed());
        assert_eq!(budget.used(), 0);
    }

    type Queues = Vec<(u64, BudgetedSender, BudgetedReceiver)>;

    /// Closes and clears the largest of `queues`, as the host and the guest
    /// do.
    fn evict(queues: &mut Queues, evicted: &mut Vec<u64>, target: u64) -> Option<u64> {
        let key = largest_queue(queues.iter().map(|(key, sender, _)| (*key, sender)), target)?;
        let index = queues.iter().position(|(k, ..)| *k == key)?;
        let (_, sender, _) = queues.remove(index);
        sender.close_and_clear(None);
        evicted.push(key);
        Some(key)
    }

    #[test]
    fn a_message_that_doesnt_fit_evicts_the_queue_holding_the_most() {
        let budget = ByteBudget::new(10);
        let mut queues: Queues = (1..=3)
            .map(|key| {
                let (sender, receiver) = budgeted_queue(8);
                (key, sender, receiver)
            })
            .collect();
        queues[0]
            .1
            .push(budget.charge("x".repeat(7)).expect("fits"))
            .expect("queued");
        queues[1]
            .1
            .push(budget.charge("y".repeat(2)).expect("fits"))
            .expect("queued");
        let mut evicted = Vec::new();
        // The third queue, holding nothing, gets its message: the first,
        // holding the most, goes.
        let message = charge_evicting(&budget, "z".repeat(4), &3, || {
            evict(&mut queues, &mut evicted, 3)
        });
        assert_eq!(evicted, [1]);
        assert_eq!(budget.used(), 2 + 4);
        queues[1].1.push(message.expect("fits")).expect("queued");

        // When the target holds the most itself, it goes instead.
        queues[0]
            .1
            .push(budget.charge("y".repeat(3)).expect("fits"))
            .expect("queued");
        let message = charge_evicting(&budget, "w".repeat(9), &2, || {
            evict(&mut queues, &mut evicted, 2)
        });
        assert!(message.is_none());
        assert_eq!(evicted, [1, 2]);
        assert_eq!(budget.used(), 4, "only the third queue's message is left");
    }

    #[test]
    fn ties_go_to_the_target_then_the_lowest_key() {
        let budget = ByteBudget::new(100);
        let senders: Queues = (1..=3)
            .map(|key| {
                let (sender, receiver) = budgeted_queue(8);
                sender
                    .push(budget.charge("ab".to_owned()).expect("fits"))
                    .expect("queued");
                (key, sender, receiver)
            })
            .collect();
        let queues = || senders.iter().map(|(key, sender, _)| (*key, sender));
        assert_eq!(largest_queue(queues(), 2), Some(2));
        assert_eq!(largest_queue(queues(), 9), Some(1));
        let (empty, _receiver) = budgeted_queue(1);
        assert_eq!(largest_queue([(5, &empty)], 5), None);
    }

    #[test]
    fn an_oversized_message_returns_none_without_evicting_other_queues() {
        let budget = ByteBudget::new(10);
        let mut queues: Queues = (1..=2)
            .map(|key| {
                let (sender, receiver) = budgeted_queue(8);
                (key, sender, receiver)
            })
            .collect();
        queues[0]
            .1
            .push(budget.charge("abcd".to_owned()).expect("fits"))
            .expect("queued");
        let mut evicted = Vec::new();
        let message = charge_evicting(&budget, "x".repeat(11), &2, || {
            evict(&mut queues, &mut evicted, 2)
        });
        assert!(message.is_none());
        assert!(evicted.is_empty(), "innocent queues stay untouched");
        assert_eq!(budget.used(), 4);
        assert!(!queues[0].1.is_closed());
    }
}
