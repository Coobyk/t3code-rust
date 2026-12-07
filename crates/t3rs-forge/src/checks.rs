//! Check rollups shared by every pull-request provider.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{Duration, NaiveDate};
use regex::Regex;
use t3rs_contracts::{PullRequestCheck, PullRequestCheckStatus, PullRequestChecksState};

use crate::git_remote::regex;

static ZONED_DATE_TIME: LazyLock<Regex> = regex!(
    r"(?i)^(\d{4}|[+-]\d{6})-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])T(?:([01]\d|2[0-3]):([0-5]\d)(?::([0-5]\d)(?:\.(\d+))?)?|(24):00(?::00(?:\.(0+))?)?)(Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)$"
);

/// Whole seconds since the epoch plus the written fraction digits, so sub-millisecond fractions
/// keep their precision. `None` when the value is not a zoned timestamp on a real calendar day.
fn timestamp_parts(value: &str) -> Option<(i64, String)> {
    let captures = ZONED_DATE_TIME.captures(value)?;
    let number = |index: usize| {
        captures
            .get(index)
            .and_then(|part| part.as_str().parse::<i64>().ok())
    };
    // Impossible days such as February 30 are rejected, not normalized.
    let date = NaiveDate::from_ymd_opt(number(1)? as i32, number(2)? as u32, number(3)? as u32)?;
    let midnight = date.and_hms_opt(0, 0, 0)?;
    let (local, fraction) = if captures.get(8).is_some() {
        (
            midnight + Duration::days(1),
            captures.get(9).map_or("", |part| part.as_str()),
        )
    } else {
        let seconds = number(4)? * 3600 + number(5)? * 60 + number(6).unwrap_or(0);
        (
            midnight + Duration::seconds(seconds),
            captures.get(7).map_or("", |part| part.as_str()),
        )
    };
    let zone = captures.get(10)?.as_str();
    let offset = if zone.eq_ignore_ascii_case("z") {
        0
    } else {
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        sign * (zone[1..3].parse::<i64>().ok()? * 3600 + zone[4..6].parse::<i64>().ok()? * 60)
    };
    Some((local.and_utc().timestamp() - offset, fraction.to_owned()))
}

fn is_at_least_as_new(candidate: Option<&str>, kept: Option<&str>) -> bool {
    let (candidate, kept) = match (candidate, kept) {
        (None, kept) => return kept.is_none(),
        (Some(_), None) => return true,
        (Some(candidate), Some(kept)) => (candidate, kept),
    };
    let (Some((candidate_time, candidate_fraction)), Some((kept_time, kept_fraction))) =
        (timestamp_parts(candidate), timestamp_parts(kept))
    else {
        return candidate >= kept;
    };
    if candidate_time != kept_time {
        return candidate_time > kept_time;
    }
    let precision = candidate_fraction.len().max(kept_fraction.len());
    format!("{candidate_fraction:0<precision$}") >= format!("{kept_fraction:0<precision$}")
}

pub fn rollup_check_statuses(
    statuses: &[PullRequestCheckStatus],
) -> Option<PullRequestChecksState> {
    use PullRequestCheckStatus::*;
    let has = |status: &PullRequestCheckStatus| statuses.contains(status);
    if statuses.is_empty() {
        None
    } else if has(&Failure) || has(&Cancelled) {
        Some(PullRequestChecksState::Failing)
    } else if has(&Pending) || has(&ActionRequired) {
        Some(PullRequestChecksState::Pending)
    } else {
        has(&Success).then_some(PullRequestChecksState::Passing)
    }
}

fn failed(check: &PullRequestCheck) -> bool {
    matches!(
        check.status,
        PullRequestCheckStatus::Failure | PullRequestCheckStatus::Cancelled
    )
}

/// Failures and cancellations first; otherwise the given order.
pub fn sort_checks(mut checks: Vec<PullRequestCheck>) -> Vec<PullRequestCheck> {
    checks.sort_by_key(|check| !failed(check));
    checks
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckEntry {
    pub check: PullRequestCheck,
    pub workflow_name: Option<String>,
    pub at: Option<String>,
    /// Hosts with one-second timestamps can date a final and an earlier status alike.
    pub sequence: Option<u64>,
}

/// Rollups repeat checks during reruns or overlapping runs, and checks carry no ids. Checks are
/// identified by workflow plus name because different workflows may share job names.
pub fn dedupe_checks(entries: Vec<CheckEntry>) -> Vec<PullRequestCheck> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut newest: HashMap<(String, String), CheckEntry> = HashMap::new();
    for entry in entries {
        let key = (
            entry.workflow_name.clone().unwrap_or_default(),
            entry.check.name.clone(),
        );
        if let Some(kept) = newest.get(&key) {
            if !is_at_least_as_new(entry.at.as_deref(), kept.at.as_deref()) {
                continue;
            }
            if let (Some(sequence), Some(kept_sequence)) = (entry.sequence, kept.sequence) {
                if sequence < kept_sequence
                    && is_at_least_as_new(kept.at.as_deref(), entry.at.as_deref())
                {
                    continue;
                }
            }
        } else {
            order.push(key.clone());
        }
        newest.insert(key, entry);
    }
    let survivors: Vec<CheckEntry> = order.iter().filter_map(|key| newest.remove(key)).collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for entry in &survivors {
        *counts.entry(entry.check.name.as_str()).or_default() += 1;
    }
    let renamed = survivors
        .iter()
        .map(|entry| {
            let workflow = entry.workflow_name.as_deref().unwrap_or("");
            let mut check = entry.check.clone();
            if !workflow.is_empty() && counts.get(check.name.as_str()).copied().unwrap_or(0) > 1 {
                check.name = format!("{workflow} / {}", check.name);
            }
            check
        })
        .collect();
    sort_checks(renamed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, status: PullRequestCheckStatus) -> PullRequestCheck {
        PullRequestCheck {
            name: name.into(),
            status,
            description: None,
            url: None,
            required: None,
            placeholder: None,
        }
    }

    fn entry(
        name: &str,
        status: PullRequestCheckStatus,
        workflow: Option<&str>,
        at: Option<&str>,
    ) -> CheckEntry {
        CheckEntry {
            check: check(name, status),
            workflow_name: workflow.map(Into::into),
            at: at.map(Into::into),
            sequence: None,
        }
    }

    #[test]
    fn rolls_up_statuses() {
        use PullRequestCheckStatus::*;
        assert_eq!(rollup_check_statuses(&[]), None);
        assert_eq!(
            rollup_check_statuses(&[Success, Cancelled, Pending]),
            Some(PullRequestChecksState::Failing)
        );
        assert_eq!(
            rollup_check_statuses(&[Success, ActionRequired]),
            Some(PullRequestChecksState::Pending)
        );
        assert_eq!(
            rollup_check_statuses(&[Skipped, Success]),
            Some(PullRequestChecksState::Passing)
        );
        assert_eq!(rollup_check_statuses(&[Skipped, Neutral]), None);
    }

    #[test]
    fn sorts_failures_first_stably() {
        use PullRequestCheckStatus::*;
        let sorted = sort_checks(vec![
            check("a", Success),
            check("b", Failure),
            check("c", Pending),
            check("d", Cancelled),
        ]);
        assert_eq!(
            sorted.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["b", "d", "a", "c"]
        );
    }

    #[test]
    fn keeps_the_newest_run_of_each_check() {
        use PullRequestCheckStatus::*;
        let checks = dedupe_checks(vec![
            entry("build", Failure, Some("CI"), Some("2024-01-01T00:00:00Z")),
            entry(
                "build",
                Success,
                Some("CI"),
                Some("2024-01-01T01:00:00+00:00"),
            ),
            entry("build", Pending, Some("CI"), Some("2023-12-31T23:00:00Z")),
        ]);
        assert_eq!(checks, vec![check("build", Success)]);
    }

    #[test]
    fn compares_offsets_and_sub_millisecond_fractions() {
        assert!(is_at_least_as_new(
            Some("2024-01-01T00:00:00.1234567Z"),
            Some("2024-01-01T00:00:00.1234566Z")
        ));
        assert!(!is_at_least_as_new(
            Some("2024-01-01T00:00:00.12Z"),
            Some("2024-01-01T00:00:00.1201Z")
        ));
        assert!(is_at_least_as_new(
            Some("2024-01-01T00:00:00-01:00"),
            Some("2024-01-01T00:30:00Z")
        ));
        assert!(is_at_least_as_new(
            Some("2024-01-01T24:00Z"),
            Some("2024-01-02T00:00:00Z")
        ));
        // Not a calendar day: falls back to comparing the strings.
        assert!(timestamp_parts("2024-02-30T00:00:00Z").is_none());
        assert!(is_at_least_as_new(None, None));
        assert!(!is_at_least_as_new(None, Some("x")));
        assert!(is_at_least_as_new(Some("x"), None));
    }

    #[test]
    fn sequence_breaks_timestamp_ties() {
        use PullRequestCheckStatus::*;
        let at = Some("2024-01-01T00:00:00Z");
        let mut done = entry("build", Success, None, at);
        done.sequence = Some(2);
        let mut earlier = entry("build", Pending, None, at);
        earlier.sequence = Some(1);
        assert_eq!(
            dedupe_checks(vec![done, earlier]),
            vec![check("build", Success)]
        );
    }

    #[test]
    fn names_workflows_only_when_job_names_collide() {
        use PullRequestCheckStatus::*;
        let checks = dedupe_checks(vec![
            entry("test", Success, Some("CI"), None),
            entry("test", Failure, Some("Nightly"), None),
            entry("lint", Success, Some("CI"), None),
        ]);
        assert_eq!(
            checks.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["Nightly / test", "CI / test", "lint"]
        );
    }
}
