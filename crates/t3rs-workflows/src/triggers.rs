//! What starts a workflow's runs: schedules, webhooks, and newly opened issues or pull requests.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::duration::{duration_of, format_duration, DurationInput, Span};
use crate::schedule::{parse_time_of_day, Schedule};

/// The payload of a run a schedule started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tick {
    #[serde(rename = "scheduledAt")]
    pub scheduled_at: String,
}

/// The payload of a run a webhook started.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WebhookRequest {
    pub method: String,
    /// Header names are lower-case.
    pub headers: BTreeMap<String, String>,
    pub query: String,
    pub body: String,
}

/// Reads the text that makes two requests one run.
pub type WebhookKey = Arc<dyn Fn(&WebhookRequest) -> Result<Option<String>, String> + Send + Sync>;

#[derive(Clone)]
pub enum Trigger {
    Schedule {
        id: String,
        schedule: Schedule,
    },
    Webhook {
        name: String,
        key: Option<WebhookKey>,
    },
    Issues {
        id: String,
        project: String,
        labels: Option<Vec<String>>,
        query: Option<String>,
    },
    PullRequests {
        id: String,
        project: String,
        query: Option<String>,
    },
}

impl fmt::Debug for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Trigger::Schedule { id, .. } => write!(f, "Schedule({id})"),
            Trigger::Webhook { name, .. } => write!(f, "Webhook({name})"),
            Trigger::Issues { id, .. } => write!(f, "Issues({id})"),
            Trigger::PullRequests { id, .. } => write!(f, "PullRequests({id})"),
        }
    }
}

impl Trigger {
    /// The id its saved state is kept under; a webhook keeps none.
    pub fn id(&self) -> Option<&str> {
        match self {
            Trigger::Schedule { id, .. }
            | Trigger::Issues { id, .. }
            | Trigger::PullRequests { id, .. } => Some(id),
            Trigger::Webhook { .. } => None,
        }
    }
}

/// A run every `interval`, the first one interval after the workflow is first loaded.
pub fn every(interval: impl Into<DurationInput>) -> Result<Trigger, String> {
    let interval = interval.into();
    let shown = match &interval {
        DurationInput::Text(text) => serde_json::Value::String(text.clone()).to_string(),
        DurationInput::Millis(millis) => millis.to_string(),
        DurationInput::Infinite => "\"Infinity\"".to_owned(),
    };
    let label = format!("every({shown})");
    let Span::Finite(length) = duration_of(&label, &interval)? else {
        return Err(format!("{label} needs a finite interval."));
    };
    let every_ms = length.as_millis() as u64;
    // The sweep would quietly stretch a shorter one to a minute.
    if every_ms < 60_000 {
        return Err(format!("{label} is shorter than the shortest, one minute."));
    }
    Ok(Trigger::Schedule {
        id: format!("every:{every_ms}"),
        schedule: Schedule::Interval { every_ms },
    })
}

fn daily_id((hour, minute): (u32, u32), weekdays: &[u8]) -> String {
    // None and all seven are both every day, as the schedule reads them.
    let days = if weekdays.is_empty() || weekdays.len() == 7 {
        "all".to_owned()
    } else {
        weekdays
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!("daily:{hour:02}:{minute:02}:{days}")
}

/// The id `daily` gives now for one it gave when ids followed the spelling (`daily:9:00:all`,
/// `daily:09:00:3,1,1`), which saved next times and run keys may still carry. Any other id is
/// returned as it is.
pub fn current_schedule_id(id: &str) -> String {
    let Some(rest) = id.strip_prefix("daily:") else {
        return id.to_owned();
    };
    let Some((time, days)) = rest.rsplit_once(':') else {
        return id.to_owned();
    };
    let Some(time) = parse_time_of_day(time) else {
        return id.to_owned();
    };
    let mut weekdays = BTreeSet::new();
    if days != "all" && !days.is_empty() {
        for day in days.split(',') {
            match day.as_bytes() {
                [digit @ b'0'..=b'6'] => weekdays.insert(digit - b'0'),
                _ => return id.to_owned(),
            };
        }
    }
    daily_id(time, &weekdays.into_iter().collect::<Vec<_>>())
}

/// A run at a time of day (`"09:00"`) on the server's clock, on every day or on the given weekdays
/// (0 is Sunday). A time missed by more than ten minutes, for a server that was down, is skipped.
pub fn daily(time_of_day: &str, weekdays: Option<&[i64]>) -> Result<Trigger, String> {
    // Read once here: a time the schedule cannot read would otherwise never fire, without a word.
    let Some(time) = parse_time_of_day(time_of_day) else {
        return Err(format!(
            "daily(\"{time_of_day}\") needs a 24-hour time such as \"09:00\"."
        ));
    };
    let given = weekdays.unwrap_or_default();
    if given.iter().any(|day| !(0..=6).contains(day)) {
        let listed = given
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "daily's weekdays are 0 (Sunday) to 6 (Saturday), not {listed}."
        ));
    }
    let days: Vec<u8> = given
        .iter()
        .map(|day| *day as u8)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(Trigger::Schedule {
        // From what the schedule reads, not how it was written: `"9:00"` and `"09:00"` are one time.
        id: daily_id(time, &days),
        schedule: Schedule::FixedTime {
            time_of_day: time_of_day.to_owned(),
            weekdays: weekdays.map(|days| days.iter().map(|day| *day as u8).collect()),
        },
    })
}

/// A run for each request to this workflow's hook URL. Two requests for which `key` gives the same
/// text are one run, which is how a sender's retries are told from new deliveries.
pub fn webhook(name: &str, key: Option<WebhookKey>) -> Trigger {
    Trigger::Webhook {
        name: name.to_owned(),
        key,
    }
}

fn opened_id(kind: &str, project: &str, labels: Option<&[String]>, query: Option<&str>) -> String {
    let mut labels: Vec<&String> = labels.unwrap_or_default().iter().collect();
    labels.sort();
    // A tuple, so no label or query can be read as part of another.
    serde_json::json!([kind, project, labels, query.unwrap_or("")]).to_string()
}

/// A run for each issue opened in the project's tracker from now on. Issues already there when
/// the workflow was first loaded start nothing. `labels` are ones the issue must carry, all of them.
pub fn issues_opened(project: &str, labels: Option<Vec<String>>, query: Option<String>) -> Trigger {
    Trigger::Issues {
        id: opened_id("issues", project, labels.as_deref(), query.as_deref()),
        project: project.to_owned(),
        labels,
        query,
    }
}

/// A run for each pull request opened against the project's repository from now on.
pub fn pull_requests_opened(project: &str, query: Option<String>) -> Trigger {
    Trigger::PullRequests {
        id: opened_id("pullRequests", project, None, query.as_deref()),
        project: project.to_owned(),
        query,
    }
}

/// Refuses two hooks of one name, or two triggers that would fire on the same thing.
pub fn check_triggers(workflow: &str, triggers: &[Trigger]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for trigger in triggers {
        // Labels are all-of, so repeats match the same issues; saved ids keep them to keep cursors.
        let id = match trigger {
            Trigger::Webhook { name, .. } => format!("webhook:{name}"),
            Trigger::Issues {
                project,
                labels,
                query,
                ..
            } => {
                let unique: Option<Vec<String>> = labels.as_ref().map(|labels| {
                    labels
                        .iter()
                        .cloned()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                });
                opened_id("issues", project, unique.as_deref(), query.as_deref())
            }
            Trigger::Schedule { id, .. } | Trigger::PullRequests { id, .. } => id.clone(),
        };
        if !seen.insert(id) {
            return Err(match trigger {
                Trigger::Webhook { name, .. } => format!(
                    "workflow(\"{workflow}\") has two hooks named \"{name}\". Give each its own name."
                ),
                Trigger::Schedule { .. } => {
                    format!("workflow(\"{workflow}\") lists the same schedule twice. List it once.")
                }
                _ => format!("workflow(\"{workflow}\") lists the same trigger twice. List it once."),
            });
        }
    }
    Ok(())
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// A trigger in words, for a workflow's summary.
pub fn trigger_text(trigger: &Trigger) -> String {
    match trigger {
        Trigger::Webhook { name, .. } => format!("webhook {name}"),
        Trigger::Issues { project, .. } => format!("new issues in {project}"),
        Trigger::PullRequests { project, .. } => format!("new pull requests in {project}"),
        Trigger::Schedule {
            schedule: Schedule::Interval { every_ms },
            ..
        } => {
            format!(
                "every {}",
                format_duration(Duration::from_millis(*every_ms))
            )
        }
        Trigger::Schedule {
            schedule:
                Schedule::FixedTime {
                    time_of_day,
                    weekdays,
                },
            ..
        } => {
            // Read as the schedule does: repeats once, in order, and all seven are every day.
            let days: BTreeSet<u8> = weekdays.iter().flatten().copied().collect();
            let on = if !days.is_empty() && days.len() < 7 {
                let names: Vec<&str> = days.iter().map(|day| WEEKDAYS[*day as usize % 7]).collect();
                format!(" on {}", names.join(", "))
            } else {
                String::new()
            };
            format!("daily at {time_of_day}{on}")
        }
        Trigger::Schedule { .. } => "schedule".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_validates_its_interval() {
        let Trigger::Schedule { id, schedule } = every("5 minutes").unwrap() else {
            panic!()
        };
        assert_eq!(id, "every:300000");
        assert_eq!(schedule, Schedule::Interval { every_ms: 300_000 });
        assert_eq!(
            every("30 seconds").unwrap_err(),
            "every(\"30 seconds\") is shorter than the shortest, one minute."
        );
        assert_eq!(
            every(DurationInput::Infinite).unwrap_err(),
            "every(\"Infinity\") needs a finite interval."
        );
        assert!(every("sometimes").unwrap_err().contains("cannot read"));
    }

    #[test]
    fn daily_ids_follow_what_the_schedule_reads() {
        assert_eq!(daily("9:00", None).unwrap().id(), Some("daily:09:00:all"));
        assert_eq!(
            daily("09:00", Some(&[3, 1, 1])).unwrap().id(),
            Some("daily:09:00:1,3")
        );
        assert_eq!(
            daily("09:00", Some(&[0, 1, 2, 3, 4, 5, 6])).unwrap().id(),
            Some("daily:09:00:all")
        );
        assert_eq!(
            daily("25:00", None).unwrap_err(),
            "daily(\"25:00\") needs a 24-hour time such as \"09:00\"."
        );
        assert_eq!(
            daily("09:00", Some(&[1, 7])).unwrap_err(),
            "daily's weekdays are 0 (Sunday) to 6 (Saturday), not 1, 7."
        );
    }

    #[test]
    fn older_daily_ids_are_brought_up_to_date() {
        assert_eq!(current_schedule_id("daily:9:00:all"), "daily:09:00:all");
        assert_eq!(current_schedule_id("daily:09:00:3,1,1"), "daily:09:00:1,3");
        assert_eq!(current_schedule_id("daily:09:00:"), "daily:09:00:all");
        assert_eq!(current_schedule_id("daily:09:00:8"), "daily:09:00:8");
        assert_eq!(current_schedule_id("every:60000"), "every:60000");
        assert_eq!(current_schedule_id("daily:nope:all"), "daily:nope:all");
    }

    #[test]
    fn duplicate_triggers_are_refused() {
        let hooks = [webhook("push", None), webhook("push", None)];
        assert_eq!(
            check_triggers("ci", &hooks).unwrap_err(),
            "workflow(\"ci\") has two hooks named \"push\". Give each its own name."
        );
        let schedules = [daily("9:00", None).unwrap(), daily("09:00", None).unwrap()];
        assert_eq!(
            check_triggers("ci", &schedules).unwrap_err(),
            "workflow(\"ci\") lists the same schedule twice. List it once."
        );
        let issues = [
            issues_opened("app", Some(vec!["bug".into(), "bug".into()]), None),
            issues_opened("app", Some(vec!["bug".into()]), None),
        ];
        assert_eq!(
            check_triggers("ci", &issues).unwrap_err(),
            "workflow(\"ci\") lists the same trigger twice. List it once."
        );
        assert!(check_triggers("ci", &[webhook("a", None), every("1 hour").unwrap()]).is_ok());
    }

    #[test]
    fn opened_ids_are_tuples() {
        let trigger = issues_opened("app", Some(vec!["b".into(), "a".into()]), None);
        assert_eq!(trigger.id(), Some(r#"["issues","app",["a","b"],""]"#));
        assert_eq!(
            pull_requests_opened("app", Some("is:open".into())).id(),
            Some(r#"["pullRequests","app",[],"is:open"]"#)
        );
    }

    #[test]
    fn triggers_read_in_words() {
        assert_eq!(trigger_text(&every("90 minutes").unwrap()), "every 1h 30m");
        assert_eq!(
            trigger_text(&daily("09:00", Some(&[5, 1])).unwrap()),
            "daily at 09:00 on Mon, Fri"
        );
        assert_eq!(
            trigger_text(&daily("09:00", None).unwrap()),
            "daily at 09:00"
        );
        assert_eq!(trigger_text(&webhook("push", None)), "webhook push");
        assert_eq!(
            trigger_text(&issues_opened("app", None, None)),
            "new issues in app"
        );
    }
}
