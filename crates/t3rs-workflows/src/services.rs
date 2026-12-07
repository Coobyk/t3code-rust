//! What the engine reaches outside itself through: issue trackers and code hosts, and the agents
//! whose turns a step waits on. Tests and servers without them give fakes or nothing.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::model::{Json, ReferenceNote, TurnRef};

/// An issue or pull request a look found, as a trigger sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenedItem {
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
    pub host: String,
    pub repository: String,
    /// The run's payload.
    pub payload: Json,
    /// What the run it starts is noted as having touched first.
    pub reference: Option<ReferenceNote>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct IssueQuery {
    pub project: String,
    pub labels: Option<Vec<String>>,
    pub query: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PullRequestQuery {
    pub project: String,
    pub query: Option<String>,
    pub limit: usize,
    /// Where the page before left off, as the forge gave it.
    pub cursors: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PullRequestPage {
    pub entries: Vec<OpenedItem>,
    pub cursors: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullRequestCheck {
    pub status: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub placeholder: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullRequestDetail {
    pub state: String,
    pub checks: Vec<PullRequestCheck>,
    pub mergeability: Json,
    pub url: String,
    #[serde(skip)]
    pub reference: Option<ReferenceNoteOwned>,
}

/// A [`ReferenceNote`] that travels with a detail.
pub type ReferenceNoteOwned = ReferenceNote;

/// Where a pull request stands, as a wait on it receives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullRequestStanding {
    pub state: String,
    /// `none`, `pending`, `failing` or `passing`.
    pub checks: String,
    pub mergeability: Json,
    pub url: String,
}

const NO_CHECKS_AFTER_MS: i64 = 2 * 60_000;

/// Required checks are the ones counted when any is required; placeholders never are.
pub fn standing_of(detail: &PullRequestDetail) -> PullRequestStanding {
    let listed: Vec<&PullRequestCheck> = detail
        .checks
        .iter()
        .filter(|check| !check.placeholder)
        .collect();
    let counted: Vec<&PullRequestCheck> = if listed.iter().any(|check| check.required) {
        listed.into_iter().filter(|check| check.required).collect()
    } else {
        listed
    };
    let failing = counted.iter().any(|check| {
        matches!(
            check.status.as_str(),
            "failure" | "cancelled" | "action-required"
        )
    });
    let pending = counted.iter().any(|check| check.status == "pending");
    let checks = if counted.is_empty() {
        "none"
    } else if pending {
        "pending"
    } else if failing {
        "failing"
    } else {
        "passing"
    };
    PullRequestStanding {
        state: detail.state.clone(),
        checks: checks.to_owned(),
        mergeability: detail.mergeability.clone(),
        url: detail.url.clone(),
    }
}

/// Whether a wait `until` this is over, the host having listed no checks for `without_checks_ms`.
pub fn is_settled(until: &str, standing: &PullRequestStanding, without_checks_ms: i64) -> bool {
    if standing.state != "open" {
        return true;
    }
    if until != "checks" {
        return false;
    }
    if standing.checks == "none" {
        return without_checks_ms >= NO_CHECKS_AFTER_MS;
    }
    standing.checks != "pending"
}

#[async_trait]
pub trait WorkflowForge: Send + Sync {
    /// Issues of any state, newest created first.
    async fn list_issues(&self, query: IssueQuery) -> Result<Vec<OpenedItem>, String>;
    /// Pull requests of any state, most recently updated first.
    async fn list_pull_requests(&self, query: PullRequestQuery) -> Result<PullRequestPage, String>;
    async fn read_pull_request(&self, address: &Json) -> Result<PullRequestDetail, String>;
}

/// Why an agent's turn could not be stopped. Final: asking again would not help.
#[derive(Debug, Clone, PartialEq)]
pub struct StopRefused {
    pub reason: String,
    pub is_final: bool,
}

#[async_trait]
pub trait WorkflowAgents: Send + Sync {
    /// Stops the turn a cancelled run's step waits on.
    async fn interrupt(&self, turn: &TurnRef) -> Result<(), StopRefused>;
    /// Sees the watched turn through, and gives what its wait is woken with.
    async fn settle_turn(&self, watch: &Json) -> Result<Json, String>;
}

/// Percent-encodes as a URI component: all but letters, digits and `-_.!~*'()`.
pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Hook ids of workflows start with this; a scheduled task's hook id never does.
pub const HOOK_PREFIX: &str = "wf-";

/// The id of the hook `name` of `workflow`, which its URL and its secret are kept by. The dot
/// between the two parts is never in either, so no two hooks share an id.
pub fn hook_id(workflow: &str, name: &str) -> String {
    let part = |text: &str| encode_uri_component(text).replace('.', "%2E");
    format!("{HOOK_PREFIX}{}.{}", part(workflow), part(name))
}

/// Compares without stopping at the first difference, so timing says nothing of the secret.
pub fn constant_time_equals(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn detail(state: &str, checks: &[(&str, bool, bool)]) -> PullRequestDetail {
        PullRequestDetail {
            state: state.to_owned(),
            checks: checks
                .iter()
                .map(|(status, required, placeholder)| PullRequestCheck {
                    status: (*status).to_owned(),
                    required: *required,
                    placeholder: *placeholder,
                })
                .collect(),
            mergeability: json!("mergeable"),
            url: "https://example.test/pr/1".to_owned(),
            reference: None,
        }
    }

    #[test]
    fn standing_counts_required_checks_only_when_any_is() {
        assert_eq!(standing_of(&detail("open", &[])).checks, "none");
        assert_eq!(
            standing_of(&detail("open", &[("pending", false, true)])).checks,
            "none"
        );
        assert_eq!(
            standing_of(&detail(
                "open",
                &[("success", true, false), ("failure", false, false)]
            ))
            .checks,
            "passing"
        );
        assert_eq!(
            standing_of(&detail(
                "open",
                &[("success", false, false), ("failure", false, false)]
            ))
            .checks,
            "failing"
        );
        assert_eq!(
            standing_of(&detail(
                "open",
                &[("pending", false, false), ("failure", false, false)]
            ))
            .checks,
            "pending"
        );
    }

    #[test]
    fn settled_once_closed_or_checks_are_in() {
        let open = |checks: &str| PullRequestStanding {
            state: "open".into(),
            checks: checks.into(),
            mergeability: json!(null),
            url: String::new(),
        };
        assert!(is_settled(
            "checks",
            &PullRequestStanding {
                state: "merged".into(),
                ..open("pending")
            },
            0
        ));
        assert!(!is_settled("closed", &open("passing"), 0));
        assert!(!is_settled("checks", &open("pending"), 0));
        assert!(is_settled("checks", &open("failing"), 0));
        assert!(!is_settled("checks", &open("none"), 119_999));
        assert!(is_settled("checks", &open("none"), 120_000));
    }

    #[test]
    fn hook_ids_keep_their_parts_apart() {
        assert_eq!(hook_id("deploy", "push"), "wf-deploy.push");
        assert_eq!(hook_id("a.b", "c d/e"), "wf-a%2Eb.c%20d%2Fe");
        assert!(constant_time_equals("secret", "secret"));
        assert!(!constant_time_equals("secret", "secreT"));
        assert!(!constant_time_equals("secret", "secret2"));
    }
}
