//! Usage-limit window merging. Port of upstream `usageLimits.ts`.

use std::collections::BTreeMap;

use t3rs_contracts::{
    HttpQuotaAccountWindowsItemKind as WindowKind, ProviderUsageLimitsUpdate,
    ServerProviderUsageLimits, ServerProviderUsageLimitsUnavailable,
    ServerProviderUsageLimitsUnavailableReason as UnavailableReason, ServerProviderUsageWindow,
};

use crate::time::{parse_iso_ms, Clock};

fn kind_order(kind: &WindowKind) -> u8 {
    match kind {
        WindowKind::Session => 0,
        WindowKind::Weekly => 1,
        WindowKind::Monthly => 2,
        _ => 3,
    }
}

/// Clamps to `[0, 100]`; NaN and infinities become 0.
pub fn clamp_percent(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

fn sort_windows(mut windows: Vec<ServerProviderUsageWindow>) -> Vec<ServerProviderUsageWindow> {
    windows.sort_by(|left, right| {
        kind_order(&left.kind)
            .cmp(&kind_order(&right.kind))
            .then_with(|| left.id.cmp(&right.id))
    });
    windows
}

fn empty_limits(checked_at: String) -> ServerProviderUsageLimits {
    ServerProviderUsageLimits {
        checked_at,
        windows: Vec::new(),
        zero_spend_cap: None,
        credential_fingerprint: None,
        reset_credits: None,
        external_usage: None,
        needs_usage_access: None,
        unavailable: None,
    }
}

/// Limits with windows sorted by kind (session, weekly, monthly, other) then id.
pub fn make_usage_limits(
    checked_at: impl Into<String>,
    windows: impl IntoIterator<Item = ServerProviderUsageWindow>,
) -> ServerProviderUsageLimits {
    ServerProviderUsageLimits {
        windows: sort_windows(windows.into_iter().collect()),
        ..empty_limits(checked_at.into())
    }
}

pub fn make_unavailable_usage_limits(
    checked_at: impl Into<String>,
    reason: UnavailableReason,
    message: Option<String>,
) -> ServerProviderUsageLimits {
    ServerProviderUsageLimits {
        unavailable: Some(ServerProviderUsageLimitsUnavailable {
            reason,
            message: message.filter(|message| !message.is_empty()),
        }),
        ..empty_limits(checked_at.into())
    }
}

/// Merges a sparse update by window id. `None` means the published limits stand as they are:
/// the update had no window, the provider is unsupported, or no window moved.
pub fn apply_usage_limits_update(
    previous: Option<&ServerProviderUsageLimits>,
    update: &ProviderUsageLimitsUpdate,
    checked_at: &str,
) -> Option<ServerProviderUsageLimits> {
    let unsupported = previous
        .and_then(|limits| limits.unavailable.as_ref())
        .is_some_and(|unavailable| unavailable.reason == UnavailableReason::Unsupported);
    if update.windows.is_empty() || unsupported {
        return None;
    }
    // Insertion order is irrelevant: the result is sorted by kind then id.
    let mut merged: BTreeMap<String, ServerProviderUsageWindow> = previous
        .map(|limits| {
            limits
                .windows
                .iter()
                .map(|window| (window.id.clone(), window.clone()))
                .collect()
        })
        .unwrap_or_default();
    // Codex repeats unchanged limits on token ticks; avoid new snapshots for no-ops.
    let mut changed = false;
    for window in &update.windows {
        let existing = merged.get(&window.id);
        let mut next = window.clone();
        next.used_percent = clamp_percent(window.used_percent);
        if next.resets_at.is_none() {
            next.resets_at = existing.and_then(|window| window.resets_at.clone());
        }
        if next.window_duration_mins.is_none() {
            next.window_duration_mins = existing.and_then(|window| window.window_duration_mins);
        }
        if existing != Some(&next) {
            merged.insert(next.id.clone(), next);
            changed = true;
        }
    }
    if !changed && previous.is_some() {
        return None;
    }
    let unavailable = match previous {
        None => Some(ServerProviderUsageLimitsUnavailable {
            reason: UnavailableReason::ProbeFailed,
            message: None,
        }),
        Some(previous) => previous.unavailable.clone(),
    };
    Some(ServerProviderUsageLimits {
        reset_credits: previous.and_then(|limits| limits.reset_credits.clone()),
        zero_spend_cap: previous
            .and_then(|limits| limits.zero_spend_cap)
            .filter(|cap| *cap),
        unavailable,
        ..make_usage_limits(checked_at, merged.into_values())
    })
}

/// Chooses what to publish after a probe: a failed probe keeps the last good snapshot, and
/// windows read live after the probe started outrank the probe's.
pub fn resolve_usage_limits_after_probe(
    published: Option<ServerProviderUsageLimits>,
    probed: Option<ServerProviderUsageLimits>,
) -> Option<ServerProviderUsageLimits> {
    let probe_failed = probed
        .as_ref()
        .and_then(|limits| limits.unavailable.as_ref())
        .is_some_and(|unavailable| unavailable.reason == UnavailableReason::ProbeFailed);
    if let Some(published) = &published {
        if probe_failed && published.unavailable.is_none() {
            return Some(published.clone());
        }
    }
    if let (Some(published), Some(probed)) = (&published, &probed) {
        let newer = match (
            parse_iso_ms(&published.checked_at),
            parse_iso_ms(&probed.checked_at),
        ) {
            (Some(published_at), Some(probed_at)) => published_at > probed_at,
            _ => false,
        };
        if published.unavailable.is_none()
            && probed.unavailable.is_none()
            && probed.needs_usage_access != Some(true)
            && newer
        {
            return Some(ServerProviderUsageLimits {
                checked_at: published.checked_at.clone(),
                windows: published.windows.clone(),
                ..probed.clone()
            });
        }
    }
    probed
}

/// What a provider reports when its limits need the user's usage access first.
pub fn needs_usage_access_limits(clock: &dyn Clock) -> ServerProviderUsageLimits {
    ServerProviderUsageLimits {
        needs_usage_access: Some(true),
        ..empty_limits(clock.now_iso())
    }
}

/// Runs a limits read that opens the provider's own sign-in files only once the user
/// allows usage access. `read` is not polled otherwise.
pub async fn with_usage_access<E, F>(
    usage_access: bool,
    clock: &dyn Clock,
    read: F,
) -> Result<ServerProviderUsageLimits, E>
where
    F: std::future::Future<Output = Result<ServerProviderUsageLimits, E>>,
{
    if usage_access {
        read.await
    } else {
        Ok(needs_usage_access_limits(clock))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::ManualClock;

    const CHECKED_AT: &str = "2026-09-03T12:00:00.000Z";

    fn window(id: &str, kind: WindowKind, label: &str, used: f64) -> ServerProviderUsageWindow {
        ServerProviderUsageWindow {
            id: id.into(),
            kind,
            label: label.into(),
            model_ids: None,
            provider_ids: None,
            used_percent: used,
            resets_at: None,
            window_duration_mins: None,
        }
    }

    fn session() -> ServerProviderUsageWindow {
        ServerProviderUsageWindow {
            window_duration_mins: Some(300),
            resets_at: Some("2026-09-03T14:00:00.000Z".into()),
            ..window("five_hour", WindowKind::Session, "Session", 40.0)
        }
    }

    fn weekly() -> ServerProviderUsageWindow {
        ServerProviderUsageWindow {
            window_duration_mins: Some(10_080),
            ..window("seven_day", WindowKind::Weekly, "Weekly", 20.0)
        }
    }

    fn published() -> ServerProviderUsageLimits {
        make_usage_limits(CHECKED_AT, [session(), weekly()])
    }

    fn update(windows: Vec<ServerProviderUsageWindow>) -> ProviderUsageLimitsUpdate {
        ProviderUsageLimitsUpdate { windows }
    }

    #[test]
    fn keeps_published_limits_when_no_window_moved() {
        let published = published();
        let sparse = update(vec![
            weekly(),
            window("five_hour", WindowKind::Session, "Session", 40.0),
        ]);
        assert_eq!(
            apply_usage_limits_update(Some(&published), &sparse, "2026-09-03T12:00:05.000Z"),
            None
        );
        let scoped = make_usage_limits(
            CHECKED_AT,
            [ServerProviderUsageWindow {
                model_ids: Some(vec!["opencode/a".into()]),
                ..weekly()
            }],
        );
        let same = update(scoped.windows.clone());
        assert_eq!(
            apply_usage_limits_update(Some(&scoped), &same, CHECKED_AT),
            None
        );
        let moved = update(vec![ServerProviderUsageWindow {
            model_ids: Some(vec!["opencode/b".into()]),
            ..weekly()
        }]);
        let next = apply_usage_limits_update(Some(&scoped), &moved, CHECKED_AT).unwrap();
        assert_eq!(
            next.windows[0].model_ids,
            Some(vec!["opencode/b".to_owned()])
        );
    }

    #[test]
    fn upserts_by_id_and_keeps_omitted_reset() {
        let published = published();
        let next = apply_usage_limits_update(
            Some(&published),
            &update(vec![window(
                "five_hour",
                WindowKind::Session,
                "Session",
                55.0,
            )]),
            "2026-09-03T12:00:05.000Z",
        )
        .unwrap();
        assert_eq!(next.checked_at, "2026-09-03T12:00:05.000Z");
        assert_eq!(
            next.windows,
            vec![
                ServerProviderUsageWindow {
                    used_percent: 55.0,
                    ..session()
                },
                weekly()
            ]
        );
    }

    #[test]
    fn clamps_and_marks_first_update_as_unprobed() {
        let next = apply_usage_limits_update(
            None,
            &update(vec![
                window("z", WindowKind::Other, "Other", f64::NAN),
                window("a", WindowKind::Monthly, "Monthly", 140.0),
            ]),
            CHECKED_AT,
        )
        .unwrap();
        assert_eq!(next.windows[0].id, "a");
        assert_eq!(next.windows[0].used_percent, 100.0);
        assert_eq!(next.windows[1].used_percent, 0.0);
        assert_eq!(
            next.unavailable.unwrap().reason,
            UnavailableReason::ProbeFailed
        );
        let unsupported =
            make_unavailable_usage_limits(CHECKED_AT, UnavailableReason::Unsupported, None);
        assert_eq!(
            apply_usage_limits_update(Some(&unsupported), &update(vec![weekly()]), CHECKED_AT),
            None
        );
    }

    #[test]
    fn newer_live_windows_outrank_an_older_probe() {
        let live = ServerProviderUsageLimits {
            checked_at: "2026-09-03T12:00:05.000Z".into(),
            ..make_usage_limits(
                CHECKED_AT,
                [
                    ServerProviderUsageWindow {
                        used_percent: 95.0,
                        ..session()
                    },
                    weekly(),
                ],
            )
        };
        let probed = make_usage_limits(
            CHECKED_AT,
            [ServerProviderUsageWindow {
                used_percent: 0.0,
                ..session()
            }],
        );
        let resolved =
            resolve_usage_limits_after_probe(Some(live.clone()), Some(probed.clone())).unwrap();
        assert_eq!(resolved.checked_at, live.checked_at);
        assert_eq!(resolved.windows, live.windows);
        let same_time = ServerProviderUsageLimits {
            checked_at: live.checked_at.clone(),
            ..probed.clone()
        };
        assert_eq!(
            resolve_usage_limits_after_probe(Some(live), Some(same_time.clone())),
            Some(same_time)
        );
    }

    #[test]
    fn failed_probe_keeps_last_good_but_unsupported_replaces_it() {
        let failed =
            make_unavailable_usage_limits(CHECKED_AT, UnavailableReason::ProbeFailed, None);
        let unsupported =
            make_unavailable_usage_limits(CHECKED_AT, UnavailableReason::Unsupported, None);
        assert_eq!(
            resolve_usage_limits_after_probe(Some(published()), Some(failed.clone())),
            Some(published())
        );
        assert_eq!(
            resolve_usage_limits_after_probe(Some(published()), Some(unsupported.clone())),
            Some(unsupported)
        );
        assert_eq!(
            resolve_usage_limits_after_probe(None, Some(failed.clone())),
            Some(failed)
        );
    }

    #[tokio::test]
    async fn usage_access_gates_the_read() {
        let clock = ManualClock::at_iso(CHECKED_AT);
        let denied = with_usage_access::<(), _>(false, clock.as_ref(), async {
            panic!("credentials must not be read without consent")
        })
        .await
        .unwrap();
        assert_eq!(denied.needs_usage_access, Some(true));
        assert!(denied.windows.is_empty());
        let allowed = with_usage_access::<(), _>(true, clock.as_ref(), async { Ok(published()) })
            .await
            .unwrap();
        assert_eq!(allowed, published());
    }
}
