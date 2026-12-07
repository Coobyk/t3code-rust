use std::collections::BTreeMap;

use serde_json::json;

use super::pending::*;
use super::pending_input::*;
use crate::sync::projection::ThreadProjection;

fn option(label: &str, value: Option<&str>) -> QuestionOption {
    QuestionOption {
        label: label.into(),
        value: value.map(str::to_owned),
    }
}

fn question(options: Vec<QuestionOption>) -> Question {
    Question {
        id: "q".into(),
        options,
        ..Question::default()
    }
}

fn selected(values: &[&str]) -> DraftAnswer {
    DraftAnswer {
        selected_option_values: values.iter().map(|v| v.to_string()).collect(),
        ..DraftAnswer::default()
    }
}

#[test]
fn option_values_stay_exact_and_labels_match_trimmed() {
    let q = question(vec![option("Yes", Some(" yes ")), option(" Maybe ", None)]);
    assert_eq!(
        normalize_selected(
            &q,
            &[" yes ".into(), "yes".into(), "Maybe".into(), " yes ".into()]
        ),
        [" yes ", "Maybe"]
    );
    assert_eq!(
        resolve_answer(&q, Some(&selected(&[" yes "]))),
        Some(Answer::Text(" yes ".into()))
    );
    assert_eq!(resolve_answer(&q, Some(&selected(&["nope"]))), None);
}

#[test]
fn a_custom_answer_wins_over_a_selection_unless_selections_are_required() {
    let mut q = question(vec![option("A", None), option("B", None)]);
    let draft = DraftAnswer {
        custom_answer: Some("  mine ".into()),
        ..selected(&["A"])
    };
    assert_eq!(
        resolve_answer(&q, Some(&draft)),
        Some(Answer::Text("mine".into()))
    );
    assert!(!is_option_selected(&q, Some(&draft), "A"));
    q.allow_custom_answer = Some(false);
    assert_eq!(
        resolve_answer(&q, Some(&draft)),
        Some(Answer::Text("A".into()))
    );
    q.allow_custom_answer = None;
    q.multi_select = true;
    q.required = Some(true);
    q.min_selections = Some(2);
    assert_eq!(resolve_answer(&q, Some(&draft)), None);
    let both = DraftAnswer {
        custom_answer: Some("mine".into()),
        ..selected(&["A", "B"])
    };
    assert_eq!(
        resolve_answer(&q, Some(&both)),
        Some(Answer::Selections(vec!["A".into(), "B".into()]))
    );
}

#[test]
fn checking_nothing_answers_none_unless_a_choice_is_required() {
    let mut q = question(vec![option("A", None)]);
    q.multi_select = true;
    assert_eq!(resolve_answer(&q, None), Some(Answer::Selections(vec![])));
    q.required = Some(true);
    assert_eq!(resolve_answer(&q, None), None);
    let attached = DraftAnswer {
        attachment_count: 1,
        ..DraftAnswer::default()
    };
    assert_eq!(
        resolve_answer(&q, Some(&attached)),
        Some(Answer::Text(String::new()))
    );
    let blocked = DraftAnswer {
        attachments_blocked: true,
        ..selected(&["A"])
    };
    assert_eq!(resolve_answer(&q, Some(&blocked)), None);
}

#[test]
fn an_initial_answer_keeps_the_text_as_typed() {
    let mut q = question(vec![]);
    q.initial_answer = Some("seed".into());
    let draft = DraftAnswer {
        custom_answer: Some(" spaced ".into()),
        ..DraftAnswer::default()
    };
    assert_eq!(
        resolve_answer(&q, Some(&draft)),
        Some(Answer::Text(" spaced ".into()))
    );
}

#[test]
fn toggling_and_typing_replace_each_other() {
    let mut q = question(vec![option("A", None), option("B", None)]);
    let draft = toggle_option(&q, None, "A");
    assert_eq!(
        toggle_option(&q, Some(&draft), "B").selected_option_values,
        ["B"]
    );
    assert_eq!(toggle_option(&q, Some(&draft), "zzz"), draft);
    assert!(set_custom_answer(&q, Some(&draft), "x")
        .selected_option_values
        .is_empty());
    assert_eq!(
        set_custom_answer(&q, Some(&draft), " ").selected_option_values,
        ["A"]
    );
    q.multi_select = true;
    let two = toggle_option(&q, Some(&draft), "B");
    assert_eq!(two.selected_option_values, ["A", "B"]);
    assert_eq!(
        toggle_option(&q, Some(&two), "A").selected_option_values,
        ["B"]
    );
}

#[test]
fn answers_skip_optional_questions_and_wait_for_required_ones() {
    let mut optional = question(vec![option("A", None)]);
    optional.id = "optional".into();
    optional.required = Some(false);
    let mut required = question(vec![option("A", None)]);
    required.id = "required".into();
    let mut drafts = BTreeMap::new();
    assert_eq!(
        build_answers(&[optional.clone(), required.clone()], &drafts),
        None
    );
    drafts.insert("required".to_owned(), selected(&["A"]));
    let answers = build_answers(&[optional.clone(), required.clone()], &drafts).unwrap();
    assert_eq!(answers.keys().collect::<Vec<_>>(), ["required"]);
    drafts.insert(
        "optional".to_owned(),
        DraftAnswer {
            attachments_blocked: true,
            ..DraftAnswer::default()
        },
    );
    assert_eq!(build_answers(&[optional, required], &drafts), None);
}

#[test]
fn pending_requests_come_from_pending_runtime_requests() {
    let projection = ThreadProjection::from_wire(&json!({
        "thread": {"id": "t1"},
        "runtimeRequests": [
            {"id": "r1", "status": "pending", "kind": "command_execution",
             "responseCapability": {"type": "live", "supportsFeedback": true}},
            {"id": "r2", "status": "resolved", "kind": "command_execution",
             "responseCapability": {"type": "live"}},
            {"id": "r3", "status": "pending", "kind": "user_input",
             "responseCapability": {"type": "message"}},
            {"id": "r4", "status": "pending", "kind": "auth_refresh",
             "responseCapability": {"type": "live"}},
            {"id": "r5", "status": "pending", "kind": "file_change",
             "responseCapability": {"type": "not_resumable"}},
        ],
        "turnItems": [
            {"id": "i1", "type": "approval_request", "requestId": "r1", "prompt": "old"},
            {"id": "i2", "type": "approval_request", "requestId": "r1", "prompt": "rm -rf build"},
            {"id": "i3", "type": "user_input_request", "requestId": "r3", "questions": [
                {"id": "q1", "header": "Scope", "question": "Which?",
                 "options": [{"label": "All"}], "multiSelect": true}]},
        ],
    }))
    .unwrap();
    let pending = pending_requests(&projection);
    assert_eq!(pending.approvals.len(), 2);
    assert_eq!(pending.approvals[0].detail.as_deref(), Some("rm -rf build"));
    assert!(pending.approvals[0].supports_feedback);
    assert!(!pending.approvals[1].live);
    assert_eq!(approvals_to_decline(&pending.approvals), ["r1"]);
    assert_eq!(
        feedback_response(&pending.approvals[0], " no "),
        Some((ApprovalDecision::Decline, "no".into()))
    );
    assert_eq!(feedback_response(&pending.approvals[1], "no"), None);
    assert_eq!(pending.user_inputs.len(), 1);
    assert!(pending.user_inputs[0].dismissible);
    assert!(pending.user_inputs[0].questions[0].multi_select);
    assert_eq!(
        ApprovalDecision::AcceptForSession.wire(),
        "acceptForSession"
    );
}

#[test]
fn undrawn_characters_are_shown() {
    assert_eq!(
        escape_undrawn("ls\u{202e}\u{200b} -a\n\tok\u{1b}"),
        "ls\\u{202e}\\u{200b} -a\n\tok\\u{1b}"
    );
}
