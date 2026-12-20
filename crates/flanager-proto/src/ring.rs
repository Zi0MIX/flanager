//! Fixed-capacity ring buffer of host summaries.

use std::collections::VecDeque;

use crate::types::HostSummary;

#[derive(Debug, Clone)]
pub struct HistoryRing {
    cap: usize,
    buf: VecDeque<HostSummary>,
}

impl HistoryRing {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            buf: VecDeque::with_capacity(cap),
        }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn push(&mut self, sample: HostSummary) {
        if self.buf.len() == self.cap {
            self.buf.pop_front();
        }
        self.buf.push_back(sample);
    }

    /// Replace the contents with `samples`, keeping only the newest `cap`.
    pub fn replace(&mut self, samples: Vec<HostSummary>) {
        self.buf.clear();
        let skip = samples.len().saturating_sub(self.cap);
        self.buf.extend(samples.into_iter().skip(skip));
    }

    /// The newest `n` samples, oldest first.
    pub fn last_n(&self, n: usize) -> Vec<HostSummary> {
        let skip = self.buf.len().saturating_sub(n);
        self.buf.iter().skip(skip).cloned().collect()
    }

    pub fn latest(&self) -> Option<&HostSummary> {
        self.buf.back()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &HostSummary> + ExactSizeIterator {
        self.buf.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(t: u64) -> HostSummary {
        HostSummary {
            timestamp_unix_ms: t,
            ..Default::default()
        }
    }

    #[test]
    fn evicts_oldest() {
        let mut r = HistoryRing::new(3);
        for t in 0..5 {
            r.push(s(t));
        }
        let ts: Vec<_> = r.iter().map(|x| x.timestamp_unix_ms).collect();
        assert_eq!(ts, vec![2, 3, 4]);
        let last: Vec<_> = r.last_n(2).iter().map(|x| x.timestamp_unix_ms).collect();
        assert_eq!(last, vec![3, 4]);
        assert_eq!(r.last_n(10).len(), 3);
    }

    #[test]
    fn replace_keeps_newest() {
        let mut r = HistoryRing::new(2);
        r.replace((0..5).map(s).collect());
        let ts: Vec<_> = r.iter().map(|x| x.timestamp_unix_ms).collect();
        assert_eq!(ts, vec![3, 4]);
    }
}
