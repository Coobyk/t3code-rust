//! Which auth policy an environment runs under, and the descriptor clients read.

use t3rs_contracts::{
    EnvironmentMaintainLiteral, ServerAuthBootstrapMethod, ServerAuthDescriptor, ServerAuthPolicy,
    ServerAuthSessionMethod,
};

use super::utils::{resolve_session_cookie_name, ServerMode, SessionCookieInput};
use crate::host::is_remote_reachable_host;

pub fn resolve_auth_policy(mode: ServerMode, host: Option<&str>) -> ServerAuthPolicy {
    if is_remote_reachable_host(host) {
        ServerAuthPolicy::RemoteReachable
    } else if mode == ServerMode::Desktop {
        ServerAuthPolicy::DesktopManagedLocal
    } else {
        ServerAuthPolicy::LoopbackBrowser
    }
}

pub fn bootstrap_methods(
    mode: ServerMode,
    policy: &ServerAuthPolicy,
) -> Vec<ServerAuthBootstrapMethod> {
    match (policy, mode) {
        (ServerAuthPolicy::DesktopManagedLocal, _) => {
            vec![ServerAuthBootstrapMethod::DesktopBootstrap]
        }
        (ServerAuthPolicy::RemoteReachable, ServerMode::Desktop) => vec![
            ServerAuthBootstrapMethod::DesktopBootstrap,
            ServerAuthBootstrapMethod::OneTimeToken,
        ],
        _ => vec![ServerAuthBootstrapMethod::OneTimeToken],
    }
}

pub fn auth_descriptor(input: &SessionCookieInput<'_>) -> ServerAuthDescriptor {
    let policy = resolve_auth_policy(input.mode, input.host);
    ServerAuthDescriptor {
        bootstrap_methods: bootstrap_methods(input.mode, &policy),
        policy,
        session_methods: vec![
            ServerAuthSessionMethod::BrowserSessionCookie,
            ServerAuthSessionMethod::BearerAccessToken,
            ServerAuthSessionMethod::DpopAccessToken,
        ],
        session_cookie_name: resolve_session_cookie_name(input),
        server_update_scope: Some(EnvironmentMaintainLiteral::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_follows_host_and_mode() {
        use ServerAuthBootstrapMethod::*;
        let cases = [
            (
                ServerMode::Desktop,
                None,
                ServerAuthPolicy::DesktopManagedLocal,
                vec![DesktopBootstrap],
            ),
            (
                ServerMode::Desktop,
                Some("0.0.0.0"),
                ServerAuthPolicy::RemoteReachable,
                vec![DesktopBootstrap, OneTimeToken],
            ),
            (
                ServerMode::Web,
                Some("localhost"),
                ServerAuthPolicy::LoopbackBrowser,
                vec![OneTimeToken],
            ),
            (
                ServerMode::Web,
                Some("::"),
                ServerAuthPolicy::RemoteReachable,
                vec![OneTimeToken],
            ),
        ];
        for (mode, host, policy, methods) in cases {
            let resolved = resolve_auth_policy(mode, host);
            assert_eq!(resolved, policy);
            assert_eq!(bootstrap_methods(mode, &resolved), methods);
        }
    }
}
