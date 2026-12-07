use std::collections::BTreeSet;

use serde_json::json;
use t3rs_contracts::rpc::methods;
use t3rs_contracts::*;

#[test]
fn identifiers_trim_and_reject_blank() {
    let id: ThreadId = serde_json::from_value(json!("  thread-1 ")).unwrap();
    assert_eq!(id.as_str(), "thread-1");
    assert!(serde_json::from_value::<ThreadId>(json!("   ")).is_err());
    assert_eq!(serde_json::to_value(&id).unwrap(), json!("thread-1"));
}

#[test]
fn string_enums_keep_unknown_values() {
    let mode: RuntimeMode = serde_json::from_value(json!("some-future-mode")).unwrap();
    assert!(!mode.is_known());
    assert_eq!(
        serde_json::to_value(&mode).unwrap(),
        json!("some-future-mode")
    );
}

#[test]
fn commands_round_trip_by_type_tag() {
    let wire = json!({
        "type": "thread.stop",
        "commandId": "cmd-1",
        "threadId": "thread-1",
        "reason": "user",
    });
    let command: OrchestrationV2Command = serde_json::from_value(wire.clone()).unwrap();
    let OrchestrationV2Command::ThreadStop(stop) = &command else {
        panic!("expected thread.stop, got {command:?}");
    };
    assert_eq!(stop.reason.as_deref(), Some("user"));
    assert_eq!(serde_json::to_value(&command).unwrap(), wire);
    assert!(serde_json::from_value::<OrchestrationV2Command>(json!({"type": "nope"})).is_err());
}

#[test]
fn effect_option_and_void_use_upstream_encoding() {
    assert_eq!(
        serde_json::to_value(EffectOption::Some { value: 5 }).unwrap(),
        json!({"_tag": "Some", "value": 5})
    );
    assert_eq!(
        serde_json::to_value(EffectOption::<u8>::None).unwrap(),
        json!({"_tag": "None"})
    );
    assert_eq!(serde_json::to_value(Void).unwrap(), json!(null));
    assert!(serde_json::from_value::<Void>(json!("x")).is_err());
}

#[test]
fn rpc_inventory_is_complete_and_consistent() {
    assert_eq!(WS_RPCS.len(), 274);
    let names: BTreeSet<_> = WS_RPCS.iter().map(|rpc| rpc.method).collect();
    assert_eq!(names.len(), WS_RPCS.len());
    assert_eq!(WsRpcMethod::KNOWN.len(), WS_RPCS.len());
    for rpc in WS_RPCS {
        assert!(WsRpcMethod::from(rpc.method).is_known(), "{}", rpc.method);
    }
    assert!(names.contains(ws_methods::TERMINAL_OPEN));
    assert_eq!(
        <methods::TerminalOpen as RpcDefinition>::METHOD,
        "terminal.open"
    );
    assert!(WS_RPCS.iter().any(|rpc| rpc.stream));
}
