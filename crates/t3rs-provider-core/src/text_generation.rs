//! The text generation boundary of a provider. Port of upstream `textGeneration.ts`
//! and `textGenerationPolicy.ts`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use t3rs_contracts::{
    ChatAttachment, ProjectId, ProviderSendTurnInputModelSelection as ModelSelection,
    PullRequestReviewGuideStop, TextGenerationError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextGenerationPolicyKind {
    #[default]
    Default,
    ConventionalCommits,
    RepoConventions,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TextGenerationPolicy {
    pub kind: TextGenerationPolicyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_request_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_instructions: Option<String>,
    pub infer_repository_conventions: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommitMessageGenerationInput {
    pub cwd: String,
    pub branch: Option<String>,
    pub staged_summary: String,
    pub staged_patch: String,
    pub include_branch: bool,
    pub policy: Option<TextGenerationPolicy>,
    pub model_selection: ModelSelection,
    pub project_id: Option<ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMessageGenerationResult {
    pub subject: String,
    pub body: String,
    pub branch: Option<String>,
}

/// A model and the harness it ran in, credited with making a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeProducer {
    pub model: String,
    pub harness: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrContentGenerationInput {
    pub cwd: String,
    pub base_branch: String,
    pub head_branch: String,
    pub commit_summary: String,
    pub diff_summary: String,
    pub diff_patch: String,
    pub change_request_template: Option<String>,
    pub thread_context: Option<String>,
    pub produced_by: Vec<ChangeProducer>,
    pub policy: Option<TextGenerationPolicy>,
    pub model_selection: ModelSelection,
    pub project_id: Option<ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrContentGenerationResult {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BranchNameGenerationInput {
    /// Branch naming options as stored in settings.
    pub naming: Option<serde_json::Value>,
    pub cwd: String,
    pub message: String,
    pub attachments: Vec<ChatAttachment>,
    pub model_selection: ModelSelection,
    pub project_id: Option<ProjectId>,
}

/// The thread a fork branched from, and its conversation up to the fork point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTitleForkSource {
    pub title: String,
    pub history: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadTitleGenerationInput {
    pub linked_context: Option<String>,
    pub cwd: String,
    pub message: String,
    pub project_title: Option<String>,
    pub previous_title: Option<String>,
    pub fork_source: Option<ThreadTitleForkSource>,
    pub attachments: Vec<ChatAttachment>,
    pub instructions: Option<String>,
    pub model_selection: ModelSelection,
    pub project_id: Option<ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTitleGenerationResult {
    pub title: String,
    pub needs_refinement: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewGuideStackState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewGuideStackLayer {
    pub number: u64,
    pub title: Option<String>,
    pub head_sha: Option<String>,
    pub state: ReviewGuideStackState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReviewGuideGenerationInput {
    /// A scratch checkout of the pull request's head.
    pub cwd: String,
    /// The project folder the checkout was made from; the user's own relative paths resolve here.
    pub project_cwd: String,
    pub number: u64,
    pub title: String,
    pub description: String,
    pub base_branch: String,
    pub base_commit: String,
    pub settled_review: String,
    pub instructions: Option<String>,
    pub stack: Vec<ReviewGuideStackLayer>,
    pub model_selection: ModelSelection,
    pub project_id: Option<ProjectId>,
}

/// A review guide before the server stamps head, time and model on it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewGuideGenerationResult {
    pub stops: Vec<PullRequestReviewGuideStop>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionPostProcessingInput {
    pub cwd: String,
    pub prompt: String,
    pub model_selection: ModelSelection,
}

pub type TextGenerationResult<T> = Result<T, TextGenerationError>;

/// One-shot text generation a provider instance offers besides turns.
#[async_trait]
pub trait ProviderTextGeneration: Send + Sync {
    async fn generate_transcription_post_processing(
        &self,
        input: TranscriptionPostProcessingInput,
    ) -> TextGenerationResult<String>;
    async fn generate_commit_message(
        &self,
        input: CommitMessageGenerationInput,
    ) -> TextGenerationResult<CommitMessageGenerationResult>;
    async fn generate_pr_content(
        &self,
        input: PrContentGenerationInput,
    ) -> TextGenerationResult<PrContentGenerationResult>;
    async fn generate_branch_name(
        &self,
        input: BranchNameGenerationInput,
    ) -> TextGenerationResult<String>;
    async fn generate_thread_title(
        &self,
        input: ThreadTitleGenerationInput,
    ) -> TextGenerationResult<ThreadTitleGenerationResult>;
    async fn generate_review_guide(
        &self,
        input: ReviewGuideGenerationInput,
    ) -> TextGenerationResult<ReviewGuideGenerationResult>;
}
