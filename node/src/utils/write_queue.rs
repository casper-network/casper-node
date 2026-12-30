//! Groups concurrent write requests, so that they share one transaction and one disk flush.

use std::{collections::VecDeque, mem, sync::Mutex};

/// Maximum number of items in a batch.
const MAX_BATCH_SIZE: usize = 1024;

#[derive(Debug)]
struct Inner<T> {
    pending: VecDeque<T>,
    /// Whether some task is already processing batches.
    is_writer_active: bool,
}

/// Queue of items to be written.
///
/// There is no timer: a batch consists of whatever arrived while the previous one was being
/// written, so a lone item is written immediately.
#[derive(Debug)]
pub(crate) struct WriteQueue<T> {
    inner: Mutex<Inner<T>>,
}

impl<T> Default for WriteQueue<T> {
    fn default() -> Self {
        WriteQueue {
            inner: Mutex::new(Inner {
                pending: VecDeque::new(),
                is_writer_active: false,
            }),
        }
    }
}

impl<T> WriteQueue<T> {
    /// Queues an item. If this returns `true`, the caller must call `next_batch` until it returns
    /// `None`, and write every batch.
    #[must_use]
    pub(crate) fn enqueue(&self, item: T) -> bool {
        let mut inner = self.inner.lock().expect("write queue lock poisoned");
        inner.pending.push_back(item);
        !mem::replace(&mut inner.is_writer_active, true)
    }

    /// Returns the next items to write, or `None` if the caller is done.
    pub(crate) fn next_batch(&self) -> Option<Vec<T>> {
        let mut inner = self.inner.lock().expect("write queue lock poisoned");
        if inner.pending.is_empty() {
            inner.is_writer_active = false;
            return None;
        }
        let batch_size = inner.pending.len().min(MAX_BATCH_SIZE);
        Some(inner.pending.drain(..batch_size).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_have_one_writer_and_lose_nothing() {
        let queue = WriteQueue::default();
        let total = MAX_BATCH_SIZE + 1;
        assert!(queue.enqueue(0));
        for item in 1..total {
            assert!(!queue.enqueue(item));
        }

        let mut items = vec![];
        let mut sizes = vec![];
        while let Some(batch) = queue.next_batch() {
            sizes.push(batch.len());
            items.extend(batch);
        }
        assert_eq!(sizes, vec![MAX_BATCH_SIZE, 1]);
        assert_eq!(items, (0..total).collect::<Vec<_>>());

        // Once the writer has finished, the next item must start a new one.
        assert!(queue.enqueue(total));
    }
}
