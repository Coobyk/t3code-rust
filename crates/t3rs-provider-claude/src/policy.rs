//! Maps T3 runtime policy onto Claude Code permission modes and tool grants.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use t3rs_contracts::{ProviderInteractionMode, RuntimeMode};

/// Claude Code permission modes, with the CLI's wire spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PermissionMode {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "acceptEdits")]
    AcceptEdits,
    #[serde(rename = "bypassPermissions")]
    BypassPermissions,
    #[serde(rename = "plan")]
    Plan,
    #[serde(rename = "dontAsk")]
    DontAsk,
    #[serde(rename = "auto")]
    Auto,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::BypassPermissions => "bypassPermissions",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::Auto => "auto",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "default" => Self::Default,
            "acceptEdits" => Self::AcceptEdits,
            "bypassPermissions" => Self::BypassPermissions,
            "plan" => Self::Plan,
            "dontAsk" => Self::DontAsk,
            "auto" => Self::Auto,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkspaceFolder {
    pub name: String,
    pub path: String,
    #[serde(rename = "isGitRepository")]
    pub is_git_repository: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeWorkspace {
    pub folders: Vec<RuntimeWorkspaceFolder>,
    #[serde(rename = "extraRoots")]
    pub extra_roots: Vec<String>,
}

/// The provider-facing runtime policy for one session or turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimePolicy {
    #[serde(rename = "runtimeMode")]
    pub runtime_mode: RuntimeMode,
    #[serde(rename = "interactionMode")]
    pub interaction_mode: ProviderInteractionMode,
    pub cwd: Option<String>,
    #[serde(
        rename = "approvalPolicy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub approval_policy: Option<Value>,
    #[serde(
        rename = "sandboxPolicy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sandbox_policy: Option<Value>,
    #[serde(
        rename = "maxRuntimeMode",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub max_runtime_mode: Option<RuntimeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<RuntimeWorkspace>,
}

impl RuntimePolicy {
    pub fn new(runtime_mode: RuntimeMode) -> Self {
        Self {
            runtime_mode,
            interaction_mode: ProviderInteractionMode::Default,
            cwd: None,
            approval_policy: None,
            sandbox_policy: None,
            max_runtime_mode: None,
            workspace: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    DangerFullAccess,
    ExternalSandbox,
    ReadOnly,
    WorkspaceWrite,
}

pub fn sandbox_kind(policy: &RuntimePolicy) -> Option<SandboxKind> {
    match policy.sandbox_policy.as_ref()?.get("type")?.as_str()? {
        "dangerFullAccess" => Some(SandboxKind::DangerFullAccess),
        "externalSandbox" => Some(SandboxKind::ExternalSandbox),
        "readOnly" => Some(SandboxKind::ReadOnly),
        "workspaceWrite" => Some(SandboxKind::WorkspaceWrite),
        _ => None,
    }
}

fn read_only_allows_global_reads(policy: &RuntimePolicy) -> bool {
    policy.sandbox_policy.as_ref().is_some_and(|sandbox| {
        sandbox.get("type").and_then(Value::as_str) == Some("readOnly")
            && sandbox
                .get("access")
                .and_then(|access| access.get("type"))
                .and_then(Value::as_str)
                == Some("fullAccess")
    })
}

fn approval_is_never(policy: &RuntimePolicy) -> bool {
    policy.approval_policy.as_ref().and_then(Value::as_str) == Some("never")
}

/// The permission mode T3 asks Claude for, before settings can turn it down.
pub fn permission_mode_for_runtime_policy(policy: &RuntimePolicy) -> PermissionMode {
    if policy.interaction_mode == ProviderInteractionMode::Plan {
        return PermissionMode::Plan;
    }
    let sandbox = sandbox_kind(policy);
    if approval_is_never(policy) {
        return match sandbox {
            Some(SandboxKind::ReadOnly) => PermissionMode::DontAsk,
            Some(SandboxKind::DangerFullAccess | SandboxKind::ExternalSandbox) => {
                PermissionMode::BypassPermissions
            }
            Some(SandboxKind::WorkspaceWrite) | None => match policy.runtime_mode {
                RuntimeMode::ApprovalRequired => PermissionMode::DontAsk,
                RuntimeMode::AutoAcceptEdits => PermissionMode::AcceptEdits,
                _ => PermissionMode::BypassPermissions,
            },
        };
    }
    if policy.approval_policy.is_some() {
        return PermissionMode::Default;
    }
    match sandbox {
        Some(SandboxKind::ReadOnly) => return PermissionMode::DontAsk,
        Some(SandboxKind::DangerFullAccess) => {
            return if policy.runtime_mode == RuntimeMode::ApprovalRequired {
                PermissionMode::Default
            } else {
                PermissionMode::BypassPermissions
            };
        }
        _ => {}
    }
    match policy.runtime_mode {
        RuntimeMode::ApprovalRequired => PermissionMode::Default,
        RuntimeMode::AutoAcceptEdits => PermissionMode::AcceptEdits,
        RuntimeMode::Auto => PermissionMode::Auto,
        RuntimeMode::FullAccess => PermissionMode::BypassPermissions,
        // A mode from a newer peer must not widen access.
        RuntimeMode::Unknown(_) => PermissionMode::Default,
    }
}

pub const CLAUDE_READ_ONLY_ALLOWED_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];

/// Which tools a query offers: the Claude Code preset or an explicit list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum QueryTools {
    List(Vec<String>),
    Preset {
        r#type: &'static str,
        preset: &'static str,
    },
}

impl QueryTools {
    pub fn claude_code_preset() -> Self {
        Self::Preset {
            r#type: "preset",
            preset: "claude_code",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeQueryPolicy {
    pub permission_mode: PermissionMode,
    pub tools: Option<QueryTools>,
    pub allowed_tools: Option<Vec<String>>,
    pub allow_dangerously_skip_permissions: bool,
    pub install_permission_callback: bool,
}

/// Why auto mode is turned off, broadest source first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModeLimitReason {
    ManagedSettings,
    UserSettings,
    ProjectSettings,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BypassAvailability {
    pub bypass_disabled: bool,
    pub auto_disabled: bool,
    pub auto_disabled_by: Option<ModeLimitReason>,
}

pub fn runtime_query_policy(
    policy: &RuntimePolicy,
    availability: BypassAvailability,
) -> RuntimeQueryPolicy {
    let requested = permission_mode_for_runtime_policy(policy);
    let downgraded = requested == PermissionMode::BypassPermissions && availability.bypass_disabled;
    let permission_mode = if downgraded {
        if availability.auto_disabled {
            PermissionMode::Default
        } else {
            PermissionMode::Auto
        }
    } else {
        requested
    };
    let read_only_tools = (sandbox_kind(policy) == Some(SandboxKind::ReadOnly)).then(|| {
        CLAUDE_READ_ONLY_ALLOWED_TOOLS
            .iter()
            .map(|tool| tool.to_string())
            .collect::<Vec<_>>()
    });
    let allowed_tools = read_only_tools
        .clone()
        .filter(|_| read_only_allows_global_reads(policy));
    // acceptEdits approves edits before the callback; the callback must ask for everything else.
    let install_permission_callback = downgraded
        || permission_mode == PermissionMode::Auto
        || match &policy.approval_policy {
            None => matches!(
                policy.runtime_mode,
                RuntimeMode::ApprovalRequired | RuntimeMode::AutoAcceptEdits
            ),
            Some(_) => !approval_is_never(policy),
        };
    let tools = read_only_tools.map(QueryTools::List);
    if permission_mode == PermissionMode::Plan {
        // Claude routes Plan-mode writes to the callback even in Auto or Full access.
        return RuntimeQueryPolicy {
            permission_mode,
            tools,
            allowed_tools,
            allow_dangerously_skip_permissions: false,
            install_permission_callback: true,
        };
    }
    RuntimeQueryPolicy {
        permission_mode,
        tools,
        allowed_tools,
        allow_dangerously_skip_permissions: permission_mode == PermissionMode::BypassPermissions,
        install_permission_callback,
    }
}

/// CLI-forwarded requests need a person's decision even under bypass.
pub fn requires_approval(policy: &RuntimeQueryPolicy) -> bool {
    policy.install_permission_callback
        || policy.permission_mode == PermissionMode::BypassPermissions
}

/// Reads the mode switches out of one Claude settings document.
pub fn bypass_availability_from_settings(settings: &Value) -> BypassAvailability {
    let disabled = |value: Option<&Value>| value.and_then(Value::as_str) == Some("disable");
    let permissions = settings.get("permissions");
    BypassAvailability {
        bypass_disabled: disabled(
            permissions.and_then(|value| value.get("disableBypassPermissionsMode")),
        ),
        auto_disabled: disabled(settings.get("disableAutoMode"))
            || disabled(permissions.and_then(|value| value.get("disableAutoMode"))),
        auto_disabled_by: None,
    }
}

/// One settings layer and where it came from.
#[derive(Debug, Clone)]
pub struct SettingsSource {
    pub reason: ModeLimitReason,
    pub settings: Value,
}

/// Combines every settings layer: any layer may turn a mode off, none can turn it back on.
pub fn resolve_mode_availability(sources: &[SettingsSource]) -> BypassAvailability {
    let mut result = BypassAvailability::default();
    let mut reasons = Vec::new();
    for source in sources {
        let availability = bypass_availability_from_settings(&source.settings);
        result.bypass_disabled |= availability.bypass_disabled;
        if availability.auto_disabled {
            result.auto_disabled = true;
            reasons.push(source.reason);
        }
    }
    if result.auto_disabled {
        result.auto_disabled_by = [
            ModeLimitReason::ManagedSettings,
            ModeLimitReason::UserSettings,
            ModeLimitReason::ProjectSettings,
        ]
        .into_iter()
        .find(|reason| reasons.contains(reason))
        .or(Some(ModeLimitReason::Settings));
    }
    result
}

/// What a thread shows when it was asked for Auto and Claude is not running in it.
pub fn auto_mode_unavailable_notice(reason: Option<ModeLimitReason>) -> String {
    let switch = "Switch this thread to Supervised or Auto-accept edits";
    match reason {
        Some(ModeLimitReason::ManagedSettings) => format!(
            "Asking about each action: your organization's Claude settings turn auto mode off. {switch}."
        ),
        Some(ModeLimitReason::UserSettings) => format!(
            "Asking about each action: your Claude settings turn auto mode off. {switch}, or change the setting."
        ),
        Some(ModeLimitReason::ProjectSettings) => format!(
            "Asking about each action: this project's Claude settings turn auto mode off. {switch}, or change the setting."
        ),
        Some(ModeLimitReason::Settings) => format!(
            "Asking about each action: Claude's settings turn auto mode off. {switch}, or change the setting."
        ),
        None => format!(
            "Asking about each action: Claude's auto mode is unavailable here, and Claude did not say why. Some models have none. {switch}, or try another model."
        ),
    }
}

/// Live-query reuse key: a different key needs a new Claude process.
pub fn effective_query_policy_key(
    policy: &RuntimeQueryPolicy,
    mcp_allowed_tools: Option<&[String]>,
    mcp_servers: Option<&Value>,
    sdk_settings: Option<&Value>,
    workspace: Option<&RuntimeWorkspace>,
) -> String {
    let allowed = mcp_allowed_tools
        .map(<[String]>::to_vec)
        .or_else(|| policy.allowed_tools.clone());
    serde_json::json!({
        "workspace": workspace,
        "runtimePolicy": {
            "permissionMode": policy.permission_mode,
            "tools": policy.tools,
            "allowedTools": allowed,
            "allowDangerouslySkipPermissions": policy.allow_dangerously_skip_permissions,
            "installPermissionCallback": policy.install_permission_callback,
        },
        "mcpServers": mcp_servers,
        "sdkSettings": sdk_settings,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(mode: RuntimeMode) -> RuntimePolicy {
        RuntimePolicy::new(mode)
    }

    #[test]
    fn runtime_modes_map_to_permission_modes() {
        let cases = [
            (RuntimeMode::ApprovalRequired, PermissionMode::Default, true),
            (
                RuntimeMode::AutoAcceptEdits,
                PermissionMode::AcceptEdits,
                true,
            ),
            (RuntimeMode::Auto, PermissionMode::Auto, true),
            (
                RuntimeMode::FullAccess,
                PermissionMode::BypassPermissions,
                false,
            ),
        ];
        for (mode, expected, callback) in cases {
            let query = runtime_query_policy(&policy(mode), BypassAvailability::default());
            assert_eq!(query.permission_mode, expected);
            assert_eq!(query.install_permission_callback, callback);
            assert_eq!(
                query.allow_dangerously_skip_permissions,
                expected == PermissionMode::BypassPermissions
            );
        }
    }

    #[test]
    fn plan_mode_always_installs_the_callback() {
        let mut plan = policy(RuntimeMode::FullAccess);
        plan.interaction_mode = ProviderInteractionMode::Plan;
        let query = runtime_query_policy(&plan, BypassAvailability::default());
        assert_eq!(query.permission_mode, PermissionMode::Plan);
        assert!(query.install_permission_callback);
        assert!(!query.allow_dangerously_skip_permissions);
    }

    #[test]
    fn never_approval_policy_uses_the_sandbox() {
        let mut never = policy(RuntimeMode::ApprovalRequired);
        never.approval_policy = Some(json!("never"));
        assert_eq!(
            permission_mode_for_runtime_policy(&never),
            PermissionMode::DontAsk
        );
        never.sandbox_policy = Some(json!({"type": "dangerFullAccess"}));
        assert_eq!(
            permission_mode_for_runtime_policy(&never),
            PermissionMode::BypassPermissions
        );
        never.sandbox_policy = Some(json!({"type": "workspaceWrite"}));
        never.runtime_mode = RuntimeMode::AutoAcceptEdits;
        assert_eq!(
            permission_mode_for_runtime_policy(&never),
            PermissionMode::AcceptEdits
        );
        never.approval_policy = Some(json!("on-request"));
        assert_eq!(
            permission_mode_for_runtime_policy(&never),
            PermissionMode::Default
        );
    }

    #[test]
    fn read_only_sandbox_limits_tools() {
        let mut read_only = policy(RuntimeMode::FullAccess);
        read_only.sandbox_policy = Some(json!({"type": "readOnly"}));
        let query = runtime_query_policy(&read_only, BypassAvailability::default());
        assert_eq!(query.permission_mode, PermissionMode::DontAsk);
        assert_eq!(
            query.tools,
            Some(QueryTools::List(vec![
                "Read".into(),
                "Glob".into(),
                "Grep".into()
            ]))
        );
        assert_eq!(query.allowed_tools, None);
        read_only.sandbox_policy =
            Some(json!({"type": "readOnly", "access": {"type": "fullAccess"}}));
        let query = runtime_query_policy(&read_only, BypassAvailability::default());
        assert_eq!(query.allowed_tools.as_deref().map(<[String]>::len), Some(3));
    }

    #[test]
    fn disabled_bypass_downgrades_to_auto_then_default() {
        let full = policy(RuntimeMode::FullAccess);
        let auto = runtime_query_policy(
            &full,
            BypassAvailability {
                bypass_disabled: true,
                ..Default::default()
            },
        );
        assert_eq!(auto.permission_mode, PermissionMode::Auto);
        assert!(auto.install_permission_callback);
        assert!(!auto.allow_dangerously_skip_permissions);
        let ask = runtime_query_policy(
            &full,
            BypassAvailability {
                bypass_disabled: true,
                auto_disabled: true,
                auto_disabled_by: None,
            },
        );
        assert_eq!(ask.permission_mode, PermissionMode::Default);
        assert!(requires_approval(&ask));
    }

    #[test]
    fn settings_layers_only_disable() {
        let availability = resolve_mode_availability(&[
            SettingsSource {
                reason: ModeLimitReason::ProjectSettings,
                settings: json!({"permissions": {"disableAutoMode": "disable"}}),
            },
            SettingsSource {
                reason: ModeLimitReason::UserSettings,
                settings: json!({"disableAutoMode": "disable", "permissions": {"disableBypassPermissionsMode": false}}),
            },
            SettingsSource {
                reason: ModeLimitReason::ManagedSettings,
                settings: json!({"permissions": {"disableBypassPermissionsMode": "disable"}}),
            },
        ]);
        assert!(availability.bypass_disabled);
        assert!(availability.auto_disabled);
        assert_eq!(
            availability.auto_disabled_by,
            Some(ModeLimitReason::UserSettings)
        );
        assert!(auto_mode_unavailable_notice(availability.auto_disabled_by)
            .contains("your Claude settings"));
    }

    #[test]
    fn policy_key_changes_with_mcp_grants_and_workspace() {
        let query = runtime_query_policy(&policy(RuntimeMode::Auto), BypassAvailability::default());
        let base = effective_query_policy_key(&query, None, None, None, None);
        let granted = effective_query_policy_key(
            &query,
            Some(&["mcp__t3-code__*".to_string()]),
            None,
            None,
            None,
        );
        assert_ne!(base, granted);
        let workspace = RuntimeWorkspace {
            folders: vec![],
            extra_roots: vec!["/x".into()],
        };
        assert_ne!(
            base,
            effective_query_policy_key(&query, None, None, None, Some(&workspace))
        );
        assert_eq!(
            base,
            effective_query_policy_key(&query, None, None, None, None)
        );
    }
}
