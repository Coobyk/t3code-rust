//! Answers to a provider's questions, from the draft the user is editing.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuestionOption {
    pub label: String,
    /// Provider values stay exact; an option without one is matched by its label.
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
    pub min_selections: Option<usize>,
    /// `None` reads as allowed.
    pub allow_custom_answer: Option<bool>,
    pub initial_answer: Option<String>,
    /// `None` is neither required nor explicitly optional.
    pub required: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DraftAnswer {
    pub selected_option_values: Vec<String>,
    pub custom_answer: Option<String>,
    pub attachment_count: usize,
    pub attachments_blocked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Text(String),
    Selections(Vec<String>),
}

fn normalized(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

fn resolve_option_value(question: &Question, value: &str) -> Option<String> {
    if question
        .options
        .iter()
        .any(|option| option.value.as_deref() == Some(value))
    {
        return Some(value.to_owned());
    }
    let label = value.trim();
    (!label.is_empty()
        && question
            .options
            .iter()
            .any(|o| o.value.is_none() && o.label.trim() == label))
    .then(|| label.to_owned())
}

/// The draft's selections that name an offered option, deduplicated, in selection order.
pub fn normalize_selected(question: &Question, values: &[String]) -> Vec<String> {
    let mut selected: Vec<String> = Vec::new();
    for value in values
        .iter()
        .filter_map(|value| resolve_option_value(question, value))
    {
        if !selected.contains(&value) {
            selected.push(value);
        }
    }
    selected
}

/// The answer to submit for one question, or `None` while it is unanswered.
pub fn resolve_answer(question: &Question, draft: Option<&DraftAnswer>) -> Option<Answer> {
    if draft.is_some_and(|draft| draft.attachments_blocked) {
        return None;
    }
    // Text or attachments cannot stand in for a required minimum of checked options.
    let selections_required = question.multi_select
        && question.required == Some(true)
        && question.min_selections.is_some();
    let draft_custom = draft.and_then(|draft| draft.custom_answer.as_deref());
    let custom: Option<&str> = if question.allow_custom_answer == Some(false) {
        None
    } else if question.initial_answer.is_some() {
        draft_custom
    } else {
        normalized(draft_custom)
    };
    if let Some(custom) = custom.filter(|custom| !custom.is_empty() && !selections_required) {
        return Some(Answer::Text(custom.to_owned()));
    }
    if question.required == Some(false) && question.options.is_empty() {
        return Some(Answer::Text(String::new()));
    }
    let selected = normalize_selected(
        question,
        draft.map_or(&[][..], |d| &d.selected_option_values),
    );
    let has_attachments = draft.is_some_and(|draft| draft.attachment_count > 0);
    let fallback = custom.map(str::to_owned).or_else(|| {
        (question.allow_custom_answer != Some(false) && has_attachments).then(String::new)
    });
    if question.multi_select {
        // Checking nothing answers "none of these" unless the provider requires a choice.
        if selected.is_empty() {
            if selections_required {
                return None;
            }
            return fallback.map(Answer::Text).or_else(|| {
                (question.required != Some(true)).then(|| Answer::Selections(Vec::new()))
            });
        }
        return (selected.len() >= question.min_selections.unwrap_or(1))
            .then_some(Answer::Selections(selected));
    }
    selected.into_iter().next().or(fallback).map(Answer::Text)
}

pub fn set_custom_answer(
    question: &Question,
    draft: Option<&DraftAnswer>,
    custom: &str,
) -> DraftAnswer {
    if question.allow_custom_answer == Some(false) {
        return draft.cloned().unwrap_or_default();
    }
    let keep_selection = question.initial_answer.is_none() && custom.trim().is_empty();
    DraftAnswer {
        custom_answer: Some(custom.to_owned()),
        selected_option_values: if keep_selection {
            normalize_selected(
                question,
                draft.map_or(&[][..], |d| &d.selected_option_values),
            )
        } else {
            Vec::new()
        },
        ..DraftAnswer::default()
    }
}

pub fn is_option_selected(question: &Question, draft: Option<&DraftAnswer>, value: &str) -> bool {
    let Some(draft) = draft else { return false };
    if question.allow_custom_answer != Some(false)
        && normalized(draft.custom_answer.as_deref()).is_some()
    {
        return false;
    }
    resolve_option_value(question, value).is_some_and(|value| {
        normalize_selected(question, &draft.selected_option_values).contains(&value)
    })
}

/// Toggles an offered option. An unknown option returns the same draft.
pub fn toggle_option(question: &Question, draft: Option<&DraftAnswer>, value: &str) -> DraftAnswer {
    let Some(value) = resolve_option_value(question, value) else {
        return draft.cloned().unwrap_or_default();
    };
    let selected_option_values = if question.multi_select {
        let mut selected = normalize_selected(
            question,
            draft.map_or(&[][..], |d| &d.selected_option_values),
        );
        match selected.iter().position(|candidate| *candidate == value) {
            Some(index) => {
                selected.remove(index);
            }
            None => selected.push(value),
        }
        selected
    } else {
        vec![value]
    };
    DraftAnswer {
        custom_answer: Some(String::new()),
        selected_option_values,
        ..DraftAnswer::default()
    }
}

/// The answers to submit keyed by question id, or `None` while a question still needs one.
/// An optional question left unanswered gets no entry.
pub fn build_answers(
    questions: &[Question],
    drafts: &BTreeMap<String, DraftAnswer>,
) -> Option<BTreeMap<String, Answer>> {
    let mut answers = BTreeMap::new();
    for question in questions {
        let draft = drafts.get(&question.id);
        match resolve_answer(question, draft) {
            Some(answer) => {
                answers.insert(question.id.clone(), answer);
            }
            None if question.required == Some(false)
                && !draft.is_some_and(|draft| draft.attachments_blocked) => {}
            None => return None,
        }
    }
    Some(answers)
}
