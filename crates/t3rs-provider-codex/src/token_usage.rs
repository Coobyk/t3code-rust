//! Per-turn token usage derived from Codex's thread-wide cumulative totals.

use std::collections::HashMap;

use t3rs_contracts::{
    CompleteLiteral, MainAgentLiteral, TurnTokenUsage, TurnTokenUsageComplete,
    TurnTokenUsagePartial, TurnTokenUsagePartialUsageStatus,
};

use crate::schema::{ThreadTokenUsage, TokenUsageBreakdown};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CumulativeTokenUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_tokens: Option<u64>,
    output_tokens: u64,
    reasoning_tokens: u64,
}

impl From<&TokenUsageBreakdown> for CumulativeTokenUsage {
    fn from(usage: &TokenUsageBreakdown) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_creation_tokens: usage.cache_write_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_output_tokens,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAccumulator {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_tokens: Option<u64>,
    output_tokens: u64,
    reasoning_tokens: u64,
    observed: bool,
    pub has_subagents: bool,
}

impl Default for TurnAccumulator {
    fn default() -> Self {
        Self {
            input_tokens: 0,
            cached_input_tokens: 0,
            cache_creation_tokens: Some(0),
            output_tokens: 0,
            reasoning_tokens: 0,
            observed: false,
            has_subagents: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct TurnTokenUsageState {
    baseline: Option<CumulativeTokenUsage>,
    pub active_turn_id: Option<String>,
    by_turn_id: HashMap<String, TurnAccumulator>,
}

/// `total` is thread-wide; `last` covers the newest model response.
fn delta(
    previous: Option<CumulativeTokenUsage>,
    current: CumulativeTokenUsage,
    last: CumulativeTokenUsage,
) -> CumulativeTokenUsage {
    let Some(previous) = previous else {
        return last;
    };
    if current.input_tokens < previous.input_tokens
        || current.cached_input_tokens < previous.cached_input_tokens
        || current.output_tokens < previous.output_tokens
        || current.reasoning_tokens < previous.reasoning_tokens
    {
        return last;
    }
    CumulativeTokenUsage {
        input_tokens: current.input_tokens - previous.input_tokens,
        cached_input_tokens: current.cached_input_tokens - previous.cached_input_tokens,
        cache_creation_tokens: match (
            current.cache_creation_tokens,
            previous.cache_creation_tokens,
        ) {
            (Some(current), Some(previous)) if current >= previous => Some(current - previous),
            _ => None,
        },
        output_tokens: current.output_tokens - previous.output_tokens,
        reasoning_tokens: current.reasoning_tokens - previous.reasoning_tokens,
    }
}

impl TurnTokenUsageState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accumulator(&mut self, turn_id: &str) -> &mut TurnAccumulator {
        self.by_turn_id.entry(turn_id.to_owned()).or_default()
    }

    pub fn accumulate(&mut self, turn_id: &str, usage: &ThreadTokenUsage) {
        let current = CumulativeTokenUsage::from(&usage.total);
        if self.active_turn_id.as_deref() != Some(turn_id) {
            // Every thread-wide total updates the baseline; late finished-turn
            // updates do not count toward the live turn.
            self.baseline = Some(current);
            return;
        }
        let delta = delta(
            self.baseline,
            current,
            CumulativeTokenUsage::from(&usage.last),
        );
        self.baseline = Some(current);
        let accumulator = self.accumulator(turn_id);
        if delta.input_tokens > 0
            || delta.cached_input_tokens > 0
            || delta.output_tokens > 0
            || delta.reasoning_tokens > 0
        {
            accumulator.observed = true;
        }
        accumulator.input_tokens += delta.input_tokens;
        accumulator.cached_input_tokens += delta.cached_input_tokens;
        accumulator.output_tokens += delta.output_tokens;
        accumulator.reasoning_tokens += delta.reasoning_tokens;
        accumulator.cache_creation_tokens = match (
            accumulator.cache_creation_tokens,
            delta.cache_creation_tokens,
        ) {
            (Some(total), Some(delta)) => Some(total + delta),
            _ => None,
        };
    }

    /// `model` is the thread model Codex last reported, which a reroute replaces.
    pub fn complete(
        &mut self,
        turn_id: &str,
        completed: bool,
        model: Option<&str>,
    ) -> TurnTokenUsage {
        let usage = self.by_turn_id.remove(turn_id);
        if self.active_turn_id.as_deref() == Some(turn_id) {
            self.active_turn_id = None;
        }
        let models = model.map(|model| vec![model.to_owned()]);
        let partial = |status, usage: Option<&TurnAccumulator>, counted: bool| {
            let usage = usage.filter(|_| counted);
            TurnTokenUsage::Partial(TurnTokenUsagePartial {
                usage_scope: MainAgentLiteral,
                cached_input_tokens: usage.map(|u| u.input_tokens.min(u.cached_input_tokens)),
                cache_creation_tokens: usage
                    .and_then(|u| u.cache_creation_tokens.map(|c| u.input_tokens.min(c))),
                reasoning_tokens: usage.map(|u| u.output_tokens.min(u.reasoning_tokens)),
                has_subagents: false,
                models: None,
                local_command: None,
                other_usage: None,
                usage_status: status,
                input_tokens: usage.map(|u| u.input_tokens),
                output_tokens: usage.map(|u| u.output_tokens),
            })
        };
        let has_subagents = usage.as_ref().is_some_and(|usage| usage.has_subagents);
        let mut result = match &usage {
            Some(usage) if usage.observed => {
                // Codex counts cache reads and writes inside inputTokens.
                if completed {
                    TurnTokenUsage::Complete(TurnTokenUsageComplete {
                        usage_scope: MainAgentLiteral,
                        cached_input_tokens: Some(
                            usage.input_tokens.min(usage.cached_input_tokens),
                        ),
                        cache_creation_tokens: usage
                            .cache_creation_tokens
                            .map(|cache| usage.input_tokens.min(cache)),
                        reasoning_tokens: Some(usage.output_tokens.min(usage.reasoning_tokens)),
                        has_subagents,
                        models: None,
                        local_command: None,
                        other_usage: None,
                        usage_status: CompleteLiteral,
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                    })
                } else {
                    partial(TurnTokenUsagePartialUsageStatus::Partial, Some(usage), true)
                }
            }
            _ => partial(TurnTokenUsagePartialUsageStatus::Unavailable, None, false),
        };
        match &mut result {
            TurnTokenUsage::Complete(value) => value.models = models,
            TurnTokenUsage::Partial(value) => {
                value.models = models;
                value.has_subagents = has_subagents;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breakdown(input: u64, cached: u64, output: u64, reasoning: u64) -> TokenUsageBreakdown {
        TokenUsageBreakdown {
            cache_write_input_tokens: None,
            cached_input_tokens: cached,
            input_tokens: input,
            output_tokens: output,
            reasoning_output_tokens: reasoning,
            total_tokens: input + output,
        }
    }

    fn usage(total: TokenUsageBreakdown, last: TokenUsageBreakdown) -> ThreadTokenUsage {
        ThreadTokenUsage {
            last,
            model_context_window: None,
            total,
        }
    }

    #[test]
    fn accumulates_deltas_against_the_thread_baseline() {
        let mut state = TurnTokenUsageState::new();
        // A late update from an earlier turn only moves the baseline.
        state.accumulate(
            "old",
            &usage(breakdown(100, 10, 20, 5), breakdown(100, 10, 20, 5)),
        );
        state.active_turn_id = Some("t1".into());
        state.accumulate(
            "t1",
            &usage(breakdown(150, 30, 35, 9), breakdown(50, 20, 15, 4)),
        );
        state.accumulate(
            "t1",
            &usage(breakdown(180, 30, 40, 9), breakdown(30, 0, 5, 0)),
        );
        match state.complete("t1", true, None) {
            TurnTokenUsage::Complete(done) => {
                assert_eq!(done.input_tokens, 80);
                assert_eq!(done.cached_input_tokens, Some(20));
                assert_eq!(done.output_tokens, 20);
                assert_eq!(done.reasoning_tokens, Some(4));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn complete_reports_clamped_totals() {
        let mut state = TurnTokenUsageState::new();
        state.active_turn_id = Some("t1".into());
        state.accumulate(
            "t1",
            &usage(breakdown(50, 80, 15, 40), breakdown(50, 80, 15, 40)),
        );
        match state.complete("t1", true, Some("gpt-x")) {
            TurnTokenUsage::Complete(done) => {
                assert_eq!(done.input_tokens, 50);
                assert_eq!(done.cached_input_tokens, Some(50));
                assert_eq!(done.reasoning_tokens, Some(15));
                assert_eq!(done.cache_creation_tokens, None);
                assert_eq!(done.models, Some(vec!["gpt-x".to_owned()]));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(state.active_turn_id, None);
    }

    #[test]
    fn counter_reset_falls_back_to_last_and_interrupt_is_partial() {
        let mut state = TurnTokenUsageState::new();
        state.accumulate(
            "old",
            &usage(breakdown(1000, 0, 500, 0), breakdown(1, 0, 1, 0)),
        );
        state.active_turn_id = Some("t2".into());
        state.accumulator("t2").has_subagents = true;
        // Totals went backwards (e.g. compaction): use `last`.
        state.accumulate("t2", &usage(breakdown(40, 0, 10, 0), breakdown(7, 1, 3, 2)));
        match state.complete("t2", false, None) {
            TurnTokenUsage::Partial(done) => {
                assert_eq!(done.usage_status, TurnTokenUsagePartialUsageStatus::Partial);
                assert_eq!(done.input_tokens, Some(7));
                assert_eq!(done.output_tokens, Some(3));
                assert_eq!(done.reasoning_tokens, Some(2));
                assert!(done.has_subagents);
                assert_eq!(done.models, None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn unobserved_turn_is_unavailable() {
        let mut state = TurnTokenUsageState::new();
        match state.complete("none", true, None) {
            TurnTokenUsage::Partial(done) => {
                assert_eq!(
                    done.usage_status,
                    TurnTokenUsagePartialUsageStatus::Unavailable
                );
                assert_eq!(done.input_tokens, None);
                assert!(!done.has_subagents);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
