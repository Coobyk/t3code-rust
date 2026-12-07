//! Builds the options one Claude Code query is launched with.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::error::ClaudeError;
use crate::launch_args::{expand_home_path, LaunchArgs};
use crate::policy::{PermissionMode, QueryTools, RuntimeWorkspace};

pub const CLAUDE_T3_MCP_SERVER: &str = "t3-code";
pub const CLAUDE_T3_MCP_TOOL_WILDCARD: &str = "mcp__t3-code__*";
/// request_secret can wait an hour; exceed Claude's default 60 s timeout.
pub const CLAUDE_T3_MCP_TOOL_TIMEOUT_MS: u64 = 65 * 60 * 1_000;

/// T3 tools annotated read-only; the only ones pre-approved in a read-only sandbox.
pub const CLAUDE_READ_ONLY_T3_MCP_ALLOWED_TOOLS: [&str; 19] = [
    "mcp__t3-code__orchestrator_capabilities",
    "mcp__t3-code__list_scheduled_tasks",
    "mcp__t3-code__t3_background_wait",
    "mcp__t3-code__t3_thread_list",
    "mcp__t3-code__t3_thread_wait",
    "mcp__t3-code__t3_worktree_status",
    "mcp__t3-code__t3_worktree_list",
    "mcp__t3-code__t3_project_list",
    "mcp__t3-code__t3_project_read",
    "mcp__t3-code__t3_thread_search",
    "mcp__t3-code__t3_preview_list",
    "mcp__t3-code__t3_environment_read",
    "mcp__t3-code__t3_environment_links",
    "mcp__t3-code__t3_mcp_servers_read",
    "mcp__t3-code__t3_theme_read",
    "mcp__t3-code__html_preview",
    "mcp__t3-code__html_render",
    "mcp__t3-code__send_to_user",
    "mcp__t3-code__t3_submit_output",
];

const CLAUDE_CODE_MODEL_ALIASES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// A model selection resolved to what Claude Code is launched with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompiledModelSelection {
    pub api_model_id: String,
    pub effort: Option<String>,
    pub always_thinking_enabled: Option<bool>,
    pub fast_mode: Option<bool>,
    pub ultracode: Option<bool>,
    /// The alias of a custom model named like one, which Claude Code would otherwise expand.
    pub pinned_alias: Option<String>,
}

impl CompiledModelSelection {
    pub fn new(api_model_id: impl Into<String>) -> Self {
        Self {
            api_model_id: api_model_id.into(),
            ..Default::default()
        }
    }

    /// Marks a custom model whose id is one of Claude Code's own aliases.
    pub fn pin_alias_if_custom(mut self, is_custom_model: bool) -> Self {
        self.pinned_alias = (is_custom_model
            && CLAUDE_CODE_MODEL_ALIASES.contains(&self.api_model_id.as_str()))
        .then(|| self.api_model_id.clone());
        self
    }

    pub fn settings(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        if let Some(thinking) = self.always_thinking_enabled {
            settings.insert("alwaysThinkingEnabled".into(), json!(thinking));
        }
        if let Some(fast) = self.fast_mode {
            settings.insert("fastMode".into(), json!(fast));
        }
        if let Some(ultracode) = self.ultracode {
            settings.insert("ultracode".into(), json!(ultracode));
        }
        settings
    }

    /// Selections with the same identity can share a live query without any change.
    pub fn query_identity(&self) -> String {
        json!({
            "apiModelId": self.api_model_id,
            "effort": self.effort,
            "settings": self.settings(),
            "pinnedAlias": self.pinned_alias,
        })
        .to_string()
    }

    /// Whether `next` can be applied to a running query that was started with `self`.
    pub fn can_apply_live(&self, next: &Self) -> bool {
        self.always_thinking_enabled == next.always_thinking_enabled
            && (next.effort.is_some() || self.effort.is_none())
            && self.pinned_alias == next.pinned_alias
    }

    /// The flag settings that move a running query to this selection.
    pub fn live_flag_settings(&self) -> Value {
        let mut settings = Map::new();
        if let Some(effort) = &self.effort {
            settings.insert("effortLevel".into(), json!(effort));
        }
        settings.insert("fastMode".into(), json!(self.fast_mode));
        settings.insert("ultracode".into(), json!(self.ultracode));
        Value::Object(settings)
    }
}

/// Settings handed to Claude: a file path goes through unchanged, an object can take extra keys.
#[derive(Debug, Clone, PartialEq)]
pub enum SdkSettings {
    Path(String),
    Inline(Map<String, Value>),
}

/// Everything one query launch needs. Built by [`make_query_options`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueryOptions {
    pub model: String,
    pub permission_mode: Option<PermissionMode>,
    pub tools: Option<QueryTools>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub allow_dangerously_skip_permissions: bool,
    pub install_permission_callback: bool,
    pub include_partial_messages: bool,
    pub prompt_suggestions: bool,
    pub effort: Option<String>,
    pub adaptive_thinking: bool,
    /// A new native session id, or the id to resume.
    pub session_id: Option<String>,
    pub resume: Option<String>,
    pub resume_session_at: Option<String>,
    pub settings: Option<SdkSettings>,
    pub binary_path: Option<String>,
    pub environment: Option<BTreeMap<String, String>>,
    /// Sent over stdin after start-up so credentials stay out of argv.
    pub mcp_servers: Option<Map<String, Value>>,
    pub append_system_prompt: String,
    pub title: Option<String>,
    pub additional_directories: Vec<String>,
    pub plugin_directories: Vec<String>,
    pub cwd: Option<String>,
    pub extra_args: BTreeMap<String, Option<String>>,
    pub hooks: Vec<String>,
    pub supported_dialog_kinds: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct QueryOptionsInput<'a> {
    pub selection: CompiledModelSelection,
    pub native_thread_id: &'a str,
    pub title: Option<&'a str>,
    pub resume: bool,
    pub resume_session_at: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub workspace: Option<&'a RuntimeWorkspace>,
    pub attachments_dir: Option<&'a str>,
    pub launch_args: Option<&'a str>,
    pub binary_path: Option<&'a str>,
    pub auto_compact_window: Option<&'a str>,
    pub prompt_suggestions: bool,
    pub sdk_settings: Option<SdkSettings>,
    pub environment: Option<BTreeMap<String, String>>,
    pub mcp_servers: Option<Map<String, Value>>,
    pub tools: Option<QueryTools>,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub permission_mode: Option<PermissionMode>,
    pub install_permission_callback: bool,
    pub allow_dangerously_skip_permissions: bool,
    pub append_system_prompt_file_text: Option<&'a str>,
    /// Instructions T3 appends to the Claude Code preset prompt.
    pub runtime_instructions: &'a str,
    pub tool_search_override: bool,
    pub hooks: Vec<String>,
    pub supported_dialog_kinds: Vec<String>,
}

fn inline(settings: Option<SdkSettings>) -> Map<String, Value> {
    match settings {
        Some(SdkSettings::Inline(map)) => map,
        _ => Map::new(),
    }
}

pub fn make_query_options(input: QueryOptionsInput<'_>) -> QueryOptions {
    let launch = input.launch_args.map(LaunchArgs::parse).unwrap_or_default();
    let mut extra_args = launch.flags.clone();
    // These flags are folded into dedicated options instead of being passed through.
    for folded in [
        "add-dir",
        "plugin-dir",
        "permission-mode",
        "dangerously-skip-permissions",
        "append-system-prompt",
        "append-system-prompt-file",
        "settings",
    ] {
        extra_args.remove(folded);
    }
    let launch_permission_mode = launch
        .get("permission-mode")
        .and_then(|v| v.as_deref())
        .and_then(PermissionMode::parse);
    let launch_skip = launch
        .get("dangerously-skip-permissions")
        .is_some_and(|value| matches!(value.as_deref(), None | Some("true")));
    // The CLI puts file text before inline text and trims one trailing newline.
    let file_text = input.append_system_prompt_file_text.map(|text| {
        text.strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text)
    });
    let launch_append: Vec<&str> = [
        file_text,
        launch
            .get("append-system-prompt")
            .and_then(|value| value.as_deref()),
    ]
    .into_iter()
    .flatten()
    .filter(|text| !text.is_empty())
    .collect();

    let selection = &input.selection;
    let request_thinking_summaries = selection.always_thinking_enabled != Some(false)
        && extra_args
            .get("thinking-display")
            .and_then(|v| v.as_deref())
            != Some("omitted");
    if request_thinking_summaries && !extra_args.contains_key("thinking-display") {
        extra_args.insert("thinking-display".into(), Some("summarized".into()));
    }
    // A bare --plugin-dir still reaches Claude, which reports the missing path.
    if launch.get("plugin-dir") == Some(&None) {
        extra_args.insert("plugin-dir".into(), None);
    }

    let selection_settings = selection.settings();
    let mut settings = if selection_settings.is_empty() {
        input.sdk_settings
    } else {
        let mut merged = inline(input.sdk_settings);
        merged.extend(selection_settings);
        Some(SdkSettings::Inline(merged))
    };
    let auto_compact_window = input
        .auto_compact_window
        .filter(|window| !window.is_empty());
    if let Some(window) = auto_compact_window {
        let mut merged = inline(settings);
        merged.insert(
            "autoCompactWindow".into(),
            window
                .parse::<f64>()
                .map(|n| json!(n))
                .unwrap_or(Value::Null),
        );
        settings = Some(SdkSettings::Inline(merged));
    }
    // Claude Code expands a bare alias to its own model, so a custom model with an alias's name
    // pins the alias to itself.
    let needs_env = input.tool_search_override
        || selection.pinned_alias.is_some()
        || auto_compact_window.is_some();
    // A settings file path cannot take extra keys, so it goes through unchanged.
    if needs_env && !matches!(settings, Some(SdkSettings::Path(_))) {
        let mut merged = inline(settings);
        let mut env = merged
            .get("env")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(alias) = &selection.pinned_alias {
            env.insert(
                format!("ANTHROPIC_DEFAULT_{}_MODEL", alias.to_uppercase()),
                json!(alias),
            );
        }
        // Claude Code ranks this env var above the autoCompactWindow setting.
        if let Some(window) = auto_compact_window {
            env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), json!(window));
        }
        if input.tool_search_override {
            env.insert("ENABLE_TOOL_SEARCH".into(), json!("true"));
        }
        merged.insert("env".into(), Value::Object(env));
        settings = Some(SdkSettings::Inline(merged));
    }
    if request_thinking_summaries {
        if let Some(SdkSettings::Inline(map)) = &mut settings {
            map.insert("showThinkingSummaries".into(), json!(true));
        } else if settings.is_none() {
            let mut map = Map::new();
            map.insert("showThinkingSummaries".into(), json!(true));
            settings = Some(SdkSettings::Inline(map));
        }
    }

    let permission_mode = launch_permission_mode.or(if launch_skip {
        Some(PermissionMode::BypassPermissions)
    } else {
        Some(input.permission_mode.unwrap_or(PermissionMode::Default))
    });
    let mut append = vec![input.runtime_instructions];
    append.extend(launch_append);

    let mut additional_directories: Vec<String> = Vec::new();
    additional_directories.extend(input.cwd.map(str::to_owned));
    if let Some(workspace) = input.workspace {
        additional_directories.extend(workspace.extra_roots.iter().cloned());
    }
    additional_directories.extend(input.attachments_dir.map(str::to_owned));
    additional_directories.extend(launch.directories().iter().cloned());

    QueryOptions {
        model: selection.api_model_id.clone(),
        permission_mode,
        tools: Some(input.tools.unwrap_or_else(QueryTools::claude_code_preset)),
        allowed_tools: input.allowed_tools.unwrap_or_default(),
        disallowed_tools: input.disallowed_tools.unwrap_or_default(),
        allow_dangerously_skip_permissions: input.allow_dangerously_skip_permissions,
        install_permission_callback: input.install_permission_callback,
        include_partial_messages: true,
        prompt_suggestions: input.prompt_suggestions,
        effort: selection.effort.clone(),
        adaptive_thinking: request_thinking_summaries,
        session_id: (!input.resume).then(|| input.native_thread_id.to_owned()),
        resume: input.resume.then(|| input.native_thread_id.to_owned()),
        resume_session_at: input.resume_session_at.map(str::to_owned),
        settings,
        binary_path: input
            .binary_path
            .filter(|path| !path.is_empty())
            .map(str::to_owned),
        environment: input.environment,
        mcp_servers: input.mcp_servers,
        append_system_prompt: append.join("\n\n"),
        // T3 names threads; a supplied title skips Claude's redundant naming request.
        title: input.title.map(str::to_owned),
        additional_directories,
        plugin_directories: launch.plugin_directories().to_vec(),
        cwd: input.cwd.map(str::to_owned),
        extra_args,
        hooks: input.hooks,
        supported_dialog_kinds: input.supported_dialog_kinds,
    }
}

/// The MCP grants and server table a thread's T3 MCP session adds to a query.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct McpQueryOverrides {
    pub allowed_tools: Option<Vec<String>>,
    pub mcp_servers: Option<Map<String, Value>>,
    pub sdk_settings: Option<Map<String, Value>>,
}

/// The thread's T3 MCP endpoint and the user's own servers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct McpSessionConfig {
    pub endpoint: String,
    pub authorization_header: String,
    /// The user's servers, already in Claude's `mcpServers` entry shape.
    pub user_servers: Map<String, Value>,
    pub disabled_skills: Vec<String>,
}

/// `allowedTools` pre-approves calls; T3 tools are pre-approved for headless modes, limited to
/// read-only tools in read-only sandboxes.
pub fn mcp_query_overrides(
    session: Option<&McpSessionConfig>,
    read_only_sandbox: bool,
    allowed_tools: Option<&[String]>,
) -> McpQueryOverrides {
    let Some(session) = session else {
        return McpQueryOverrides {
            allowed_tools: allowed_tools.map(<[String]>::to_vec),
            ..Default::default()
        };
    };
    let mut allowed: Vec<String> = allowed_tools.unwrap_or(&[]).to_vec();
    let grants: Vec<&str> = if read_only_sandbox {
        CLAUDE_READ_ONLY_T3_MCP_ALLOWED_TOOLS.to_vec()
    } else {
        vec![CLAUDE_T3_MCP_TOOL_WILDCARD]
    };
    for grant in grants {
        if !allowed.iter().any(|tool| tool == grant) {
            allowed.push(grant.to_owned());
        }
    }
    // The user's servers are not pre-approved: full access already skips the prompt, so an
    // allow rule would only bypass the modes that ask to approve.
    let mut servers = session.user_servers.clone();
    servers.insert(
        CLAUDE_T3_MCP_SERVER.to_owned(),
        json!({
            "type": "http",
            "url": session.endpoint,
            "headers": { "Authorization": session.authorization_header },
            "timeout": CLAUDE_T3_MCP_TOOL_TIMEOUT_MS,
        }),
    );
    let sdk_settings = (!session.disabled_skills.is_empty()).then(|| {
        // The flag-settings layer outranks the user's and project's settings files.
        let overrides: Map<String, Value> = session
            .disabled_skills
            .iter()
            .map(|name| (name.clone(), json!("off")))
            .collect();
        let mut settings = Map::new();
        settings.insert("skillOverrides".into(), Value::Object(overrides));
        settings
    });
    McpQueryOverrides {
        allowed_tools: Some(allowed),
        mcp_servers: Some(servers),
        sdk_settings,
    }
}

/// `--settings` with the thread's skill switches on top: a skill either one turns off stays off.
pub fn with_thread_skill_settings(
    launch: Option<Map<String, Value>>,
    thread: Option<Map<String, Value>>,
) -> Option<Map<String, Value>> {
    let (Some(mut launch), Some(thread)) = (launch.clone(), thread.clone()) else {
        return launch.or(thread);
    };
    let mut skills = launch
        .get("skillOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(overrides) = thread.get("skillOverrides").and_then(Value::as_object) {
        skills.extend(overrides.clone());
    }
    launch.extend(thread);
    launch.insert("skillOverrides".into(), Value::Object(skills));
    Some(launch)
}

/// The environment additions for one query.
///
/// A delegated child is its own session, so it follows the user's subagent cache TTL like a
/// native subagent would. A resumed session's first request otherwise goes out before its MCP
/// servers connect. Explicit values already in the environment win.
pub fn query_environment(
    mut environment: BTreeMap<String, String>,
    is_subagent_thread: bool,
    subagent_prompt_cache_ttl: Option<&str>,
    resume: bool,
) -> BTreeMap<String, String> {
    if is_subagent_thread && !environment.contains_key("CLAUDE_CODE_PROMPT_CACHE_TTL") {
        if let Some(ttl) = subagent_prompt_cache_ttl.filter(|ttl| matches!(*ttl, "5m" | "1h")) {
            environment.insert("CLAUDE_CODE_PROMPT_CACHE_TTL".into(), ttl.to_owned());
        }
    }
    if resume && !environment.contains_key("MCP_CONNECTION_NONBLOCKING") {
        environment.insert("MCP_CONNECTION_NONBLOCKING".into(), "0".into());
    }
    environment
}

/// What the `--settings` launch argument resolves to before any file is read.
#[derive(Debug, Clone, PartialEq)]
pub enum LaunchArgSettings {
    Inline(Map<String, Value>),
    File(String),
}

/// A value starting with a brace is inline JSON; anything else is a path, `~` expanded and
/// otherwise relative to the thread's cwd.
pub fn launch_arg_settings(
    launch_args: &str,
    cwd: Option<&str>,
    home: &str,
) -> Result<Option<LaunchArgSettings>, ClaudeError> {
    let args = LaunchArgs::parse(launch_args);
    let Some(value) = args.get("settings") else {
        return Ok(None);
    };
    let trimmed = value.as_deref().unwrap_or("").trim();
    if trimmed.is_empty() {
        return Err(ClaudeError::SettingsLaunchArg { path: None });
    }
    // Malformed inline JSON must not become a file path in an error message.
    if trimmed.starts_with('{') {
        return match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(map)) => Ok(Some(LaunchArgSettings::Inline(map))),
            _ => Err(ClaudeError::SettingsLaunchArg { path: None }),
        };
    }
    Ok(Some(LaunchArgSettings::File(resolve_path(
        cwd,
        &expand_home_path(trimmed, home),
    ))))
}

/// Reads a settings file found by [`launch_arg_settings`].
pub async fn read_launch_arg_settings_file(path: &str) -> Result<Map<String, Value>, ClaudeError> {
    let error = || ClaudeError::SettingsLaunchArg {
        path: Some(path.to_owned()),
    };
    let text = tokio::fs::read_to_string(path).await.map_err(|_| error())?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(error()),
    }
}

/// The file `--append-system-prompt-file` names, after checking both append flags the way the
/// CLI would: a folded flag the CLI would have rejected must be rejected here too.
pub fn append_system_prompt_file(
    launch_args: &str,
    cwd: Option<&str>,
    home: &str,
) -> Result<Option<String>, ClaudeError> {
    let args = LaunchArgs::parse(launch_args);
    if args.get("append-system-prompt") == Some(&None) {
        return Err(ClaudeError::AppendSystemPromptMissingValue {
            flag: "--append-system-prompt",
        });
    }
    match args.get("append-system-prompt-file") {
        None => Ok(None),
        Some(Some(file)) if !file.is_empty() => {
            Ok(Some(resolve_path(cwd, &expand_home_path(file, home))))
        }
        Some(_) => Err(ClaudeError::AppendSystemPromptMissingValue {
            flag: "--append-system-prompt-file",
        }),
    }
}

fn resolve_path(cwd: Option<&str>, path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        std::path::Path::new(cwd.unwrap_or("."))
            .join(path)
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base<'a>() -> QueryOptionsInput<'a> {
        QueryOptionsInput {
            selection: CompiledModelSelection::new("claude-opus-5-5"),
            native_thread_id: "native-1",
            runtime_instructions: "T3 rules",
            ..Default::default()
        }
    }

    #[test]
    fn new_and_resumed_threads_use_different_identity_flags() {
        let fresh = make_query_options(base());
        assert_eq!(fresh.session_id.as_deref(), Some("native-1"));
        assert_eq!(fresh.resume, None);
        assert_eq!(fresh.permission_mode, Some(PermissionMode::Default));
        assert_eq!(fresh.tools, Some(QueryTools::claude_code_preset()));
        assert!(fresh.include_partial_messages);
        let resumed = make_query_options(QueryOptionsInput {
            resume: true,
            resume_session_at: Some("uuid-9"),
            ..base()
        });
        assert_eq!(resumed.session_id, None);
        assert_eq!(resumed.resume.as_deref(), Some("native-1"));
        assert_eq!(resumed.resume_session_at.as_deref(), Some("uuid-9"));
    }

    #[test]
    fn thinking_summaries_are_requested_unless_turned_off() {
        let on = make_query_options(base());
        assert!(on.adaptive_thinking);
        assert_eq!(
            on.extra_args["thinking-display"].as_deref(),
            Some("summarized")
        );
        assert_eq!(
            on.settings,
            Some(SdkSettings::Inline(
                json!({"showThinkingSummaries": true})
                    .as_object()
                    .unwrap()
                    .clone()
            ))
        );
        let mut selection = CompiledModelSelection::new("m");
        selection.always_thinking_enabled = Some(false);
        let off = make_query_options(QueryOptionsInput {
            selection,
            ..base()
        });
        assert!(!off.adaptive_thinking);
        assert!(!off.extra_args.contains_key("thinking-display"));
        let omitted = make_query_options(QueryOptionsInput {
            launch_args: Some("--thinking-display omitted"),
            ..base()
        });
        assert!(!omitted.adaptive_thinking);
        assert_eq!(omitted.settings, None);
    }

    #[test]
    fn launch_args_fold_into_options() {
        let options = make_query_options(QueryOptionsInput {
            launch_args: Some(
                "--dangerously-skip-permissions --add-dir /x --plugin-dir /p --append-system-prompt 'inline' --verbose --betas a",
            ),
            append_system_prompt_file_text: Some("from file\n"),
            cwd: Some("/repo"),
            attachments_dir: Some("/att"),
            workspace: Some(&RuntimeWorkspace { folders: vec![], extra_roots: vec!["/other".into()] }),
            ..base()
        });
        assert_eq!(
            options.permission_mode,
            Some(PermissionMode::BypassPermissions)
        );
        assert_eq!(
            options.additional_directories,
            ["/repo", "/other", "/att", "/x"]
        );
        assert_eq!(options.plugin_directories, ["/p"]);
        assert_eq!(
            options.append_system_prompt,
            "T3 rules\n\nfrom file\n\ninline"
        );
        assert_eq!(options.extra_args.get("betas"), Some(&Some("a".to_owned())));
        assert_eq!(options.extra_args.get("verbose"), Some(&None));
        assert!(!options.extra_args.contains_key("add-dir"));
        let explicit = make_query_options(QueryOptionsInput {
            launch_args: Some("--permission-mode plan --dangerously-skip-permissions"),
            ..base()
        });
        assert_eq!(explicit.permission_mode, Some(PermissionMode::Plan));
    }

    #[test]
    fn settings_env_carries_alias_pin_compaction_and_tool_search() {
        let selection = CompiledModelSelection::new("opus").pin_alias_if_custom(true);
        let options = make_query_options(QueryOptionsInput {
            selection,
            auto_compact_window: Some("200000"),
            tool_search_override: true,
            sdk_settings: Some(SdkSettings::Inline(
                json!({"env": {"KEEP": "1"}}).as_object().unwrap().clone(),
            )),
            ..base()
        });
        let Some(SdkSettings::Inline(settings)) = options.settings else {
            panic!("inline")
        };
        assert_eq!(settings["autoCompactWindow"], json!(200000.0));
        assert_eq!(
            settings["env"],
            json!({"KEEP": "1", "ANTHROPIC_DEFAULT_OPUS_MODEL": "opus",
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "200000", "ENABLE_TOOL_SEARCH": "true"})
        );
        let path = make_query_options(QueryOptionsInput {
            sdk_settings: Some(SdkSettings::Path("/s.json".into())),
            tool_search_override: true,
            ..base()
        });
        assert_eq!(path.settings, Some(SdkSettings::Path("/s.json".into())));
    }

    #[test]
    fn live_selection_changes() {
        let mut live = CompiledModelSelection::new("a");
        live.effort = Some("high".into());
        let mut next = CompiledModelSelection::new("b");
        assert!(
            !live.can_apply_live(&next),
            "dropping an effort needs a new query"
        );
        next.effort = Some("low".into());
        next.fast_mode = Some(true);
        assert!(live.can_apply_live(&next));
        assert_eq!(
            next.live_flag_settings(),
            json!({"effortLevel": "low", "fastMode": true, "ultracode": null})
        );
        next.always_thinking_enabled = Some(false);
        assert!(!live.can_apply_live(&next));
        assert_ne!(live.query_identity(), next.query_identity());
    }

    #[test]
    fn mcp_overrides_pre_approve_only_t3_tools() {
        let session = McpSessionConfig {
            endpoint: "http://127.0.0.1:1/mcp".into(),
            authorization_header: "Bearer t".into(),
            user_servers: json!({"docs": {"type": "stdio", "command": "docs"}})
                .as_object()
                .unwrap()
                .clone(),
            disabled_skills: vec!["deploy".into()],
        };
        let full = mcp_query_overrides(Some(&session), false, Some(&["Read".to_owned()]));
        assert_eq!(
            full.allowed_tools.unwrap(),
            ["Read", CLAUDE_T3_MCP_TOOL_WILDCARD]
        );
        let servers = full.mcp_servers.unwrap();
        assert_eq!(servers["t3-code"]["timeout"], json!(3_900_000));
        assert!(servers.contains_key("docs"));
        assert_eq!(
            full.sdk_settings.unwrap()["skillOverrides"],
            json!({"deploy": "off"})
        );
        let read_only = mcp_query_overrides(Some(&session), true, None);
        assert_eq!(read_only.allowed_tools.unwrap().len(), 19);
        assert_eq!(
            mcp_query_overrides(None, true, None),
            McpQueryOverrides::default()
        );
    }

    #[test]
    fn skill_settings_merge_and_environment() {
        let merged = with_thread_skill_settings(
            json!({"skillOverrides": {"a": "off"}, "x": 1})
                .as_object()
                .cloned(),
            json!({"skillOverrides": {"b": "off"}}).as_object().cloned(),
        )
        .unwrap();
        assert_eq!(merged["skillOverrides"], json!({"a": "off", "b": "off"}));
        assert_eq!(merged["x"], 1);
        let env = query_environment(BTreeMap::new(), true, Some("1h"), true);
        assert_eq!(env["CLAUDE_CODE_PROMPT_CACHE_TTL"], "1h");
        assert_eq!(env["MCP_CONNECTION_NONBLOCKING"], "0");
        let explicit = BTreeMap::from([("MCP_CONNECTION_NONBLOCKING".to_owned(), "1".to_owned())]);
        let env = query_environment(explicit, false, Some("1h"), true);
        assert_eq!(env["MCP_CONNECTION_NONBLOCKING"], "1");
        assert!(!env.contains_key("CLAUDE_CODE_PROMPT_CACHE_TTL"));
    }

    #[test]
    fn launch_argument_files_are_validated() {
        assert_eq!(launch_arg_settings("--model x", None, "/h"), Ok(None));
        assert_eq!(
            launch_arg_settings("--settings ~/s.json", Some("/repo"), "/h"),
            Ok(Some(LaunchArgSettings::File("/h/s.json".into())))
        );
        assert_eq!(
            launch_arg_settings("--settings rel.json", Some("/repo"), "/h"),
            Ok(Some(LaunchArgSettings::File("/repo/rel.json".into())))
        );
        assert!(matches!(
            launch_arg_settings("--settings '{\"a\":1}'", None, "/h"),
            Ok(Some(LaunchArgSettings::Inline(_)))
        ));
        assert_eq!(
            launch_arg_settings("--settings '{broken secret'", None, "/h"),
            Err(ClaudeError::SettingsLaunchArg { path: None })
        );
        assert_eq!(
            launch_arg_settings("--settings", None, "/h"),
            Err(ClaudeError::SettingsLaunchArg { path: None })
        );
        assert_eq!(
            append_system_prompt_file("--append-system-prompt", None, "/h"),
            Err(ClaudeError::AppendSystemPromptMissingValue {
                flag: "--append-system-prompt"
            })
        );
        assert_eq!(
            append_system_prompt_file("--append-system-prompt-file=", None, "/h"),
            Err(ClaudeError::AppendSystemPromptMissingValue {
                flag: "--append-system-prompt-file"
            })
        );
        assert_eq!(
            append_system_prompt_file("--append-system-prompt-file p.md", Some("/r"), "/h"),
            Ok(Some("/r/p.md".into()))
        );
    }
}
