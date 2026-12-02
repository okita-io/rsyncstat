//! FIFO queue of selection-copy jobs while a sync is running.

use rsyncstat_plan::SyncPlan;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueuedCopy {
    pub plan: SyncPlan,
    pub verb: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyQueue {
    pending: VecDeque<QueuedCopy>,
}

impl CopyQueue {
    pub(crate) fn push(&mut self, job: QueuedCopy) -> usize {
        self.pending.push_back(job);
        self.pending.len()
    }

    pub(crate) fn pop(&mut self) -> Option<QueuedCopy> {
        self.pending.pop_front()
    }

    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsyncstat_plan::SyncPlan;

    fn sample_job(label: &str) -> QueuedCopy {
        QueuedCopy {
            plan: SyncPlan::default(),
            verb: label.to_string(),
        }
    }

    #[test]
    fn fifo_push_and_pop() {
        let mut queue = CopyQueue::default();
        assert_eq!(queue.push(sample_job("first")), 1);
        assert_eq!(queue.push(sample_job("second")), 2);
        assert_eq!(queue.pop().unwrap().verb, "first");
        assert_eq!(queue.pop().unwrap().verb, "second");
        assert!(queue.pop().is_none());
    }

    #[test]
    fn clear_drops_waiting_jobs() {
        let mut queue = CopyQueue::default();
        queue.push(sample_job("a"));
        queue.clear();
        assert!(queue.is_empty());
        assert!(queue.pop().is_none());
    }
}
