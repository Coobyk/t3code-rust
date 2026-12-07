//! Converts Codex rate-limit snapshots into the provider usage-limit contract.

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use t3rs_contracts::{
    HttpQuotaAccountWindowsItemKind as WindowKind, ProviderUsageLimitsUpdate,
    ServerProviderResetCredits, ServerProviderUsageLimits, ServerProviderUsageWindow,
};

use crate::app_server::AppServerError;
use crate::schema::{GetAccountRateLimitsResponse, RateLimitSnapshot, ResetCreditsSummary};

const SESSION_MINS: f64 = 5.0 * 60.0;
const WEEK_MINS: f64 = 7.0 * 24.0 * 60.0;
const MONTH_MINS: f64 = 30.0 * 24.0 * 60.0;

pub fn clamp_percent(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

fn format_iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_from_epoch_seconds(value: Option<f64>) -> Option<String> {
    let value = value.filter(|value| value.is_finite() && *value > 0.0)?;
    DateTime::<Utc>::from_timestamp_millis((value * 1000.0) as i64).map(format_iso)
}

fn kind_for_duration(mins: f64) -> WindowKind {
    if mins >= MONTH_MINS {
        WindowKind::Monthly
    } else if mins >= WEEK_MINS {
        WindowKind::Weekly
    } else {
        WindowKind::Session
    }
}

fn label_for_kind(kind: &WindowKind) -> &'static str {
    match kind {
        WindowKind::Session => "Session",
        WindowKind::Weekly => "Weekly",
        _ => "Monthly",
    }
}

fn kind_order(kind: &WindowKind) -> u8 {
    match kind {
        WindowKind::Session => 0,
        WindowKind::Weekly => 1,
        WindowKind::Monthly => 2,
        _ => 3,
    }
}

fn window(
    id: &str,
    kind: WindowKind,
    label: &str,
    used_percent: f64,
    resets_at: Option<String>,
    window_duration_mins: Option<u64>,
) -> ServerProviderUsageWindow {
    ServerProviderUsageWindow {
        id: id.to_owned(),
        kind,
        label: label.to_owned(),
        model_ids: None,
        provider_ids: None,
        used_percent,
        resets_at,
        window_duration_mins,
    }
}

/// `primary`/`secondary` are positions. Without `windowDurationMins`, paid
/// plans use 5-hour/weekly windows and Free/Go use monthly.
fn rate_limits_to_windows(snapshot: &RateLimitSnapshot) -> Vec<ServerProviderUsageWindow> {
    // Keep model-specific limits out of main allowance rows; older CLIs omit limit IDs.
    if let Some(Some(limit_id)) = &snapshot.limit_id {
        if !limit_id.is_empty() && limit_id != "codex" {
            return Vec::new();
        }
    }
    let plan = snapshot.plan_type.as_ref().and_then(Option::as_deref);
    let is_monthly_plan = matches!(plan, Some("free" | "go"));
    let positions = [
        (
            "primary",
            &snapshot.primary,
            if is_monthly_plan {
                MONTH_MINS
            } else {
                SESSION_MINS
            },
        ),
        ("secondary", &snapshot.secondary, WEEK_MINS),
    ];
    let mut windows = Vec::new();
    for (id, limit, fallback_mins) in positions {
        let Some(Some(limit)) = limit else { continue };
        if !limit.used_percent.is_finite() {
            continue;
        }
        let duration = limit.window_duration_mins.unwrap_or(fallback_mins);
        let kind = kind_for_duration(duration);
        let label = label_for_kind(&kind);
        windows.push(window(
            id,
            kind,
            label,
            clamp_percent(limit.used_percent),
            iso_from_epoch_seconds(limit.resets_at),
            Some(duration.max(0.0) as u64),
        ));
    }
    if let Some(Some(individual)) = &snapshot.individual_limit {
        if individual.remaining_percent.is_finite() {
            windows.push(window(
                "individual",
                WindowKind::Monthly,
                "Monthly credit limit",
                clamp_percent(100.0 - individual.remaining_percent),
                iso_from_epoch_seconds(Some(individual.resets_at)),
                None,
            ));
        }
    }
    windows
}

fn reset_credits_to_contract(
    summary: Option<&ResetCreditsSummary>,
) -> Option<ServerProviderResetCredits> {
    let summary = summary?;
    let next_expiry = summary
        .credits
        .iter()
        .flatten()
        .filter(|credit| credit.status == "available")
        .filter_map(|credit| credit.expires_at)
        .reduce(f64::min);
    Some(ServerProviderResetCredits {
        available_count: summary.available_count.max(0.0) as u64,
        next_expires_at: iso_from_epoch_seconds(next_expiry),
        ..empty_reset_credits()
    })
}

fn empty_reset_credits() -> ServerProviderResetCredits {
    serde_json::from_value(serde_json::json!({ "availableCount": 0 }))
        .expect("reset credits need only availableCount")
}

/// Full usage limits from an `account/rateLimits/read` response.
pub fn codex_rate_limits_to_limits(
    response: &GetAccountRateLimitsResponse,
    checked_at: &str,
) -> ServerProviderUsageLimits {
    let snapshot = response
        .rate_limits_by_limit_id
        .as_ref()
        .and_then(|by_id| by_id.get("codex"))
        .unwrap_or(&response.rate_limits);
    let mut windows = rate_limits_to_windows(snapshot);
    windows.sort_by(|left, right| {
        kind_order(&left.kind)
            .cmp(&kind_order(&right.kind))
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut limits: ServerProviderUsageLimits = serde_json::from_value(serde_json::json!({
        "checkedAt": checked_at,
        "windows": [],
    }))
    .expect("usage limits need only checkedAt and windows");
    limits.windows = windows;
    limits.reset_credits = reset_credits_to_contract(response.rate_limit_reset_credits.as_ref());
    limits
}

/// The windows that changed since `previous`, or `None` when nothing did.
pub fn codex_rate_limits_to_update(
    snapshot: &RateLimitSnapshot,
    previous: Option<&RateLimitSnapshot>,
) -> Option<ProviderUsageLimitsUpdate> {
    let previous_windows = previous.map(rate_limits_to_windows).unwrap_or_default();
    // Token ticks repeat session-cached limits that may predate an account probe or reset.
    let windows: Vec<_> = rate_limits_to_windows(snapshot)
        .into_iter()
        .filter(|window| {
            previous_windows
                .iter()
                .find(|candidate| candidate.id == window.id)
                .is_none_or(|existing| {
                    existing.kind != window.kind
                        || existing.used_percent != window.used_percent
                        || existing.resets_at != window.resets_at
                        || existing.window_duration_mins != window.window_duration_mins
                })
        })
        .collect();
    (!windows.is_empty()).then_some(ProviderUsageLimitsUpdate { windows })
}

pub fn codex_rate_limits_failure_message(error: &AppServerError) -> String {
    match error {
        AppServerError::Request(error) => {
            format!("Codex could not read usage (JSON-RPC {}).", error.code)
        }
        AppServerError::Spawn { .. } => "Codex could not be started to read usage.".to_owned(),
        AppServerError::ProcessExited { .. } => {
            "Codex exited before it could report usage.".to_owned()
        }
        _ => "Codex did not answer the usage request.".to_owned(),
    }
}

/// Rate-limit notifications are partial: omitted fields preserve earlier session values.
pub fn merge_codex_rate_limits(
    previous: Option<RateLimitSnapshot>,
    update: RateLimitSnapshot,
) -> Option<RateLimitSnapshot> {
    // Model-specific snapshots must not overwrite the main allowance.
    if let Some(Some(limit_id)) = &update.limit_id {
        if !limit_id.is_empty() && limit_id != "codex" {
            return previous;
        }
    }
    let Some(previous) = previous else {
        return Some(update);
    };
    Some(RateLimitSnapshot {
        limit_id: update.limit_id.or(previous.limit_id),
        plan_type: update.plan_type.or(previous.plan_type),
        rate_limit_reached_type: update
            .rate_limit_reached_type
            .or(previous.rate_limit_reached_type),
        primary: update.primary.or(previous.primary),
        secondary: update.secondary.or(previous.secondary),
        individual_limit: update.individual_limit.or(previous.individual_limit),
    })
}

/// All exhausted windows must reset before a continuation can run.
pub fn codex_usage_limit_reset_at(snapshot: Option<&RateLimitSnapshot>) -> Option<String> {
    let windows: Vec<_> = rate_limits_to_windows(snapshot?)
        .into_iter()
        .filter(|window| window.used_percent >= 100.0)
        .collect();
    if windows.is_empty() {
        return None;
    }
    let mut latest: Option<(DateTime<Utc>, String)> = None;
    for window in windows {
        let resets_at = window.resets_at?;
        let parsed = DateTime::parse_from_rfc3339(&resets_at).ok()?.to_utc();
        if latest.as_ref().is_none_or(|(current, _)| parsed > *current) {
            latest = Some((parsed, resets_at));
        }
    }
    latest.map(|(_, iso)| iso)
}

static RESET_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[Tt]ry again at (?:([A-Z][a-z]{2}) (\d{1,2})(?:st|nd|rd|th), (\d{4}) )?(\d{1,2}):(\d{2}) ([AP]M)\.",
    )
    .expect("valid regex")
});

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The zone Codex prints reset times in: its own `TZ`, else the server's.
pub fn codex_time_zone(tz: Option<&str>) -> Option<Tz> {
    tz.map(|tz| tz.strip_prefix(':').unwrap_or(tz))
        .and_then(|tz| tz.parse().ok())
}

fn resolve_local<Z: TimeZone>(
    zone: &Z,
    date: NaiveDate,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Utc>> {
    let naive = date.and_hms_opt(hour, minute, 0)?;
    match zone.from_local_datetime(&naive) {
        LocalResult::Single(value) => Some(value.to_utc()),
        // The repeated hour at a DST fall-back takes its later instant so a resume never fires early.
        LocalResult::Ambiguous(_, later) => Some(later.to_utc()),
        // A time skipped by spring-forward maps to the same offset shift later.
        LocalResult::None => zone
            .from_local_datetime(&(naive + Duration::hours(1)))
            .latest()
            .map(|value| value.to_utc()),
    }
}

/// Codex writes a usage limit's reset into its error text in its own local
/// time: "Try again at 3:37 PM." for today, else "try again at Nov 11th, 2026
/// 3:37 PM.". It is the only reset left when a proxy strips the rate-limit
/// snapshot. `failed_at` fixes the date of today's form; `zone` of `None`
/// means the server's local zone.
pub fn codex_message_reset_at(
    message: &str,
    failed_at: DateTime<Utc>,
    zone: Option<Tz>,
) -> Option<String> {
    let captures = RESET_TEXT.captures(message)?;
    let number = |index: usize| captures.get(index)?.as_str().parse::<u32>().ok();
    let today = match zone {
        Some(zone) => failed_at.with_timezone(&zone).date_naive(),
        None => failed_at.with_timezone(&chrono::Local).date_naive(),
    };
    let date = match captures.get(1) {
        Some(month) => {
            let month_index = MONTHS.iter().position(|name| *name == month.as_str())?;
            NaiveDate::from_ymd_opt(number(3)? as i32, month_index as u32 + 1, number(2)?)?
        }
        None => NaiveDate::from_ymd_opt(today.year(), today.month(), today.day())?,
    };
    let hour = number(4)? % 12 + if &captures[6] == "PM" { 12 } else { 0 };
    let minute = number(5)?;
    let reset = match zone {
        Some(zone) => resolve_local(&zone, date, hour, minute)?,
        None => resolve_local(&chrono::Local, date, hour, minute)?,
    };
    // Codex drops the seconds, so the next minute is the first one past the reset.
    let reset_at = reset + Duration::minutes(1);
    (reset_at > failed_at).then(|| format_iso(reset_at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(value: serde_json::Value) -> RateLimitSnapshot {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn converts_windows_with_plan_fallbacks() {
        let paid = rate_limits_to_windows(&snapshot(json!({
            "planType": "pro",
            "primary": {"usedPercent": 140.0, "resetsAt": 1_800_000_000},
            "secondary": {"usedPercent": 12.5, "windowDurationMins": 10080},
            "individualLimit": {"remainingPercent": 25.0, "resetsAt": 0}
        })));
        assert_eq!(paid.len(), 3);
        assert_eq!(paid[0].kind, WindowKind::Session);
        assert_eq!(paid[0].used_percent, 100.0);
        assert_eq!(paid[0].window_duration_mins, Some(300));
        assert_eq!(
            paid[0].resets_at.as_deref(),
            Some("2027-01-15T08:00:00.000Z")
        );
        assert_eq!(paid[1].label, "Weekly");
        assert_eq!(paid[2].id, "individual");
        assert_eq!(paid[2].used_percent, 75.0);
        assert_eq!(paid[2].resets_at, None);

        let free = rate_limits_to_windows(&snapshot(
            json!({"planType": "free", "primary": {"usedPercent": 1.0}}),
        ));
        assert_eq!(free[0].kind, WindowKind::Monthly);

        let model_specific = rate_limits_to_windows(&snapshot(
            json!({"limitId": "codex_other", "primary": {"usedPercent": 1.0}}),
        ));
        assert!(model_specific.is_empty());
    }

    #[test]
    fn full_limits_prefer_the_codex_bucket_and_sort() {
        let response: GetAccountRateLimitsResponse = serde_json::from_value(json!({
            "rateLimits": {"primary": {"usedPercent": 99.0}},
            "rateLimitsByLimitId": {"codex": {
                "secondary": {"usedPercent": 5.0},
                "primary": {"usedPercent": 10.0, "windowDurationMins": 43200}
            }},
            "rateLimitResetCredits": {"availableCount": 2, "credits": [
                {"status": "used", "expiresAt": 1},
                {"status": "available", "expiresAt": 1_800_000_600},
                {"status": "available", "expiresAt": 1_800_000_000}
            ]}
        }))
        .unwrap();
        let limits = codex_rate_limits_to_limits(&response, "2026-01-01T00:00:00.000Z");
        assert_eq!(
            limits
                .windows
                .iter()
                .map(|w| w.id.as_str())
                .collect::<Vec<_>>(),
            ["secondary", "primary"]
        );
        let credits = limits.reset_credits.unwrap();
        assert_eq!(credits.available_count, 2);
        assert_eq!(
            credits.next_expires_at.as_deref(),
            Some("2027-01-15T08:00:00.000Z")
        );
    }

    #[test]
    fn merges_sparse_updates_and_reports_changes_only() {
        let first = snapshot(json!({
            "planType": "pro",
            "primary": {"usedPercent": 10.0},
            "secondary": {"usedPercent": 20.0}
        }));
        let merged = merge_codex_rate_limits(
            Some(first.clone()),
            snapshot(json!({"primary": {"usedPercent": 11.0}})),
        )
        .unwrap();
        assert_eq!(merged.plan_type, Some(Some("pro".into())));
        assert_eq!(merged.secondary, first.secondary);
        let update = codex_rate_limits_to_update(&merged, Some(&first)).unwrap();
        assert_eq!(update.windows.len(), 1);
        assert_eq!(update.windows[0].id, "primary");
        assert!(codex_rate_limits_to_update(&merged, Some(&merged)).is_none());

        // Explicit null clears; another model's bucket is ignored.
        let cleared =
            merge_codex_rate_limits(Some(first.clone()), snapshot(json!({"secondary": null})))
                .unwrap();
        assert_eq!(cleared.secondary, Some(None));
        let ignored = merge_codex_rate_limits(
            Some(first.clone()),
            snapshot(json!({"limitId": "other", "primary": {"usedPercent": 100.0}})),
        );
        assert_eq!(ignored, Some(first));
    }

    #[test]
    fn reset_needs_every_exhausted_window() {
        let both = snapshot(json!({
            "primary": {"usedPercent": 100.0, "resetsAt": 1_800_000_000},
            "secondary": {"usedPercent": 100.0, "resetsAt": 1_800_000_600}
        }));
        assert_eq!(
            codex_usage_limit_reset_at(Some(&both)).as_deref(),
            Some("2027-01-15T08:10:00.000Z")
        );
        let unknown = snapshot(json!({
            "primary": {"usedPercent": 100.0, "resetsAt": 1_800_000_000},
            "secondary": {"usedPercent": 100.0}
        }));
        assert_eq!(codex_usage_limit_reset_at(Some(&unknown)), None);
        let none = snapshot(json!({"primary": {"usedPercent": 50.0, "resetsAt": 1_800_000_000}}));
        assert_eq!(codex_usage_limit_reset_at(Some(&none)), None);
    }

    #[test]
    fn parses_reset_prose_in_codex_zone() {
        let zone = codex_time_zone(Some(":America/New_York"));
        assert!(zone.is_some());
        let failed_at = DateTime::parse_from_rfc3339("2026-07-01T16:00:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(
            codex_message_reset_at("Limit hit. Try again at 3:37 PM.", failed_at, zone).as_deref(),
            Some("2026-07-01T19:38:00.000Z")
        );
        // Already past today: no reset.
        assert_eq!(
            codex_message_reset_at("Try again at 11:00 AM.", failed_at, zone),
            None
        );
        assert_eq!(
            codex_message_reset_at("or try again at Nov 11th, 2026 12:05 AM.", failed_at, zone)
                .as_deref(),
            Some("2026-11-11T05:06:00.000Z")
        );
        // Fall-back repeated hour takes the later instant (EST).
        assert_eq!(
            codex_message_reset_at("try again at Nov 1st, 2026 1:30 AM.", failed_at, zone)
                .as_deref(),
            Some("2026-11-01T06:31:00.000Z")
        );
        assert_eq!(codex_message_reset_at("try later", failed_at, zone), None);
        assert_eq!(codex_time_zone(Some("Not/AZone")), None);
    }
}
