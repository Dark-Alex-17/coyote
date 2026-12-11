use super::run_stats::{UsageEntry, UsageLedger, merge_by_key};
use crate::client::TokenUsage;
use indexmap::IndexMap;
use std::collections::VecDeque;

/// Requests a context makes before its hit rate is watched: the first ones
/// write the cache that later requests read.
const CACHE_HIT_WARMUP_REQUESTS: u32 = 2;
const CACHE_HIT_WINDOW: usize = 10;

/// The prompt-cache hit rate over one context's recent large requests,
/// warning at most once per context.
#[derive(Debug, Default)]
pub struct CacheHitWindow {
    seen: u32,
    recent: VecDeque<(u64, u64)>,
    warned: bool,
}

impl CacheHitWindow {
    /// Feeds one request's usage. Returns the window's hit rate (0 to 1)
    /// the first time a full window falls below `threshold`; a threshold of
    /// 0 or less never warns.
    pub fn observe(
        &mut self,
        usage: &TokenUsage,
        min_prompt_tokens: u64,
        threshold: f32,
    ) -> Option<f64> {
        if self.seen < CACHE_HIT_WARMUP_REQUESTS {
            self.seen += 1;
            return None;
        }
        let prompt = usage.total_prompt_tokens();
        if prompt == 0 || prompt < min_prompt_tokens {
            return None;
        }
        self.recent
            .push_back((usage.cache_read_input_tokens.unwrap_or(0), prompt));
        if self.recent.len() > CACHE_HIT_WINDOW {
            self.recent.pop_front();
        }
        if self.warned || threshold <= 0.0 || self.recent.len() < CACHE_HIT_WINDOW {
            return None;
        }
        let (read, prompt) = self
            .recent
            .iter()
            .fold((0u64, 0u64), |(read, prompt), (r, p)| {
                (read.saturating_add(*r), prompt.saturating_add(*p))
            });
        let rate = read as f64 / prompt as f64;
        if rate >= f64::from(threshold) {
            return None;
        }
        self.warned = true;
        Some(rate)
    }
}

pub fn cache_hit_warning(agent: &str, rate: f64, threshold: f32) -> String {
    format!(
        "{agent}: prompt-cache hit rate is {:.0}% over its last {CACHE_HIT_WINDOW} large requests, below the {:.0}% cache_hit_warn_threshold; something in the prompt prefix changes between requests or the cache expires between them",
        rate * 100.0,
        f64::from(threshold) * 100.0,
    )
}

/// What `.cost` prints: own, children and total usage, then the same split
/// by model and by child agent. `own_by_model` is the context's own usage;
/// the model table adds the children's to it.
pub fn render_cost_report(
    own: &UsageEntry,
    own_by_model: &IndexMap<String, UsageEntry>,
    descendants: &UsageLedger,
    persisted: bool,
) -> String {
    let children = descendants.total();
    let mut total = own.clone();
    total.merge(&children);
    let mut by_model = own_by_model.clone();
    merge_by_key(&mut by_model, descendants.by_model());
    // Sessions saved before per-model usage was recorded carry tokens and
    // cost but no call count.
    let own_calls_unknown = own_by_model.is_empty()
        && (own.tokens.total_prompt_tokens() > 0
            || own.tokens.output_tokens.unwrap_or(0) > 0
            || own.cost_usd != 0.0);

    let scope = if persisted {
        "Cost of this session"
    } else {
        "Cost of this run (not persisted)"
    };
    let mut out = format!("{scope}\n\n");
    let mut summary = [
        ("own", usage_cells(own)),
        ("children", usage_cells(&children)),
        ("total", usage_cells(&total)),
    ];
    if own_calls_unknown {
        summary[0].1[0] = "-".to_string();
        summary[2].1[0] = "-".to_string();
    }
    out.push_str(&usage_table("", &summary));
    if !by_model.is_empty() {
        out.push('\n');
        out.push_str(&usage_table("model", &keyed_cells(&by_model)));
    }
    if !descendants.by_agent().is_empty() {
        out.push('\n');
        out.push_str(&usage_table("agent", &keyed_cells(descendants.by_agent())));
    }
    if total.unpriced_calls > 0 {
        out.push_str(&format!(
            "\n+? = {} call(s) had no catalog price; $ undercounts\n",
            total.unpriced_calls
        ));
    }
    out
}

fn keyed_cells(entries: &IndexMap<String, UsageEntry>) -> Vec<(&str, [String; 8])> {
    entries
        .iter()
        .map(|(key, entry)| (key.as_str(), usage_cells(entry)))
        .collect()
}

const USAGE_COLUMNS: [&str; 8] = [
    "calls",
    "input",
    "cache read",
    "5m write",
    "1h write",
    "output",
    "hit %",
    "$",
];

fn usage_cells(entry: &UsageEntry) -> [String; 8] {
    let tokens = &entry.tokens;
    let prompt = tokens.total_prompt_tokens();
    let cache_read = tokens.cache_read_input_tokens.unwrap_or(0);
    let hit = match prompt {
        0 => "-".to_string(),
        prompt => format!("{:.1}%", cache_read as f64 * 100.0 / prompt as f64),
    };
    [
        entry.calls.to_string(),
        tokens.input_tokens.unwrap_or(0).to_string(),
        cache_read.to_string(),
        tokens.cache_creation_5m_input_tokens().to_string(),
        tokens
            .cache_creation_1h_input_tokens
            .unwrap_or(0)
            .to_string(),
        tokens.output_tokens.unwrap_or(0).to_string(),
        hit,
        if entry.unpriced_calls > 0 {
            format!("{:.4}+?", entry.cost_usd)
        } else {
            format!("{:.4}", entry.cost_usd)
        },
    ]
}

/// A left-aligned name column followed by right-aligned usage columns.
fn usage_table(name_header: &str, cells: &[(&str, [String; 8])]) -> String {
    let name_width = cells
        .iter()
        .map(|(name, _)| name.chars().count())
        .chain([name_header.chars().count()])
        .max()
        .unwrap_or(0);
    let mut widths = USAGE_COLUMNS.map(str::len);
    for (_, row) in cells {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut out = String::new();
    let mut push_line = |name: &str, columns: &[&str]| {
        let mut line = format!("{name:<name_width$}");
        for (cell, width) in columns.iter().zip(widths) {
            line.push_str(&format!("  {cell:>width$}"));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    };
    push_line(name_header, &USAGE_COLUMNS);
    for (name, row) in cells {
        let row: Vec<&str> = row.iter().map(String::as_str).collect();
        push_line(name, &row);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(read: u64, prompt: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(prompt - read),
            output_tokens: Some(10),
            cache_read_input_tokens: Some(read),
            cache_creation_input_tokens: None,
            cache_creation_1h_input_tokens: None,
        }
    }

    #[test]
    fn low_cache_hit_warns_once_after_warmup() {
        let mut window = CacheHitWindow::default();
        for _ in 0..CACHE_HIT_WARMUP_REQUESTS {
            assert_eq!(window.observe(&usage(0, 10_000), 1024, 0.6), None);
        }
        let mut warnings = Vec::new();
        for _ in 0..25 {
            warnings.extend(window.observe(&usage(3_000, 10_000), 1024, 0.6));
        }
        assert_eq!(warnings.len(), 1);
        assert!((warnings[0] - 0.3).abs() < 1e-9);
    }

    #[test]
    fn low_cache_hit_needs_a_full_window_of_large_requests() {
        let mut window = CacheHitWindow::default();
        for _ in 0..CACHE_HIT_WARMUP_REQUESTS {
            window.observe(&usage(3_000, 10_000), 1024, 0.6);
        }
        for _ in 0..CACHE_HIT_WINDOW - 1 {
            assert_eq!(window.observe(&usage(3_000, 10_000), 1024, 0.6), None);
        }
        for _ in 0..20 {
            assert_eq!(window.observe(&usage(0, 500), 1024, 0.6), None);
        }
        assert!(window.observe(&usage(3_000, 10_000), 1024, 0.6).is_some());
    }

    #[test]
    fn low_cache_hit_warmup_requests_never_count() {
        let mut window = CacheHitWindow::default();
        for _ in 0..CACHE_HIT_WARMUP_REQUESTS {
            window.observe(&usage(0, 10_000), 1024, 0.6);
        }
        for _ in 0..CACHE_HIT_WINDOW {
            assert_eq!(window.observe(&usage(9_000, 10_000), 1024, 0.6), None);
        }
    }

    #[test]
    fn cache_hit_threshold_zero_disables_the_warning() {
        let mut window = CacheHitWindow::default();
        for _ in 0..30 {
            assert_eq!(window.observe(&usage(0, 10_000), 1024, 0.0), None);
        }
    }

    #[test]
    fn cache_hit_skips_requests_with_no_prompt() {
        let mut window = CacheHitWindow::default();
        for _ in 0..CACHE_HIT_WARMUP_REQUESTS {
            window.observe(&usage(0, 10_000), 0, 0.6);
        }
        for _ in 0..30 {
            assert_eq!(window.observe(&usage(0, 0), 0, 0.6), None);
        }
        assert!(window.recent.is_empty());
    }

    fn entry(calls: u64, input: u64, read: u64, cost: f64) -> UsageEntry {
        UsageEntry {
            calls,
            tokens: TokenUsage {
                input_tokens: Some(input),
                output_tokens: Some(5),
                cache_read_input_tokens: Some(read),
                cache_creation_input_tokens: Some(30),
                cache_creation_1h_input_tokens: Some(10),
            },
            cost_usd: cost,
            unpriced_calls: 0,
        }
    }

    #[test]
    fn cost_report_shows_own_children_total_per_model_and_per_agent() {
        let own = entry(2, 100, 870, 0.5);
        let own_by_model = IndexMap::from([("claude:sonnet".to_string(), own.clone())]);
        let mut descendants = UsageLedger::default();
        descendants.record(
            "explore",
            "claude:haiku",
            &entry(1, 10, 60, 0.0).tokens,
            Some(0.25),
        );

        let report = render_cost_report(&own, &own_by_model, &descendants, true);

        assert_eq!(
            report,
            "\
Cost of this session

          calls  input  cache read  5m write  1h write  output  hit %       $
own           2    100         870        20        10       5  87.0%  0.5000
children      1     10          60        20        10       5  60.0%  0.2500
total         3    110         930        40        20      10  84.5%  0.7500

model          calls  input  cache read  5m write  1h write  output  hit %       $
claude:sonnet      2    100         870        20        10       5  87.0%  0.5000
claude:haiku       1     10          60        20        10       5  60.0%  0.2500

agent    calls  input  cache read  5m write  1h write  output  hit %       $
explore      1     10          60        20        10       5  60.0%  0.2500
"
        );
    }

    #[test]
    fn cost_report_without_a_session_says_not_persisted() {
        let report = render_cost_report(
            &UsageEntry::default(),
            &IndexMap::new(),
            &UsageLedger::default(),
            false,
        );
        assert!(report.starts_with("Cost of this run (not persisted)\n"));
        assert!(report.contains("\nown           0      0"));
        assert!(!report.contains("model"));
        assert!(!report.contains("agent"));
    }

    #[test]
    fn cost_report_of_a_legacy_session_shows_unknown_own_calls() {
        let own = entry(0, 100, 870, 0.5);
        let mut descendants = UsageLedger::default();
        descendants.record(
            "explore",
            "claude:haiku",
            &entry(1, 10, 60, 0.0).tokens,
            Some(0.25),
        );

        let report = render_cost_report(&own, &IndexMap::new(), &descendants, true);

        assert!(report.contains("\nown           -    100"), "{report}");
        assert!(report.contains("\nchildren      1     10"), "{report}");
        assert!(report.contains("\ntotal         -    110"), "{report}");
    }

    #[test]
    fn cost_report_marks_unpriced_calls_and_explains_the_marker() {
        let own = entry(1, 100, 0, 0.5);
        let own_by_model = IndexMap::from([("claude:sonnet".to_string(), own.clone())]);
        let mut descendants = UsageLedger::default();
        descendants.record(
            "compression",
            "local:free",
            &entry(1, 10, 0, 0.0).tokens,
            None,
        );

        let report = render_cost_report(&own, &own_by_model, &descendants, true);

        assert!(
            report
                .lines()
                .any(|line| line.starts_with("own ") && line.ends_with(" 0.5000")),
            "{report}"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("total ") && line.ends_with("0.5000+?")),
            "{report}"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("compression ") && line.ends_with("0.0000+?")),
            "{report}"
        );
        assert!(
            report.ends_with("\n+? = 1 call(s) had no catalog price; $ undercounts\n"),
            "{report}"
        );
    }

    #[test]
    fn cost_report_has_no_unpriced_footer_when_every_call_was_priced() {
        let own = entry(1, 100, 0, 0.5);
        let report = render_cost_report(&own, &IndexMap::new(), &UsageLedger::default(), true);
        assert!(!report.contains("+?"), "{report}");
    }
}
