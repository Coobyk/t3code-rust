//! A line transport: what a JSONL protocol client needs from its peer.
//!
//! Production transports wrap a child process; tests script the peer in memory.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;

use super::process::{self, ChildProcess, ExitInfo, Inbound, ProcessError, SpawnSpec};

#[async_trait]
pub trait Terminator: Send + Sync {
    /// Stops the peer. Idempotent.
    async fn terminate(&self);
    fn exit_info(&self) -> Option<ExitInfo> {
        None
    }
    fn stderr_tail(&self) -> String {
        String::new()
    }
}

#[async_trait]
impl Terminator for ChildProcess {
    async fn terminate(&self) {
        ChildProcess::terminate(self).await;
    }
    fn exit_info(&self) -> Option<ExitInfo> {
        ChildProcess::exit_info(self)
    }
    fn stderr_tail(&self) -> String {
        ChildProcess::stderr_tail(self)
    }
}

pub struct LineTransport {
    pub outgoing: mpsc::UnboundedSender<String>,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
    pub terminator: Arc<dyn Terminator>,
}

impl LineTransport {
    pub fn spawn(spec: &SpawnSpec, max_record_bytes: usize) -> Result<Self, ProcessError> {
        let (child, inbound) = process::spawn(spec, max_record_bytes)?;
        let child = Arc::new(child);
        let (outgoing, mut lines) = mpsc::unbounded_channel::<String>();
        let writer = Arc::clone(&child);
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if writer.send_line(&line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            outgoing,
            inbound,
            terminator: child,
        })
    }
}

/// The peer side of an in-memory transport.
pub struct MemoryPeer {
    /// Lines the client wrote.
    pub received: mpsc::UnboundedReceiver<String>,
    /// Lines (or closure) the client will read.
    pub send: mpsc::UnboundedSender<Inbound>,
    pub terminated: Arc<std::sync::atomic::AtomicBool>,
}

struct MemoryTerminator {
    terminated: Arc<std::sync::atomic::AtomicBool>,
    inbound: mpsc::UnboundedSender<Inbound>,
}

#[async_trait]
impl Terminator for MemoryTerminator {
    async fn terminate(&self) {
        if !self
            .terminated
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = self.inbound.send(Inbound::Closed {
                exit: Some(ExitInfo {
                    code: None,
                    signal: Some(15),
                }),
            });
        }
    }
}

/// A connected transport/peer pair with no process behind it.
pub fn memory_transport() -> (LineTransport, MemoryPeer) {
    let (outgoing, received) = mpsc::unbounded_channel();
    let (send, inbound) = mpsc::unbounded_channel();
    let terminated = Arc::new(std::sync::atomic::AtomicBool::new(false));
    (
        LineTransport {
            outgoing,
            inbound,
            terminator: Arc::new(MemoryTerminator {
                terminated: Arc::clone(&terminated),
                inbound: send.clone(),
            }),
        },
        MemoryPeer {
            received,
            send,
            terminated,
        },
    )
}
