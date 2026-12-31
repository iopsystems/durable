use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::{FutureExt, Stream};
use parking_lot::RwLock;
use tokio::sync::futures::Notified;
use tokio::sync::Notify;

#[derive(Debug)]
struct Data<T> {
    epoch: u64,
    value: T,
}

#[derive(Debug)]
pub(crate) struct Mailbox<T> {
    data: RwLock<Data<T>>,
    notify: Notify,
}

impl<T> Mailbox<T> {
    pub fn new(value: T) -> Self {
        Self {
            data: RwLock::new(Data { epoch: 0, value }),
            notify: Notify::new(),
        }
    }

    pub fn store(&self, value: T) {
        let mut data = self.data.write();
        let _old = std::mem::replace(&mut data.value, value);
        data.epoch += 1;

        // Ensure that _old gets dropped after we release the lock.
        drop(data);

        // Streams create their `Notified` future while holding the read lock so
        // any stream that has not seen the new value will be woken up here.
        self.notify.notify_waiters();
    }
}

impl<T: Copy> Mailbox<T> {
    pub fn get(&self) -> T {
        let data = self.data.read();
        data.value
    }

    /// Get a stream of future values in the mailbox.
    ///
    /// Note that this stream does not include _all_ future values sent to the
    /// mailbox. The only guarantee is that if new values are sent to the stream
    /// then there will be a prompt wakeup.
    pub fn stream(&self) -> MailboxStream<'_, T> {
        let data = self.data.read();

        MailboxStream {
            watermark: data.epoch,
            mailbox: self,
            notify: self.notify.notified(),
        }
    }
}

#[pin_project::pin_project]
pub(crate) struct MailboxStream<'a, T> {
    watermark: u64,
    mailbox: &'a Mailbox<T>,
    #[pin]
    notify: Notified<'a>,
}

impl<'a, T: Copy> MailboxStream<'a, T> {
    pub async fn next(mut self: Pin<&mut Self>) -> T {
        std::future::poll_fn(|cx| self.as_mut().poll_next(cx))
            .await
            .unwrap()
    }
}

impl<T: Copy> Stream for MailboxStream<'_, T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if this.notify.as_mut().poll_unpin(cx).is_pending() {
            return Poll::Pending;
        }

        let data = this.mailbox.data.read();
        *this.watermark = data.epoch;
        let item = data.value;
        let notify = this.mailbox.notify.notified();
        drop(data);

        Pin::set(&mut this.notify, notify);
        Poll::Ready(Some(item))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use futures_util::poll;

    use super::*;

    #[tokio::test]
    async fn store_wakes_pending_stream() {
        let mailbox = Mailbox::new(1);
        let mut stream = pin!(mailbox.stream());

        let mut next = pin!(stream.as_mut().next());
        assert!(poll!(&mut next).is_pending());

        mailbox.store(2);
        assert_eq!(poll!(&mut next), Poll::Ready(2));
    }

    #[tokio::test]
    async fn store_before_first_poll_is_not_lost() {
        let mailbox = Mailbox::new(1);
        let mut stream = pin!(mailbox.stream());

        mailbox.store(2);
        mailbox.store(3);

        // Intermediate values are skipped, only the latest one is returned.
        assert_eq!(poll!(pin!(stream.as_mut().next())), Poll::Ready(3));
        assert!(poll!(pin!(stream.as_mut().next())).is_pending());
    }

    #[tokio::test]
    async fn store_wakes_all_streams() {
        let mailbox = Mailbox::new(1);
        let mut a = pin!(mailbox.stream());
        let mut b = pin!(mailbox.stream());

        for value in 2..5 {
            assert!(poll!(pin!(a.as_mut().next())).is_pending());
            assert!(poll!(pin!(b.as_mut().next())).is_pending());

            mailbox.store(value);

            assert_eq!(poll!(pin!(a.as_mut().next())), Poll::Ready(value));
            assert_eq!(poll!(pin!(b.as_mut().next())), Poll::Ready(value));
        }
    }
}
