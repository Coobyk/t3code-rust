use super::dispatch::*;
use super::drafts::*;
use super::trigger::*;

fn detect(text: &str) -> Option<(TriggerKind, String)> {
    detect_trigger(text, text.len()).map(|trigger| (trigger.kind, trigger.query))
}

#[test]
fn triggers_come_from_the_word_under_the_caret() {
    assert_eq!(
        detect("/mod"),
        Some((TriggerKind::SlashCommand, "mod".into()))
    );
    assert_eq!(
        detect("see @src/ma"),
        Some((TriggerKind::Path, "src/ma".into()))
    );
    assert_eq!(detect("use $rev"), Some((TriggerKind::Skill, "rev".into())));
    assert_eq!(
        detect("fix #12"),
        Some((TriggerKind::PullRequest, "12".into()))
    );
    assert_eq!(
        detect("(#"),
        Some((TriggerKind::PullRequest, String::new()))
    );
    assert_eq!(detect("plain word"), None);
    assert_eq!(detect("a#1"), None);
    assert_eq!(
        detect("/src/main.rs"),
        None,
        "a second slash makes it a path"
    );
    // The caret sits before the second slash; the whole word still decides.
    assert_eq!(detect_trigger("/src/main.rs", 4), None);
    let trigger = detect_trigger("héllo @fi rest", 10).unwrap();
    assert_eq!((trigger.range_start, trigger.range_end), (7, 10));
    assert_eq!(
        replace_text_range("héllo @fi rest", 7, 10, "[f](f.rs)"),
        ("héllo [f](f.rs) rest".into(), 16)
    );
}

#[test]
fn money_is_not_a_skill() {
    for amount in [
        "$5", "€9.99", "$10k", "$10k.", "$1,000", "$5)", "$.50", "$1e6",
    ] {
        assert_eq!(detect(amount), None, "{amount}");
    }
    assert_eq!(detect("$5x"), Some((TriggerKind::Skill, "5x".into())));
    assert_eq!(detect("$"), Some((TriggerKind::Skill, String::new())));
}

#[test]
fn whole_message_commands() {
    assert!(is_clear_command("  /CLEAR \n"));
    assert!(!is_clear_command("/clear now"));
    assert_eq!(
        parse_side_chat_command("/btw   what is this"),
        Some("what is this".into())
    );
    assert_eq!(parse_side_chat_command("/side"), Some(String::new()));
    assert_eq!(parse_side_chat_command("/sidebar"), None);
    assert_eq!(
        parse_feedback_command("/feedback  slow "),
        Some(Some("slow".into()))
    );
    assert_eq!(parse_feedback_command("/feedback"), Some(None));
    assert!(is_slash_command("/context all", 0));
    assert!(!is_slash_command("/src/a.ts", 0));
    assert!(!is_slash_command("/context", 1));
}

#[test]
fn dispatch_mode_follows_the_running_turn() {
    use ActiveTurnAction as A;
    use DispatchMode as M;
    assert_eq!(resolve_dispatch_mode(false, true, A::Queue, false), M::Auto);
    assert_eq!(resolve_dispatch_mode(true, false, A::Steer, true), M::Steer);
    assert_eq!(resolve_dispatch_mode(true, true, A::Steer, true), M::Queue);
    assert_eq!(resolve_dispatch_mode(true, true, A::Queue, true), M::Steer);
    assert_eq!(
        resolve_dispatch_mode(true, true, A::Restart, true),
        M::Queue
    );
    assert_eq!(
        resolve_dispatch_mode(true, false, A::Restart, true),
        M::Restart
    );
    assert_eq!(resolve_dispatch_mode(true, true, A::Queue, false), M::Queue);
    assert_eq!(wire_dispatch(M::Queue).dispatch_mode, "queue_after_active");
    assert_eq!(wire_dispatch(M::Queue).delivery_intent, None);
    let steer = wire_dispatch(M::Steer);
    assert_eq!(
        (steer.dispatch_mode, steer.delivery_intent),
        ("start_immediately", Some("steer"))
    );
}

#[test]
fn compaction_blocks_steering_unless_the_provider_keeps_running() {
    let compact = RunMessage {
        text: " /compact keep tests",
        attachments: 0,
    };
    let chat = RunMessage {
        text: "/compactly",
        attachments: 0,
    };
    assert!(compaction_blocks_steering(true, false, true, false, None));
    assert!(!compaction_blocks_steering(
        false,
        false,
        false,
        true,
        Some(compact)
    ));
    assert!(compaction_blocks_steering(
        false,
        true,
        false,
        true,
        Some(chat)
    ));
    assert!(!compaction_blocks_steering(
        false,
        true,
        true,
        false,
        Some(compact)
    ));
    assert!(compaction_blocks_steering(
        false,
        true,
        true,
        true,
        Some(compact)
    ));
    assert!(!compaction_blocks_steering(
        false,
        true,
        true,
        true,
        Some(chat)
    ));
}

#[test]
fn local_commands_never_reach_the_turn() {
    let all = LocalCommands {
        side_chat: true,
        usage_limits: true,
        codex_feedback: true,
        fresh_session: true,
    };
    assert_eq!(
        local_command("/side hi", false, all),
        Some(LocalCommand::SideChat {
            prompt: "hi".into()
        })
    );
    assert_eq!(
        local_command("/usage-limits", true, all),
        Some(LocalCommand::UsageLimits)
    );
    assert_eq!(
        local_command("/usage-limits", false, all),
        None,
        "attachments make it a message"
    );
    assert_eq!(
        local_command("/clear", true, all),
        Some(LocalCommand::FreshSession)
    );
    assert_eq!(
        local_command("/clear", true, LocalCommands::default()),
        None
    );
    assert_eq!(local_command("hello", true, all), None);
}

fn thread(environment: &str, id: &str) -> DraftTarget {
    DraftTarget::Thread(ThreadRef {
        environment_id: environment.into(),
        thread_id: id.into(),
    })
}

#[test]
fn a_failed_send_restores_the_draft_unless_a_new_one_was_typed() {
    let mut store = DraftStore::default();
    let target = thread("e1", "t1");
    store.set_prompt(&target, "ship it", 1);
    assert!(store.take_dirty());
    let sent = store.take_for_send(&target).unwrap();
    assert_eq!(store.prompt(&target), "");
    store.restore_after_failed_send(&target, sent.clone());
    assert_eq!(store.prompt(&target), "ship it");
    store.take_for_send(&target);
    store.set_prompt(&target, "newer", 2);
    store.restore_after_failed_send(&target, sent);
    assert_eq!(store.prompt(&target), "newer");
    store.set_prompt(&target, "  ", 3);
    assert!(store.draft(&target).is_none(), "an empty draft is not kept");
}

#[test]
fn promotion_keeps_the_draft_route_until_the_server_thread_arrives() {
    let mut store = DraftStore::default();
    store.create_draft_thread(
        "d1",
        DraftThread {
            environment_id: "e1".into(),
            thread_id: "t9".into(),
            project_id: "p".into(),
            created_at: 0,
            promoted_to: None,
        },
    );
    assert_eq!(
        store.resolve_live_target("d1"),
        Some(DraftTarget::Draft("d1".into()))
    );
    store.mark_promoting("d1");
    assert!(store.is_promoting("d1"));
    assert_eq!(
        store.resolve_live_target("d1"),
        Some(DraftTarget::Draft("d1".into()))
    );
    store.set_prompt(&DraftTarget::Draft("d1".into()), "follow up", 5);
    assert_eq!(store.finalize_promotion("d1").unwrap().thread_id, "t9");
    assert_eq!(store.resolve_live_target("d1"), Some(thread("e1", "t9")));
    assert_eq!(store.prompt(&thread("e1", "t9")), "follow up");
    assert_eq!(store.resolve_live_target("unknown"), None);
}

#[test]
fn drafts_round_trip_and_follow_their_environment() {
    let mut store = DraftStore::default();
    store.set_prompt(&thread("e1", "t1"), "one", 1);
    store.set_prompt(&thread("e2", "t1"), "two", 1);
    store.create_draft_thread(
        "d1",
        DraftThread {
            environment_id: "e1".into(),
            thread_id: "t9".into(),
            project_id: "p".into(),
            created_at: 0,
            promoted_to: None,
        },
    );
    store.set_prompt(&DraftTarget::Draft("d1".into()), "three", 1);
    let json = serde_json::to_value(&store).unwrap();
    assert_eq!(json["draftsByThreadKey"]["e1:t1"]["prompt"], "one");
    let mut restored: DraftStore = serde_json::from_value(json).unwrap();
    restored.clear_environment("e1");
    assert_eq!(restored.prompt(&thread("e1", "t1")), "");
    assert_eq!(restored.prompt(&DraftTarget::Draft("d1".into())), "");
    assert!(restored.draft_thread("d1").is_none());
    assert_eq!(restored.prompt(&thread("e2", "t1")), "two");
}
