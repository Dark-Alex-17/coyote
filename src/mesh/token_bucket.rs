//! A token bucket over a caller-supplied clock, so admission is a pure function of the
//! calls made and the instants passed in.

use std::time::{Duration, Instant};

/// Holds up to `capacity` tokens and gains one per `interval` since it was last credited.
/// Only whole intervals are credited, so the remainder of a partial one still counts
/// towards the next token.
#[derive(Debug)]
pub(crate) struct TokenBucket {
    capacity: u32,
    interval: Duration,
    tokens: u32,
    last_refill: Option<Instant>,
}

impl TokenBucket {
    /// A full bucket whose clock starts at its first refill, which credits nothing.
    pub(crate) fn new(capacity: u32, interval: Duration) -> Self {
        Self {
            capacity,
            interval,
            tokens: capacity,
            last_refill: None,
        }
    }

    /// A full bucket whose clock starts at `now`.
    pub(crate) fn anchored_at(capacity: u32, interval: Duration, now: Instant) -> Self {
        Self {
            last_refill: Some(now),
            ..Self::new(capacity, interval)
        }
    }

    pub(crate) fn refill(&mut self, now: Instant) {
        let Some(last) = self.last_refill else {
            self.last_refill = Some(now);
            return;
        };
        let elapsed = now.saturating_duration_since(last);
        let intervals = elapsed.as_nanos() / self.interval.as_nanos();
        if intervals == 0 {
            return;
        }
        let intervals = u32::try_from(intervals).unwrap_or(u32::MAX);
        self.tokens = self.tokens.saturating_add(intervals).min(self.capacity);
        self.last_refill = last
            .checked_add(self.interval.saturating_mul(intervals))
            .or(Some(now));
    }

    /// Refills, then spends one token if the bucket has one.
    pub(crate) fn try_take(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }

    /// Zero when a token is available now; otherwise the wait from `now` until the next
    /// credit, as of the last refill.
    pub(crate) fn next_token_in(&self, now: Instant) -> Duration {
        if self.tokens > 0 {
            return Duration::ZERO;
        }
        self.last_refill
            .and_then(|last| last.checked_add(self.interval))
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(10);

    fn drain(bucket: &mut TokenBucket, now: Instant) {
        while bucket.try_take(now) {}
    }

    #[test]
    fn a_full_bucket_gives_capacity_tokens_then_refuses() {
        let now = Instant::now();
        let mut bucket = TokenBucket::anchored_at(3, INTERVAL, now);
        assert!(bucket.try_take(now));
        assert!(bucket.try_take(now));
        assert!(bucket.try_take(now));
        assert!(!bucket.try_take(now));
    }

    #[test]
    fn a_partial_interval_credits_nothing() {
        let now = Instant::now();
        let mut bucket = TokenBucket::anchored_at(3, INTERVAL, now);
        drain(&mut bucket, now);
        assert!(!bucket.try_take(now + INTERVAL - Duration::from_millis(1)));
        assert!(bucket.try_take(now + INTERVAL));
        assert!(!bucket.try_take(now + INTERVAL));
    }

    #[test]
    fn refill_keeps_the_remainder_of_a_partial_interval() {
        let now = Instant::now();
        let mut bucket = TokenBucket::anchored_at(3, INTERVAL, now);
        drain(&mut bucket, now);
        let one_and_a_half = now + INTERVAL * 3 / 2;
        assert!(bucket.try_take(one_and_a_half));
        assert!(!bucket.try_take(one_and_a_half));
        // Anchoring the credit at `one_and_a_half` would withhold this token until
        // `now + 2.5 intervals`.
        assert!(bucket.try_take(now + INTERVAL * 2));
    }

    #[test]
    fn refill_credits_every_whole_interval_up_to_capacity() {
        let now = Instant::now();
        let mut bucket = TokenBucket::anchored_at(3, INTERVAL, now);
        drain(&mut bucket, now);
        let later = now + INTERVAL * 2;
        assert!(bucket.try_take(later));
        assert!(bucket.try_take(later));
        assert!(!bucket.try_take(later));

        drain(&mut bucket, later);
        let much_later = later + INTERVAL * 1_000;
        assert!(bucket.try_take(much_later));
        assert!(bucket.try_take(much_later));
        assert!(bucket.try_take(much_later));
        assert!(!bucket.try_take(much_later));
    }

    #[test]
    fn an_unanchored_bucket_starts_its_clock_at_the_first_take_without_credit() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(2, INTERVAL);
        let first = start + INTERVAL * 5;
        assert!(bucket.try_take(first));
        assert!(bucket.try_take(first));
        assert!(!bucket.try_take(first));
        assert!(!bucket.try_take(first + INTERVAL - Duration::from_millis(1)));
        assert!(bucket.try_take(first + INTERVAL));
    }

    #[test]
    fn next_token_in_is_zero_while_tokens_remain() {
        let now = Instant::now();
        let mut bucket = TokenBucket::anchored_at(2, INTERVAL, now);
        assert!(bucket.try_take(now));
        assert_eq!(bucket.next_token_in(now), Duration::ZERO);
    }

    #[test]
    fn next_token_in_counts_down_from_the_last_credit() {
        let now = Instant::now();
        let mut bucket = TokenBucket::anchored_at(1, INTERVAL, now);
        assert!(bucket.try_take(now));
        assert_eq!(bucket.next_token_in(now), INTERVAL);

        let a_while_later = now + INTERVAL * 5 / 2;
        assert!(bucket.try_take(a_while_later));
        bucket.refill(a_while_later);
        assert_eq!(
            bucket.next_token_in(a_while_later),
            INTERVAL / 2,
            "measured from the last whole-interval credit, not from the refill call"
        );
        assert_eq!(
            bucket.next_token_in(a_while_later + INTERVAL),
            Duration::ZERO
        );
    }
}
