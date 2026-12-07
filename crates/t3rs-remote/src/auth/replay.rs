//! Pruning of single-use replay markers kept in the secrets directory.

use std::path::Path;
use std::time::{Duration, SystemTime};

use super::dpop::DPOP_REPLAY_MARKER_PREFIX;

pub const CLOUD_MINT_NONCE_PREFIX: &str = "cloud-mint-nonce-";
pub const CLOUD_MINT_JTI_PREFIX: &str = "cloud-mint-jti-";
pub const CLOUD_HEALTH_NONCE_PREFIX: &str = "cloud-health-nonce-";
pub const CLOUD_HEALTH_JTI_PREFIX: &str = "cloud-health-jti-";

/// Only names with these prefixes are markers; every other secret is long-lived.
pub const REPLAY_MARKER_PREFIXES: &[&str] = &[
    DPOP_REPLAY_MARKER_PREFIX,
    CLOUD_MINT_NONCE_PREFIX,
    CLOUD_MINT_JTI_PREFIX,
    CLOUD_HEALTH_NONCE_PREFIX,
    CLOUD_HEALTH_JTI_PREFIX,
];

/// Far longer than any proof stays valid, so a pruned marker can no longer be replayed.
pub const REPLAY_MARKER_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const REPLAY_MARKER_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub matched: usize,
    pub removed: usize,
    pub failed: usize,
}

fn is_marker(name: &str) -> bool {
    name.ends_with(".bin")
        && REPLAY_MARKER_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Removes `<marker prefix>*.bin` files older than a day. Blocking; run it off the async runtime.
pub fn prune_expired_replay_markers(
    secrets_dir: &Path,
    now: SystemTime,
) -> std::io::Result<PruneReport> {
    let cutoff = now.checked_sub(REPLAY_MARKER_MAX_AGE);
    let mut report = PruneReport::default();
    for entry in std::fs::read_dir(secrets_dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_marker(&name) {
            continue;
        }
        report.matched += 1;
        let path = entry.path();
        let modified = match std::fs::metadata(&path).and_then(|metadata| metadata.modified()) {
            Ok(modified) => modified,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                report.failed += 1;
                continue;
            }
        };
        if cutoff.is_some_and(|cutoff| modified < cutoff) {
            match std::fs::remove_file(&path) {
                Ok(()) => report.removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => report.failed += 1,
            }
        }
    }
    Ok(report)
}

/// Prunes now and then hourly until the task is dropped.
pub async fn run_replay_marker_pruner(secrets_dir: std::path::PathBuf) {
    let mut interval = tokio::time::interval(REPLAY_MARKER_PRUNE_INTERVAL);
    loop {
        interval.tick().await;
        let dir = secrets_dir.clone();
        match tokio::task::spawn_blocking(move || {
            prune_expired_replay_markers(&dir, SystemTime::now())
        })
        .await
        {
            Ok(Ok(report)) if report.failed > 0 => {
                tracing::warn!(
                    failed = report.failed,
                    "Failed to prune some replay markers"
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Failed to prune expired replay markers"),
            Err(error) => tracing::warn!(%error, "Replay marker pruner task failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_only_old_markers() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            "dpop-proof-old.bin",
            "cloud-mint-jti-old.bin",
            "cloud-health-nonce-old.bin",
            "server-signing-key.bin",
            "cloud-mint-ed25519-public-key.bin",
            "dpop-proof-old.bin.123.tmp",
        ];
        for name in names {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        // Nothing is old enough yet.
        let report = prune_expired_replay_markers(dir.path(), SystemTime::now()).unwrap();
        assert_eq!(
            report,
            PruneReport {
                matched: 3,
                removed: 0,
                failed: 0
            }
        );
        let later = SystemTime::now() + REPLAY_MARKER_MAX_AGE + Duration::from_secs(60);
        let report = prune_expired_replay_markers(dir.path(), later).unwrap();
        assert_eq!(
            report,
            PruneReport {
                matched: 3,
                removed: 3,
                failed: 0
            }
        );
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                "cloud-mint-ed25519-public-key.bin",
                "dpop-proof-old.bin.123.tmp",
                "server-signing-key.bin"
            ]
        );
    }
}
