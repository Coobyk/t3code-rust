//! The forges this build knows, and the registry that orders them.

use std::sync::{Arc, LazyLock};

use crate::registry::{RegistryOptions, SourceControlDefinitionRegistry};

pub mod azure_devops;
pub mod bitbucket;
pub mod cursor_origin;
pub mod forgejo;
pub mod gitcafe;
pub mod github;
pub mod gitlab;
pub mod tanstack_source;

/// GitHub comes first as the client default for unknown hosts. GitCafe, TanStack Source and
/// Origin claim URLs first: GitHub and Forgejo accept the same routes on any hostname. GitLab's
/// `/-/` routes claim before GitHub's, which a nested project path can also match.
pub fn built_in_source_control_definitions() -> &'static SourceControlDefinitionRegistry {
    static REGISTRY: LazyLock<SourceControlDefinitionRegistry> = LazyLock::new(|| {
        SourceControlDefinitionRegistry::new(
            vec![
                Arc::new(github::GitHub),
                Arc::new(cursor_origin::CursorOrigin),
                Arc::new(gitlab::GitLab),
                Arc::new(gitcafe::GitCafe),
                Arc::new(tanstack_source::TanStackSource),
                Arc::new(forgejo::Forgejo),
                Arc::new(bitbucket::Bitbucket),
                Arc::new(azure_devops::AzureDevOps),
            ],
            RegistryOptions {
                claim_change_request_urls_first: vec![
                    gitcafe::KIND,
                    tanstack_source::KIND,
                    cursor_origin::KIND,
                    azure_devops::KIND,
                    gitlab::KIND,
                ],
                recognize_remotes_in: vec![
                    gitcafe::KIND,
                    tanstack_source::KIND,
                    cursor_origin::KIND,
                    forgejo::KIND,
                    github::KIND,
                    gitlab::KIND,
                    azure_devops::KIND,
                    bitbucket::KIND,
                ],
            },
        )
        .expect("built-in forge kinds are unique")
    });
    &REGISTRY
}

#[cfg(test)]
mod tests;
