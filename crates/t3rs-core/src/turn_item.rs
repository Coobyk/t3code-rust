//! Uniform read access to the turn-item unions.
//!
//! The contracts expose the same 27 turn-item members through three unions:
//! the closed event payload and the two open projection forms. Projection
//! logic only needs a handful of shared fields, read here without caring
//! which union holds the item. Unknown future members are read from their
//! preserved raw JSON.

use t3rs_contracts::{
    OrchestrationV2ThreadProjectionTurnItemsItem as StoredTurnItem,
    OrchestrationV2ThreadProjectionVisibleTurnItemsItemItem as VisibleTurnItem,
    OrchestrationV2TurnItem, UnknownMember,
};

/// The fields every turn item shares, borrowed from whichever member holds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnItemFields<'a> {
    /// The wire discriminant, e.g. `user_message`.
    pub kind: &'a str,
    pub id: &'a str,
    pub thread_id: &'a str,
    pub run_id: Option<&'a str>,
    pub node_id: Option<&'a str>,
    pub status: &'a str,
    pub ordinal: u64,
    /// Only user messages carry an input intent.
    pub input_intent: Option<&'a str>,
}

pub trait TurnItemView {
    fn fields(&self) -> TurnItemFields<'_>;
}

fn unknown_fields(member: &UnknownMember) -> TurnItemFields<'_> {
    let text = |key: &str| member.raw.get(key).and_then(|value| value.as_str());
    TurnItemFields {
        kind: &member.tag,
        id: text("id").unwrap_or_default(),
        thread_id: text("threadId").unwrap_or_default(),
        run_id: text("runId"),
        node_id: text("nodeId"),
        status: text("status").unwrap_or_default(),
        ordinal: member
            .raw
            .get("ordinal")
            .and_then(|value| value.as_u64())
            .unwrap_or(0),
        input_intent: text("inputIntent"),
    }
}

macro_rules! for_each_turn_item_member {
    ($callback:ident!($($args:tt)*)) => {
        $callback!($($args)* [
            Notification = "notification",
            UserMessage = "user_message",
            AssistantMessage = "assistant_message",
            Reasoning = "reasoning",
            ProposedPlan = "proposed_plan",
            TodoList = "todo_list",
            UserInputRequest = "user_input_request",
            FileChange = "file_change",
            CommandExecution = "command_execution",
            FileSearch = "file_search",
            WebSearch = "web_search",
            ApprovalRequest = "approval_request",
            Checkpoint = "checkpoint",
            RunInterruptRequest = "run_interrupt_request",
            RunInterruptResult = "run_interrupt_result",
            SystemNotice = "system_notice",
            Error = "error",
            Compaction = "compaction",
            Handoff = "handoff",
            Fork = "fork",
            ThreadCreated = "thread_created",
            SecretRequest = "secret_request",
            LinkRequest = "link_request",
            FeedbackRequest = "feedback_request",
            HandoffRequest = "handoff_request",
            Subagent = "subagent",
            DynamicTool = "dynamic_tool",
        ]);
    };
}

macro_rules! impl_turn_item_view {
    ($ty:ty, { $($unknown:tt)* } [$($variant:ident = $kind:literal,)+]) => {
        impl TurnItemView for $ty {
            fn fields(&self) -> TurnItemFields<'_> {
                let input_intent = match self {
                    Self::UserMessage(item) => Some(item.input_intent.as_str()),
                    _ => None,
                };
                match self {
                    $(Self::$variant(item) => TurnItemFields {
                        kind: $kind,
                        id: item.id.as_str(),
                        thread_id: item.thread_id.as_str(),
                        run_id: item.run_id.as_ref().map(|id| id.as_str()),
                        node_id: item.node_id.as_ref().map(|id| id.as_str()),
                        status: item.status.as_str(),
                        ordinal: item.ordinal,
                        input_intent,
                    },)+
                    $($unknown)*
                }
            }
        }
    };
}

macro_rules! impl_turn_item_from {
    ($from:ty => $to:ty, { $($unknown:tt)* } [$($variant:ident = $kind:literal,)+]) => {
        impl IntoTurnItem<$to> for $from {
            fn into_turn_item(self) -> $to {
                match self {
                    $(Self::$variant(item) => <$to>::$variant(item),)+
                    $($unknown)*
                }
            }
        }
    };
}

/// Moves an item between the turn-item unions without re-encoding it.
pub trait IntoTurnItem<Target> {
    fn into_turn_item(self) -> Target;
}

for_each_turn_item_member!(impl_turn_item_view!(OrchestrationV2TurnItem, {}));
for_each_turn_item_member!(impl_turn_item_view!(StoredTurnItem, {
    Self::Unknown(member) => unknown_fields(member),
}));
for_each_turn_item_member!(impl_turn_item_view!(VisibleTurnItem, {
    Self::Unknown(member) => unknown_fields(member),
}));
for_each_turn_item_member!(impl_turn_item_from!(OrchestrationV2TurnItem => StoredTurnItem, {}));
for_each_turn_item_member!(impl_turn_item_from!(OrchestrationV2TurnItem => VisibleTurnItem, {}));
for_each_turn_item_member!(impl_turn_item_from!(StoredTurnItem => VisibleTurnItem, {
    Self::Unknown(member) => VisibleTurnItem::Unknown(member),
}));
