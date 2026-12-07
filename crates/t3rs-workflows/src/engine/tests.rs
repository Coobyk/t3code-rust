use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use futures::FutureExt;
use serde_json::json;

use super::*;
use crate::definition::{RunEnd, WorkflowBuilder};
use crate::error::{skip, stop};
use crate::schema::Schema;
use crate::services::*;
use crate::triggers::{every, issues_opened, webhook, WebhookRequest};

struct ManualClock(Mutex<DateTime<Utc>>);

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

struct World {
    clock: Arc<ManualClock>,
    engine: WorkflowEngine,
}

impl World {
    fn new() -> Self {
        Self::with(EngineOptions::default())
    }
    fn with(options: EngineOptions) -> Self {
        let clock = Arc::new(ManualClock(Mutex::new(
            Utc.with_ymd_and_hms(2026, 1, 5, 12, 0, 0).unwrap(),
        )));
        let engine = WorkflowEngine::new(WorkflowStore::new(clock.clone()), options);
        Self { clock, engine }
    }
    fn advance(&self, by: ChronoDuration) {
        *self.clock.0.lock().unwrap() += by;
    }
    fn run(&self, run_id: &str) -> RunRow {
        self.engine.store().run(run_id).unwrap()
    }
    async fn start(&self, workflow: &str, key: &str, payload: Json) -> String {
        let started = self.engine.start(workflow, key, payload, None).unwrap();
        self.engine.settled().await;
        started.run_id
    }
}

fn flow(name: &str) -> WorkflowBuilder {
    WorkflowDefinition::builder(name, 1)
}

fn wait_address(run_id: &str, wait: &str) -> SignalAddress {
    SignalAddress::Wait {
        run_id: run_id.to_owned(),
        wait: wait.to_owned(),
    }
}

#[tokio::test]
async fn a_step_is_done_once_however_often_the_body_replays() {
    let world = World::new();
    let done = Arc::new(AtomicU32::new(0));
    let counted = done.clone();
    world.engine.register(
        flow("greet")
            .build(move |run, payload| {
                let counted = counted.clone();
                async move {
                    let name = payload["name"].as_str().unwrap_or("you").to_owned();
                    let greeting: String = run
                        .step("greet", |_| {
                            counted.fetch_add(1, Ordering::SeqCst);
                            let name = name.clone();
                            async move { Ok(format!("hello {name}")) }
                        })
                        .await?;
                    let more = run.wait("more", WaitOptions::default()).await?;
                    Ok(json!({ "greeting": greeting, "more": more.value() }))
                }
            })
            .unwrap(),
    );
    let run_id = world.start("greet", "k", json!({ "name": "Ada" })).await;
    assert_eq!(world.run(&run_id).status, WorkflowRunStatus::Waiting);
    assert_eq!(world.run(&run_id).detail.as_deref(), Some("more"));

    let sent = world.engine.signal(
        &wait_address(&run_id, "more"),
        json!(7),
        SignalOptions::default(),
    );
    assert_eq!(
        sent.unwrap(),
        Signalled::Woke {
            run_id: run_id.clone(),
            wait: "more".into()
        }
    );
    world.engine.settled().await;

    let run = world.run(&run_id);
    assert_eq!(run.status, WorkflowRunStatus::Completed);
    assert_eq!(
        run.result,
        Some(json!({ "greeting": "hello Ada", "more": 7 }))
    );
    assert_eq!(done.load(Ordering::SeqCst), 1);
    let detail = world.engine.detail(&run_id).unwrap();
    assert_eq!(
        detail
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .collect::<Vec<_>>(),
        ["greet", "more"]
    );
    assert!(detail
        .steps
        .iter()
        .all(|step| step.status == WorkflowStepStatus::Completed));
    assert_eq!(detail.steps[0].result, Some(json!("hello Ada")));
}

#[tokio::test]
async fn starting_a_key_again_gives_the_run_it_has() {
    let world = World::new();
    world.engine.register(
        flow("once")
            .payload(Schema::object(&[("n", Schema::number())]))
            .build(|_, payload| async move { Ok(payload) })
            .unwrap(),
    );
    let first = world
        .engine
        .start("once", "a", json!({ "n": 1 }), None)
        .unwrap();
    let again = world
        .engine
        .start("once", "a", json!({ "n": 2 }), None)
        .unwrap();
    assert!(!first.existing);
    assert_eq!(
        again,
        Started {
            run_id: first.run_id.clone(),
            existing: true
        }
    );
    world.engine.settled().await;
    assert_eq!(world.run(&first.run_id).result, Some(json!({ "n": 1 })));

    let refused = world
        .engine
        .start("once", "b", json!({ "n": "one" }), None)
        .unwrap_err();
    assert!(
        matches!(refused, WorkflowError::Input { ref problem } if problem.contains("$.n must be number"))
    );
    let missing = world
        .engine
        .start("nothing", "a", Json::Null, None)
        .unwrap_err();
    assert_eq!(
        missing,
        WorkflowError::NotRegistered {
            workflow: "nothing".into(),
            version: None
        }
    );
}

#[tokio::test]
async fn mistakes_in_step_names_pause_the_run_for_good() {
    let world = World::new();
    world.engine.register(
        flow("twice")
            .build(|run, _| async move {
                run.step("same", |_| async { Ok(1) }).await?;
                run.step("same", |_| async { Ok(2) }).await?;
                Ok(Json::Null)
            })
            .unwrap(),
    );
    world.engine.register(
        flow("reserved")
            .build(|run, payload| async move {
                let name = payload.as_str().unwrap_or_default().to_owned();
                run.step(&name, |_| async { Ok(1) }).await?;
                Ok(Json::Null)
            })
            .unwrap(),
    );
    let twice = world.run(&world.start("twice", "k", Json::Null).await);
    assert_eq!(twice.status, WorkflowRunStatus::Paused);
    assert!(twice.held);
    assert!(twice
        .detail
        .unwrap()
        .starts_with("Two steps of this run are named \"same\"."));
    assert_eq!(world.engine.list(None)[0].resumes_at, None);

    let end = world.run(&world.start("reserved", "end", json!("onEnd")).await);
    assert!(end.detail.unwrap().contains("the workflow's cleanup"));
    let pool = world.run(&world.start("reserved", "pool", json!("@pool:x")).await);
    assert!(pool.detail.unwrap().contains("kept for pools"));
}

#[tokio::test(start_paused = true)]
async fn a_failed_step_is_retried_then_pauses_its_run_until_resumed() {
    let world = World::new();
    let tries = Arc::new(AtomicU32::new(0));
    let counted = tries.clone();
    world.engine.register(
        flow("flaky")
            .build(move |run, _| {
                let counted = counted.clone();
                async move {
                    let options = StepOptions {
                        retry: Retry::exponential(2, std::time::Duration::from_secs(1)),
                        ..StepOptions::default()
                    };
                    let value: u32 = run
                        .step_with("fetch", options, |step| {
                            let nth = counted.fetch_add(1, Ordering::SeqCst) + 1;
                            async move {
                                if nth < 5 {
                                    Err(format!("try {nth} of attempt {}", step.attempt))
                                } else {
                                    Ok(nth)
                                }
                            }
                        })
                        .await?;
                    Ok(json!(value))
                }
            })
            .unwrap(),
    );
    let run_id = world.start("flaky", "k", Json::Null).await;
    let run = world.run(&run_id);
    assert_eq!(run.status, WorkflowRunStatus::Paused);
    assert_eq!(run.detail.as_deref(), Some("fetch: try 3 of attempt 3"));
    assert_eq!((run.pauses, run.held), (1, false));
    assert_eq!(tries.load(Ordering::SeqCst), 3);
    let listed = &world.engine.list(None)[0];
    assert_eq!(
        listed.resumes_at.as_deref(),
        Some("2026-01-05T12:05:00.000Z")
    );
    assert_eq!(world.engine.counts().needs_you, 1.0);

    // Not before its rest is over.
    world.advance(ChronoDuration::minutes(4));
    world.engine.sweep().await;
    world.engine.settled().await;
    assert_eq!(tries.load(Ordering::SeqCst), 3);

    world.advance(ChronoDuration::minutes(1));
    world.engine.sweep().await;
    world.engine.settled().await;
    let run = world.run(&run_id);
    assert_eq!(
        (run.status.clone(), run.pauses),
        (WorkflowRunStatus::Completed, 0)
    );
    assert_eq!(run.result, Some(json!(5)));
    assert_eq!(world.engine.detail(&run_id).unwrap().steps[0].attempts, 5.0);
    assert!(!world.engine.resume(&run_id).unwrap());
}

#[tokio::test]
async fn a_failure_the_body_handles_is_kept_and_the_run_goes_on() {
    let world = World::new();
    let tries = Arc::new(AtomicU32::new(0));
    let counted = tries.clone();
    world.engine.register(
        flow("tolerant")
            .build(move |run, _| {
                let counted = counted.clone();
                async move {
                    let tried: Result<u32, String> = run
                        .try_step("maybe", StepOptions::default(), |_| {
                            counted.fetch_add(1, Ordering::SeqCst);
                            async { Err("no luck".to_owned()) }
                        })
                        .await?;
                    run.wait("then", WaitOptions::default()).await?;
                    Ok(json!(tried.unwrap_err()))
                }
            })
            .unwrap(),
    );
    let run_id = world.start("tolerant", "k", Json::Null).await;
    world
        .engine
        .signal(
            &wait_address(&run_id, "then"),
            Json::Null,
            SignalOptions::default(),
        )
        .unwrap();
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).result, Some(json!("no luck")));
    assert_eq!(tries.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_body_ends_its_run_by_stopping_or_skipping() {
    let world = World::new();
    world.engine.register(
        flow("picky")
            .build(|_, payload| async move {
                match payload.as_str() {
                    Some("stop") => Err(stop("nothing to do")),
                    Some("skip") => Err(skip("not mine")),
                    _ => Ok(json!("done")),
                }
            })
            .unwrap(),
    );
    let stopped = world.run(&world.start("picky", "a", json!("stop")).await);
    assert_eq!(
        (stopped.status, stopped.detail.as_deref()),
        (WorkflowRunStatus::Stopped, Some("nothing to do"))
    );
    let skipped = world.run(&world.start("picky", "b", json!("skip")).await);
    assert_eq!(skipped.status, WorkflowRunStatus::Skipped);
    assert_eq!(skipped.input, None);
    assert_eq!(
        world
            .run(&world.start("picky", "c", json!("go")).await)
            .status,
        WorkflowRunStatus::Completed
    );
}

#[tokio::test]
async fn signals_wake_one_wait_once_and_are_kept_for_waits_not_yet_open() {
    let world = World::new();
    world.engine.register(
        flow("listener")
            .build(|run, _| async move {
                let options = || WaitOptions {
                    schema: Schema::object(&[("n", Schema::number())]),
                    channel: Some("numbers".into()),
                    ..WaitOptions::default()
                };
                let first = run.wait("first", options()).await?.value();
                let second = run.wait("second", options()).await?.value();
                Ok(json!([first, second]))
            })
            .unwrap(),
    );
    let channel = SignalAddress::Channel {
        workflow: "listener".into(),
        channel: "numbers".into(),
    };
    let id = |id: &str| SignalOptions {
        id: Some(id.to_owned()),
        ..SignalOptions::default()
    };

    // Before any run waits, the signal is kept.
    assert_eq!(
        world
            .engine
            .signal(&channel, json!({ "n": 1 }), id("s1"))
            .unwrap(),
        Signalled::Kept
    );
    let run_id = world.start("listener", "k", Json::Null).await;
    let run = world.run(&run_id);
    assert_eq!(
        (run.status, run.detail.as_deref()),
        (WorkflowRunStatus::Waiting, Some("second"))
    );

    // The same id again wakes nothing.
    assert_eq!(
        world
            .engine
            .signal(&channel, json!({ "n": 1 }), id("s1"))
            .unwrap(),
        Signalled::Seen
    );
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).status, WorkflowRunStatus::Waiting);

    // A value that does not fit leaves the wait open for one that does.
    assert!(matches!(
        world
            .engine
            .signal(&channel, json!({ "n": "two" }), id("s2"))
            .unwrap(),
        Signalled::Woke { .. }
    ));
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).status, WorkflowRunStatus::Waiting);
    let step = world.engine.detail(&run_id).unwrap().steps.pop().unwrap();
    assert!(step
        .detail
        .unwrap()
        .starts_with("Not what was waited for: $.n must be number"));

    world
        .engine
        .signal(
            &wait_address(&run_id, "second"),
            json!({ "n": 2 }),
            id("s3"),
        )
        .unwrap();
    world.engine.settled().await;
    assert_eq!(
        world.run(&run_id).result,
        Some(json!([{ "n": 1 }, { "n": 2 }]))
    );
}

#[tokio::test]
async fn kept_signals_expire() {
    let world = World::new();
    world.engine.register(
        flow("late")
            .build(|run, _| async move {
                Ok(json!(run.wait("w", WaitOptions::default()).await?.value()))
            })
            .unwrap(),
    );
    let channelless = wait_address(&run_id_of("late", "k"), "w");
    let short = SignalOptions {
        ttl: Some("1 minute".into()),
        ..SignalOptions::default()
    };
    assert_eq!(
        world.engine.signal(&channelless, json!(1), short).unwrap(),
        Signalled::Kept
    );
    let none = SignalOptions {
        ttl: Some(0u64.into()),
        ..SignalOptions::default()
    };
    assert_eq!(
        world.engine.signal(&channelless, json!(2), none).unwrap(),
        Signalled::Dropped
    );
    world.advance(ChronoDuration::minutes(2));
    let run_id = world.start("late", "k", Json::Null).await;
    assert_eq!(world.run(&run_id).status, WorkflowRunStatus::Waiting);
}

#[tokio::test]
async fn sleeps_and_timeouts_end_when_their_time_has_come() {
    let world = World::new();
    world.engine.register(
        flow("sleepy")
            .build(|run, _| async move {
                run.sleep("nap", "10 minutes").await?;
                let options = WaitOptions {
                    timeout: Some("1 hour".into()),
                    ..WaitOptions::default()
                };
                Ok(json!(run.wait("word", options).await? == Waited::TimedOut))
            })
            .unwrap(),
    );
    let run_id = world.start("sleepy", "k", Json::Null).await;
    let run = world.run(&run_id);
    assert_eq!(
        (run.status, run.detail.as_deref()),
        (WorkflowRunStatus::Waiting, Some("sleep nap"))
    );
    world.advance(ChronoDuration::minutes(9));
    world.engine.sweep().await;
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).detail.as_deref(), Some("sleep nap"));
    world.advance(ChronoDuration::minutes(1));
    world.engine.sweep().await;
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).detail.as_deref(), Some("word"));
    world.advance(ChronoDuration::hours(1));
    world.engine.sweep().await;
    world.engine.settled().await;
    let run = world.run(&run_id);
    assert_eq!(
        (run.status, run.result),
        (WorkflowRunStatus::Completed, Some(json!(true)))
    );
}

fn approval() -> WorkflowDefinition {
    flow("approval")
        .ask_kind("deploy", "Deploy?")
        .build(|run, _| async move {
            let request = json!({
                "kind": "deploy",
                "title": "Ship it?",
                "choiceDetails": [{ "value": "no", "requireReason": true }, { "value": "yes" }],
            });
            let schema = Schema::object(&[
                ("choice", Schema::literals(&["yes", "no"])),
                ("reason?", Schema::string()),
            ]);
            Ok(match run.ask("approve", request, schema).await? {
                Waited::Value(answer) => answer,
                Waited::Withdrawn(withdrawn) => json!({ "withdrawnBy": withdrawn.by }),
                Waited::TimedOut => Json::Null,
            })
        })
        .unwrap()
}

#[tokio::test]
async fn a_question_takes_one_answer_that_fits() {
    let world = World::new();
    world.engine.register(approval());
    let mut milestones = world.engine.store().milestones();
    let run_id = world.start("approval", "k", Json::Null).await;

    let snapshot = world.engine.snapshot();
    assert_eq!(snapshot.questions.len(), 1);
    assert_eq!(snapshot.questions[0].kind.as_deref(), Some("deploy"));
    assert_eq!(
        snapshot.workflows[0].asks.as_ref().unwrap()[0].label,
        "Deploy?"
    );
    assert_eq!(world.engine.counts().needs_you, 1.0);

    let bad = world
        .engine
        .answer(&run_id, "approve", json!({ "choice": "later" }), None)
        .unwrap_err();
    assert!(bad
        .to_string()
        .starts_with("The answer does not fit the question"));
    let unreasoned = world
        .engine
        .answer(&run_id, "approve", json!({ "choice": "no" }), None)
        .unwrap_err();
    assert_eq!(
        unreasoned.to_string(),
        "\"no\" needs a reason. Send one with the answer."
    );
    assert!(world
        .engine
        .answer(&run_id, "other", json!({ "choice": "yes" }), None)
        .is_err());

    world
        .engine
        .answer(
            &run_id,
            "approve",
            json!({ "choice": "no", "reason": "friday" }),
            None,
        )
        .unwrap();
    assert!(world
        .engine
        .answer(&run_id, "approve", json!({ "choice": "yes" }), None)
        .is_err());
    world.engine.settled().await;
    assert_eq!(
        world.run(&run_id).result,
        Some(json!({ "choice": "no", "reason": "friday" }))
    );
    assert!(world.engine.questions().is_empty());

    let mut told = Vec::new();
    while let Ok(milestone) = milestones.try_recv() {
        told.push(milestone.news["type"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        told,
        [
            "workflow.run_started",
            "workflow.needs_input",
            "workflow.input_resolved",
            "workflow.run_ended"
        ]
    );
}

#[tokio::test]
async fn a_withdrawn_question_ends_its_wait() {
    let world = World::new();
    world.engine.register(approval());
    let run_id = world.start("approval", "k", Json::Null).await;
    assert!(world
        .engine
        .withdraw(&run_id, "approve", "ada", Some("moot"))
        .unwrap());
    world.engine.settled().await;
    assert_eq!(
        world.run(&run_id).result,
        Some(json!({ "withdrawnBy": "ada" }))
    );
}

fn family(ended: Arc<Mutex<Vec<RunEnd>>>) -> [WorkflowDefinition; 2] {
    let child = flow("child")
        .on_end(move |_, _, end| {
            let ended = ended.clone();
            async move {
                ended.lock().unwrap().push(end);
                Ok(())
            }
        })
        .build(|run, payload| async move {
            if payload == json!("wait") {
                run.wait("forever", WaitOptions::default()).await?;
            }
            Ok(json!({ "echo": payload }))
        })
        .unwrap();
    let parent = flow("parent")
        .build(|run, payload| async move {
            let invoked = run.invoke("child", "child", payload).await?;
            Ok(json!({ "outcome": invoked.outcome, "result": invoked.result }))
        })
        .unwrap();
    [child, parent]
}

#[tokio::test]
async fn an_invoked_run_tells_the_run_that_invoked_it_how_it_ended() {
    let world = World::new();
    let ended = Arc::new(Mutex::new(Vec::new()));
    family(ended.clone()).map(|definition| world.engine.register(definition));
    let run_id = world.start("parent", "k", json!("go")).await;
    assert_eq!(
        world.run(&run_id).result,
        Some(json!({ "outcome": "completed", "result": { "echo": "go" } }))
    );
    let detail = world.engine.detail(&run_id).unwrap();
    let child = &detail.children.unwrap()[0];
    assert_eq!(
        (child.parent_run_id.as_deref(), child.parent_step.as_deref()),
        (Some(run_id.as_str()), Some("child"))
    );
    assert_eq!(ended.lock().unwrap()[0].outcome, "completed");
}

#[tokio::test]
async fn cancelling_a_run_cancels_the_runs_it_invoked_and_cleans_up() {
    let world = World::new();
    let ended = Arc::new(Mutex::new(Vec::new()));
    family(ended.clone()).map(|definition| world.engine.register(definition));
    let run_id = world.start("parent", "k", json!("wait")).await;
    let child = world.engine.store().children(&run_id, true).remove(0);

    let own = world
        .engine
        .cancel(&run_id, None, Some(&run_id))
        .await
        .unwrap_err();
    assert_eq!(
        own.to_string(),
        "A run cannot cancel itself. End it from its body with `stop`."
    );
    assert!(matches!(
        world.engine.cancel("nope", None, None).await,
        Err(WorkflowError::RunNotFound { .. })
    ));

    assert!(world
        .engine
        .cancel(&run_id, Some("changed my mind"), None)
        .await
        .unwrap());
    world.engine.settled().await;
    assert!(!world.engine.cancel(&run_id, None, None).await.unwrap());
    let parent = world.run(&run_id);
    assert_eq!(
        (parent.status, parent.detail.as_deref()),
        (WorkflowRunStatus::Cancelled, Some("changed my mind"))
    );
    let child = world.run(&child.run_id);
    assert_eq!(
        (child.status, child.detail.as_deref()),
        (WorkflowRunStatus::Cancelled, Some("parent cancelled"))
    );
    let steps = world.engine.detail(&run_id).unwrap().steps;
    assert_eq!(
        (steps[0].status.clone(), steps[0].detail.as_deref()),
        (WorkflowStepStatus::Failed, Some("cancelled"))
    );
    let ended = ended.lock().unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (ended[0].outcome.as_str(), ended[0].reason.as_deref()),
        ("cancelled", Some("parent cancelled"))
    );
    assert!(world.engine.store().waits_on("x", None).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_cleanup_that_fails_is_tried_again() {
    let world = World::new();
    let tries = Arc::new(AtomicU32::new(0));
    let counted = tries.clone();
    world.engine.register(
        flow("tidy")
            .on_end(move |step, payload, end| {
                let nth = counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(
                        (step.step.as_str(), payload, end.outcome.as_str()),
                        ("onEnd", json!(1), "completed")
                    );
                    if nth < 2 {
                        Err("busy".to_owned())
                    } else {
                        Ok(())
                    }
                }
            })
            .build(|_, _| async { Ok(Json::Null) })
            .unwrap(),
    );
    let run_id = world.start("tidy", "k", json!(1)).await;
    assert_eq!(tries.load(Ordering::SeqCst), 3);
    let end = world.engine.detail(&run_id).unwrap().steps.pop().unwrap();
    assert_eq!(
        (end.name.as_str(), end.status, end.attempts),
        ("onEnd", WorkflowStepStatus::Completed, 3.0)
    );
}

#[tokio::test]
async fn a_pool_lets_in_as_many_as_it_has_places_for_in_the_order_they_asked() {
    let world = World::new();
    world.engine.register(
        flow("deploy")
            .build(|run, _| async move {
                run.within("prod", 1, "ship", |run| async move {
                    run.wait("go", WaitOptions::default()).await?;
                    Ok(())
                })
                .await?;
                Ok(Json::Null)
            })
            .unwrap(),
    );
    let first = world.start("deploy", "1", Json::Null).await;
    let second = world.start("deploy", "2", Json::Null).await;
    let third = world.start("deploy", "3", Json::Null).await;
    assert_eq!(world.run(&first).detail.as_deref(), Some("go"));
    assert_eq!(world.run(&second).detail.as_deref(), Some("queue prod"));
    let queued = |run_id: &str| world.engine.detail(run_id).unwrap().steps[0].ahead;
    assert_eq!((queued(&second), queued(&third)), (Some(0.0), Some(1.0)));

    // A signal does not let a queued step in.
    let place = wait_address(&second, "@pool:prod:ship");
    assert_eq!(
        world
            .engine
            .signal(&place, Json::Null, SignalOptions::default())
            .unwrap(),
        Signalled::Kept
    );

    let go = |run_id: &str| {
        world
            .engine
            .signal(
                &wait_address(run_id, "go"),
                Json::Null,
                SignalOptions::default(),
            )
            .unwrap()
    };
    go(&first);
    world.engine.settled().await;
    assert_eq!(world.run(&first).status, WorkflowRunStatus::Completed);
    assert_eq!(world.run(&second).detail.as_deref(), Some("go"));
    assert_eq!(world.run(&third).detail.as_deref(), Some("queue prod"));

    // A cancelled run's place goes to the next in line.
    world.engine.cancel(&second, None, None).await.unwrap();
    world.engine.settled().await;
    assert_eq!(world.run(&third).detail.as_deref(), Some("go"));
    go(&third);
    world.engine.settled().await;
    assert_eq!(world.run(&third).status, WorkflowRunStatus::Completed);
}

#[tokio::test]
async fn a_paused_run_gives_up_its_place_and_takes_it_back_ahead_of_the_queue() {
    let world = World::new();
    let fail = Arc::new(AtomicU32::new(1));
    let failing = fail.clone();
    world.engine.register(
        flow("build")
            .concurrency(1)
            .build(move |run, payload| {
                let failing = failing.clone();
                async move {
                    run.step("work", |_| {
                        let fails = payload == json!("flaky") && failing.load(Ordering::SeqCst) > 0;
                        async move {
                            if fails {
                                Err("broke".to_owned())
                            } else {
                                Ok(())
                            }
                        }
                    })
                    .await?;
                    run.wait("go", WaitOptions::default()).await?;
                    Ok(Json::Null)
                }
            })
            .unwrap(),
    );
    let flaky = world.start("build", "1", json!("flaky")).await;
    assert_eq!(world.run(&flaky).status, WorkflowRunStatus::Paused);
    // Its place went to the run behind it.
    let steady = world.start("build", "2", json!("steady")).await;
    let queued = world.start("build", "3", json!("steady")).await;
    assert_eq!(world.run(&steady).detail.as_deref(), Some("go"));
    assert_eq!(
        world.run(&queued).detail.as_deref(),
        Some("queue workflow:build")
    );

    fail.store(0, Ordering::SeqCst);
    assert!(world.engine.resume(&flaky).unwrap());
    world.engine.settled().await;
    let run = world.run(&flaky);
    assert_eq!(
        (run.status, run.detail.as_deref()),
        (WorkflowRunStatus::Waiting, Some("queue workflow:build"))
    );

    world
        .engine
        .signal(
            &wait_address(&steady, "go"),
            Json::Null,
            SignalOptions::default(),
        )
        .unwrap();
    world.engine.settled().await;
    assert_eq!(world.run(&flaky).detail.as_deref(), Some("go"));
    assert_eq!(
        world.run(&queued).detail.as_deref(),
        Some("queue workflow:build")
    );
}

#[tokio::test]
async fn a_pool_inside_itself_is_a_mistake() {
    let world = World::new();
    world.engine.register(
        flow("nested")
            .build(|run, _| async move {
                run.within("p", 2, "outer", |run| async move {
                    run.within("p", 2, "inner", |_| async { Ok(()) }).await
                })
                .await?;
                Ok(Json::Null)
            })
            .unwrap(),
    );
    world.engine.register(
        flow("limitless")
            .build(
                |run, _| async move { run.within("p", 0, "x", |_| async { Ok(Json::Null) }).await },
            )
            .unwrap(),
    );
    let nested = world.run(&world.start("nested", "k", Json::Null).await);
    assert!(nested
        .detail
        .unwrap()
        .contains("inside another within(\"p\")"));
    let limitless = world.run(&world.start("limitless", "k", Json::Null).await);
    assert!(limitless
        .detail
        .unwrap()
        .contains("whole number of places of 1 or more"));
    assert!(flow("bad")
        .concurrency(0)
        .build(|_, _| async { Ok(Json::Null) })
        .is_err());
}

#[tokio::test]
async fn parts_done_side_by_side_all_finish_before_the_run_waits() {
    let world = World::new();
    world.engine.register(
        flow("fan")
            .build(|run, _| async move {
                let waits = run
                    .wait("slow", WaitOptions::default())
                    .map(|waited| waited.map(|_| 0));
                let works = run.step("fast", |_| async { Ok(1) });
                let both = all(vec![waits.boxed(), works.boxed()]).await?;
                Ok(json!(both))
            })
            .unwrap(),
    );
    let run_id = world.start("fan", "k", Json::Null).await;
    let steps = world.engine.detail(&run_id).unwrap().steps;
    assert_eq!(
        steps
            .iter()
            .find(|step| step.name == "fast")
            .unwrap()
            .status,
        WorkflowStepStatus::Completed
    );
    world
        .engine
        .signal(
            &wait_address(&run_id, "slow"),
            Json::Null,
            SignalOptions::default(),
        )
        .unwrap();
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).result, Some(json!([0, 1])));
}

#[tokio::test]
async fn a_schedule_starts_one_run_each_time_it_comes_due() {
    let world = World::new();
    world.engine.register(
        flow("tick")
            .trigger(every("10 minutes").unwrap())
            .build(|_, payload| async move { Ok(payload) })
            .unwrap(),
    );
    world.engine.sweep().await;
    assert!(world.engine.list(None).is_empty());
    world.advance(ChronoDuration::minutes(10));
    world.engine.sweep().await;
    world.engine.sweep().await;
    world.engine.settled().await;
    let runs = world.engine.list(None);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].result,
        Some(json!({ "scheduledAt": "2026-01-05T12:10:00.000Z" }))
    );
    world.advance(ChronoDuration::minutes(25));
    world.engine.sweep().await;
    world.engine.settled().await;
    assert_eq!(world.engine.list(None).len(), 2);
    assert_eq!(world.engine.summaries()[0].triggers.len(), 1);

    // A workflow no longer registered leaves no schedule behind.
    world.engine.unregister("tick");
    world.engine.sweep().await;
    assert!(world.engine.store().trigger_ids().is_empty());
}

#[tokio::test]
async fn a_hook_starts_runs_for_whoever_has_its_token() {
    let world = World::new();
    let key: crate::triggers::WebhookKey =
        Arc::new(|request| Ok(request.headers.get("x-delivery").cloned()));
    world.engine.register(
        flow("on push")
            .trigger(webhook("push", Some(key)))
            .build(|_, payload| async move { Ok(json!(payload["body"])) })
            .unwrap(),
    );
    let hook = world.engine.hooks().remove(0);
    assert_eq!(world.engine.hooks()[0].path, hook.path);
    let token = hook.path.rsplit('/').next().unwrap().to_owned();
    let id = hook_id("on push", "push");
    assert_eq!(hook.path, format!("/api/hooks/wf-on%2520push.push/{token}"));

    let request = |delivery: Option<&str>| WebhookRequest {
        method: "POST".into(),
        headers: delivery
            .map(|d| ("x-delivery".to_owned(), d.to_owned()))
            .into_iter()
            .collect(),
        query: String::new(),
        body: "{}".into(),
    };
    assert!(world
        .engine
        .hook_called(&id, "wrong", &request(None))
        .is_none());
    assert!(world
        .engine
        .hook_called("wf-other.push", &token, &request(None))
        .is_none());

    let first = world
        .engine
        .hook_called(&id, &token, &request(Some("d1")))
        .unwrap()
        .unwrap();
    let again = world
        .engine
        .hook_called(&id, &token, &request(Some("d1")))
        .unwrap()
        .unwrap();
    assert_eq!(
        (first.existing, again.existing, &first.run_id),
        (false, true, &again.run_id)
    );
    world.engine.settled().await;
    assert_eq!(world.run(&first.run_id).result, Some(json!("{}")));

    // Sixty runs a minute, and no more.
    for _ in 0..59 {
        world
            .engine
            .hook_called(&id, &token, &request(None))
            .unwrap()
            .unwrap();
    }
    let busy = world
        .engine
        .hook_called(&id, &token, &request(None))
        .unwrap()
        .unwrap_err();
    assert_eq!(busy, WorkflowError::HookBusy { hook: id.clone() });
    // A retry of a delivery already started is not counted.
    assert!(
        world
            .engine
            .hook_called(&id, &token, &request(Some("d1")))
            .unwrap()
            .unwrap()
            .existing
    );
    world.advance(ChronoDuration::seconds(61));
    assert!(world
        .engine
        .hook_called(&id, &token, &request(None))
        .unwrap()
        .is_ok());
    world.engine.settled().await;
}

#[derive(Default)]
struct FakeForge {
    issues: Mutex<Vec<OpenedItem>>,
    pull_request: Mutex<Option<PullRequestDetail>>,
}

#[async_trait]
impl WorkflowForge for FakeForge {
    async fn list_issues(&self, _: IssueQuery) -> Result<Vec<OpenedItem>, String> {
        Ok(self.issues.lock().unwrap().clone())
    }
    async fn list_pull_requests(&self, _: PullRequestQuery) -> Result<PullRequestPage, String> {
        Ok(PullRequestPage::default())
    }
    async fn read_pull_request(&self, _: &Json) -> Result<PullRequestDetail, String> {
        self.pull_request
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "gone".to_owned())
    }
}

fn issue(number: u32, created_at: &str) -> OpenedItem {
    let url = format!("https://forge.test/acme/app/issues/{number}");
    OpenedItem {
        url: url.clone(),
        created_at: created_at.to_owned(),
        updated_at: created_at.to_owned(),
        host: "forge.test".into(),
        repository: "acme/app".into(),
        payload: json!({ "number": number }),
        reference: Some(ReferenceNote {
            kind: "issue".into(),
            key: format!("forge.test/acme/app#{number}"),
            address: json!({ "number": number }),
            title: format!("Issue {number}"),
            url: Some(url),
            state: Some("open".into()),
        }),
    }
}

#[tokio::test]
async fn an_issue_opened_after_the_trigger_was_first_seen_starts_one_run() {
    let forge = Arc::new(FakeForge::default());
    let world = World::with(EngineOptions {
        forge: Some(forge.clone()),
        ..EngineOptions::default()
    });
    world.engine.register(
        flow("triage")
            .trigger(issues_opened("acme/app", None, None))
            .build(|_, payload| async move { Ok(payload) })
            .unwrap(),
    );
    forge
        .issues
        .lock()
        .unwrap()
        .push(issue(1, "2026-01-01T00:00:00.000Z"));
    world.engine.sweep().await;
    assert!(world.engine.list(None).is_empty());

    forge
        .issues
        .lock()
        .unwrap()
        .push(issue(2, "2026-01-05T12:00:30.000Z"));
    world.advance(ChronoDuration::minutes(1));
    world.engine.sweep().await;
    world.engine.sweep().await;
    world.engine.settled().await;
    let runs = world.engine.list(None);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].result, Some(json!({ "number": 2 })));
    let references = world.engine.detail(&runs[0].run_id).unwrap().references;
    assert_eq!(
        (references[0].title.as_str(), references[0].origin.as_str()),
        ("Issue 2", "trigger")
    );
    let about = RunFilter {
        subject: Some(SubjectFilter::Text(
            "https://forge.test/acme/app/issues/2".into(),
        )),
        ..RunFilter::default()
    };
    assert_eq!(world.engine.list_where(&about).len(), 1);
}

#[tokio::test]
async fn a_wait_on_a_pull_request_ends_when_its_checks_are_in() {
    let forge = Arc::new(FakeForge::default());
    let world = World::with(EngineOptions {
        forge: Some(forge.clone()),
        ..EngineOptions::default()
    });
    world.engine.register(
        flow("merge")
            .build(|run, _| async move {
                let watch =
                    json!({ "type": "pullRequest", "address": { "number": 4 }, "until": "checks" });
                let options = WaitOptions {
                    watch: Some(watch),
                    ..WaitOptions::default()
                };
                Ok(json!(run.wait("checks", options).await?.value()))
            })
            .unwrap(),
    );
    let detail = |checks: &[&str]| PullRequestDetail {
        state: "open".into(),
        checks: checks
            .iter()
            .map(|status| PullRequestCheck {
                status: (*status).into(),
                required: false,
                placeholder: false,
            })
            .collect(),
        mergeability: json!("mergeable"),
        url: "https://forge.test/pr/4".into(),
        reference: None,
    };
    let run_id = world.start("merge", "k", Json::Null).await;
    // No checks listed yet: perhaps none are coming, which two minutes tell.
    *forge.pull_request.lock().unwrap() = Some(detail(&[]));
    world.engine.sweep().await;
    world.advance(ChronoDuration::seconds(90));
    world.engine.sweep().await;
    *forge.pull_request.lock().unwrap() = Some(detail(&["pending"]));
    world.engine.sweep().await;
    world.engine.settled().await;
    assert_eq!(world.run(&run_id).status, WorkflowRunStatus::Waiting);
    *forge.pull_request.lock().unwrap() = Some(detail(&["success", "failure"]));
    world.engine.sweep().await;
    world.engine.settled().await;
    let result = world.run(&run_id).result.unwrap();
    assert_eq!(
        (result["checks"].as_str(), result["state"].as_str()),
        (Some("failing"), Some("open"))
    );
}

struct FakeAgents {
    interrupted: Mutex<Vec<String>>,
    turn: tokio::sync::Notify,
}

#[async_trait]
impl WorkflowAgents for FakeAgents {
    async fn interrupt(&self, turn: &TurnRef) -> Result<(), StopRefused> {
        self.interrupted
            .lock()
            .unwrap()
            .push(turn.thread_id.clone());
        Ok(())
    }
    async fn settle_turn(&self, watch: &Json) -> Result<Json, String> {
        self.turn.notified().await;
        Ok(json!({ "said": format!("done in {}", watch["threadId"].as_str().unwrap_or_default()) }))
    }
}

fn agent_flow() -> WorkflowDefinition {
    flow("agent")
        .build(|run, _| async move {
            let turn = TurnRef {
                thread_id: "thread-1".into(),
                environment: None,
                turn_id: Some("turn-1".into()),
            };
            let started = turn.clone();
            run.step("begin", move |step| {
                step.thread(&started);
                async { Ok(()) }
            })
            .await?;
            let options = WaitOptions {
                watch: Some(json!({ "type": "turn", "threadId": turn.thread_id })),
                kind: WorkflowStepKind::Agent,
                ..WaitOptions::default()
            };
            Ok(json!(run.wait("agent", options).await?.value()))
        })
        .unwrap()
}

#[tokio::test]
async fn a_wait_on_an_agents_turn_ends_with_the_turn() {
    let agents = Arc::new(FakeAgents {
        interrupted: Mutex::default(),
        turn: tokio::sync::Notify::new(),
    });
    let world = World::with(EngineOptions {
        agents: Some(agents.clone()),
        ..EngineOptions::default()
    });
    world.engine.register(agent_flow());
    let started = world.engine.start("agent", "k", Json::Null, None).unwrap();
    tokio::task::yield_now().await;
    while world.run(&started.run_id).detail.as_deref() != Some("agent agent") {
        tokio::task::yield_now().await;
    }
    agents.turn.notify_one();
    world.engine.settled().await;
    assert_eq!(
        world.run(&started.run_id).result,
        Some(json!({ "said": "done in thread-1" }))
    );
}

#[tokio::test]
async fn the_state_goes_on_in_another_process() {
    let world = World::new();
    let define = |done: Arc<AtomicU32>| {
        flow("long")
            .build(move |run, _| {
                let done = done.clone();
                async move {
                    let first: u32 = run
                        .step("first", |_| {
                            done.fetch_add(1, Ordering::SeqCst);
                            async { Ok(41) }
                        })
                        .await?;
                    let more = run.wait("more", WaitOptions::default()).await?.value();
                    Ok(json!(
                        first + more.and_then(|more| more.as_u64()).unwrap_or(0) as u32
                    ))
                }
            })
            .unwrap()
    };
    let done = Arc::new(AtomicU32::new(0));
    world.engine.register(define(done.clone()));
    let run_id = world.start("long", "k", Json::Null).await;
    let kept = world.engine.store().snapshot();
    let text = serde_json::to_string(&kept).unwrap();

    let store =
        WorkflowStore::restore(world.clock.clone(), serde_json::from_str(&text).unwrap()).unwrap();
    let engine = WorkflowEngine::new(store, EngineOptions::default());
    engine.register(define(done.clone()));
    engine.recover();
    engine.settled().await;
    assert_eq!(
        engine.store().run(&run_id).unwrap().status,
        WorkflowRunStatus::Waiting
    );
    engine
        .signal(
            &wait_address(&run_id, "more"),
            json!(1),
            SignalOptions::default(),
        )
        .unwrap();
    engine.settled().await;
    assert_eq!(engine.store().run(&run_id).unwrap().result, Some(json!(42)));
    assert_eq!(done.load(Ordering::SeqCst), 1);

    // A version no longer registered pauses its runs where they are.
    let unknown = WorkflowEngine::new(
        WorkflowStore::restore(world.clock.clone(), kept).unwrap(),
        EngineOptions::default(),
    );
    unknown.recover();
    unknown.settled().await;
    let run = unknown.store().run(&run_id).unwrap();
    assert_eq!((run.status, run.held), (WorkflowRunStatus::Paused, true));
    assert_eq!(
        run.detail.as_deref(),
        Some("Workflow long version 1 is not registered.")
    );
}

#[tokio::test]
async fn old_runs_lose_their_journals_and_skipped_ones_are_deleted_but_not_started_again() {
    let world = World::with(EngineOptions {
        skipped_runs_kept: 1,
        ..EngineOptions::default()
    });
    world.engine.register(
        flow("picky")
            .build(|_, _| async { Err::<Json, _>(skip("not mine")) })
            .unwrap(),
    );
    let first = world.start("picky", "1", Json::Null).await;
    world.advance(ChronoDuration::seconds(1));
    let second = world.start("picky", "2", Json::Null).await;
    world.advance(ChronoDuration::minutes(61));
    world.engine.sweep().await;
    world.engine.sweep().await;
    assert!(world.engine.store().run(&first).is_none());
    assert!(world
        .engine
        .store()
        .run(&second)
        .unwrap()
        .engine_pruned_at
        .is_some());
    let again = world.engine.start("picky", "1", Json::Null, None).unwrap();
    assert_eq!(
        again,
        Started {
            run_id: first,
            existing: true
        }
    );
    assert_eq!(world.engine.list(None).len(), 1);
}
