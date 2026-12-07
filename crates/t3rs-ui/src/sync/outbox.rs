//! Delivery rules for queued thread mutations.

use super::shell::ShellStatus;

pub const OUTBOX_MAX_RETRY_DELAY_MS: u64 = 16_000;

pub fn retry_delay_ms(attempt: u32) -> u64 {
    1_000u64
        .saturating_mul(1u64 << attempt.saturating_sub(1).min(20))
        .min(OUTBOX_MAX_RETRY_DELAY_MS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryAction {
    Wait,
    Remove,
    Send,
}

/// Whether a read of the thread's family has settled. Where the shell can leave idle
/// subagent children out, absence alone is not deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyRead {
    Pending,
    Settled,
}

pub fn delivery_action(
    is_creation: bool,
    thread_exists: bool,
    shell: ShellStatus,
    connected: bool,
    family_read: Option<FamilyRead>,
) -> DeliveryAction {
    if is_creation {
        if thread_exists {
            return DeliveryAction::Remove;
        }
        // An unsynchronized list can hide a delivered creation and cause a duplicate.
        return if connected && shell == ShellStatus::Live {
            DeliveryAction::Send
        } else {
            DeliveryAction::Wait
        };
    }
    if !thread_exists {
        return if shell == ShellStatus::Live && family_read != Some(FamilyRead::Pending) {
            DeliveryAction::Remove
        } else {
            DeliveryAction::Wait
        };
    }
    if connected {
        DeliveryAction::Send
    } else {
        DeliveryAction::Wait
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryError {
    /// The server refused the command.
    Dispatch(String),
    Authorization(String),
    /// The session dropped or could not be reached.
    Transport(String),
    /// An attachment upload failed for the wrapped reason.
    AttachmentUpload(Box<DeliveryError>),
    Other(String),
}

const NETWORK_BLOCKING_HINT: &str = "Your DNS or firewall may be blocking T3 Connect. Try another network, such as a different Wi-Fi or mobile data.";

/// Whether a message reads as a dropped transport rather than a refusal.
pub fn is_transport_error_message(message: &str) -> bool {
    let message = message.trim();
    if message.is_empty() {
        return false;
    }
    let lower = message.to_lowercase();
    const ANYWHERE: [&str; 7] = [
        "socketcloseerror",
        "socketopenerror",
        "socket is not connected",
        "unable to connect to the t3 server websocket.",
        "clientprotocolerror",
        "rpcclienterror",
        "ping timeout",
    ];
    if ANYWHERE.iter().any(|pattern| lower.contains(pattern)) {
        return true;
    }
    // Trailing text other than the network hint means a different error.
    let hint = format!(" {}", NETWORK_BLOCKING_HINT.to_lowercase());
    let tail = lower.strip_suffix(&hint).unwrap_or(&lower);
    const ENDINGS: [&str; 4] = [
        "is not connected.",
        "disconnected.",
        "stopped responding.",
        "could not establish a websocket connection.",
    ];
    if ENDINGS.iter().any(|ending| tail.ends_with(ending)) {
        return true;
    }
    // "stopped responding for 12s. It may be overloaded, asleep, or off the network."
    lower
        .strip_suffix(". it may be overloaded, asleep, or off the network.")
        .and_then(|rest| rest.strip_suffix('s'))
        .is_some_and(|rest| {
            let digits = rest.trim_end_matches(|c: char| c.is_ascii_digit());
            digits.len() < rest.len() && digits.ends_with("stopped responding for ")
        })
}

/// Refusals invalidate the payload; a dropped transport may deliver on the next try.
pub fn should_retry(error: &DeliveryError) -> bool {
    match error {
        DeliveryError::Dispatch(_) | DeliveryError::Authorization(_) => false,
        DeliveryError::Transport(_) => true,
        DeliveryError::AttachmentUpload(cause) => should_retry(cause),
        DeliveryError::Other(message) => is_transport_error_message(message),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutboxEntry<P> {
    pub command_id: String,
    pub thread_id: String,
    pub is_creation: bool,
    pub payload: P,
    pub attempt: u32,
    pub retry_at: Option<u64>,
    pub error: Option<String>,
}

/// Queued mutations, delivered in order per thread. A mutation is never replayed after
/// the server acknowledged it: the command id makes a resend of an unacknowledged one safe.
#[derive(Debug, Clone)]
pub struct Outbox<P> {
    entries: Vec<OutboxEntry<P>>,
    in_flight: Option<String>,
}

impl<P> Default for Outbox<P> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            in_flight: None,
        }
    }
}

impl<P> Outbox<P> {
    pub fn entries(&self) -> &[OutboxEntry<P>] {
        &self.entries
    }

    pub fn push(&mut self, command_id: String, thread_id: String, is_creation: bool, payload: P) {
        if self
            .entries
            .iter()
            .any(|entry| entry.command_id == command_id)
        {
            return;
        }
        self.entries.push(OutboxEntry {
            command_id,
            thread_id,
            is_creation,
            payload,
            attempt: 0,
            retry_at: None,
            error: None,
        });
    }

    /// Picks the next entry to send, dropping entries whose thread is gone. One delivery
    /// runs at a time, and an entry waiting on a retry holds back later ones on its thread.
    pub fn next(
        &mut self,
        now: u64,
        mut action: impl FnMut(&OutboxEntry<P>) -> DeliveryAction,
    ) -> Option<&OutboxEntry<P>> {
        if self.in_flight.is_some() {
            return None;
        }
        self.entries
            .retain(|entry| action(entry) != DeliveryAction::Remove);
        let mut held: Vec<&str> = Vec::new();
        let mut chosen = None;
        for (index, entry) in self.entries.iter().enumerate() {
            if held.contains(&entry.thread_id.as_str()) {
                continue;
            }
            let due = entry.retry_at.is_none_or(|at| now >= at);
            if due && action(entry) == DeliveryAction::Send {
                chosen = Some(index);
                break;
            }
            held.push(&entry.thread_id);
        }
        let index = chosen?;
        self.entries[index].attempt += 1;
        self.in_flight = Some(self.entries[index].command_id.clone());
        Some(&self.entries[index])
    }

    pub fn delivered(&mut self, command_id: &str) {
        self.settle(command_id);
        self.entries.retain(|entry| entry.command_id != command_id);
    }

    /// Returns the entry when the failure is final, so the caller can restore its draft.
    pub fn failed(
        &mut self,
        command_id: &str,
        error: &DeliveryError,
        message: &str,
        now: u64,
    ) -> Option<OutboxEntry<P>> {
        self.settle(command_id);
        let index = self
            .entries
            .iter()
            .position(|entry| entry.command_id == command_id)?;
        if should_retry(error) {
            let entry = &mut self.entries[index];
            entry.retry_at = Some(now + retry_delay_ms(entry.attempt));
            entry.error = Some(message.to_owned());
            return None;
        }
        let mut entry = self.entries.remove(index);
        entry.error = Some(message.to_owned());
        Some(entry)
    }

    fn settle(&mut self, command_id: &str) {
        if self.in_flight.as_deref() == Some(command_id) {
            self.in_flight = None;
        }
    }

    pub fn next_retry_at(&self) -> Option<u64> {
        self.entries.iter().filter_map(|entry| entry.retry_at).min()
    }
}
