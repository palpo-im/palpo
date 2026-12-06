use std::collections::BTreeSet;
use std::fmt::{self, Debug, Display, Formatter};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::sync::Notify;

use crate::core::Seqnum;

#[derive(Debug, Default)]
struct SeqnumQueueInner {
    queue: Mutex<BTreeSet<Seqnum>>,
    notify: Notify,
}

impl SeqnumQueueInner {
    fn has_reached(&self, value: Seqnum) -> bool {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.first().is_none_or(|first| *first > value)
    }
}

async fn wait_for_seqnum(inner: Arc<SeqnumQueueInner>, value: Seqnum) {
    loop {
        let notified = inner.notify.notified();
        tokio::pin!(notified);
        // Register in Notify's waiter list before checking `queue` so a guard
        // drop between the mutex unlock and `notified.await` cannot be lost.
        notified.as_mut().enable();

        if inner.has_reached(value) {
            return;
        }

        notified.await;
    }
}

#[derive(Debug, Default)]
pub struct SeqnumQueue {
    inner: Arc<SeqnumQueueInner>,
}

pub struct SeqnumQueueFuture {
    inner: Arc<SeqnumQueueInner>,
    value: Seqnum,
    waiter: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Debug for SeqnumQueueFuture {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeqnumQueueFuture")
            .field("value", &self.value)
            .finish()
    }
}

impl Future for SeqnumQueueFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.waiter.is_none() {
            if self.inner.has_reached(self.value) {
                return Poll::Ready(());
            }
            self.waiter = Some(Box::pin(wait_for_seqnum(
                Arc::clone(&self.inner),
                self.value,
            )));
        }

        let poll = self
            .waiter
            .as_mut()
            .expect("waiter initialized above")
            .as_mut()
            .poll(cx);
        if poll.is_ready() {
            self.waiter = None;
        }
        poll
    }
}

pub struct SeqnumQueueGuard {
    inner: Arc<SeqnumQueueInner>,
    value: Seqnum,
}

impl SeqnumQueue {
    pub fn new() -> Self {
        Self {
            inner: Default::default(),
        }
    }

    pub fn push(&self, sn: Seqnum) -> SeqnumQueueGuard {
        let mut queue = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.insert(sn);
        SeqnumQueueGuard {
            inner: Arc::clone(&self.inner),
            value: sn,
        }
    }

    pub fn reach(&self, sn: Seqnum) -> SeqnumQueueFuture {
        SeqnumQueueFuture {
            inner: Arc::clone(&self.inner),
            value: sn,
            waiter: None,
        }
    }

    pub fn contains(&self, sn: Seqnum) -> bool {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&sn)
    }

    pub fn is_empty(&self) -> bool {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub fn len(&self) -> usize {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl Drop for SeqnumQueueGuard {
    fn drop(&mut self) {
        {
            let mut queue = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.remove(&self.value);
        }
        self.inner.notify.notify_waiters();
    }
}

impl Display for SeqnumQueueGuard {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "SeqnumQueueGuard({})", self.value)
    }
}

impl Debug for SeqnumQueueGuard {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "SeqnumQueueGuard({})", self.value)
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::SeqnumQueue;

    #[tokio::test]
    async fn reach_parks_with_zero_extra_polls_until_blocking_guard_drops() {
        let queue = Arc::new(SeqnumQueue::new());
        let guard = queue.push(5);
        let polls = Arc::new(AtomicUsize::new(0));

        let waiter_queue = Arc::clone(&queue);
        let waiter_polls = Arc::clone(&polls);
        let handle = tokio::spawn(async move {
            let mut fut = pin!(waiter_queue.reach(5));
            poll_fn(|cx| {
                waiter_polls.fetch_add(1, Ordering::SeqCst);
                fut.as_mut().poll(cx)
            })
            .await;
        });

        // Give the spawned task plenty of scheduler turns and wall time.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            polls.load(Ordering::SeqCst),
            1,
            "reach must park on Notify without busy-spinning"
        );
        assert!(!handle.is_finished());

        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("waiter should wake promptly after guard drop")
            .unwrap();
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reach_ignores_higher_seqnums_and_recovers_on_panic_drop() {
        let queue = Arc::new(SeqnumQueue::new());
        let later_guard = queue.push(20);

        let polls = AtomicUsize::new(0);
        {
            let mut fut = pin!(queue.reach(10));
            poll_fn(|cx| {
                polls.fetch_add(1, Ordering::SeqCst);
                fut.as_mut().poll(cx)
            })
            .await;
        }
        assert_eq!(polls.load(Ordering::SeqCst), 1);

        let panic_queue = Arc::clone(&queue);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (panic_tx, panic_rx) = tokio::sync::oneshot::channel::<()>();
        let panicking = tokio::spawn(async move {
            let _guard = panic_queue.push(7);
            entered_tx.send(()).unwrap();
            let _ = panic_rx.await;
            panic!("simulated failure while holding seqnum guard");
        });
        entered_rx.await.unwrap();

        let waiter_queue = Arc::clone(&queue);
        let waiter = tokio::spawn(async move {
            waiter_queue.reach(10).await;
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        let _ = panic_tx.send(());
        assert!(panicking.await.is_err());

        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("panic unwind drop must notify waiters")
            .unwrap();
        drop(later_guard);
        assert!(queue.is_empty());
    }
}
