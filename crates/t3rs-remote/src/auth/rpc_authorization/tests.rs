use serde_json::{json, Value};
use t3rs_contracts::{ORCHESTRATION_V2_WS_METHODS_JSON, WS_METHODS_JSON};

use super::*;
use crate::auth::scopes::{administrative_client_scopes, standard_client_scopes};

struct SignOutWord;

impl ProviderSignOutPolicy for SignOutWord {
    fn is_provider_sign_out_prompt(&self, text: &str, attachments: &[Value]) -> bool {
        text.trim() == "/logout" && attachments.is_empty()
    }
}

fn scopes(method: &str, payload: Value) -> Vec<Scope> {
    required_scopes_for_rpc_call(method, &payload, &SignOutWord).unwrap()
}

fn all_methods() -> Vec<String> {
    [WS_METHODS_JSON, ORCHESTRATION_V2_WS_METHODS_JSON]
        .into_iter()
        .flat_map(|source| {
            serde_json::from_str::<std::collections::BTreeMap<String, String>>(source)
                .unwrap()
                .into_values()
        })
        .collect()
}

#[test]
fn every_contract_method_declares_a_scope_and_the_table_is_sorted() {
    for method in all_methods() {
        assert!(required_scope_for_rpc_method(&method).is_ok(), "{method}");
    }
    assert!(table::SERVER_DECLARED_RPC_SCOPES
        .windows(2)
        .all(|pair| pair[0].0 < pair[1].0));
    let known = all_methods();
    for (method, scope) in table::SERVER_DECLARED_RPC_SCOPES {
        assert!(
            known.iter().any(|name| name == method),
            "{method} is not a contract method"
        );
        assert!(scope.is_known());
    }
}

#[test]
fn unknown_methods_fail_closed() {
    assert_eq!(
        required_scope_for_rpc_method("server.selfDestruct"),
        Err(RpcAuthorizationError::UndeclaredMethod(
            "server.selfDestruct".into()
        ))
    );
    let everything = administrative_client_scopes();
    assert!(matches!(
        authorize_rpc_call(&everything, "toString", &Value::Null, &SignOutWord),
        Err(RpcAuthorizationError::UndeclaredMethod(_))
    ));
}

#[test]
fn the_first_missing_scope_is_reported() {
    let granted = [Scope::OrchestrationRead];
    assert_eq!(
        authorize_rpc_call(&granted, "server.getConfig", &Value::Null, &SignOutWord),
        Ok(())
    );
    assert_eq!(
        authorize_rpc_call(&granted, "terminal.write", &Value::Null, &SignOutWord),
        Err(RpcAuthorizationError::MissingScope(Scope::TerminalOperate))
    );
    assert_eq!(
        authorize_rpc_call(
            &granted,
            "server.retryResourceTelemetry",
            &Value::Null,
            &SignOutWord
        ),
        Err(RpcAuthorizationError::MissingScope(
            Scope::EnvironmentMaintain
        ))
    );
    assert_eq!(
        authorize_rpc_call(
            &standard_client_scopes(),
            "orchestration.dispatchCommand",
            &json!({"type":"thread.stop"}),
            &SignOutWord
        ),
        Ok(())
    );
}

#[test]
fn denials_name_a_legacy_scope_older_clients_can_decode() {
    let error = rpc_authorization_error(&Scope::FilesystemWrite);
    assert_eq!(error.required_scope, Scope::OrchestrationOperate);
    assert_eq!(
        error.required_permission.as_deref(),
        Some("filesystem:write")
    );
    assert_eq!(
        error.message,
        "The authenticated token is missing required scope: filesystem:write."
    );
    assert_eq!(
        auth_scope_required_response(&Scope::RelayConfigure).0,
        Scope::RelayWrite
    );
    assert_eq!(
        auth_scope_required_response(&Scope::TerminalRead).0,
        Scope::TerminalOperate
    );
    assert_eq!(
        auth_scope_required_response(&Scope::AccessRead).0,
        Scope::AccessRead
    );
}

#[test]
fn asset_urls_for_files_need_filesystem_read() {
    for tag in ["workspace-file", "media-file", "draft-workspace-file"] {
        assert_eq!(
            scopes("assets.createUrl", json!({"resource": {"_tag": tag}})),
            vec![Scope::FilesystemRead]
        );
    }
    let icon = |app: &str| json!({"resource": {"_tag": "native-app-icon", "app": {"_tag": app}}});
    assert_eq!(
        scopes("assets.createUrl", icon("app-path")),
        vec![Scope::FilesystemRead]
    );
    assert_eq!(
        scopes("assets.createUrl", icon("bundle-id")),
        vec![Scope::OrchestrationRead]
    );
    assert_eq!(
        scopes(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment"}})
        ),
        vec![Scope::OrchestrationRead]
    );
    assert!(matches!(
        required_scopes_for_rpc_call("assets.createUrl", &json!({}), &SignOutWord),
        Err(RpcAuthorizationError::MalformedPayload(_))
    ));
}

#[test]
fn settings_patches_are_scoped_by_what_they_touch() {
    let update = |patch: Value| scopes("server.updateSettings", json!({ "patch": patch }));
    assert_eq!(update(json!({})), vec![Scope::SettingsWrite]);
    assert_eq!(
        update(json!({"enableAssistantStreaming": true})),
        vec![Scope::SettingsWrite]
    );
    assert_eq!(
        update(json!({"providers": {}})),
        vec![Scope::ProvidersManage]
    );
    assert_eq!(
        update(json!({"enablePreviewTunnel": true})),
        vec![Scope::AccessWrite]
    );
    assert_eq!(
        update(json!({"theme": "dark", "mcpServers": {}, "requireConnectDeviceApproval": true})),
        vec![
            Scope::SettingsWrite,
            Scope::ProvidersManage,
            Scope::AccessWrite
        ]
    );
    // A secret reference anywhere is provider authority.
    assert_eq!(
        update(
            json!({"observability": {"token": {"provider": "1Password", "reference": "op://x"}}})
        ),
        vec![Scope::SettingsWrite, Scope::ProvidersManage]
    );
    // Removing a secret provider also clears settings that read from it.
    assert_eq!(
        update(json!({"secretProviders": {"op": null}})),
        vec![Scope::SettingsWrite, Scope::ProvidersManage]
    );
    assert_eq!(
        update(
            json!({"projectSettingsOverrides": {"p": {"mcpServers": {"s": {"transport": {}}}}}})
        ),
        vec![Scope::SettingsWrite, Scope::ProvidersManage]
    );
    assert_eq!(
        update(
            json!({"projectSettingsOverrides": {"p": {"mcpServers": {"s": {"enabled": false}}}}})
        ),
        vec![Scope::SettingsWrite]
    );
    // Saving a script is choosing a command for the host to run.
    assert_eq!(
        update(json!({"defaultProjectScripts": []})),
        vec![Scope::SettingsWrite, Scope::OrchestrationOperate]
    );
    assert_eq!(
        update(json!({"projectScriptOverrides": {"p": null}})),
        vec![Scope::SettingsWrite]
    );
    assert_eq!(
        update(json!({"projectScriptOverrides": {"p": []}})),
        vec![Scope::SettingsWrite, Scope::OrchestrationOperate]
    );

    let with_mutation = |patch: Value| {
        scopes(
            "server.updateSettings",
            json!({"patch": patch, "providerInstanceMutation": {}}),
        )
    };
    assert_eq!(with_mutation(json!({})), vec![Scope::ProvidersManage]);
    assert_eq!(
        with_mutation(json!({"theme": "dark"})),
        vec![Scope::SettingsWrite, Scope::ProvidersManage]
    );
    assert!(
        required_scopes_for_rpc_call("server.updateSettings", &json!({}), &SignOutWord).is_err()
    );
}

#[test]
fn project_mutations_with_scripts_need_settings_authority() {
    assert_eq!(
        scopes("projects.mutate", json!({"type": "project.update"})),
        vec![Scope::OrchestrationOperate]
    );
    assert_eq!(
        scopes(
            "projects.mutate",
            json!({"type": "project.delete", "scripts": []})
        ),
        vec![Scope::OrchestrationOperate]
    );
    assert_eq!(
        scopes(
            "projects.mutate",
            json!({"type": "project.update", "scripts": []})
        ),
        vec![Scope::OrchestrationOperate, Scope::SettingsWrite]
    );
    assert!(required_scopes_for_rpc_call("projects.mutate", &json!({}), &SignOutWord).is_err());
}

#[test]
fn secret_references_raise_the_bar() {
    let reference = json!({"provider": "vault", "reference": "kv/token"});
    for method in [
        "device.simlockIdentity",
        "device.easAccount",
        "server.listTextGeneratorModels",
    ] {
        assert_eq!(
            scopes(method, json!({"nested": [reference.clone()]})),
            vec![Scope::SettingsWrite, Scope::ProvidersManage]
        );
        assert_eq!(
            scopes(method, json!({"token": "literal"})),
            vec![Scope::SettingsWrite]
        );
    }
    assert_eq!(
        scopes(
            "secrets.answerRequest",
            json!({"answer": {"type": "reference"}})
        ),
        vec![Scope::OrchestrationOperate, Scope::ProvidersManage]
    );
    assert_eq!(
        scopes(
            "secrets.answerRequest",
            json!({"answer": {"type": "value"}})
        ),
        vec![Scope::OrchestrationOperate]
    );
    assert!(!contains_secret_reference(
        &json!({"provider": "-bad", "reference": "x"})
    ));
    assert!(!contains_secret_reference(
        &json!({"provider": "ok", "reference": "two\nlines"})
    ));
    assert!(!contains_secret_reference(&json!("provider")));
}

#[test]
fn client_guarded_methods_use_payload_rules() {
    assert_eq!(
        scopes(
            "git.preparePullRequestThread",
            json!({"mode": "local", "threadId": "t"})
        ),
        vec![Scope::SourceControlWrite]
    );
    assert_eq!(
        scopes(
            "git.preparePullRequestThread",
            json!({"mode": "worktree", "threadId": "t"})
        ),
        vec![Scope::SourceControlWrite, Scope::OrchestrationOperate]
    );
    assert_eq!(
        scopes(
            "git.runStackedAction",
            json!({"action": "commit", "threadId": "t"})
        ),
        vec![Scope::SourceControlWrite]
    );
    assert_eq!(
        scopes(
            "git.runStackedAction",
            json!({"action": "commit_push_pr", "threadId": "t"})
        ),
        vec![Scope::SourceControlWrite, Scope::OrchestrationRead]
    );
    assert_eq!(
        scopes("guestShare.create", Value::Null),
        vec![Scope::AccessWrite, Scope::OrchestrationRead]
    );
    assert_eq!(
        scopes("server.checkSecretSource", Value::Null),
        vec![Scope::SettingsWrite, Scope::ProvidersManage]
    );
    // Handing out access takes holding it.
    let pair = scopes("peerLinks.pairLink", json!({"access": "read-only"}));
    assert_eq!(pair[0], Scope::AccessWrite);
    assert!(pair.contains(&Scope::OrchestrationRead));
    assert!(required_scopes_for_rpc_call(
        "peerLinks.pairLink",
        &json!({"access": "root"}),
        &SignOutWord
    )
    .is_err());
}

#[test]
fn provider_sign_out_prompts_need_provider_authority() {
    let dispatch = |command: Value| scopes("orchestration.dispatchCommand", command);
    let both = vec![Scope::OrchestrationOperate, Scope::ProvidersManage];
    assert_eq!(
        dispatch(json!({"type": "message.dispatch", "text": "/logout", "attachments": []})),
        both
    );
    assert_eq!(
        dispatch(json!({"type": "message.dispatch", "text": "hello"})),
        vec![Scope::OrchestrationOperate]
    );
    assert_eq!(
        dispatch(json!({"type": "queued-run.edit", "text": "/logout"})),
        vec![Scope::OrchestrationOperate]
    );
    assert_eq!(
        dispatch(json!({"type": "queued-run.edit", "text": "/logout", "attachments": []})),
        both
    );
    assert_eq!(
        dispatch(json!({"type": "delegated_task.request", "task": "/logout"})),
        both
    );
    assert_eq!(
        scopes(
            "orchestration.launchThread",
            json!({"initialMessage": {"text": "/logout"}})
        ),
        both
    );
    assert_eq!(
        scopes("orchestration.launchThread", json!({})),
        vec![Scope::OrchestrationOperate]
    );
}

#[test]
fn device_list_retries_need_operate() {
    assert_eq!(
        required_scope_for_device_list(&json!({})),
        Scope::OrchestrationRead
    );
    assert_eq!(
        required_scope_for_device_list(&json!({"retryHostId": ""})),
        Scope::OrchestrationRead
    );
    assert_eq!(
        required_scope_for_device_list(&json!({"retryHostId": "h"})),
        Scope::OrchestrationOperate
    );
    assert_eq!(
        required_scope_for_device_list(&json!({"updateTool": true})),
        Scope::OrchestrationOperate
    );
}
