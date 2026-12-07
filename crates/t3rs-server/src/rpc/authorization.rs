//! Scope authorization for websocket RPCs.
//!
//! Every method has a declared scope; a method without one fails closed.
//! Some calls need more than the declared scope depending on their payload.
//! Payloads are inspected as JSON, before a handler decodes them, and every
//! ambiguous shape resolves to the stricter requirement.

use serde_json::{Map, Value};
use t3rs_contracts::{AuthEnvironmentScope as Scope, EnvironmentAuthorizationError};

use super::scope_table::RPC_REQUIRED_SCOPES;

/// A method with no declared scope. Such a method is never served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("RPC method {method} has no declared authorization scope.")]
pub struct UndeclaredRpcScope {
    pub method: String,
}

/// The declared scope of a method.
pub fn required_scope_for_rpc_method(method: &str) -> Result<Scope, UndeclaredRpcScope> {
    RPC_REQUIRED_SCOPES
        .binary_search_by(|(name, _)| (*name).cmp(method))
        .map(|index| RPC_REQUIRED_SCOPES[index].1.clone())
        .map_err(|_| UndeclaredRpcScope {
            method: method.to_owned(),
        })
}

/// The scope reported to clients that only know the original scope enum.
pub fn legacy_required_scope(required: &Scope) -> Scope {
    match required {
        Scope::RelayConfigure => Scope::RelayWrite,
        Scope::FilesystemRead | Scope::DiagnosticsRead => Scope::OrchestrationRead,
        Scope::SettingsWrite
        | Scope::ProvidersManage
        | Scope::EnvironmentMaintain
        | Scope::PreviewOperate
        | Scope::SourceControlWrite
        | Scope::FilesystemWrite => Scope::OrchestrationOperate,
        Scope::TerminalRead => Scope::TerminalOperate,
        other => other.clone(),
    }
}

/// The typed failure sent when a session lacks `required`.
pub fn rpc_authorization_error(required: &Scope) -> EnvironmentAuthorizationError {
    EnvironmentAuthorizationError {
        tag: Default::default(),
        message: format!("The authenticated token is missing required scope: {required}."),
        required_scope: legacy_required_scope(required),
        required_permission: Some(required.as_str().to_owned()),
    }
}

fn is_secret_reference(map: &Map<String, Value>) -> bool {
    let text = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    text("provider") && text("reference")
}

/// Whether a secret reference appears anywhere in `value`.
pub fn contains_secret_reference(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            is_secret_reference(map) || map.values().any(contains_secret_reference)
        }
        Value::Array(items) => items.iter().any(contains_secret_reference),
        _ => false,
    }
}

fn object<'a>(value: Option<&'a Value>) -> Option<&'a Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn carries_project_scripts(patch: &Map<String, Value>) -> bool {
    patch.contains_key("defaultProjectScripts")
        || object(patch.get("projectScriptOverrides"))
            .is_some_and(|o| o.values().any(|v| !v.is_null()))
        || object(patch.get("projectSettingsOverrides"))
            .is_some_and(|o| o.values().any(|v| v.get("defaultProjectScripts").is_some()))
}

/// Scopes needed to apply a server settings patch.
pub fn required_scopes_for_server_settings_patch(patch: &Value) -> Vec<Scope> {
    let empty = Map::new();
    let patch_map = patch.as_object().unwrap_or(&empty);
    let (mut providers, mut settings, mut access) = (false, false, false);
    for key in patch_map.keys() {
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => access = true,
            // A server is a command run for every agent, like a provider binary.
            "providers" | "providerInstances" | "usageLimitSources" | "textGenerators"
            | "secretProviders" | "mcpServers" => providers = true,
            _ => settings = true,
        }
    }
    // A reference can name any secret the store holds; choosing where one goes is provider authority.
    if contains_secret_reference(patch) {
        providers = true;
    }
    // Removing a secret provider also clears the settings fields that read from it.
    if object(patch_map.get("secretProviders")).is_some_and(|o| o.values().any(Value::is_null)) {
        settings = true;
    }
    // A project's own server is a command too. Switching an inherited one on or off is a setting.
    if object(patch_map.get("projectSettingsOverrides")).is_some_and(|overrides| {
        overrides.values().any(|entry| {
            object(entry.get("mcpServers")).is_some_and(|servers| {
                servers
                    .values()
                    .any(|server| server.get("transport").is_some())
            })
        })
    }) {
        providers = true;
    }
    let mut scopes = Vec::new();
    if settings || (!providers && !access) {
        scopes.push(Scope::SettingsWrite);
    }
    if providers {
        scopes.push(Scope::ProvidersManage);
    }
    if access {
        scopes.push(Scope::AccessWrite);
    }
    // Saving a script is choosing a command for the host to run, wherever the patch carries it.
    if carries_project_scripts(patch_map) {
        scopes.push(Scope::OrchestrationOperate);
    }
    scopes
}

fn push_unique(scopes: &mut Vec<Scope>, scope: Scope) {
    if !scopes.contains(&scope) {
        scopes.push(scope);
    }
}

/// Host-executed project scripts require settings authority on top of operate.
pub fn required_scopes_for_project_mutation(mutation: &Value) -> Vec<Scope> {
    let is_delete = mutation.get("type").and_then(Value::as_str) == Some("project.delete");
    let Some(scripts) = mutation.get("scripts").filter(|_| !is_delete) else {
        return vec![Scope::OrchestrationOperate];
    };
    let mut scopes = vec![Scope::OrchestrationOperate];
    let patch = Value::Object(Map::from_iter([(
        "defaultProjectScripts".to_owned(),
        scripts.clone(),
    )]));
    for scope in required_scopes_for_server_settings_patch(&patch) {
        push_unique(&mut scopes, scope);
    }
    scopes
}

fn required_scopes_for_settings_update(payload: &Value) -> Vec<Scope> {
    let patch = payload
        .get("patch")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let scopes = required_scopes_for_server_settings_patch(&patch);
    if payload.get("providerInstanceMutation").is_none() {
        return scopes;
    }
    if patch.as_object().is_none_or(Map::is_empty) {
        return vec![Scope::ProvidersManage];
    }
    let mut scopes = scopes;
    push_unique(&mut scopes, Scope::ProvidersManage);
    scopes
}

/// The scopes an agent session gets for an access level.
pub fn mcp_client_scopes(access: &str) -> Vec<Scope> {
    match access {
        "read-only" => vec![Scope::OrchestrationRead],
        "full-access" => vec![
            Scope::OrchestrationRead,
            Scope::OrchestrationOperate,
            Scope::SettingsWrite,
            Scope::SourceControlWrite,
        ],
        _ => vec![Scope::OrchestrationRead, Scope::OrchestrationOperate],
    }
}

fn client_guarded_scope(method: &str) -> Option<Scope> {
    use std::sync::OnceLock;
    static GUARDED: OnceLock<Map<String, Value>> = OnceLock::new();
    GUARDED
        .get_or_init(|| {
            serde_json::from_str(t3rs_contracts::CLIENT_GUARDED_RPC_SCOPES_JSON)
                .expect("generated guarded scope table is valid JSON")
        })
        .get(method)
        .and_then(Value::as_str)
        .map(Scope::from)
}

/// The client-enforced requirement; the server enforces it as well.
pub fn client_rpc_required_scopes(method: &str, input: &Value) -> Vec<Scope> {
    let has = |key: &str| input.get(key).is_some_and(|v| !v.is_null());
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    match method {
        "git.preparePullRequestThread" if text("mode") == Some("worktree") && has("threadId") => {
            return vec![Scope::SourceControlWrite, Scope::OrchestrationOperate];
        }
        "git.runStackedAction"
            if has("threadId")
                && matches!(text("action"), Some("create_pr" | "commit_push_pr")) =>
        {
            return vec![Scope::SourceControlWrite, Scope::OrchestrationRead];
        }
        // Handing out access takes holding it: the caller gets back a credential it can spend itself.
        "peerLinks.pairLink" if !input.is_null() => {
            let mut scopes = vec![Scope::AccessWrite];
            // An unreadable level is held to the widest one.
            scopes.extend(mcp_client_scopes(text("access").unwrap_or("full-access")));
            return scopes;
        }
        "guestShare.create" => return vec![Scope::AccessWrite, Scope::OrchestrationRead],
        // Checking a secret source resolves a caller-named reference and applies it to providers.
        "server.checkSecretSource" => return vec![Scope::SettingsWrite, Scope::ProvidersManage],
        _ => {}
    }
    client_guarded_scope(method).into_iter().collect()
}

/// A message that signs a provider account out at turn start. With
/// attachments the same text is an ordinary prompt.
pub fn is_provider_sign_out_prompt(text: &str, attachment_count: usize) -> bool {
    attachment_count == 0 && text.trim().eq_ignore_ascii_case("/logout")
}

fn attachment_count(value: Option<&Value>) -> usize {
    value.and_then(Value::as_array).map_or(0, Vec::len)
}

fn message_signs_out(message: &Value) -> bool {
    message
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| {
            is_provider_sign_out_prompt(text, attachment_count(message.get("attachments")))
        })
}

fn sends_provider_sign_out_prompt(method: &str, payload: &Value) -> bool {
    if method == "orchestration.launchThread" {
        return payload.get("initialMessage").is_some_and(message_signs_out);
    }
    if method != "orchestration.dispatchCommand" {
        return false;
    }
    match payload.get("type").and_then(Value::as_str) {
        Some("message.dispatch") => message_signs_out(payload),
        // An edit that omits attachments keeps the queued ones, which a
        // payload cannot show; command intake decides that case.
        Some("queued-run.edit") => {
            payload.get("attachments").is_some() && message_signs_out(payload)
        }
        Some("delegated_task.request") => payload
            .get("task")
            .and_then(Value::as_str)
            .is_some_and(|task| is_provider_sign_out_prompt(task, 0)),
        _ => false,
    }
}

/// Every scope a call needs, given its payload.
pub fn required_scopes_for_rpc_call(
    method: &str,
    payload: &Value,
) -> Result<Vec<Scope>, UndeclaredRpcScope> {
    // Fail closed before any payload rule can grant a narrower requirement.
    let declared = required_scope_for_rpc_method(method)?;
    match method {
        "server.retryResourceTelemetry" => {
            return Ok(vec![Scope::EnvironmentMaintain, Scope::DiagnosticsRead])
        }
        "assets.createUrl" => {
            let resource = payload.get("resource");
            let tag = resource.and_then(|r| r.get("_tag")).and_then(Value::as_str);
            let reads_files = match tag {
                Some("workspace-file" | "media-file" | "draft-workspace-file") => true,
                Some("native-app-icon") => {
                    resource
                        .and_then(|r| r.get("app"))
                        .and_then(|a| a.get("_tag"))
                        .and_then(Value::as_str)
                        == Some("app-path")
                }
                _ => false,
            };
            return Ok(vec![if reads_files {
                Scope::FilesystemRead
            } else {
                Scope::OrchestrationRead
            }]);
        }
        "server.updateSettings" => return Ok(required_scopes_for_settings_update(payload)),
        // These send the credential they are given to a URL the caller names, as a saved setting would.
        "device.simlockIdentity" | "device.easAccount" | "server.listTextGeneratorModels"
            if contains_secret_reference(payload) =>
        {
            return Ok(vec![Scope::SettingsWrite, Scope::ProvidersManage]);
        }
        // A reference answer has the server read a secret the caller names.
        "secrets.answerRequest"
            if payload
                .get("answer")
                .and_then(|a| a.get("type"))
                .and_then(Value::as_str)
                == Some("reference") =>
        {
            return Ok(vec![Scope::OrchestrationOperate, Scope::ProvidersManage]);
        }
        "projects.mutate" => return Ok(required_scopes_for_project_mutation(payload)),
        _ => {}
    }
    let guarded = client_rpc_required_scopes(method, payload);
    let mut scopes = if guarded.is_empty() {
        vec![declared]
    } else {
        guarded
    };
    if sends_provider_sign_out_prompt(method, payload) {
        scopes.push(Scope::ProvidersManage);
    }
    Ok(scopes)
}

/// Retrying can install or restart tools even though ordinary listing is readable.
pub fn required_scope_for_device_list(input: &Value) -> Scope {
    let truthy = |key: &str| match input.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    if truthy("retryHostId") || truthy("updateTool") {
        Scope::OrchestrationOperate
    } else {
        Scope::OrchestrationRead
    }
}

/// Why a call was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AuthorizationFailure {
    /// A typed error the client can show.
    #[error("{}", .0.message)]
    MissingScope(EnvironmentAuthorizationError),
    /// A server defect: the method is not in the scope table.
    #[error(transparent)]
    Undeclared(#[from] UndeclaredRpcScope),
}

/// The scopes a connection's session holds.
#[derive(Debug, Clone, Default)]
pub struct RpcAuthorizer {
    scopes: Vec<Scope>,
}

impl RpcAuthorizer {
    pub fn new(scopes: impl IntoIterator<Item = Scope>) -> Self {
        Self {
            scopes: scopes.into_iter().collect(),
        }
    }

    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    /// Refuses the call when the session lacks any scope it needs.
    pub fn authorize(&self, method: &str, payload: &Value) -> Result<(), AuthorizationFailure> {
        let required = required_scopes_for_rpc_call(method, payload)?;
        match required.iter().find(|scope| !self.scopes.contains(scope)) {
            Some(missing) => Err(AuthorizationFailure::MissingScope(rpc_authorization_error(
                missing,
            ))),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use t3rs_contracts::WS_RPCS;

    #[test]
    fn scope_table_is_sorted_and_covers_every_rpc() {
        assert!(RPC_REQUIRED_SCOPES
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(RPC_REQUIRED_SCOPES.len(), WS_RPCS.len());
        for rpc in WS_RPCS {
            let scope = required_scope_for_rpc_method(rpc.method).unwrap();
            assert!(scope.is_known(), "{}", rpc.method);
        }
    }

    #[test]
    fn guarded_scopes_agree_with_the_server_table() {
        let guarded: Map<String, Value> =
            serde_json::from_str(t3rs_contracts::CLIENT_GUARDED_RPC_SCOPES_JSON).unwrap();
        for (method, scope) in guarded {
            assert_eq!(
                required_scope_for_rpc_method(&method).unwrap().as_str(),
                scope.as_str().unwrap()
            );
        }
    }

    #[test]
    fn unknown_methods_fail_closed() {
        let error = required_scopes_for_rpc_call("server.nope", &Value::Null).unwrap_err();
        assert_eq!(
            error.to_string(),
            "RPC method server.nope has no declared authorization scope."
        );
        assert!(matches!(
            RpcAuthorizer::new(Scope::KNOWN.iter().map(|s| Scope::from(*s)))
                .authorize("nope", &Value::Null),
            Err(AuthorizationFailure::Undeclared(_))
        ));
    }

    #[test]
    fn missing_scope_reports_legacy_and_precise_scope() {
        let authorizer = RpcAuthorizer::new([Scope::OrchestrationRead]);
        let Err(AuthorizationFailure::MissingScope(error)) = authorizer.authorize(
            "server.updateSettings",
            &json!({"patch":{"enablePreviewTunnel":true}}),
        ) else {
            panic!()
        };
        assert_eq!(error.required_scope, Scope::AccessWrite);
        assert_eq!(error.required_permission.as_deref(), Some("access:write"));
        assert_eq!(
            error.message,
            "The authenticated token is missing required scope: access:write."
        );
        assert_eq!(
            legacy_required_scope(&Scope::RelayConfigure),
            Scope::RelayWrite
        );
        assert_eq!(
            legacy_required_scope(&Scope::FilesystemRead),
            Scope::OrchestrationRead
        );
        assert_eq!(
            legacy_required_scope(&Scope::TerminalRead),
            Scope::TerminalOperate
        );
    }

    #[test]
    fn settings_patch_scopes() {
        let scopes = |patch: Value| required_scopes_for_server_settings_patch(&patch);
        assert_eq!(scopes(json!({})), vec![Scope::SettingsWrite]);
        assert_eq!(
            scopes(json!({"providers":{}})),
            vec![Scope::ProvidersManage]
        );
        assert_eq!(
            scopes(json!({"enablePreviewTunnel":true})),
            vec![Scope::AccessWrite]
        );
        assert_eq!(
            scopes(json!({"theme":"x","mcpServers":{}, "requireConnectDeviceApproval":false})),
            vec![
                Scope::SettingsWrite,
                Scope::ProvidersManage,
                Scope::AccessWrite
            ]
        );
        assert_eq!(
            scopes(json!({"secretProviders":{"op":null}})),
            vec![Scope::SettingsWrite, Scope::ProvidersManage]
        );
        assert_eq!(
            scopes(json!({"otlpToken":{"provider":"op","reference":"a/b"}})),
            vec![Scope::SettingsWrite, Scope::ProvidersManage]
        );
        assert_eq!(
            scopes(json!({"defaultProjectScripts":[]})),
            vec![Scope::SettingsWrite, Scope::OrchestrationOperate]
        );
        assert_eq!(
            scopes(json!({"projectSettingsOverrides":{"p":{"mcpServers":{"s":{"transport":{}}}}}})),
            vec![Scope::SettingsWrite, Scope::ProvidersManage]
        );
        assert_eq!(
            scopes(
                json!({"projectSettingsOverrides":{"p":{"mcpServers":{"s":{"enabled":false}}}}})
            ),
            vec![Scope::SettingsWrite]
        );
    }

    #[test]
    fn settings_update_with_instance_mutation() {
        let call = |payload: Value| {
            required_scopes_for_rpc_call("server.updateSettings", &payload).unwrap()
        };
        assert_eq!(
            call(json!({"patch":{}, "providerInstanceMutation":{}})),
            vec![Scope::ProvidersManage]
        );
        assert_eq!(
            call(json!({"patch":{"theme":"x"}, "providerInstanceMutation":{}})),
            vec![Scope::SettingsWrite, Scope::ProvidersManage]
        );
    }

    #[test]
    fn project_mutation_scopes() {
        let call =
            |payload: Value| required_scopes_for_rpc_call("projects.mutate", &payload).unwrap();
        assert_eq!(
            call(json!({"type":"project.delete","scripts":[]})),
            vec![Scope::OrchestrationOperate]
        );
        assert_eq!(
            call(json!({"type":"project.update"})),
            vec![Scope::OrchestrationOperate]
        );
        assert_eq!(
            call(json!({"type":"project.update","scripts":[]})),
            vec![Scope::OrchestrationOperate, Scope::SettingsWrite]
        );
    }

    #[test]
    fn payload_dependent_scopes() {
        let call =
            |method: &str, payload: Value| required_scopes_for_rpc_call(method, &payload).unwrap();
        assert_eq!(
            call("server.retryResourceTelemetry", json!({})),
            vec![Scope::EnvironmentMaintain, Scope::DiagnosticsRead]
        );
        assert_eq!(
            call(
                "assets.createUrl",
                json!({"resource":{"_tag":"workspace-file"}})
            ),
            vec![Scope::FilesystemRead]
        );
        assert_eq!(
            call(
                "assets.createUrl",
                json!({"resource":{"_tag":"native-app-icon","app":{"_tag":"app-path"}}})
            ),
            vec![Scope::FilesystemRead]
        );
        assert_eq!(
            call(
                "assets.createUrl",
                json!({"resource":{"_tag":"attachment"}})
            ),
            vec![Scope::OrchestrationRead]
        );
        assert_eq!(
            call(
                "secrets.answerRequest",
                json!({"answer":{"type":"reference"}})
            ),
            vec![Scope::OrchestrationOperate, Scope::ProvidersManage]
        );
        assert_eq!(
            call(
                "server.listTextGeneratorModels",
                json!({"apiKey":{"provider":"p","reference":"r"}})
            ),
            vec![Scope::SettingsWrite, Scope::ProvidersManage]
        );
        assert_eq!(
            call("server.listTextGeneratorModels", json!({"apiKey":"k"})),
            vec![Scope::SettingsWrite]
        );
        assert_eq!(
            call(
                "git.runStackedAction",
                json!({"threadId":"t","action":"create_pr"})
            ),
            vec![Scope::SourceControlWrite, Scope::OrchestrationRead]
        );
        assert_eq!(
            call("peerLinks.pairLink", json!({"access":"read-only"})),
            vec![Scope::AccessWrite, Scope::OrchestrationRead]
        );
        assert_eq!(
            call("guestShare.create", json!({})),
            vec![Scope::AccessWrite, Scope::OrchestrationRead]
        );
    }

    #[test]
    fn sign_out_prompts_need_provider_authority() {
        let call =
            |method: &str, payload: Value| required_scopes_for_rpc_call(method, &payload).unwrap();
        assert_eq!(
            call(
                "orchestration.dispatchCommand",
                json!({"type":"message.dispatch","text":" /LOGOUT ","attachments":[]})
            ),
            vec![Scope::OrchestrationOperate, Scope::ProvidersManage]
        );
        assert_eq!(
            call(
                "orchestration.dispatchCommand",
                json!({"type":"message.dispatch","text":"/logout","attachments":[{}]})
            ),
            vec![Scope::OrchestrationOperate]
        );
        assert_eq!(
            call(
                "orchestration.dispatchCommand",
                json!({"type":"queued-run.edit","text":"/logout"})
            ),
            vec![Scope::OrchestrationOperate]
        );
        assert_eq!(
            call(
                "orchestration.dispatchCommand",
                json!({"type":"delegated_task.request","task":"/logout"})
            ),
            vec![Scope::OrchestrationOperate, Scope::ProvidersManage]
        );
        assert_eq!(
            call(
                "orchestration.launchThread",
                json!({"initialMessage":{"text":"/logout","attachments":[]}})
            ),
            vec![Scope::OrchestrationOperate, Scope::ProvidersManage]
        );
    }

    #[test]
    fn device_list_scope() {
        assert_eq!(
            required_scope_for_device_list(&json!({})),
            Scope::OrchestrationRead
        );
        assert_eq!(
            required_scope_for_device_list(&json!({"retryHostId":"h"})),
            Scope::OrchestrationOperate
        );
        assert_eq!(
            required_scope_for_device_list(&json!({"updateTool":true})),
            Scope::OrchestrationOperate
        );
    }
}
