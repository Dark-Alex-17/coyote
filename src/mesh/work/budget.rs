//! Per-identity work budgets over the day-long work window. Every verdict is derived from
//! the task records the queue store already holds, so a restart sees the same budget and
//! no window or counter is persisted on its own.

use crate::config::mesh_config::WorkerConfig;
use crate::mesh::limits::RefusalReason;
use crate::mesh::work::constants::{WORK_RETRY_AFTER_CAPACITY, WORK_WINDOW_SECS};
use crate::mesh::work::grant::{BudgetOverrides, UsdAmount};
use crate::mesh::work::queue::QueueSnapshot;
use crate::mesh::work::task::{TaskRecord, TaskUsage, TerminalOutcome};

/// The node's work limits, 0 being unlimited for each. A grant's overrides replace every
/// limit but `queue_max`, which bounds the whole node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkBudget {
    max_queued_per_identity: u32,
    queue_max: u32,
    max_tokens_per_day: u64,
    max_cost_usd_per_day: UsdAmount,
}

impl From<&WorkerConfig> for WorkBudget {
    /// A cost that is not a dollar amount reads as no ceiling; `WorkerConfig::validate`
    /// refuses one at config load, so that fallback is never taken.
    fn from(config: &WorkerConfig) -> Self {
        let no_ceiling = UsdAmount::new(0.0).expect("zero is a dollar amount");
        Self {
            max_queued_per_identity: config.max_queued_per_identity,
            queue_max: config.queue_max,
            max_tokens_per_day: config.max_tokens_per_day,
            max_cost_usd_per_day: UsdAmount::new(config.max_cost_usd_per_day).unwrap_or(no_ceiling),
        }
    }
}

/// Why the next task from an identity is refused, and the whole seconds (at least 1)
/// until the earliest a retry could pass: for a ceiling, until the oldest counted usage
/// leaves the window, which may not be enough on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Exhausted {
    pub reason: RefusalReason,
    pub retry_after: u64,
}

impl From<Exhausted> for TerminalOutcome {
    fn from(exhausted: Exhausted) -> Self {
        Self::BudgetExhausted {
            reason: exhausted.reason,
            retry_after: exhausted.retry_after,
        }
    }
}

impl WorkBudget {
    /// Whether `identity` (a requester identity hash, hex) may queue one more task. The
    /// node queue is checked first, then the identity's queue, then its tokens and cost
    /// over the last 24 hours; the first limit reached is the one refused.
    pub(crate) fn check(
        &self,
        identity: &str,
        overrides: &BudgetOverrides,
        snapshot: &QueueSnapshot,
        now: u64,
    ) -> Result<(), Exhausted> {
        let queue_full = Exhausted {
            reason: RefusalReason::WorkQueueFull,
            retry_after: WORK_RETRY_AFTER_CAPACITY,
        };
        let records = snapshot.records();
        if reached(snapshot.depth(), self.queue_max) {
            return Err(queue_full);
        }
        let own: Vec<&TaskRecord> = records.iter().filter(|r| r.requester == identity).collect();
        let max_queued = overrides.max_queued.unwrap_or(self.max_queued_per_identity);
        if reached(own.iter().filter(|r| r.is_open()).count(), max_queued) {
            return Err(queue_full);
        }

        let window = window_usage(own.into_iter(), now);
        let Some(oldest) = window.iter().map(|usage| usage.at).min() else {
            return Ok(());
        };
        let retry_after = WORK_WINDOW_SECS - (now - oldest);

        let max_tokens = overrides
            .max_tokens_per_day
            .unwrap_or(self.max_tokens_per_day);
        let tokens = token_sum(&window);
        if max_tokens > 0 && tokens >= max_tokens {
            return Err(Exhausted {
                reason: RefusalReason::TokenCeiling,
                retry_after,
            });
        }
        let max_cost = overrides
            .max_cost_usd_per_day
            .unwrap_or(self.max_cost_usd_per_day)
            .dollars();
        let cost: f64 = window.iter().map(|usage| usage.cost_usd.dollars()).sum();
        if max_cost > 0.0 && cost >= max_cost {
            return Err(Exhausted {
                reason: RefusalReason::CostCeiling,
                retry_after,
            });
        }
        Ok(())
    }
}

/// The tokens `identity` spent over the work window ending `now`, as the token ceiling
/// counts them.
pub(crate) fn tokens_in_window(records: &[TaskRecord], identity: &str, now: u64) -> u64 {
    token_sum(&window_usage(
        records.iter().filter(|r| r.requester == identity),
        now,
    ))
}

/// A usage stamped in the future counts as stamped now, so a skewed clock can only
/// shorten the wait, never hide the usage.
fn window_usage<'a>(records: impl Iterator<Item = &'a TaskRecord>, now: u64) -> Vec<TaskUsage> {
    records
        .filter_map(TaskRecord::usage)
        .map(|usage| TaskUsage {
            at: usage.at.min(now),
            ..usage
        })
        .filter(|usage| now - usage.at < WORK_WINDOW_SECS)
        .collect()
}

fn token_sum(window: &[TaskUsage]) -> u64 {
    window
        .iter()
        .fold(0u64, |sum, usage| sum.saturating_add(usage.tokens))
}

fn reached(count: usize, limit: u32) -> bool {
    limit != 0 && count >= limit as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{
        DEFAULT_WORKER_MAX_QUEUED_PER_IDENTITY, DEFAULT_WORKER_MAX_TOKENS_PER_DAY,
        DEFAULT_WORKER_QUEUE_MAX,
    };
    use crate::mesh::test_support::TestNode;
    use crate::mesh::test_support::work::WorkerFixture;
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::task::TaskEvent;

    const NOW: u64 = 1_700_100_000;
    /// How long ago a row's usage was recorded unless the row says otherwise.
    const AGO: u64 = 60;

    fn identity() -> String {
        "ab".repeat(16)
    }

    fn other() -> String {
        "cd".repeat(16)
    }

    fn task(requester: &str) -> TaskRecord {
        TaskRecord::admit(
            "0123456789abcdef0123456789abcdef".to_string(),
            requester.to_string(),
            "ef".repeat(16),
            "thread-1".to_string(),
            "coding".to_string(),
            NOW - 7_200,
            None,
        )
    }

    fn queued(requester: &str, count: usize) -> Vec<TaskRecord> {
        vec![task(requester); count]
    }

    fn running(requester: &str) -> TaskRecord {
        let mut record = task(requester);
        for event in [
            TaskEvent::Accept {
                session: SessionFlag::Fresh,
                position: None,
            },
            TaskEvent::Submit { run_id: 1 },
            TaskEvent::Start {
                started_at: NOW - 100,
            },
        ] {
            record.apply(event).unwrap();
        }
        record
    }

    /// A finished task of `identity()` whose reply went out, with its usage recorded `at`.
    fn spent_at(tokens: u64, cost: f64, at: u64) -> TaskRecord {
        let mut record = task(&identity());
        record.record_usage(TaskUsage {
            tokens,
            cost_usd: UsdAmount::new(cost).unwrap(),
            at,
        });
        record
            .apply(TaskEvent::Finish(TerminalOutcome::Answered {}))
            .unwrap();
        record.apply(TaskEvent::MarkSent).unwrap();
        record
    }

    fn spent(tokens: u64, cost: f64) -> TaskRecord {
        spent_at(tokens, cost, NOW - AGO)
    }

    fn tombstoned(mut record: TaskRecord) -> TaskRecord {
        record
            .apply(TaskEvent::Tombstone {
                until: NOW + 7 * WORK_WINDOW_SECS,
            })
            .unwrap();
        record
    }

    fn owned_by(requester: String, mut record: TaskRecord) -> TaskRecord {
        record.requester = requester;
        record
    }

    fn node(edit: impl FnOnce(&mut WorkerConfig)) -> WorkBudget {
        let mut config = WorkerConfig::default();
        edit(&mut config);
        WorkBudget::from(&config)
    }

    fn defaults() -> WorkBudget {
        node(|_| {})
    }

    fn tokens_at(limit: u64) -> WorkBudget {
        node(|c| c.max_tokens_per_day = limit)
    }

    fn cost_at(limit: f64) -> WorkBudget {
        node(|c| c.max_cost_usd_per_day = limit)
    }

    fn queued_at(limit: u32) -> WorkBudget {
        node(|c| c.max_queued_per_identity = limit)
    }

    fn queue_max_at(limit: u32) -> WorkBudget {
        node(|c| c.queue_max = limit)
    }

    fn none() -> BudgetOverrides {
        BudgetOverrides::default()
    }

    fn dollars(amount: f64) -> Option<UsdAmount> {
        UsdAmount::new(amount)
    }

    fn token_ceiling(retry_after: u64) -> Result<(), Exhausted> {
        Err(Exhausted {
            reason: RefusalReason::TokenCeiling,
            retry_after,
        })
    }

    fn cost_ceiling(retry_after: u64) -> Result<(), Exhausted> {
        Err(Exhausted {
            reason: RefusalReason::CostCeiling,
            retry_after,
        })
    }

    fn queue_full() -> Result<(), Exhausted> {
        Err(Exhausted {
            reason: RefusalReason::WorkQueueFull,
            retry_after: WORK_RETRY_AFTER_CAPACITY,
        })
    }

    struct Row {
        name: &'static str,
        budget: WorkBudget,
        overrides: BudgetOverrides,
        records: Vec<TaskRecord>,
        expected: Result<(), Exhausted>,
    }

    fn row(
        name: &'static str,
        budget: WorkBudget,
        overrides: BudgetOverrides,
        records: Vec<TaskRecord>,
        expected: Result<(), Exhausted>,
    ) -> Row {
        Row {
            name,
            budget,
            overrides,
            records,
            expected,
        }
    }

    fn rows() -> Vec<Row> {
        let window_wait = WORK_WINDOW_SECS - AGO;
        let tokens_over = |limit| BudgetOverrides {
            max_tokens_per_day: Some(limit),
            ..none()
        };
        let cost_over = |limit| BudgetOverrides {
            max_cost_usd_per_day: dollars(limit),
            ..none()
        };
        let queued_over = |limit| BudgetOverrides {
            max_queued: Some(limit),
            ..none()
        };
        vec![
            row(
                "tokens: default, under",
                defaults(),
                none(),
                vec![spent(DEFAULT_WORKER_MAX_TOKENS_PER_DAY - 1, 0.0)],
                Ok(()),
            ),
            row(
                "tokens: default, at",
                defaults(),
                none(),
                vec![spent(DEFAULT_WORKER_MAX_TOKENS_PER_DAY, 0.0)],
                token_ceiling(window_wait),
            ),
            row(
                "tokens: limit, under",
                tokens_at(1_000),
                none(),
                vec![spent(400, 0.0), spent(599, 0.0)],
                Ok(()),
            ),
            row(
                "tokens: limit, at",
                tokens_at(1_000),
                none(),
                vec![spent(400, 0.0), spent(600, 0.0)],
                token_ceiling(window_wait),
            ),
            row(
                "tokens: limit, over",
                tokens_at(1_000),
                none(),
                vec![spent(1_500, 0.0)],
                token_ceiling(window_wait),
            ),
            row(
                "tokens: override raises the limit",
                tokens_at(1_000),
                tokens_over(5_000),
                vec![spent(1_500, 0.0)],
                Ok(()),
            ),
            row(
                "tokens: override lowers the limit",
                defaults(),
                tokens_over(1_000),
                vec![spent(1_000, 0.0)],
                token_ceiling(window_wait),
            ),
            row(
                "tokens: unlimited on the node",
                tokens_at(0),
                none(),
                vec![spent(u64::MAX, 0.0), spent(u64::MAX, 0.0)],
                Ok(()),
            ),
            row(
                "tokens: unlimited by override",
                tokens_at(1_000),
                tokens_over(0),
                vec![spent(1_500, 0.0)],
                Ok(()),
            ),
            row(
                "tokens: another identity's usage is not counted",
                tokens_at(1_000),
                none(),
                vec![owned_by(other(), spent(1_500, 0.0))],
                Ok(()),
            ),
            row(
                "tokens: the wait is until the oldest counted usage leaves",
                tokens_at(1_000),
                none(),
                vec![
                    spent_at(600, 0.0, NOW - 3_600),
                    spent_at(600, 0.0, NOW - 60),
                ],
                token_ceiling(WORK_WINDOW_SECS - 3_600),
            ),
            row(
                "window edge: exactly 24 h old is not counted",
                tokens_at(1_000),
                none(),
                vec![spent_at(1_000, 0.0, NOW - WORK_WINDOW_SECS)],
                Ok(()),
            ),
            row(
                "window edge: one second younger is counted",
                tokens_at(1_000),
                none(),
                vec![spent_at(1_000, 0.0, NOW - WORK_WINDOW_SECS + 1)],
                token_ceiling(1),
            ),
            row(
                "window edge: a usage stamped in the future counts as now",
                tokens_at(1_000),
                none(),
                vec![spent_at(1_000, 0.0, NOW + 500)],
                token_ceiling(WORK_WINDOW_SECS),
            ),
            row(
                "tombstone: its usage still counts",
                tokens_at(1_000),
                none(),
                vec![tombstoned(spent(1_000, 0.0))],
                token_ceiling(window_wait),
            ),
            row(
                "cost: default is no ceiling",
                defaults(),
                none(),
                vec![spent(0, 10_000.0)],
                Ok(()),
            ),
            row(
                "cost: limit, under",
                cost_at(1.0),
                none(),
                vec![spent(0, 0.5), spent(0, 0.25)],
                Ok(()),
            ),
            row(
                "cost: limit, at",
                cost_at(1.0),
                none(),
                vec![spent(0, 0.5), spent(0, 0.5)],
                cost_ceiling(window_wait),
            ),
            row(
                "cost: limit, over",
                cost_at(1.0),
                none(),
                vec![spent(0, 1.5)],
                cost_ceiling(window_wait),
            ),
            row(
                "cost: override raises the limit",
                cost_at(1.0),
                cost_over(5.0),
                vec![spent(0, 1.5)],
                Ok(()),
            ),
            row(
                "cost: override sets a limit the node lacks",
                defaults(),
                cost_over(1.0),
                vec![spent(0, 1.0)],
                cost_ceiling(window_wait),
            ),
            row(
                "cost: unlimited by override",
                cost_at(1.0),
                cost_over(0.0),
                vec![spent(0, 1.5)],
                Ok(()),
            ),
            row(
                "cost: window edge, exactly 24 h old is not counted",
                cost_at(1.0),
                none(),
                vec![spent_at(0, 1.0, NOW - WORK_WINDOW_SECS)],
                Ok(()),
            ),
            row(
                "cost: tombstone, its usage still counts",
                cost_at(1.0),
                none(),
                vec![tombstoned(spent(0, 1.0))],
                cost_ceiling(window_wait),
            ),
            row(
                "queued: default, under",
                defaults(),
                none(),
                queued(
                    &identity(),
                    DEFAULT_WORKER_MAX_QUEUED_PER_IDENTITY as usize - 1,
                ),
                Ok(()),
            ),
            row(
                "queued: default, at",
                defaults(),
                none(),
                queued(&identity(), DEFAULT_WORKER_MAX_QUEUED_PER_IDENTITY as usize),
                queue_full(),
            ),
            row(
                "queued: limit, under",
                queued_at(2),
                none(),
                queued(&identity(), 1),
                Ok(()),
            ),
            row(
                "queued: limit, at, running counts as queued",
                queued_at(2),
                none(),
                vec![task(&identity()), running(&identity())],
                queue_full(),
            ),
            row(
                "queued: limit, over",
                queued_at(2),
                none(),
                queued(&identity(), 3),
                queue_full(),
            ),
            row(
                "queued: ended tasks are not queued",
                queued_at(2),
                none(),
                vec![spent(0, 0.0), tombstoned(spent(0, 0.0)), task(&identity())],
                Ok(()),
            ),
            row(
                "queued: another identity's tasks are not counted",
                queued_at(2),
                none(),
                queued(&other(), 3),
                Ok(()),
            ),
            row(
                "queued: override raises the limit",
                defaults(),
                queued_over(6),
                queued(&identity(), 5),
                Ok(()),
            ),
            row(
                "queued: override lowers the limit",
                defaults(),
                queued_over(1),
                queued(&identity(), 1),
                queue_full(),
            ),
            row(
                "queued: unlimited on the node",
                node(|c| {
                    c.max_queued_per_identity = 0;
                    c.queue_max = 0;
                }),
                none(),
                queued(&identity(), 40),
                Ok(()),
            ),
            row(
                "queued: unlimited by override",
                defaults(),
                queued_over(0),
                queued(&identity(), DEFAULT_WORKER_MAX_QUEUED_PER_IDENTITY as usize),
                Ok(()),
            ),
            row(
                "queue_max: default, under",
                defaults(),
                none(),
                queued(&other(), DEFAULT_WORKER_QUEUE_MAX as usize - 1),
                Ok(()),
            ),
            row(
                "queue_max: default, at",
                defaults(),
                none(),
                queued(&other(), DEFAULT_WORKER_QUEUE_MAX as usize),
                queue_full(),
            ),
            row(
                "queue_max: limit, under",
                queue_max_at(3),
                none(),
                queued(&other(), 2),
                Ok(()),
            ),
            row(
                "queue_max: limit, at, counted over every identity",
                queue_max_at(3),
                none(),
                vec![task(&other()), task(&identity()), running(&other())],
                queue_full(),
            ),
            row(
                "queue_max: limit, over",
                queue_max_at(3),
                none(),
                queued(&other(), 4),
                queue_full(),
            ),
            row(
                "queue_max: a grant override does not change it",
                queue_max_at(3),
                queued_over(100),
                queued(&other(), 3),
                queue_full(),
            ),
            row(
                "queue_max: unlimited",
                queue_max_at(0),
                none(),
                queued(&other(), 40),
                Ok(()),
            ),
            row(
                "order: a full queue is refused before a spent budget",
                node(|c| {
                    c.queue_max = 1;
                    c.max_tokens_per_day = 1_000;
                }),
                none(),
                vec![task(&other()), spent(1_000, 0.0)],
                queue_full(),
            ),
            row(
                "order: tokens are refused before cost",
                node(|c| {
                    c.max_tokens_per_day = 1_000;
                    c.max_cost_usd_per_day = 1.0;
                }),
                none(),
                vec![spent(1_000, 1.0)],
                token_ceiling(window_wait),
            ),
            row(
                "concurrency: a grant's limit queues a task behind a running one, never refuses it",
                defaults(),
                BudgetOverrides {
                    concurrency: Some(1),
                    ..none()
                },
                vec![running(&identity())],
                Ok(()),
            ),
        ]
    }

    #[test]
    fn every_limit_follows_the_budget_table() {
        for row in rows() {
            let snapshot = QueueSnapshot::new(row.records);
            assert_eq!(
                row.budget
                    .check(&identity(), &row.overrides, &snapshot, NOW),
                row.expected,
                "{}",
                row.name
            );
        }
    }

    #[test]
    fn after_a_restart_every_row_gives_the_same_verdict_from_the_queue_reopened_from_disk() {
        for row in rows() {
            let fixture = WorkerFixture::new(TestNode::new("budget-restart"));
            fixture.seed(row.records);
            let reopened = fixture.queue().snapshot().unwrap();
            assert_eq!(
                row.budget
                    .check(&identity(), &row.overrides, &reopened, NOW),
                row.expected,
                "{}",
                row.name
            );
        }
    }

    #[test]
    fn an_exhausted_budget_converts_to_a_budget_exhausted_outcome() {
        fn intake(budget: &WorkBudget, snapshot: &QueueSnapshot) -> Result<(), TerminalOutcome> {
            budget.check(&identity(), &BudgetOverrides::default(), snapshot, NOW)?;
            Ok(())
        }
        let snapshot = QueueSnapshot::new(vec![spent(1_000, 0.0)]);
        assert_eq!(
            intake(&tokens_at(1_000), &snapshot),
            Err(TerminalOutcome::BudgetExhausted {
                reason: RefusalReason::TokenCeiling,
                retry_after: WORK_WINDOW_SECS - AGO,
            })
        );
        assert_eq!(intake(&tokens_at(2_000), &snapshot), Ok(()));
    }

    #[test]
    fn tokens_in_window_counts_what_the_token_ceiling_counts() {
        let records = vec![
            spent(400, 0.0),
            spent_at(300, 0.0, NOW + 600),
            spent_at(5_000, 0.0, NOW - WORK_WINDOW_SECS),
            owned_by(other(), spent(9_000, 0.0)),
            task(&identity()),
        ];
        let counted = tokens_in_window(&records, &identity(), NOW);
        assert_eq!(counted, 700);
        let snapshot = QueueSnapshot::new(records);
        assert!(matches!(
            tokens_at(counted).check(&identity(), &none(), &snapshot, NOW),
            Err(Exhausted {
                reason: RefusalReason::TokenCeiling,
                ..
            })
        ));
        assert_eq!(
            tokens_at(counted + 1).check(&identity(), &none(), &snapshot, NOW),
            Ok(())
        );
    }

    #[test]
    fn a_cost_the_config_check_refuses_reads_as_no_ceiling() {
        let snapshot = QueueSnapshot::new(vec![spent(0, 10_000.0)]);
        for cost in [-1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                cost_at(cost).check(&identity(), &none(), &snapshot, NOW),
                Ok(()),
                "{cost}"
            );
        }
    }
}
