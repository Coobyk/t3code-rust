//! Scope sets and the access levels built from them.

use t3rs_contracts::{AuthEnvironmentScope, AuthMcpClientAccess};

use AuthEnvironmentScope as Scope;

/// What a paired client gets by default.
pub fn standard_client_scopes() -> Vec<Scope> {
    vec![
        Scope::OrchestrationRead,
        Scope::OrchestrationOperate,
        Scope::SettingsWrite,
        Scope::ProvidersManage,
        Scope::EnvironmentMaintain,
        Scope::PreviewOperate,
        Scope::DiagnosticsRead,
        Scope::TerminalRead,
        Scope::TerminalOperate,
        Scope::SourceControlWrite,
        Scope::FilesystemRead,
        Scope::FilesystemWrite,
        Scope::RelayRead,
        Scope::AccessRead,
        Scope::AccessWrite,
        Scope::RelayWrite,
    ]
}

/// Standard scopes plus relay configuration; only the owning desktop gets these.
pub fn administrative_client_scopes() -> Vec<Scope> {
    let mut scopes = standard_client_scopes();
    scopes.push(Scope::RelayConfigure);
    scopes
}

/// The scopes an agent session gets for an access level, and a pairing code must carry.
pub fn mcp_client_scopes(access: &AuthMcpClientAccess) -> Vec<Scope> {
    match access {
        AuthMcpClientAccess::ReadOnly => vec![Scope::OrchestrationRead],
        AuthMcpClientAccess::FullAccess => vec![
            Scope::OrchestrationRead,
            Scope::OrchestrationOperate,
            Scope::SettingsWrite,
            Scope::SourceControlWrite,
        ],
        AuthMcpClientAccess::ApprovalRequired
        | AuthMcpClientAccess::AutoAcceptEdits
        | AuthMcpClientAccess::Auto => vec![Scope::OrchestrationRead, Scope::OrchestrationOperate],
        // A level this build does not know grants nothing.
        AuthMcpClientAccess::Unknown(_) => Vec::new(),
    }
}

pub fn has_scope(granted: &[Scope], required: &Scope) -> bool {
    granted.contains(required)
}

pub fn has_all_scopes(granted: &[Scope], required: &[Scope]) -> bool {
    required.iter().all(|scope| granted.contains(scope))
}

/// Keeps `granted` order and drops anything not in `allowed`. Scopes only ever narrow.
pub fn intersect_scopes(granted: &[Scope], allowed: &[Scope]) -> Vec<Scope> {
    granted
        .iter()
        .filter(|scope| allowed.contains(scope))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_sets_match_the_wire_constants() {
        let standard: Vec<Scope> =
            serde_json::from_str(t3rs_contracts::AUTH_STANDARD_CLIENT_SCOPES_JSON).unwrap();
        let administrative: Vec<Scope> =
            serde_json::from_str(t3rs_contracts::AUTH_ADMINISTRATIVE_CLIENT_SCOPES_JSON).unwrap();
        assert_eq!(standard_client_scopes(), standard);
        assert_eq!(administrative_client_scopes(), administrative);
    }
}
