use crate::client::TokenUsage;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Usage and cost accumulated across every model call of one run, shared by
/// the root context, its parallel branches and its spawned children.
#[derive(Debug, Default)]
pub struct RunStats {
    inner: Mutex<RunStatsInner>,
}

#[derive(Debug, Default)]
struct RunStatsInner {
    model_calls: u64,
    tool_calls: u64,
    usage: TokenUsage,
    cost_usd: f64,
    cost_unknown: bool,
    /// The root's own usage while it has no session to hold it.
    sessionless_own: IndexMap<String, UsageEntry>,
    /// Usage of every context but the root, held until the root's session
    /// takes it.
    descendants: UsageLedger,
}

/// Usage summed over a set of model calls that reported it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageEntry {
    pub calls: u64,
    pub tokens: TokenUsage,
    pub cost_usd: f64,
    /// Calls whose cost could not be computed; `cost_usd` leaves them out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unpriced_calls: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl UsageEntry {
    pub fn record(&mut self, usage: &TokenUsage, cost: Option<f64>) {
        self.calls = self.calls.saturating_add(1);
        self.tokens.accumulate(usage);
        match cost {
            Some(cost) => self.cost_usd += cost,
            None => self.unpriced_calls = self.unpriced_calls.saturating_add(1),
        }
    }

    pub fn merge(&mut self, other: &UsageEntry) {
        self.calls = self.calls.saturating_add(other.calls);
        self.tokens.accumulate(&other.tokens);
        self.cost_usd += other.cost_usd;
        self.unpriced_calls = self.unpriced_calls.saturating_add(other.unpriced_calls);
    }
}

/// The same usage keyed two ways: by model id and by the agent, graph node
/// or macro that made the calls.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageLedger {
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    by_model: IndexMap<String, UsageEntry>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    by_agent: IndexMap<String, UsageEntry>,
}

impl UsageLedger {
    pub fn is_empty(&self) -> bool {
        self.by_model.is_empty() && self.by_agent.is_empty()
    }

    pub fn by_model(&self) -> &IndexMap<String, UsageEntry> {
        &self.by_model
    }

    pub fn by_agent(&self) -> &IndexMap<String, UsageEntry> {
        &self.by_agent
    }

    pub fn record(&mut self, agent: &str, model: &str, usage: &TokenUsage, cost: Option<f64>) {
        record_by_key(&mut self.by_model, model, usage, cost);
        record_by_key(&mut self.by_agent, agent, usage, cost);
    }

    pub fn merge(&mut self, other: &UsageLedger) {
        merge_by_key(&mut self.by_model, &other.by_model);
        merge_by_key(&mut self.by_agent, &other.by_agent);
    }

    /// Every call in the ledger, summed once.
    pub fn total(&self) -> UsageEntry {
        let mut total = UsageEntry::default();
        for entry in self.by_agent.values() {
            total.merge(entry);
        }
        total
    }
}

pub fn record_by_key(
    entries: &mut IndexMap<String, UsageEntry>,
    key: &str,
    usage: &TokenUsage,
    cost: Option<f64>,
) {
    entries
        .entry(key.to_string())
        .or_default()
        .record(usage, cost);
}

pub fn merge_by_key(
    entries: &mut IndexMap<String, UsageEntry>,
    other: &IndexMap<String, UsageEntry>,
) {
    for (key, entry) in other {
        entries.entry(key.clone()).or_default().merge(entry);
    }
}

#[derive(Debug, Clone, Copy)]
pub enum RunCallOutcome<'a> {
    Succeeded {
        usage: Option<&'a TokenUsage>,
        cost: Option<f64>,
    },
    /// The call errored or was aborted. It counts as a call but contributes
    /// no usage, and does not make the run's cost unknown.
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunStatsSnapshot {
    pub model_calls: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    /// `None` when any succeeded call lacked usage or a computable cost.
    pub total_cost_usd: Option<f64>,
    pub tool_calls: u64,
}

impl RunStats {
    pub fn record_outcome(&self, outcome: RunCallOutcome) {
        match outcome {
            RunCallOutcome::Succeeded { usage, cost } => self.record_succeeded(usage, cost),
            RunCallOutcome::Failed => self.record_failed(),
        }
    }

    fn record_succeeded(&self, usage: Option<&TokenUsage>, cost: Option<f64>) {
        let mut inner = self.inner.lock();
        inner.model_calls = inner.model_calls.saturating_add(1);
        match usage {
            Some(usage) => inner.usage.accumulate(usage),
            None => inner.cost_unknown = true,
        }
        match cost {
            Some(cost) => inner.cost_usd += cost,
            None => inner.cost_unknown = true,
        }
    }

    fn record_failed(&self) {
        let mut inner = self.inner.lock();
        inner.model_calls = inner.model_calls.saturating_add(1);
    }

    pub fn record_tool_call(&self) {
        let mut inner = self.inner.lock();
        inner.tool_calls = inner.tool_calls.saturating_add(1);
    }

    pub fn snapshot(&self) -> RunStatsSnapshot {
        let inner = self.inner.lock();
        RunStatsSnapshot {
            model_calls: inner.model_calls,
            input_tokens: inner.usage.input_tokens,
            output_tokens: inner.usage.output_tokens,
            cache_read_input_tokens: inner.usage.cache_read_input_tokens,
            cache_creation_input_tokens: inner.usage.cache_creation_input_tokens,
            total_cost_usd: (!inner.cost_unknown).then_some(inner.cost_usd),
            tool_calls: inner.tool_calls,
        }
    }

    pub fn record_sessionless_own(&self, model: &str, usage: &TokenUsage, cost: Option<f64>) {
        record_by_key(&mut self.inner.lock().sessionless_own, model, usage, cost);
    }

    pub fn sessionless_own(&self) -> IndexMap<String, UsageEntry> {
        self.inner.lock().sessionless_own.clone()
    }

    pub fn record_descendant(
        &self,
        agent: &str,
        model: &str,
        usage: &TokenUsage,
        cost: Option<f64>,
    ) {
        self.inner
            .lock()
            .descendants
            .record(agent, model, usage, cost);
    }

    /// The descendant usage not yet taken, left in place.
    pub fn descendants(&self) -> UsageLedger {
        self.inner.lock().descendants.clone()
    }

    pub fn take_descendants(&self) -> UsageLedger {
        std::mem::take(&mut self.inner.lock().descendants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, cache_read: Option<u64>) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_input_tokens: cache_read,
            cache_creation_input_tokens: None,
            cache_creation_1h_input_tokens: None,
        }
    }

    fn succeed(stats: &RunStats, usage: Option<&TokenUsage>, cost: Option<f64>) {
        stats.record_outcome(RunCallOutcome::Succeeded { usage, cost });
    }

    #[test]
    fn empty_run_has_no_calls_usage_or_unknown_cost() {
        let snapshot = RunStats::default().snapshot();
        assert_eq!(
            snapshot,
            RunStatsSnapshot {
                total_cost_usd: Some(0.0),
                ..Default::default()
            }
        );
    }

    #[test]
    fn succeeded_calls_sum_per_field_and_cost() {
        let stats = RunStats::default();
        succeed(&stats, Some(&usage(10, 5, None)), Some(0.25));
        succeed(&stats, Some(&usage(3, 1, Some(2))), Some(0.5));

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 2);
        assert_eq!(snapshot.input_tokens, Some(13));
        assert_eq!(snapshot.output_tokens, Some(6));
        assert_eq!(snapshot.cache_read_input_tokens, Some(2));
        assert_eq!(snapshot.cache_creation_input_tokens, None);
        let cost = snapshot.total_cost_usd.expect("every call had a cost");
        assert!((cost - 0.75).abs() < 1e-12);
    }

    #[test]
    fn a_succeeded_call_without_usage_makes_the_cost_unknown() {
        let stats = RunStats::default();
        succeed(&stats, Some(&usage(10, 5, None)), Some(0.25));
        succeed(&stats, None, None);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 2);
        assert_eq!(snapshot.input_tokens, Some(10));
        assert_eq!(snapshot.total_cost_usd, None);
    }

    #[test]
    fn a_succeeded_call_without_a_cost_makes_the_cost_unknown() {
        let stats = RunStats::default();
        succeed(&stats, Some(&usage(10, 5, None)), Some(0.25));
        succeed(&stats, Some(&usage(3, 1, None)), None);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 2);
        assert_eq!(snapshot.input_tokens, Some(13));
        assert_eq!(snapshot.total_cost_usd, None);
    }

    #[test]
    fn a_failed_call_counts_but_changes_neither_usage_nor_cost() {
        let stats = RunStats::default();
        stats.record_outcome(RunCallOutcome::Succeeded {
            usage: Some(&usage(10, 5, None)),
            cost: Some(0.25),
        });
        let before = stats.snapshot();

        stats.record_outcome(RunCallOutcome::Failed);

        let after = stats.snapshot();
        assert_eq!(after.model_calls, 2);
        assert_eq!(
            after,
            RunStatsSnapshot {
                model_calls: 2,
                ..before
            }
        );
        assert_eq!(after.total_cost_usd, Some(0.25));
    }

    #[test]
    fn a_failed_call_alone_leaves_the_cost_known() {
        let stats = RunStats::default();
        stats.record_outcome(RunCallOutcome::Failed);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 1);
        assert_eq!(snapshot.input_tokens, None);
        assert_eq!(snapshot.total_cost_usd, Some(0.0));
    }

    #[test]
    fn tool_calls_are_counted_apart_from_model_calls() {
        let stats = RunStats::default();
        stats.record_tool_call();
        stats.record_tool_call();

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.tool_calls, 2);
        assert_eq!(snapshot.model_calls, 0);
    }

    #[test]
    fn descendant_ledger_sums_by_model_and_agent() {
        let stats = RunStats::default();
        stats.record_descendant(
            "explore",
            "claude:haiku",
            &usage(10, 5, Some(100)),
            Some(0.25),
        );
        stats.record_descendant("explore", "claude:sonnet", &usage(3, 1, None), Some(0.5));
        stats.record_descendant("review", "claude:haiku", &usage(7, 2, None), None);

        let ledger = stats.descendants();
        let haiku = &ledger.by_model()["claude:haiku"];
        assert_eq!(haiku.calls, 2);
        assert_eq!(haiku.tokens.input_tokens, Some(17));
        assert_eq!(haiku.tokens.cache_read_input_tokens, Some(100));
        assert!((haiku.cost_usd - 0.25).abs() < 1e-12);
        let explore = &ledger.by_agent()["explore"];
        assert_eq!(explore.calls, 2);
        assert_eq!(explore.tokens.output_tokens, Some(6));
        assert!((explore.cost_usd - 0.75).abs() < 1e-12);
        assert_eq!(ledger.by_agent()["review"].calls, 1);

        let total = ledger.total();
        assert_eq!(total.calls, 3);
        assert_eq!(total.tokens.input_tokens, Some(20));
        assert!((total.cost_usd - 0.75).abs() < 1e-12);
    }

    #[test]
    fn descendant_usage_stays_out_of_the_run_snapshot() {
        let stats = RunStats::default();
        let before = stats.snapshot();
        stats.record_descendant("explore", "m", &usage(10, 5, None), Some(0.25));
        stats.record_sessionless_own("m", &usage(10, 5, None), Some(0.25));
        assert_eq!(stats.snapshot(), before);
    }

    #[test]
    fn take_descendants_drains() {
        let stats = RunStats::default();
        stats.record_descendant("explore", "m", &usage(10, 5, None), Some(0.25));

        let taken = stats.take_descendants();
        assert_eq!(taken.total().calls, 1);
        assert!(stats.descendants().is_empty());
        assert!(stats.take_descendants().is_empty());
    }

    #[test]
    fn ledger_merge_adds_entries_key_by_key() {
        let mut ledger = UsageLedger::default();
        ledger.record("a", "m", &usage(1, 1, None), Some(0.1));
        let mut other = UsageLedger::default();
        other.record("a", "m", &usage(2, 2, None), Some(0.2));
        other.record("b", "n", &usage(3, 3, None), Some(0.3));

        ledger.merge(&other);

        assert_eq!(ledger.by_model()["m"].calls, 2);
        assert_eq!(ledger.by_model()["m"].tokens.input_tokens, Some(3));
        assert_eq!(ledger.by_agent()["b"].calls, 1);
        assert!((ledger.total().cost_usd - 0.6).abs() < 1e-12);
    }

    #[test]
    fn unpriced_calls_are_counted_merged_and_serialized_only_when_nonzero() {
        let mut entry = UsageEntry::default();
        entry.record(&usage(1, 1, None), Some(0.0));
        assert_eq!(entry.unpriced_calls, 0);
        let json = serde_json::to_value(&entry).unwrap();
        assert!(json.get("unpriced_calls").is_none(), "{json}");

        entry.record(&usage(1, 1, None), None);
        let mut other = UsageEntry::default();
        other.record(&usage(1, 1, None), None);
        entry.merge(&other);
        assert_eq!(entry.calls, 3);
        assert_eq!(entry.unpriced_calls, 2);

        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["unpriced_calls"], 2);
        let back: UsageEntry = serde_json::from_value(json).unwrap();
        assert_eq!(back, entry);

        let legacy: UsageEntry = serde_json::from_value(serde_json::json!({
            "calls": 1,
            "tokens": {},
            "cost_usd": 0.5,
        }))
        .unwrap();
        assert_eq!(legacy.unpriced_calls, 0);
    }
}
