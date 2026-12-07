//! Scope checks for every WebSocket RPC. A method with no declared scope fails closed.

mod table;

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;
use t3rs_contracts::{
    AuthEnvironmentScope as Scope, AuthMcpClientAccess, EnvironmentAuthorizationError,
    CLIENT_GUARDED_RPC_SCOPES_JSON,
};

use super::scopes::mcp_client_scopes;

const ORCHESTRATION_DISPATCH_COMMAND: &str = "orchestration.dispatchCommand";
const ORCHESTRATION_LAUNCH_THREAD: &str = "orchestration.launchThread";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RpcAuthorizationError {
    #[error("RPC method {0} has no declared authorization scope.")]
    UndeclaredMethod(String),
    /// The scopes depend on the payload and it could not be read.
    #[error("RPC method {0} carried a payload that cannot be authorized.")]
    MalformedPayload(String),
    #[error("The authenticated token is missing required scope: {0}.")]
    MissingScope(Scope),
}

/// Scopes the client-facing contract guards, keyed by method.
fn client_guarded_scopes() -> &'static HashMap<String, Scope> {
    static GUARDED: OnceLock<HashMap<String, Scope>> = OnceLock::new();
    GUARDED.get_or_init(|| {
        serde_json::from_str(CLIENT_GUARDED_RPC_SCOPES_JSON)
            .expect("generated guarded-scope table is valid JSON")
    })
}

fn server_declared_scope(method: &str) -> Option<Scope> {
    table::SERVER_DECLARED_RPC_SCOPES
        .binary_search_by(|(name, _)| (*name).cmp(method))
        .ok()
        .map(|index| table::SERVER_DECLARED_RPC_SCOPES[index].1.clone())
}

/// The single scope a method needs before its payload is considered.
pub fn required_scope_for_rpc_method(method: &str) -> Result<Scope, RpcAuthorizationError> {
    server_declared_scope(method)
        .or_else(|| client_guarded_scopes().get(method).cloned())
        .ok_or_else(|| RpcAuthorizationError::UndeclaredMethod(method.to_owned()))
}

/// Client fallback for servers that predate fine-grained permissions.
fn legacy_parent(scope: &Scope) -> Option<Scope> {
    Some(match scope {
        Scope::FilesystemRead | Scope::DiagnosticsRead => Scope::OrchestrationRead,
        Scope::SettingsWrite
        | Scope::ProvidersManage
        | Scope::EnvironmentMaintain
        | Scope::PreviewOperate
        | Scope::SourceControlWrite
        | Scope::FilesystemWrite => Scope::OrchestrationOperate,
        Scope::TerminalRead => Scope::TerminalOperate,
        _ => return None,
    })
}

/// `(requiredScope, requiredPermission)`: denials stay decodable by clients that only know
/// the original scope enum.
pub fn auth_scope_required_response(required_permission: &Scope) -> (Scope, Scope) {
    let required_scope = if *required_permission == Scope::RelayConfigure {
        Scope::RelayWrite
    } else {
        legacy_parent(required_permission).unwrap_or_else(|| required_permission.clone())
    };
    (required_scope, required_permission.clone())
}

pub fn rpc_authorization_error(required_scope: &Scope) -> EnvironmentAuthorizationError {
    let (legacy, permission) = auth_scope_required_response(required_scope);
    serde_json::from_value(serde_json::json!({
        "_tag": "EnvironmentAuthorizationError",
        "message": format!("The authenticated token is missing required scope: {}.", scope_name(required_scope)),
        "requiredScope": legacy,
        "requiredPermission": permission,
    }))
    .expect("authorization error matches its contract")
}

fn scope_name(scope: &Scope) -> String {
    serde_json::to_value(scope)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn is_blank(value: &str) -> bool {
    value.trim().is_empty()
}

/// A `{provider, reference}` pair naming a secret held by a secret provider.
fn is_secret_reference(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let provider_ok = object
        .get("provider")
        .and_then(Value::as_str)
        .is_some_and(|provider| {
            let provider = provider.trim();
            let mut chars = provider.chars();
            !provider.is_empty()
                && provider.len() <= 64
                && chars
                    .next()
                    .is_some_and(|first| first.is_ascii_alphanumeric())
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    let reference_ok = object
        .get("reference")
        .and_then(Value::as_str)
        .is_some_and(|reference| {
            let reference = reference.trim();
            !is_blank(reference)
                && reference.chars().count() <= 1024
                && !reference.contains(['\r', '\n'])
        });
    provider_ok && reference_ok
}

/// Whether a secret reference appears anywhere in `value`.
pub fn contains_secret_reference(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            is_secret_reference(value) || object.values().any(contains_secret_reference)
        }
        Value::Array(items) => items.iter().any(contains_secret_reference),
        _ => false,
    }
}

fn object_values(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|object| object.values())
}

/// The host runs saved project scripts, some without anyone asking.
fn carries_project_scripts(patch: &serde_json::Map<String, Value>) -> bool {
    patch.contains_key("defaultProjectScripts")
        || object_values(patch.get("projectScriptOverrides")).any(|scripts| !scripts.is_null())
        || object_values(patch.get("projectSettingsOverrides"))
            .any(|overrides| overrides.get("defaultProjectScripts").is_some())
}

/// Scopes a server settings patch needs, by which settings it touches.
pub fn required_scopes_for_server_settings_patch(patch: &Value) -> Option<Vec<Scope>> {
    let patch_object = patch.as_object()?;
    let (mut providers, mut settings, mut access) = (false, false, false);
    for key in patch_object.keys() {
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => access = true,
            // An MCP server is a command T3 runs for every agent, like a provider binary.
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
    if object_values(patch_object.get("secretProviders")).any(Value::is_null) {
        settings = true;
    }
    // A project's own server is a command too. Switching an inherited one on or off is a setting.
    if object_values(patch_object.get("projectSettingsOverrides")).any(|entry| {
        object_values(entry.get("mcpServers")).any(|server| server.get("transport").is_some())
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
    if carries_project_scripts(patch_object) {
        scopes.push(Scope::OrchestrationOperate);
    }
    Some(scopes)
}

fn push_unique(scopes: &mut Vec<Scope>, scope: Scope) {
    if !scopes.contains(&scope) {
        scopes.push(scope);
    }
}

fn required_scopes_for_settings_update(payload: &Value) -> Option<Vec<Scope>> {
    let patch = payload.get("patch")?;
    let mut scopes = required_scopes_for_server_settings_patch(patch)?;
    if payload.get("providerInstanceMutation").is_none() {
        return Some(scopes);
    }
    if patch.as_object()?.is_empty() {
        return Some(vec![Scope::ProvidersManage]);
    }
    push_unique(&mut scopes, Scope::ProvidersManage);
    Some(scopes)
}

/// Host-executed project scripts need settings authority on top of orchestration:operate.
fn required_scopes_for_project_mutation(mutation: &Value) -> Option<Vec<Scope>> {
    let kind = mutation.get("type")?.as_str()?;
    let mut scopes = vec![Scope::OrchestrationOperate];
    if kind != "project.delete" {
        if let Some(scripts) = mutation.get("scripts") {
            let patch = serde_json::json!({ "defaultProjectScripts": scripts });
            for scope in required_scopes_for_server_settings_patch(&patch)? {
                push_unique(&mut scopes, scope);
            }
        }
    }
    Some(scopes)
}

/// Scopes the client contract guards; empty when the method is not client-guarded.
pub fn client_rpc_required_scopes(method: &str, payload: Option<&Value>) -> Option<Vec<Scope>> {
    if let Some(payload) = payload {
        match method {
            "git.preparePullRequestThread" => {
                if payload.get("mode")?.as_str()? == "worktree" && payload.get("threadId").is_some()
                {
                    return Some(vec![Scope::SourceControlWrite, Scope::OrchestrationOperate]);
                }
            }
            "git.runStackedAction" => {
                let action = payload.get("action")?.as_str()?;
                if payload.get("threadId").is_some()
                    && matches!(action, "create_pr" | "commit_push_pr")
                {
                    return Some(vec![Scope::SourceControlWrite, Scope::OrchestrationRead]);
                }
            }
            // Handing out access takes holding it: the caller gets back a credential it can spend.
            "peerLinks.pairLink" => {
                let access: AuthMcpClientAccess =
                    serde_json::from_value(payload.get("access")?.clone()).ok()?;
                if !access.is_known() {
                    return None;
                }
                let mut scopes = vec![Scope::AccessWrite];
                scopes.extend(mcp_client_scopes(&access));
                return Some(scopes);
            }
            _ => {}
        }
    }
    match method {
        "guestShare.create" => Some(vec![Scope::AccessWrite, Scope::OrchestrationRead]),
        // Checking a secret source resolves a caller-named reference and applies it to providers.
        "server.checkSecretSource" => Some(vec![Scope::SettingsWrite, Scope::ProvidersManage]),
        _ => Some(
            client_guarded_scopes()
                .get(method)
                .cloned()
                .into_iter()
                .collect(),
        ),
    }
}

/// Decides whether a prompt asks a provider to sign out. Orchestration owns the rule.
pub trait ProviderSignOutPolicy: Send + Sync {
    fn is_provider_sign_out_prompt(&self, text: &str, attachments: &[Value]) -> bool;
}

/// Treats no prompt as a sign-out request.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProviderSignOutPrompts;

impl ProviderSignOutPolicy for NoProviderSignOutPrompts {
    fn is_provider_sign_out_prompt(&self, _text: &str, _attachments: &[Value]) -> bool {
        false
    }
}

fn prompt_parts(message: &Value) -> (&str, &[Value]) {
    let text = message
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let attachments = message
        .get("attachments")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    (text, attachments)
}

/// A queued edit that omits `attachments` keeps the queued ones, which a payload cannot show;
/// message intake decides that case.
fn sends_provider_sign_out_prompt(
    policy: &dyn ProviderSignOutPolicy,
    method: &str,
    payload: &Value,
) -> bool {
    if method == ORCHESTRATION_LAUNCH_THREAD {
        return payload.get("initialMessage").is_some_and(|message| {
            let (text, attachments) = prompt_parts(message);
            policy.is_provider_sign_out_prompt(text, attachments)
        });
    }
    if method != ORCHESTRATION_DISPATCH_COMMAND {
        return false;
    }
    match payload.get("type").and_then(Value::as_str) {
        Some("message.dispatch") => {
            let (text, attachments) = prompt_parts(payload);
            policy.is_provider_sign_out_prompt(text, attachments)
        }
        Some("queued-run.edit") => {
            payload.get("attachments").is_some() && {
                let (text, attachments) = prompt_parts(payload);
                policy.is_provider_sign_out_prompt(text, attachments)
            }
        }
        Some("delegated_task.request") => {
            let task = payload
                .get("task")
                .and_then(Value::as_str)
                .unwrap_or_default();
            policy.is_provider_sign_out_prompt(task, &[])
        }
        _ => false,
    }
}

/// Every scope one call needs: the method's scope plus whatever its payload adds.
pub fn required_scopes_for_rpc_call(
    method: &str,
    payload: &Value,
    sign_out: &dyn ProviderSignOutPolicy,
) -> Result<Vec<Scope>, RpcAuthorizationError> {
    let malformed = || RpcAuthorizationError::MalformedPayload(method.to_owned());
    match method {
        "server.retryResourceTelemetry" => {
            return Ok(vec![Scope::EnvironmentMaintain, Scope::DiagnosticsRead])
        }
        "assets.createUrl" => {
            let resource = payload.get("resource").ok_or_else(malformed)?;
            let tag = resource
                .get("_tag")
                .and_then(Value::as_str)
                .ok_or_else(malformed)?;
            let reads_files = matches!(
                tag,
                "workspace-file" | "media-file" | "draft-workspace-file"
            ) || (tag == "native-app-icon"
                && resource.pointer("/app/_tag").and_then(Value::as_str) == Some("app-path"));
            return Ok(vec![if reads_files {
                Scope::FilesystemRead
            } else {
                Scope::OrchestrationRead
            }]);
        }
        "server.updateSettings" => {
            return required_scopes_for_settings_update(payload).ok_or_else(malformed)
        }
        "device.simlockIdentity" | "device.easAccount" | "server.listTextGeneratorModels"
            if contains_secret_reference(payload) =>
        {
            return Ok(vec![Scope::SettingsWrite, Scope::ProvidersManage]);
        }
        "secrets.answerRequest" => {
            let answer_type = payload
                .pointer("/answer/type")
                .and_then(Value::as_str)
                .ok_or_else(malformed)?;
            if answer_type == "reference" {
                return Ok(vec![Scope::OrchestrationOperate, Scope::ProvidersManage]);
            }
        }
        "projects.mutate" => {
            return required_scopes_for_project_mutation(payload).ok_or_else(malformed)
        }
        _ => {}
    }
    let payload_option = (!payload.is_null()).then_some(payload);
    let mut scopes = client_rpc_required_scopes(method, payload_option).ok_or_else(malformed)?;
    if scopes.is_empty() {
        scopes.push(required_scope_for_rpc_method(method)?);
    }
    if sends_provider_sign_out_prompt(sign_out, method, payload) {
        scopes.push(Scope::ProvidersManage);
    }
    Ok(scopes)
}

/// Allows the call or names the first scope the caller lacks.
pub fn authorize_rpc_call(
    granted: &[Scope],
    method: &str,
    payload: &Value,
    sign_out: &dyn ProviderSignOutPolicy,
) -> Result<(), RpcAuthorizationError> {
    let required = required_scopes_for_rpc_call(method, payload, sign_out)?;
    match required.into_iter().find(|scope| !granted.contains(scope)) {
        Some(missing) => Err(RpcAuthorizationError::MissingScope(missing)),
        None => Ok(()),
    }
}

/// Retrying can install or restart tools even though ordinary listing is readable.
pub fn required_scope_for_device_list(input: &Value) -> Scope {
    let truthy = |key: &str| match input.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    };
    if truthy("retryHostId") || truthy("updateTool") {
        Scope::OrchestrationOperate
    } else {
        Scope::OrchestrationRead
    }
}

#[cfg(test)]
mod tests;
