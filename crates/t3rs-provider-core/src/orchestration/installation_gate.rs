//! Keeps provider work and installation updates apart. Port of upstream
//! `ProviderInstallationGate.ts`.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};

use t3rs_contracts::ProviderInstanceId;
use tokio::sync::RwLock;

/// Provider work shares an instance's gate; an update takes it alone. The lock is
/// write-preferring: once an update waits, new work queues behind it.
#[derive(Default)]
pub struct ProviderInstallationGate {
    // Instances are few and configured, so their gates are kept for the server's lifetime.
    gates: Mutex<HashMap<String, Arc<RwLock<()>>>>,
}

impl ProviderInstallationGate {
    pub fn new() -> Self {
        Self::default()
    }

    fn gate_for(&self, instance_id: &str) -> Arc<RwLock<()>> {
        Arc::clone(
            self.gates
                .lock()
                .expect("gates lock")
                .entry(instance_id.to_owned())
                .or_default(),
        )
    }

    /// Runs provider work once no update of the instance's installation is running or waiting.
    pub async fn execute<T>(
        &self,
        instance_id: &ProviderInstanceId,
        work: impl Future<Output = T>,
    ) -> T {
        let gate = self.gate_for(instance_id.as_str());
        let _shared = gate.read().await;
        work.await
    }

    /// Runs an installation update after the instances' in-flight work, excluding new work.
    pub async fn update<T>(
        &self,
        instance_ids: &[ProviderInstanceId],
        work: impl Future<Output = T>,
    ) -> T {
        // A stable order keeps two updates that share instances from deadlocking.
        let ordered: BTreeSet<&str> = instance_ids.iter().map(|id| id.as_str()).collect();
        let gates: Vec<_> = ordered.into_iter().map(|id| self.gate_for(id)).collect();
        let mut held = Vec::with_capacity(gates.len());
        for gate in &gates {
            held.push(gate.write().await);
        }
        work.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn update_waits_for_work_and_holds_back_new_work() {
        let gate = Arc::new(ProviderInstallationGate::new());
        let codex = ProviderInstanceId::new("codex");
        let order = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicUsize::new(0));
        let spawn_work = |name: &'static str, delay: u64| {
            let (gate, codex, order, running) =
                (gate.clone(), codex.clone(), order.clone(), running.clone());
            tokio::spawn(async move {
                gate.execute(&codex, async {
                    running.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    order.lock().unwrap().push(name);
                })
                .await;
            })
        };
        let first = spawn_work("first", 100);
        let second = spawn_work("second", 100);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(running.load(Ordering::SeqCst), 2);
        let update = {
            let (gate, codex, order, running) =
                (gate.clone(), codex.clone(), order.clone(), running.clone());
            tokio::spawn(async move {
                gate.update(&[codex.clone(), codex], async {
                    assert_eq!(running.load(Ordering::SeqCst), 0);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    order.lock().unwrap().push("update");
                })
                .await;
            })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        let late = spawn_work("late", 1);
        for task in [first, second, update, late] {
            task.await.unwrap();
        }
        let order = order.lock().unwrap().clone();
        assert_eq!(&order[2..], ["update", "late"]);
    }

    #[tokio::test]
    async fn other_instances_are_not_blocked() {
        let gate = ProviderInstallationGate::new();
        let value = gate
            .update(&[ProviderInstanceId::new("codex")], async {
                gate.execute(&ProviderInstanceId::new("claude"), async { 7 })
                    .await
            })
            .await;
        assert_eq!(value, 7);
    }
}
