//! Provider version compatibility. Port of upstream `compatibility.ts`.

use std::sync::Arc;

use t3rs_contracts::{
    ProviderDriverKind, ServerProviderCompatibilityAdvisory, ServerProviderCompatibilityStatus,
};

/// Rates a detected provider version against the host's compatibility policy.
pub trait ProviderCompatibilityLookup: Send + Sync {
    fn lookup(
        &self,
        driver: &ProviderDriverKind,
        version: &str,
    ) -> Option<ServerProviderCompatibilityAdvisory>;
}

/// A host without a policy rates nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCompatibilityPolicy;

impl ProviderCompatibilityLookup for NoCompatibilityPolicy {
    fn lookup(
        &self,
        _: &ProviderDriverKind,
        _: &str,
    ) -> Option<ServerProviderCompatibilityAdvisory> {
        None
    }
}

impl<F> ProviderCompatibilityLookup for F
where
    F: Fn(&ProviderDriverKind, &str) -> Option<ServerProviderCompatibilityAdvisory> + Send + Sync,
{
    fn lookup(
        &self,
        driver: &ProviderDriverKind,
        version: &str,
    ) -> Option<ServerProviderCompatibilityAdvisory> {
        self(driver, version)
    }
}

pub fn no_compatibility_policy() -> Arc<dyn ProviderCompatibilityLookup> {
    Arc::new(NoCompatibilityPolicy)
}

/// The one message for a version the policy rates `broken`; `action` names how it is updated.
pub fn broken_version_detail(
    name: &str,
    version: &str,
    advisory: Option<&ServerProviderCompatibilityAdvisory>,
    action: Option<&str>,
) -> Option<String> {
    let advisory = advisory.filter(|a| a.status == ServerProviderCompatibilityStatus::Broken)?;
    let target = advisory
        .recommended_version
        .as_deref()
        .or(advisory.recommended_range.as_deref())
        .unwrap_or("a newer version");
    let action = action.map_or_else(|| format!("Update {name}"), str::to_owned);
    Some(format!(
        "{name} {version} does not work with this T3 Code release. {action} to {target}, then retry."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advisory(status: ServerProviderCompatibilityStatus) -> ServerProviderCompatibilityAdvisory {
        ServerProviderCompatibilityAdvisory {
            status,
            latest_version_status: None,
            message: None,
            recommended_version: None,
            recommended_range: Some(">=0.145.0".into()),
        }
    }

    #[test]
    fn only_broken_versions_get_a_detail() {
        assert_eq!(
            broken_version_detail(
                "Codex",
                "0.144.3",
                Some(&advisory(ServerProviderCompatibilityStatus::Broken)),
                None
            )
            .as_deref(),
            Some("Codex 0.144.3 does not work with this T3 Code release. Update Codex to >=0.145.0, then retry.")
        );
        assert_eq!(
            broken_version_detail(
                "Codex",
                "0.144.3",
                Some(&advisory(ServerProviderCompatibilityStatus::Unsupported)),
                None
            ),
            None
        );
        assert_eq!(broken_version_detail("Codex", "1", None, None), None);
    }
}
