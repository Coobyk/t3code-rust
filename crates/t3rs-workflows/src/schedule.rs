//! When scheduled work is next due. Shared by workflow schedule triggers and scheduled tasks.

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

/// The shortest interval a schedule may repeat at.
pub const MIN_SCHEDULED_TASK_INTERVAL_MS: u64 = 60_000;
const MISSED_FIXED_TIME_GRACE_MS: i64 = 10 * 60_000;

/// A schedule, in its wire form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Schedule {
    #[serde(rename = "interval")]
    Interval {
        #[serde(rename = "everyMs")]
        every_ms: u64,
    },
    #[serde(rename = "fixed_time")]
    FixedTime {
        #[serde(rename = "timeOfDay")]
        time_of_day: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weekdays: Option<Vec<u8>>,
    },
    #[serde(rename = "once")]
    Once {
        #[serde(rename = "runAt")]
        run_at: String,
    },
    #[serde(rename = "webhook")]
    Webhook {},
}

/// Reads `H:MM` or `HH:MM` on a 24-hour clock.
pub fn parse_time_of_day(value: &str) -> Option<(u32, u32)> {
    let (hour, minute) = value.trim().split_once(':')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(hour) || hour.len() > 2 || !digits(minute) || minute.len() != 2 {
        return None;
    }
    let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

fn effective_interval_ms(every_ms: u64) -> u64 {
    every_ms.max(MIN_SCHEDULED_TASK_INTERVAL_MS)
}

/// The first time after `from` the schedule is due, in `from`'s time zone.
pub fn next_scheduled_run_at<Tz: TimeZone>(
    schedule: &Schedule,
    from: &DateTime<Tz>,
) -> Option<DateTime<Tz>> {
    match schedule {
        Schedule::Webhook {} => None,
        Schedule::Once { run_at } => {
            let run_at = DateTime::parse_from_rfc3339(run_at).ok()?;
            (run_at.timestamp_millis() > from.timestamp_millis())
                .then(|| run_at.with_timezone(&from.timezone()))
        }
        // Intervals advance elapsed time, including across daylight-saving changes.
        Schedule::Interval { every_ms } => from.clone().checked_add_signed(Duration::milliseconds(
            effective_interval_ms(*every_ms) as i64,
        )),
        Schedule::FixedTime {
            time_of_day,
            weekdays,
        } => {
            let (hour, minute) = parse_time_of_day(time_of_day)?;
            let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
            let weekdays = weekdays.as_ref().filter(|days| !days.is_empty());
            let today = from.naive_local().date();
            for offset in 0..=7 {
                let date = today.checked_add_signed(Duration::days(offset))?;
                // The wall time is resolved afresh on each day; of a repeated hour, the first.
                let candidate = match from.timezone().from_local_datetime(&date.and_time(time)) {
                    LocalResult::Single(at) => at,
                    LocalResult::Ambiguous(first, _) => first,
                    LocalResult::None => continue,
                };
                if candidate.timestamp_millis() <= from.timestamp_millis() {
                    continue;
                }
                let weekday = candidate.weekday().num_days_from_sunday() as u8;
                if weekdays.is_some_and(|days| !days.contains(&weekday)) {
                    continue;
                }
                return Some(candidate);
            }
            None
        }
    }
}

fn weekday_key(weekdays: Option<&Vec<u8>>) -> String {
    let mut unique: Vec<u8> = weekdays.cloned().unwrap_or_default();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() || unique.len() == 7 {
        return "daily".to_owned();
    }
    unique
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether two schedules fire at the same times, however they are spelt.
pub fn is_same_schedule(a: &Schedule, b: &Schedule) -> bool {
    match (a, b) {
        (Schedule::Interval { every_ms: left }, Schedule::Interval { every_ms: right }) => {
            effective_interval_ms(*left) == effective_interval_ms(*right)
        }
        (Schedule::Webhook {}, Schedule::Webhook {}) => true,
        (Schedule::Once { run_at: left }, Schedule::Once { run_at: right }) => {
            match (
                DateTime::parse_from_rfc3339(left),
                DateTime::parse_from_rfc3339(right),
            ) {
                (Ok(left), Ok(right)) => left.timestamp_millis() == right.timestamp_millis(),
                _ => false,
            }
        }
        (
            Schedule::FixedTime {
                time_of_day: left,
                weekdays: left_days,
            },
            Schedule::FixedTime {
                time_of_day: right,
                weekdays: right_days,
            },
        ) => {
            // Parsed times are compared, so a padded hour does not reschedule pending runs.
            match (parse_time_of_day(left), parse_time_of_day(right)) {
                (Some(left), Some(right)) => {
                    left == right
                        && weekday_key(left_days.as_ref()) == weekday_key(right_days.as_ref())
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Whether a fixed-time run due at `due_at` is too far past to still start.
pub fn is_missed_fixed_time_run<Tz: TimeZone>(
    schedule: &Schedule,
    due_at: &DateTime<Tz>,
    now: &DateTime<Tz>,
) -> bool {
    matches!(schedule, Schedule::FixedTime { .. })
        && now.timestamp_millis() - due_at.timestamp_millis() > MISSED_FIXED_TIME_GRACE_MS
}

/// The fixed-time slot `now` is no more than the grace period past, if any. A server back after
/// missing one slot can still be on time for a later one.
pub fn current_fixed_time_slot<Tz: TimeZone>(
    schedule: &Schedule,
    now: &DateTime<Tz>,
) -> Option<DateTime<Tz>> {
    if !matches!(schedule, Schedule::FixedTime { .. }) {
        return None;
    }
    // The search starts after its `from`, so start just before the earliest slot still on time.
    let from = now
        .clone()
        .checked_sub_signed(Duration::milliseconds(MISSED_FIXED_TIME_GRACE_MS + 1))?;
    next_scheduled_run_at(schedule, &from)
        .filter(|slot| slot.timestamp_millis() <= now.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }
    fn fixed(time: &str, weekdays: Option<Vec<u8>>) -> Schedule {
        Schedule::FixedTime {
            time_of_day: time.to_owned(),
            weekdays,
        }
    }

    #[test]
    fn parses_times_of_day() {
        assert_eq!(parse_time_of_day("9:05"), Some((9, 5)));
        assert_eq!(parse_time_of_day(" 23:59 "), Some((23, 59)));
        assert_eq!(parse_time_of_day("24:00"), None);
        assert_eq!(parse_time_of_day("9:5"), None);
        assert_eq!(parse_time_of_day("009:05"), None);
    }

    #[test]
    fn intervals_are_never_shorter_than_a_minute() {
        let from = at("2026-01-01T00:00:00Z");
        let next = next_scheduled_run_at(&Schedule::Interval { every_ms: 5 }, &from).unwrap();
        assert_eq!(next, at("2026-01-01T00:01:00Z"));
    }

    #[test]
    fn once_only_fires_in_the_future() {
        let schedule = Schedule::Once {
            run_at: "2026-01-02T00:00:00Z".to_owned(),
        };
        assert!(next_scheduled_run_at(&schedule, &at("2026-01-01T00:00:00Z")).is_some());
        assert!(next_scheduled_run_at(&schedule, &at("2026-01-02T00:00:00Z")).is_none());
        assert!(
            next_scheduled_run_at(&Schedule::Webhook {}, &at("2026-01-02T00:00:00Z")).is_none()
        );
    }

    #[test]
    fn fixed_time_picks_the_next_matching_weekday() {
        // 2026-01-01 is a Thursday (4).
        let from = at("2026-01-01T10:00:00Z");
        assert_eq!(
            next_scheduled_run_at(&fixed("09:00", None), &from),
            Some(at("2026-01-02T09:00:00Z"))
        );
        assert_eq!(
            next_scheduled_run_at(&fixed("11:00", None), &from),
            Some(at("2026-01-01T11:00:00Z"))
        );
        assert_eq!(
            next_scheduled_run_at(&fixed("09:00", Some(vec![1])), &from),
            Some(at("2026-01-05T09:00:00Z"))
        );
        // The same weekday a week on, when today's slot has passed.
        assert_eq!(
            next_scheduled_run_at(&fixed("09:00", Some(vec![4])), &from),
            Some(at("2026-01-08T09:00:00Z"))
        );
    }

    #[test]
    fn fixed_time_uses_the_wall_clock_of_the_zone() {
        let zone = FixedOffset::east_opt(2 * 3600).unwrap();
        let from = at("2026-01-01T06:30:00Z").with_timezone(&zone);
        let next = next_scheduled_run_at(&fixed("09:00", None), &from).unwrap();
        assert_eq!(next.with_timezone(&Utc), at("2026-01-01T07:00:00Z"));
    }

    #[test]
    fn missed_slots_and_the_current_one() {
        let schedule = fixed("09:00", None);
        let due = at("2026-01-01T09:00:00Z");
        assert!(!is_missed_fixed_time_run(
            &schedule,
            &due,
            &at("2026-01-01T09:10:00Z")
        ));
        assert!(is_missed_fixed_time_run(
            &schedule,
            &due,
            &at("2026-01-01T09:10:01Z")
        ));
        assert!(!is_missed_fixed_time_run(
            &Schedule::Interval { every_ms: 60_000 },
            &due,
            &at("2026-01-03T09:00:00Z")
        ));
        assert_eq!(
            current_fixed_time_slot(&schedule, &at("2026-01-03T09:05:00Z")),
            Some(at("2026-01-03T09:00:00Z"))
        );
        assert_eq!(
            current_fixed_time_slot(&schedule, &at("2026-01-03T09:30:00Z")),
            None
        );
    }

    #[test]
    fn same_schedule_ignores_spelling() {
        assert!(is_same_schedule(
            &fixed("9:00", None),
            &fixed("09:00", Some(vec![0, 1, 2, 3, 4, 5, 6]))
        ));
        assert!(!is_same_schedule(
            &fixed("9:00", Some(vec![1])),
            &fixed("09:00", None)
        ));
        assert!(is_same_schedule(
            &Schedule::Interval { every_ms: 1 },
            &Schedule::Interval { every_ms: 60_000 }
        ));
    }

    #[test]
    fn wire_form_round_trips() {
        let json =
            serde_json::json!({"type": "fixed_time", "timeOfDay": "09:00", "weekdays": [1, 2]});
        let schedule: Schedule = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&schedule).unwrap(), json);
    }
}
