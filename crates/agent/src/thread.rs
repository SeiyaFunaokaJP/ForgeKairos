use crate::db::DbPermissionJudgement;
use crate::tool_permissions::{
    PERMISSION_JUDGE_ERROR_REASON, PERMISSION_JUDGE_NO_MODEL_REASON, PERMISSION_JUDGE_TIMEOUT,
    PERMISSION_JUDGE_TIMEOUT_REASON, PermissionJudgeCacheKey, PermissionJudgeContext,
    PermissionJudgeVerdict, ThreadPermissionJudge, build_permission_judge_prompt,
    parse_permission_judge_response, permission_judge_system_prompt,
};
use crate::{
    AnnotateCodeTool, CallHierarchyTool, ClearAnnotationsTool, CodeTourTool, HighlightCodeTool,
    HoverTool, SearchSymbolsTool, ZED_AGENT_ASSIST_LABEL,
};
use crate::{
    ApplyCodeActionTool, AskUserTool, BrowserClickTool, BrowserCloseTabTool, BrowserEvalTool,
    BrowserHoverTool, BrowserNavigateTool, BrowserOpenTabTool, BrowserPressKeyTool,
    BrowserScrollTool, BrowserSelectTabTool, BrowserSetValueTool, BrowserTypeTool, CodeActionStore,
    ContextServerRegistry, CopyPathTool, CreateDirectoryTool, CreateThreadTool, DbLanguageModel,
    DbThread, DeletePathTool, DiagnosticsTool, EditFileTool, FetchTool, FindPathTool,
    FindReferencesTool, GetCodeActionsTool, GitDiffTool, GitTool, GoToDefinitionTool, GrepTool,
    ListAgentsAndModelsTool, ListDirectoryTool, MovePathTool, ProjectSnapshot, ReadFileTool,
    RenameTool, RepoMapTool, RepoMapToolInput, SandboxedTerminalTool, SpawnAgentTool,
    SystemPromptTemplate, Template, Templates, TerminalExecution, TerminalTool,
    ToolPermissionDecision, WebSearchTool, WriteFileTool,
    decide_permission_for_paths_outside_project, decide_permission_from_settings,
    decide_terminal_permission,
};
use acp_thread::{AgentModelId, ClientUserMessageId, MentionUri, ProcessOutput};
use action_log::ActionLog;
use agent_settings::UserAgentsMd;
use ide_query::AssistSource;

use crate::sandboxing::{
    SandboxRequest, ThreadSandbox, ThreadSandboxGrants, sandbox_git_dirs,
    sandbox_worktree_writable_paths, sandboxing_available_for_project,
    sandboxing_enabled_for_thread,
};
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::{
    AgentProfileId, AgentProfileSettings, AgentSettings, AutoCompactThreshold, COMPACTION_PROMPT,
    McpSelection, SUMMARIZE_THREAD_DETAILED_PROMPT, SUMMARIZE_THREAD_PROMPT, builtin_profiles,
};
use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Local, Utc};
use client::UserStore;
use cloud_api_types::Plan;
use collections::{HashMap, HashSet, IndexMap};
use fs::Fs;
use futures::{
    FutureExt,
    channel::{mpsc, oneshot},
    future::Shared,
    stream::FuturesUnordered,
};
use futures::{StreamExt, stream};
use gpui::{
    App, AppContext, AsyncApp, Context, Entity, EventEmitter, ReadGlobal as _, SharedString, Task,
    WeakEntity,
};
use heck::ToSnakeCase as _;
use language_model::{
    CompletionIntent, LanguageModel, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelId, LanguageModelImage, LanguageModelProviderId, LanguageModelRegistry,
    LanguageModelRequest, LanguageModelRequestMessage, LanguageModelRequestTool,
    LanguageModelToolChoice, LanguageModelToolResult, LanguageModelToolResultContent,
    LanguageModelToolUse, LanguageModelToolUseId, MessageContent, PromptCompactionStrategy,
    ProviderErrorCategory, Role, SelectedModel, Speed, StopReason, TokenUsage,
    ZED_CLOUD_PROVIDER_ID,
};
use project::{Project, WorktreeId, trusted_worktrees::TrustedWorktrees};
use prompt_store::ProjectContext;
use schemars::{JsonSchema, Schema};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use settings::{
    LanguageModelSelection, Settings, SettingsContent, SettingsStore, ToolPermissionMode,
    update_settings_file,
};
use std::fmt::Write;
use std::{cell::RefCell, ops::ControlFlow};
use std::{
    collections::BTreeMap,
    marker::PhantomData,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use util::{ResultExt, debug_panic, markdown::MarkdownCodeBlock, paths::PathStyle};
use uuid::Uuid;

const TOOL_CANCELED_MESSAGE: &str = "Tool canceled by user";
const TOOL_CALL_INTERRUPTED_BY_FOLLOW_UP_MESSAGE: &str =
    "Permission denied: user sent a follow-up message instead of approving the tool call.";
pub(crate) const FOLLOW_UP_PERMISSION_DENIED_OPTION_ID: &str = "follow_up_permission_denied";
pub const MAX_TOOL_NAME_LENGTH: usize = 64;
pub const MAX_SUBAGENT_DEPTH: u8 = 1;

pub(crate) fn provider_compatible_tool_name(tool_name: &str) -> String {
    let mut sanitized = String::new();
    for character in tool_name.chars() {
        if sanitized.len() >= MAX_TOOL_NAME_LENGTH {
            break;
        }

        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        sanitized.push_str("tool");
    }

    sanitized
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxStatusKey {
    pub settings_sandbox: ThreadSandbox,
    pub thread_policy: sandbox::SandboxPolicy,
    pub baseline_writable_paths: Vec<PathBuf>,
    pub git_paths: Vec<PathBuf>,
}

/// The sandbox status the UI shows. The settings layer can turn the sandbox
/// off entirely, while this thread's grants only ever widen it (ADR-F46), so
/// the thread layer is always a policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedSandboxStatus {
    pub settings_sandbox: ThreadSandbox,
    pub thread_policy: sandbox::SandboxPolicy,
    pub baseline_writable_paths: Vec<PathBuf>,
}

pub enum SandboxStatusRefresh {
    Ready(VerifiedSandboxStatus),
    Pending(Task<VerifiedSandboxStatus>),
}

/// The smallest context window for which auto-compaction still runs. Below it
/// there isn't enough headroom for a compaction pass to be worthwhile, so the
/// thread is left uncompacted and the UI warns the user instead.
///
/// Upstream hardcoded 80,000; this fork reads
/// `agent.auto_compact_min_context_window` because local models routinely ship a
/// context window below that and would otherwise never compact at all
/// (TODO F13 ③).
pub fn min_compaction_context_window(cx: &App) -> u64 {
    AgentSettings::get_global(cx).auto_compact_min_context_window
}

// Using the heuristic that 1 token is about 4 bytes, keep the last 80K bytes of user-message content (~20k tokens).
const COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET: usize = 80_000;

/// Returned when a turn is attempted but no language model has been selected.
#[derive(Debug)]
pub struct NoModelConfiguredError;

impl std::fmt::Display for NoModelConfiguredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no language model configured")
    }
}

impl std::error::Error for NoModelConfiguredError {}

/// Context passed to a subagent thread for lifecycle management
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubagentContext {
    /// ID of the parent thread
    pub parent_thread_id: acp_v2::SessionId,

    /// Current depth level (0 = root agent, 1 = first-level subagent, etc.)
    pub depth: u8,

    /// How each run of this subagent ended, so its cards keep their outcomes after a reload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<SubagentOutcome>,
}

/// How one run of a subagent ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubagentOutcome {
    /// The number of entries in the subagent's transcript when the run ended.
    pub entry_count: usize,
    pub stop_reason: acp_v2::StopReason,
}

/// The ID of the user prompt that initiated a request.
///
/// This equates to the user physically submitting a message to the model (e.g., by pressing the Enter key).
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Serialize, Deserialize)]
pub struct PromptId(Arc<str>);

impl PromptId {
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string().into())
    }
}

impl std::fmt::Display for PromptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub(crate) const MAX_RETRY_ATTEMPTS: u8 = 4;
pub(crate) const BASE_RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
enum RetryStrategy {
    ExponentialBackoff,
    FixedDelay { delay: Duration, max_attempts: u8 },
}

impl RetryStrategy {
    fn delay_after(&self, error: &LanguageModelCompletionError, attempt: u8) -> Option<Duration> {
        if attempt == 0 {
            return None;
        }
        match self {
            RetryStrategy::ExponentialBackoff => (attempt <= MAX_RETRY_ATTEMPTS)
                .then(|| error.retry_delay(attempt as usize))
                .flatten(),
            RetryStrategy::FixedDelay {
                delay,
                max_attempts,
            } => (attempt <= *max_attempts).then_some(*delay),
        }
    }

    fn max_attempts(&self) -> u8 {
        match self {
            RetryStrategy::ExponentialBackoff => MAX_RETRY_ATTEMPTS,
            RetryStrategy::FixedDelay { max_attempts, .. } => *max_attempts,
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Message {
    User(UserMessage),
    Agent(AgentMessage),
    Resume,
    Compaction(CompactionInfo),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum CompactionInfo {
    Summary(SharedString),
    ProviderNative {
        provider: LanguageModelProviderId,
        items: Vec<serde_json::Value>,
    },
}

impl CompactionInfo {
    fn to_request(&self) -> Vec<LanguageModelRequestMessage> {
        match self {
            Self::Summary(summary) => vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![format!(
                    "The previous conversation was compacted. Use this summary as context:\n\n{}",
                    summary
                )
                .into()],
                cache: false,
                reasoning_details: None,
            }],
            Self::ProviderNative { .. } => Vec::new(),
        }
    }
}

impl Message {
    pub fn as_agent_message(&self) -> Option<&AgentMessage> {
        match self {
            Message::Agent(agent_message) => Some(agent_message),
            _ => None,
        }
    }

    pub fn to_request(&self) -> Vec<LanguageModelRequestMessage> {
        match self {
            Message::User(message) => {
                if message.content.is_empty() {
                    vec![]
                } else {
                    vec![message.to_request()]
                }
            }
            Message::Agent(message) => message.to_request(),
            Message::Compaction(info) => info.to_request(),
            Message::Resume => vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Continue where you left off".into()],
                cache: false,
                reasoning_details: None,
            }],
        }
    }

    pub fn to_markdown(&self) -> String {
        match self {
            Message::User(message) => message.to_markdown(),
            Message::Agent(message) => message.to_markdown(),
            Message::Resume => "[resume]\n".into(),
            Message::Compaction(CompactionInfo::Summary(summary)) => {
                format!("## Context Compaction (Completed)\n\n{summary}\n\n")
            }
            Message::Compaction(CompactionInfo::ProviderNative { .. }) => {
                "## Context Compaction (Completed)\n\n".into()
            }
        }
    }

    pub fn role(&self) -> Role {
        match self {
            Message::User(_) | Message::Resume | Message::Compaction(_) => Role::User,
            Message::Agent(_) => Role::Assistant,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMessage {
    pub id: ClientUserMessageId,
    pub content: Arc<[UserMessageContent]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserMessageContent {
    Text(String),
    Mention {
        uri: MentionUri,
        content: SharedString,
    },
    Image(LanguageModelImage),
}

impl UserMessage {
    pub fn to_markdown(&self) -> String {
        let mut markdown = String::new();

        for content in &*self.content {
            match content {
                UserMessageContent::Text(text) => {
                    markdown.push_str(text);
                    markdown.push('\n');
                }
                UserMessageContent::Image(_) => {
                    markdown.push_str("<image />\n");
                }
                UserMessageContent::Mention { uri, content } => {
                    if !content.is_empty() {
                        let _ = writeln!(&mut markdown, "{}\n\n{}", uri.as_link(), content);
                    } else {
                        let _ = writeln!(&mut markdown, "{}", uri.as_link());
                    }
                }
            }
        }

        markdown
    }

    fn to_request(&self) -> LanguageModelRequestMessage {
        let mut message = LanguageModelRequestMessage {
            role: Role::User,
            content: Vec::with_capacity(self.content.len()),
            cache: false,
            reasoning_details: None,
        };

        const OPEN_CONTEXT: &str = "<context>\n\
            The following items were attached by the user. \
            They are up-to-date and don't need to be re-read.\n\n";

        const OPEN_FILES_TAG: &str = "<files>";
        const OPEN_DIRECTORIES_TAG: &str = "<directories>";
        const OPEN_SYMBOLS_TAG: &str = "<symbols>";
        const OPEN_SELECTIONS_TAG: &str = "<selections>";
        const OPEN_THREADS_TAG: &str = "<threads>";
        const OPEN_FETCH_TAG: &str = "<fetched_urls>";
        const OPEN_RULES_TAG: &str =
            "<rules>\nThe user has specified the following rules that should be applied:\n";
        const OPEN_DIAGNOSTICS_TAG: &str = "<diagnostics>";
        const OPEN_DIFFS_TAG: &str = "<diffs>";
        const MERGE_CONFLICT_TAG: &str = "<merge_conflicts>";
        const OPEN_SKILLS_TAG: &str =
            "<skills>\nThe user has attached the following agent skills:\n";

        let mut file_context = OPEN_FILES_TAG.to_string();
        let mut directory_context = OPEN_DIRECTORIES_TAG.to_string();
        let mut symbol_context = OPEN_SYMBOLS_TAG.to_string();
        let mut selection_context = OPEN_SELECTIONS_TAG.to_string();
        let mut thread_context = OPEN_THREADS_TAG.to_string();
        let mut fetch_context = OPEN_FETCH_TAG.to_string();
        let mut rules_context = OPEN_RULES_TAG.to_string();
        let mut diagnostics_context = OPEN_DIAGNOSTICS_TAG.to_string();
        let mut diffs_context = OPEN_DIFFS_TAG.to_string();
        let mut merge_conflict_context = MERGE_CONFLICT_TAG.to_string();
        let mut skills_context = OPEN_SKILLS_TAG.to_string();

        for chunk in &*self.content {
            let chunk = match chunk {
                UserMessageContent::Text(text) => {
                    language_model::MessageContent::Text(text.clone())
                }
                UserMessageContent::Image(value) => {
                    language_model::MessageContent::Image(value.clone())
                }
                UserMessageContent::Mention { uri, content } => {
                    match uri {
                        MentionUri::File { abs_path } => {
                            write!(
                                &mut file_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: &codeblock_tag(abs_path, None),
                                    text: content,
                                }
                            )
                            .ok();
                        }
                        MentionUri::PastedImage { .. } => {
                            debug_panic!("pasted image URI should not be used in mention content")
                        }
                        MentionUri::Directory { .. } => {
                            write!(&mut directory_context, "\n{}\n", content).ok();
                        }
                        MentionUri::Symbol {
                            abs_path: path,
                            line_range,
                            ..
                        } => {
                            write!(
                                &mut symbol_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: &codeblock_tag(path, Some(line_range)),
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Selection {
                            abs_path: path,
                            line_range,
                            ..
                        } => {
                            write!(
                                &mut selection_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: &codeblock_tag(
                                        path.as_deref().unwrap_or("Untitled".as_ref()),
                                        Some(line_range)
                                    ),
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Thread { .. } => {
                            write!(&mut thread_context, "\n{}\n", content).ok();
                        }
                        MentionUri::Rule { .. } => {
                            // Deprecated: keeps legacy rule mentions as context.
                            write!(
                                &mut rules_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: "",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Fetch { url } => {
                            write!(&mut fetch_context, "\nFetch: {}\n\n{}", url, content).ok();
                        }
                        MentionUri::Diagnostics { .. } => {
                            write!(&mut diagnostics_context, "\n{}\n", content).ok();
                        }
                        MentionUri::TerminalSelection { .. } => {
                            write!(
                                &mut selection_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: "console",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::GitDiff { base_ref } => {
                            write!(
                                &mut diffs_context,
                                "\nBranch diff against {}:\n{}",
                                base_ref,
                                MarkdownCodeBlock {
                                    tag: "diff",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::MergeConflict { file_path } => {
                            write!(
                                &mut merge_conflict_context,
                                "\nMerge conflict in {}:\n{}",
                                file_path,
                                MarkdownCodeBlock {
                                    tag: "diff",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Skill { name, source, .. } => {
                            let label = format!("{} ({})", name, source);
                            write!(&mut skills_context, "\nSkill: {}\n{}\n", label, content).ok();
                        }
                    }

                    language_model::MessageContent::Text(uri.as_link().to_string())
                }
            };

            message.content.push(chunk);
        }

        let len_before_context = message.content.len();

        if file_context.len() > OPEN_FILES_TAG.len() {
            file_context.push_str("</files>\n");
            message
                .content
                .push(language_model::MessageContent::Text(file_context));
        }

        if directory_context.len() > OPEN_DIRECTORIES_TAG.len() {
            directory_context.push_str("</directories>\n");
            message
                .content
                .push(language_model::MessageContent::Text(directory_context));
        }

        if symbol_context.len() > OPEN_SYMBOLS_TAG.len() {
            symbol_context.push_str("</symbols>\n");
            message
                .content
                .push(language_model::MessageContent::Text(symbol_context));
        }

        if selection_context.len() > OPEN_SELECTIONS_TAG.len() {
            selection_context.push_str("</selections>\n");
            message
                .content
                .push(language_model::MessageContent::Text(selection_context));
        }

        if diffs_context.len() > OPEN_DIFFS_TAG.len() {
            diffs_context.push_str("</diffs>\n");
            message
                .content
                .push(language_model::MessageContent::Text(diffs_context));
        }

        if thread_context.len() > OPEN_THREADS_TAG.len() {
            thread_context.push_str("</threads>\n");
            message
                .content
                .push(language_model::MessageContent::Text(thread_context));
        }

        if fetch_context.len() > OPEN_FETCH_TAG.len() {
            fetch_context.push_str("</fetched_urls>\n");
            message
                .content
                .push(language_model::MessageContent::Text(fetch_context));
        }

        if rules_context.len() > OPEN_RULES_TAG.len() {
            rules_context.push_str("</user_rules>\n");
            message
                .content
                .push(language_model::MessageContent::Text(rules_context));
        }

        if diagnostics_context.len() > OPEN_DIAGNOSTICS_TAG.len() {
            diagnostics_context.push_str("</diagnostics>\n");
            message
                .content
                .push(language_model::MessageContent::Text(diagnostics_context));
        }

        if skills_context.len() > OPEN_SKILLS_TAG.len() {
            skills_context.push_str("</skills>\n");
            message
                .content
                .push(language_model::MessageContent::Text(skills_context));
        }

        if merge_conflict_context.len() > MERGE_CONFLICT_TAG.len() {
            merge_conflict_context.push_str("</merge_conflicts>\n");
            message
                .content
                .push(language_model::MessageContent::Text(merge_conflict_context));
        }

        if message.content.len() > len_before_context {
            message.content.insert(
                len_before_context,
                language_model::MessageContent::Text(OPEN_CONTEXT.into()),
            );
            message
                .content
                .push(language_model::MessageContent::Text("</context>".into()));
        }

        message
    }
}

fn codeblock_tag(full_path: &Path, line_range: Option<&RangeInclusive<u32>>) -> String {
    let mut result = String::new();

    if let Some(extension) = full_path.extension().and_then(|ext| ext.to_str()) {
        let _ = write!(result, "{} ", extension);
    }

    let _ = write!(result, "{}", full_path.display());

    if let Some(range) = line_range {
        if range.start() == range.end() {
            let _ = write!(result, ":{}", range.start() + 1);
        } else {
            let _ = write!(result, ":{}-{}", range.start() + 1, range.end() + 1);
        }
    }

    result
}

impl AgentMessage {
    pub fn to_markdown(&self) -> String {
        let mut markdown = String::new();

        for content in &self.content {
            match content {
                AgentMessageContent::Text(text) => {
                    markdown.push_str(text);
                    markdown.push('\n');
                }
                AgentMessageContent::Thinking { text, .. } => {
                    markdown.push_str("<think>");
                    markdown.push_str(text);
                    markdown.push_str("</think>\n");
                }
                AgentMessageContent::RedactedThinking(_) => {
                    markdown.push_str("<redacted_thinking />\n")
                }
                AgentMessageContent::ToolUse(tool_use) => {
                    markdown.push_str(&format!(
                        "**Tool Use**: {} (ID: {})\n",
                        tool_use.name, tool_use.id
                    ));
                    markdown.push_str(&format!(
                        "{}\n",
                        MarkdownCodeBlock {
                            tag: "json",
                            text: &format!("{:#}", tool_use.input.to_display_json())
                        }
                    ));
                }
            }
        }

        for tool_result in self.tool_results.values() {
            markdown.push_str(&format!(
                "**Tool Result**: {} (ID: {})\n\n",
                tool_result.tool_name, tool_result.tool_use_id
            ));
            if tool_result.is_error {
                markdown.push_str("**ERROR:**\n");
            }

            for part in &tool_result.content {
                match part {
                    LanguageModelToolResultContent::Text(text) => {
                        writeln!(markdown, "{text}\n").ok();
                    }
                    LanguageModelToolResultContent::Image(_) => {
                        writeln!(markdown, "<image />\n").ok();
                    }
                }
            }

            if let Some(output) = tool_result.output.as_ref() {
                writeln!(
                    markdown,
                    "**Debug Output**:\n\n```json\n{}\n```\n",
                    serde_json::to_string_pretty(output).unwrap()
                )
                .unwrap();
            }
        }

        markdown
    }

    pub fn to_request(&self) -> Vec<LanguageModelRequestMessage> {
        let mut assistant_message = LanguageModelRequestMessage {
            role: Role::Assistant,
            content: Vec::with_capacity(self.content.len()),
            cache: false,
            reasoning_details: self.reasoning_details.clone(),
        };
        for chunk in &self.content {
            match chunk {
                AgentMessageContent::Text(text) => {
                    assistant_message
                        .content
                        .push(language_model::MessageContent::Text(text.clone()));
                }
                AgentMessageContent::Thinking { text, signature } => {
                    assistant_message
                        .content
                        .push(language_model::MessageContent::Thinking {
                            text: text.clone(),
                            signature: signature.clone(),
                        });
                }
                AgentMessageContent::RedactedThinking(value) => {
                    assistant_message.content.push(
                        language_model::MessageContent::RedactedThinking(value.clone()),
                    );
                }
                AgentMessageContent::ToolUse(tool_use) => {
                    if self.tool_results.contains_key(&tool_use.id) {
                        assistant_message
                            .content
                            .push(language_model::MessageContent::ToolUse(tool_use.clone()));
                    }
                }
            };
        }

        let mut user_message = LanguageModelRequestMessage {
            role: Role::User,
            content: Vec::new(),
            cache: false,
            reasoning_details: None,
        };

        for tool_result in self.tool_results.values() {
            let mut tool_result = tool_result.clone();
            // Surprisingly, the API fails if we return an empty string here.
            // It thinks we are sending a tool use without a tool result.
            if tool_result.is_content_empty() {
                tool_result.content = vec!["<Tool returned an empty string>".into()];
            }
            user_message
                .content
                .push(language_model::MessageContent::ToolResult(tool_result));
        }

        let mut messages = Vec::new();
        if !assistant_message.content.is_empty() {
            messages.push(assistant_message);
        }
        if !user_message.content.is_empty() {
            messages.push(user_message);
        }
        messages
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub(crate) content: Vec<AgentMessageContent>,
    pub(crate) tool_results: IndexMap<LanguageModelToolUseId, LanguageModelToolResult>,
    pub(crate) reasoning_details: Option<Arc<serde_json::Value>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentMessageContent {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    RedactedThinking(String),
    ToolUse(LanguageModelToolUse),
}

pub trait TerminalHandle {
    fn id(&self, cx: &AsyncApp) -> Result<acp_v2::TerminalId>;
    fn current_output(&self, cx: &AsyncApp) -> Result<ProcessOutput>;
    /// The last lines of everything printed so far, within `max_bytes`.
    /// Unlike [`Self::current_output`], never cut to the output limit, which
    /// keeps the start: past that limit it stops changing however much the
    /// command prints.
    fn output_tail(&self, max_bytes: usize, cx: &AsyncApp) -> Result<String>;
    fn wait_for_exit(&self, cx: &AsyncApp) -> Result<Shared<Task<acp_v2::TerminalExitStatus>>>;
    fn kill(&self, cx: &AsyncApp) -> Result<()>;
    fn was_stopped_by_user(&self, cx: &AsyncApp) -> Result<bool>;
}

pub trait SubagentHandle {
    /// The session ID of this subagent thread
    fn id(&self) -> acp_v2::SessionId;
    /// The current number of entries in the thread.
    /// Useful for knowing where the next turn will begin
    fn num_entries(&self, cx: &App) -> usize;
    /// Runs a turn for a given message and returns both the response and the index of that output message.
    fn send(&self, message: String, cx: &AsyncApp) -> Task<Result<String>>;
}

pub trait ThreadEnvironment {
    fn create_terminal(
        &self,
        command: String,
        extra_env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
        output_byte_limit: Option<u64>,
        sandbox_wrap: Option<acp_thread::SandboxWrap>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Rc<dyn TerminalHandle>>>;

    fn create_subagent(
        &self,
        label: String,
        model: Option<AgentModelId>,
        cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>>;

    fn resume_subagent(
        &self,
        _session_id: acp_v2::SessionId,
        _cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        Err(anyhow::anyhow!(
            "Resuming subagent sessions is not supported"
        ))
    }

    /// Creates an independent sibling thread visible in the agent sidebar.
    /// Unlike subagents, sibling threads are first-class threads that persist
    /// and run in parallel without reporting results back to the parent.
    fn create_sibling_thread(
        &self,
        request: SiblingThreadRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<SiblingThreadInfo>> {
        let _ = request;
        let _ = cx;
        Task::ready(Err(anyhow::anyhow!(
            "Creating sibling threads is not supported in this environment"
        )))
    }

    /// Lists the agents and models available for use with `create_sibling_thread`.
    fn list_available_agents(&self, cx: &mut App) -> Result<AvailableAgents> {
        let _ = cx;
        Err(anyhow::anyhow!(
            "Listing available agents is not supported in this environment"
        ))
    }
}

/// A request to create a new sibling thread.
#[derive(Debug, Clone)]
pub struct SiblingThreadRequest {
    /// A short title for the new thread, shown in the sidebar.
    pub title: SharedString,
    /// The initial prompt to send to the new thread.
    pub prompt: String,
    /// Optional agent ID to use. Defaults to the native Zed agent.
    pub agent_id: Option<String>,
    /// Optional model override, as `provider/model-id`.
    /// Defaults to the user's configured default model for the agent.
    pub model: Option<String>,
    /// Whether to create the thread in a new git worktree workspace.
    pub use_new_worktree: bool,
    /// Optional worktree directory name. When `None`, the UI generates a
    /// random non-colliding name (matching the manual "Create worktree"
    /// flow). Only relevant when `use_new_worktree` is true.
    pub worktree_name: Option<String>,
    /// Git ref (branch, tag, or commit) to base the new worktree on.
    /// Only relevant when `use_new_worktree` is true.
    pub base_ref: Option<String>,
}

/// Information returned when a sibling thread is successfully created.
#[derive(Debug, Clone)]
pub struct SiblingThreadInfo {
    /// The title assigned to the thread.
    pub title: SharedString,
    /// The agent ID used for the thread.
    pub agent_id: String,
    /// The model ID used for the thread, if known.
    pub model: Option<String>,
    /// An optional, non-fatal heads-up about the created thread that the
    /// caller should relay or take into account (e.g., the project had an
    /// unusual worktree layout that affected how the new worktree was set
    /// up). Empty when nothing noteworthy happened.
    pub warning: Option<String>,
}

/// A list of agents and, for each, the models available for use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableAgents {
    pub agents: Vec<AvailableAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableAgent {
    /// Identifier used when creating a thread.
    pub id: String,
    /// Human-readable name shown in the UI.
    pub name: SharedString,
    /// Whether this is Zed's built-in native agent.
    pub is_native: bool,
    /// Models available for this agent. May be empty if models are not
    /// enumerated up front (e.g., external agents that choose their own).
    pub models: Vec<AvailableModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableModel {
    /// Identifier to pass as the `model` field when creating a thread.
    /// For `spawn_agent`, use a model from the native Zed agent entry.
    pub id: String,
    /// Human-readable name.
    pub name: SharedString,
    /// Whether this is the default model for the agent.
    pub is_default: bool,
}

#[derive(Debug)]
pub enum ThreadEvent {
    UserMessage(UserMessage),
    AgentText(String),
    AgentThinking(String),
    ToolCallUpdate(acp_thread::ToolCallUpdate),
    ToolCallAuthorization(ToolCallAuthorization),
    ToolCallAuthorizationResolved {
        tool_call_id: acp_v2::ToolCallId,
        outcome: acp_thread::SelectedPermissionOutcome,
    },
    Elicitation(ElicitationRequest),
    Retry(acp_thread::RetryStatus),
    ContextCompaction(acp_thread::ContextCompaction),
    ContextCompactionUpdate(acp_thread::ContextCompactionUpdate),
    Stop(acp_v2::StopReason),
}

#[derive(Debug)]
pub struct NewTerminal {
    pub command: String,
    pub output_byte_limit: Option<u64>,
    pub cwd: Option<PathBuf>,
    pub response: oneshot::Sender<Result<Entity<acp_thread::Terminal>>>,
}

#[derive(Debug, Clone)]
pub struct ToolPermissionContext {
    pub tool_name: String,
    pub input_values: Vec<String>,
    pub scope: ToolPermissionScope,
    /// Where the command will run, for the terminal tool. `None` for every
    /// other tool, and for a terminal command whose execution isn't
    /// established at this point; both are then judged as if the command could
    /// run with Zed's own reach (決定 2).
    pub terminal_execution: Option<TerminalExecution>,
    /// Whether the card should say that this thread's network restriction is
    /// lifted (ADR-F96 stage 2), so that the command it asks about may reach
    /// any host.
    pub network_unrestricted_for_thread: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPermissionScope {
    ToolInput,
    SymlinkTarget,
    AgentSkills,
    /// A write to the project's `.zed` folder or to the user's global
    /// settings, which is always confirmed (ADR-F52 決定 6).
    SensitiveSettings,
}

/// The display name of a built-in Agent tool's internal name, used in the
/// "always allow/deny for <tool>" permission-scope dropdown: the internal name
/// with underscores replaced by spaces, translated for the tools that commonly
/// reach this dropdown (write/execute/network tools). Any other tool name
/// (including MCP tool names, which are defined by external servers and can't
/// be mapped statically) is left as it is.
fn localized_tool_name_for_permission(tool_name: &str) -> String {
    let localized = if tool_name == TerminalTool::NAME {
        i18n::tc!("tool name", "terminal")
    } else if tool_name == SandboxedTerminalTool::NAME {
        i18n::tc!("tool name", "sandboxed terminal")
    } else if tool_name == CopyPathTool::NAME {
        i18n::tc!("tool name", "copy path")
    } else if tool_name == MovePathTool::NAME {
        i18n::tc!("tool name", "move path")
    } else if tool_name == EditFileTool::NAME {
        i18n::tc!("tool name", "edit file")
    } else if tool_name == WriteFileTool::NAME {
        i18n::tc!("tool name", "write file")
    } else if tool_name == DeletePathTool::NAME {
        i18n::tc!("tool name", "delete path")
    } else if tool_name == CreateDirectoryTool::NAME {
        i18n::tc!("tool name", "create directory")
    } else if tool_name == FetchTool::NAME {
        i18n::tc!("tool name", "fetch")
    } else if tool_name == ApplyCodeActionTool::NAME {
        i18n::tc!("tool name", "apply code action")
    } else if tool_name == RenameTool::NAME {
        i18n::tc!("tool name", "rename symbol")
    } else if tool_name == BrowserOpenTabTool::NAME {
        i18n::tc!("tool name", "browser: open tab")
    } else if tool_name == BrowserCloseTabTool::NAME {
        i18n::tc!("tool name", "browser: close tab")
    } else if tool_name == BrowserSelectTabTool::NAME {
        i18n::tc!("tool name", "browser: select tab")
    } else if tool_name == BrowserNavigateTool::NAME {
        i18n::tc!("tool name", "browser: navigate")
    } else if tool_name == BrowserClickTool::NAME {
        i18n::tc!("tool name", "browser: click")
    } else if tool_name == BrowserHoverTool::NAME {
        i18n::tc!("tool name", "browser: hover")
    } else if tool_name == BrowserTypeTool::NAME {
        i18n::tc!("tool name", "browser: type")
    } else if tool_name == BrowserPressKeyTool::NAME {
        i18n::tc!("tool name", "browser: press key")
    } else if tool_name == BrowserScrollTool::NAME {
        i18n::tc!("tool name", "browser: scroll")
    } else if tool_name == BrowserSetValueTool::NAME {
        i18n::tc!("tool name", "browser: set value")
    } else if tool_name == BrowserEvalTool::NAME {
        i18n::tc!("tool name", "browser: run script")
    } else {
        return tool_name.replace('_', " ");
    };
    localized.to_string()
}

impl ToolPermissionContext {
    pub fn new(tool_name: impl Into<String>, input_values: Vec<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            input_values,
            scope: ToolPermissionScope::ToolInput,
            terminal_execution: None,
            network_unrestricted_for_thread: false,
        }
    }

    pub fn symlink_target(tool_name: impl Into<String>, target_paths: Vec<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            input_values: target_paths,
            scope: ToolPermissionScope::SymlinkTarget,
            terminal_execution: None,
            network_unrestricted_for_thread: false,
        }
    }

    pub fn for_agent_skills(mut self) -> Self {
        self.scope = ToolPermissionScope::AgentSkills;
        self
    }

    /// Marks a card about the project's `.zed` folder or the user's global
    /// settings, so that it doesn't offer standing approvals it can't honour
    /// (see [`Self::build_permission_options`]).
    pub fn for_sensitive_settings(mut self) -> Self {
        self.scope = ToolPermissionScope::SensitiveSettings;
        self
    }

    /// Marks a terminal command as one that will run inside the sandbox, so
    /// the permission rules can take the sandbox's own boundary into account
    /// (決定 2).
    pub fn in_sandbox(mut self) -> Self {
        self.terminal_execution = Some(TerminalExecution::Sandboxed);
        self
    }

    /// Marks a card about a command of a thread whose network restriction
    /// the user lifted (ADR-F96 stage 2), so that the card says so.
    pub fn with_network_unrestricted_for_thread(mut self) -> Self {
        self.network_unrestricted_for_thread = true;
        self
    }

    /// Builds the permission options for this tool context.
    ///
    /// This is the canonical source for permission option generation.
    /// Tests should use this function rather than manually constructing options.
    ///
    /// # Shell Compatibility for Terminal Tool
    ///
    /// For the terminal tool, "Always allow" options are only shown when the user's
    /// shell supports POSIX-like command chaining syntax (`&&`, `||`, `;`, `|`).
    ///
    /// **Why this matters:** When a user sets up an "always allow" pattern like `^cargo`,
    /// we need to parse the command to extract all sub-commands and verify that EVERY
    /// sub-command matches the pattern. Otherwise, an attacker could craft a command like
    /// `cargo build && rm -rf /` that would bypass the security check.
    ///
    /// **Supported shells:** Posix (sh, bash, dash, zsh), Fish 3.0+, PowerShell 7+/Pwsh,
    /// Cmd, Xonsh, Csh, Tcsh
    ///
    /// **Unsupported shells:** Nushell (uses `and`/`or` keywords), Elvish (uses `and`/`or`
    /// keywords), Rc (Plan 9 shell - no `&&`/`||` operators)
    ///
    /// For unsupported shells, we hide the "Always allow" UI options entirely, and if
    /// the user has `always_allow` rules configured in settings, `ToolPermissionDecision::from_input`
    /// will return a `Deny` with an explanatory error message.
    pub fn build_permission_options(&self) -> acp_thread::PermissionOptions {
        use crate::pattern_extraction::*;
        use util::shell::ShellKind;

        let tool_name = &self.tool_name;
        let input_values = &self.input_values;
        if self.scope == ToolPermissionScope::SymlinkTarget {
            return acp_thread::PermissionOptions::Flat(vec![
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    i18n::t!("Allow"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    i18n::t!("Deny"),
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
            ]);
        }

        // Skills, the project's `.zed` folder and the global settings always
        // prompt (ADR-F52 決定 6): `authorize_always_prompt` never reads the
        // tool permissions for them. An "always" choice here would write a
        // rule that this card and the next one both ignore — approval that
        // silently does nothing — so only the once-only pair is offered.
        if matches!(
            self.scope,
            ToolPermissionScope::AgentSkills | ToolPermissionScope::SensitiveSettings
        ) {
            return acp_thread::PermissionOptions::Flat(vec![
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    i18n::t!("Allow"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    i18n::t!("Deny"),
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
            ]);
        }

        // Check if the user's shell supports POSIX-like command chaining.
        // See the doc comment above for the full explanation of why this is needed.
        let shell_supports_always_allow = if tool_name == TerminalTool::NAME {
            ShellKind::system().supports_posix_chaining()
        } else {
            true
        };

        // For terminal commands with multiple pipeline commands, use DropdownWithPatterns
        // to let users individually select which command patterns to always allow.
        if tool_name == TerminalTool::NAME && shell_supports_always_allow {
            if let Some(input) = input_values.first() {
                let all_patterns = extract_all_terminal_patterns(input);
                if all_patterns.len() > 1 {
                    let mut choices = Vec::new();
                    choices.push(acp_thread::PermissionOptionChoice {
                        allow: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new(format!("always_allow:{}", tool_name)),
                            i18n::t!(
                                "Always for {}",
                                localized_tool_name_for_permission(tool_name)
                            ),
                            acp_v2::PermissionOptionKind::AllowAlways,
                        ),
                        deny: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new(format!("always_deny:{}", tool_name)),
                            i18n::t!(
                                "Always for {}",
                                localized_tool_name_for_permission(tool_name)
                            ),
                            acp_v2::PermissionOptionKind::RejectAlways,
                        ),
                        sub_patterns: vec![],
                    });
                    choices.push(acp_thread::PermissionOptionChoice {
                        allow: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new("allow"),
                            i18n::t!("Only this time"),
                            acp_v2::PermissionOptionKind::AllowOnce,
                        ),
                        deny: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new("deny"),
                            i18n::t!("Only this time"),
                            acp_v2::PermissionOptionKind::RejectOnce,
                        ),
                        sub_patterns: vec![],
                    });
                    return acp_thread::PermissionOptions::DropdownWithPatterns {
                        choices,
                        patterns: all_patterns,
                        tool_name: tool_name.clone(),
                    };
                }
            }
        }

        let extract_for_value = |value: &str| -> (Option<String>, Option<String>) {
            if tool_name == TerminalTool::NAME {
                (
                    extract_terminal_pattern(value),
                    extract_terminal_pattern_display(value),
                )
            } else if tool_name == CopyPathTool::NAME
                || tool_name == MovePathTool::NAME
                || tool_name == EditFileTool::NAME
                || tool_name == WriteFileTool::NAME
                || tool_name == DeletePathTool::NAME
                || tool_name == CreateDirectoryTool::NAME
            {
                (
                    extract_path_pattern(value),
                    extract_path_pattern_display(value),
                )
            } else if tool_name == FetchTool::NAME
                || tool_name == BrowserNavigateTool::NAME
                || tool_name == BrowserOpenTabTool::NAME
            {
                (
                    extract_url_pattern(value),
                    extract_url_pattern_display(value),
                )
            } else {
                (None, None)
            }
        };

        // Extract patterns from all input values. Only offer a pattern-specific
        // "always allow/deny" button when every value produces the same pattern.
        let (pattern, pattern_display) = match input_values.as_slice() {
            [single] => extract_for_value(single),
            _ => {
                let mut iter = input_values.iter().map(|v| extract_for_value(v));
                match iter.next() {
                    Some(first) => {
                        if iter.all(|pair| pair.0 == first.0) {
                            first
                        } else {
                            (None, None)
                        }
                    }
                    None => (None, None),
                }
            }
        };

        let mut choices = Vec::new();

        let mut push_choice =
            |label: String, allow_id, deny_id, allow_kind, deny_kind, sub_patterns: Vec<String>| {
                choices.push(acp_thread::PermissionOptionChoice {
                    allow: acp_v2::PermissionOption::new(
                        acp_v2::PermissionOptionId::new(allow_id),
                        label.clone(),
                        allow_kind,
                    ),
                    deny: acp_v2::PermissionOption::new(
                        acp_v2::PermissionOptionId::new(deny_id),
                        label,
                        deny_kind,
                    ),
                    sub_patterns,
                });
            };

        if shell_supports_always_allow {
            push_choice(
                i18n::t!(
                    "Always for {}",
                    localized_tool_name_for_permission(tool_name)
                ),
                format!("always_allow:{}", tool_name),
                format!("always_deny:{}", tool_name),
                acp_v2::PermissionOptionKind::AllowAlways,
                acp_v2::PermissionOptionKind::RejectAlways,
                vec![],
            );

            if let (Some(pattern), Some(display)) = (pattern, pattern_display) {
                let button_text = if tool_name == TerminalTool::NAME {
                    i18n::t!("Always for `{}` commands", display)
                } else {
                    i18n::t!("Always for `{}`", display)
                };
                push_choice(
                    button_text,
                    format!("always_allow:{}", tool_name),
                    format!("always_deny:{}", tool_name),
                    acp_v2::PermissionOptionKind::AllowAlways,
                    acp_v2::PermissionOptionKind::RejectAlways,
                    vec![pattern],
                );
            }
        }

        push_choice(
            i18n::t!("Only this time").to_string(),
            "allow".to_string(),
            "deny".to_string(),
            acp_v2::PermissionOptionKind::AllowOnce,
            acp_v2::PermissionOptionKind::RejectOnce,
            vec![],
        );

        acp_thread::PermissionOptions::Dropdown(choices)
    }
}

#[derive(Debug)]
pub struct ToolCallAuthorization {
    pub tool_call: acp_v2::ToolCallUpdate,
    pub options: acp_thread::PermissionOptions,
    pub response: oneshot::Sender<acp_thread::SelectedPermissionOutcome>,
    pub context: Option<ToolPermissionContext>,
    pub kind: acp_thread::AuthorizationKind,
}

fn ensure_tool_call_authorization_not_interrupted(
    outcome: &acp_thread::SelectedPermissionOutcome,
) -> Result<()> {
    if outcome.option_id.0.as_ref() == FOLLOW_UP_PERMISSION_DENIED_OPTION_ID {
        Err(anyhow!(TOOL_CALL_INTERRUPTED_BY_FOLLOW_UP_MESSAGE))
    } else {
        Ok(())
    }
}

/// A request from a tool to elicit structured input from the user via a form.
///
/// The scope (session id) is filled in by the connection layer when the request
/// is handed to the [`AcpThread`], so tools only supply the form schema and the
/// message to display.
#[derive(Debug)]
pub struct ElicitationRequest {
    pub tool_call_id: acp_v2::ToolCallId,
    pub message: String,
    pub schema: acp_v2::ElicitationSchema,
    pub response: oneshot::Sender<acp_v2::CreateElicitationResponse>,
}

fn auto_resolve_permission_outcome(
    options: &acp_thread::PermissionOptions,
    is_allow: bool,
) -> Result<acp_thread::SelectedPermissionOutcome> {
    let kind = if is_allow {
        acp_v2::PermissionOptionKind::AllowOnce
    } else {
        acp_v2::PermissionOptionKind::RejectOnce
    };
    let option = options
        .first_option_of_kind(kind)
        .ok_or_else(|| anyhow!("permission prompt has no auto-resolution option"))?;

    Ok(acp_thread::SelectedPermissionOutcome::new(
        option.option_id.clone(),
        option.kind.clone(),
    ))
}

#[derive(Debug, thiserror::Error)]
enum CompletionError {
    #[error("max tokens")]
    MaxTokens,
    #[error("refusal")]
    Refusal(Option<language_model::RefusalDetails>),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// The fork keeps the user's profile here and applies the restricted-workspace
/// downgrade on every read (`Thread::profile`), so nothing about it is stored.
struct NewThreadSettings {
    profile_id: AgentProfileId,
    thinking_enabled: bool,
    thinking_effort: Option<String>,
    speed: Option<Speed>,
}

impl NewThreadSettings {
    fn get(cx: &App) -> Self {
        let settings = AgentSettings::get_global(cx);
        let default_model = settings.default_model.as_ref();
        Self {
            profile_id: settings.default_profile.clone(),
            thinking_enabled: default_model.is_some_and(|model| model.enable_thinking),
            thinking_effort: default_model.and_then(|model| model.effort.clone()),
            speed: default_model.and_then(|model| model.speed),
        }
    }
}

pub enum ThreadModel {
    Ready(LanguageModel),
    Unresolved(SelectedModel),
    Unset,
}

impl ThreadModel {
    fn as_model(&self) -> Option<&LanguageModel> {
        match self {
            Self::Ready(model) => Some(model),
            Self::Unresolved(_) | Self::Unset => None,
        }
    }
}

impl From<&ThreadModel> for Option<DbLanguageModel> {
    fn from(model: &ThreadModel) -> Self {
        match model {
            ThreadModel::Ready(model) => Some(DbLanguageModel {
                provider: model.provider_id().to_string(),
                model: model.id().0.to_string(),
            }),
            ThreadModel::Unresolved(selection) => Some(DbLanguageModel {
                provider: selection.provider.0.to_string(),
                model: selection.model.0.to_string(),
            }),
            ThreadModel::Unset => None,
        }
    }
}

/// The parts of `to_db` that are worth saving while a message streams. Token
/// usage and scroll position are left out because they can change on every
/// streamed chunk or scroll, and some fields never change after creation.
#[derive(PartialEq)]
pub(crate) struct StreamingSaveKey {
    message_count: usize,
    retained_history_revision: usize,
    title: Option<SharedString>,
    summary: Option<SharedString>,
    model: Option<DbLanguageModel>,
    profile_id: AgentProfileId,
    speed: Option<Speed>,
    thinking_enabled: bool,
    thinking_effort: Option<String>,
    thread_only: bool,
    sandboxed_terminal_temp_dir: Option<PathBuf>,
    sandbox_grants: crate::db::DbSandboxGrants,
}

pub struct Thread {
    id: acp_v2::SessionId,
    prompt_id: PromptId,
    updated_at: DateTime<Utc>,
    title: Option<SharedString>,
    pending_title_generation: Option<Task<()>>,
    title_generation_error: Option<SharedString>,
    pending_summary_generation: Option<Shared<Task<Option<SharedString>>>>,
    summary: Option<SharedString>,
    /// Remove only via `remove_messages_from`, which keeps `context_usage` in sync.
    messages: Vec<Arc<Message>>,
    // Message count cannot detect replacements in frozen history while a successor streams.
    retained_history_revision: usize,
    user_store: Entity<UserStore>,
    /// Holds the task that handles agent interaction until the end of the turn.
    /// Survives across multiple requests as the model performs tool calls and
    /// we run tools, report their results.
    running_turn: Option<RunningTurn>,
    /// When set, the current turn ends at the next message boundary instead of
    /// running to completion. The UI sets this to deliver a "steering" queued
    /// message mid-task; by default queued messages wait for the turn to finish.
    end_turn_at_next_boundary: bool,
    pending_message: Option<AgentMessage>,
    pub(crate) tools: BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
    request_token_usage: HashMap<ClientUserMessageId, language_model::TokenUsage>,
    /// Usage reported since the last summary. `request_token_usage` can't tell
    /// this apart from pre-summary usage within a turn.
    context_usage: Option<TokenUsage>,
    cumulative_token_usage: TokenUsage,
    /// The per-field maximum usage snapshot already added to
    /// `cumulative_token_usage` for the in-flight completion request. Reset at
    /// the start of each request.
    current_request_token_usage: TokenUsage,
    pending_compaction_telemetry: Option<CompactionTelemetry>,
    initial_project_snapshot: Shared<Task<Option<Arc<ProjectSnapshot>>>>,
    pub(crate) context_server_registry: Entity<ContextServerRegistry>,
    /// The profile the user chose. In a restricted workspace this is *not* what
    /// the thread runs with — see [`Thread::profile`].
    profile_id: AgentProfileId,
    /// Whether `profile_id` is exempt from the restricted-workspace downgrade,
    /// because the user picked it explicitly (or it was restored from the
    /// database, which already stores the effective profile).
    ///
    /// The downgrade is re-evaluated on every read instead of being applied
    /// once at thread start: trust can be granted at any point in a thread's
    /// life, and a user who trusts the folder mid-thread should get the tools
    /// back right away rather than having to re-pick the profile or start a new
    /// thread.
    restricted_downgrade_exempt: bool,
    project_context: Entity<ProjectContext>,
    pub(crate) templates: Arc<Templates>,
    model: ThreadModel,
    summarization_model: Option<LanguageModel>,
    thinking_enabled: bool,
    thinking_effort: Option<String>,
    speed: Option<Speed>,
    /// Whether the model gets the `git` tool in this thread (ADR-F90). The
    /// chat input's Git button switches it; a new thread starts with
    /// `agent.git_operations`.
    git_operations_enabled: bool,
    /// The MCP servers and the AI browser this thread has turned off with the
    /// chat input's MCP menu (ADR-F102), on top of the profile. Saved with
    /// the thread and given to its subagents.
    mcp_selection: McpSelection,
    /// Whether this thread runs terminal commands in the sandbox (ADR-F96): the
    /// project's default when the thread was made or read back, then what the
    /// chat input's sandbox button chose; `None` lets the settings decide. Not
    /// saved: a thread read back after a restart of Zed starts from the
    /// project's default again.
    sandbox_choice: Option<bool>,
    /// Whether this thread keeps the built-in agent's network restriction
    /// (ADR-F96 stage 2), `Some(false)` to lift it: the project's default when
    /// the thread was made or read back, then what the chat input's network
    /// button chose; `None` lets the settings decide. Not saved, like
    /// `sandbox_choice`.
    network_choice: Option<bool>,
    /// Nothing changed in a thread-only thread is saved as a default.
    thread_only: bool,
    prompt_capabilities_tx: watch::Sender<acp_v2::PromptCapabilities>,
    pub(crate) prompt_capabilities_rx: watch::Receiver<acp_v2::PromptCapabilities>,
    pub(crate) project: Entity<Project>,
    pub(crate) action_log: Entity<ActionLog>,
    /// If this is a subagent thread, contains context about the parent
    subagent_context: Option<SubagentContext>,
    /// The user's unsent prompt text, persisted so it can be restored when reloading the thread.
    draft_prompt: Option<Vec<acp_v2::ContentBlock>>,
    ui_scroll_position: Option<gpui::ListOffset>,
    /// Weak references to running subagent threads for cancellation propagation
    running_subagents: Vec<WeakEntity<Thread>>,
    inherits_parent_model_settings: bool,
    sandboxed_terminal_temp_dir: Option<PathBuf>,
    /// Sandbox permissions the user approved "for the rest of the thread".
    /// Shared with each tool call's event stream so repeated requests for
    /// already-granted permissions skip the approval prompt.
    /// Never persisted — lives and dies with this thread.
    sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
    /// The permission judge's thread-scoped memory (ADR-F52): verdicts already
    /// given, and what it decided about each tool use. Shared with each tool
    /// call's event stream, the same way the sandbox grants are; the verdicts
    /// live and die with the thread, the decisions are persisted.
    permission_judge: Rc<RefCell<ThreadPermissionJudge>>,
    /// The `<repo_map>` section of the system prompt and the inputs it was
    /// built from (the byte budget plus every worktree's scan id), so it is
    /// rebuilt only when the project actually changed rather than on every
    /// turn — `agent.system_prompt_repo_map_bytes` (TODO F13 ③).
    system_prompt_repo_map: Option<(SystemPromptRepoMapKey, SharedString)>,
}

/// Identifies the project state a cached system-prompt repository map was built
/// from: the configured byte budget, and each worktree's id and scan id.
#[derive(Clone, PartialEq, Eq, Debug)]
struct SystemPromptRepoMapKey {
    max_bytes: usize,
    worktree_scan_ids: Vec<(WorktreeId, usize)>,
}

impl Thread {
    fn prompt_capabilities(model: Option<&LanguageModel>) -> acp_v2::PromptCapabilities {
        let image = model.map_or(true, |model| model.supports_images());
        acp_v2::PromptCapabilities::new()
            .image(image.then(acp_v2::PromptImageCapabilities::new))
            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new())
    }

    pub fn new_subagent(
        parent_thread: &Entity<Thread>,
        model_selection: Option<&LanguageModelSelection>,
        cx: &mut Context<Self>,
    ) -> Self {
        let project = parent_thread.read(cx).project.clone();
        let project_context = parent_thread.read(cx).project_context.clone();
        let context_server_registry = parent_thread.read(cx).context_server_registry.clone();
        let templates = parent_thread.read(cx).templates.clone();
        let parent_model = parent_thread.read(cx).model().cloned();
        let parent_action_log = parent_thread.read(cx).action_log().clone();
        let action_log =
            cx.new(|_cx| ActionLog::new(project.clone()).with_linked_action_log(parent_action_log));
        let mut thread = Self::new_internal(
            project,
            project_context,
            context_server_registry,
            templates,
            parent_model,
            action_log,
            cx,
        );
        thread.subagent_context = Some(SubagentContext {
            parent_thread_id: parent_thread.read(cx).id().clone(),
            depth: parent_thread.read(cx).depth() + 1,
            outcomes: Vec::new(),
        });
        thread.inherit_parent_settings(parent_thread, cx);
        let model_selection = model_selection
            .cloned()
            .or_else(|| AgentSettings::get_global(cx).subagent_model.clone());
        if let Some(model_selection) = model_selection {
            thread.inherits_parent_model_settings = false;
            thread.apply_model_selection(&model_selection, cx);
        }
        thread
    }

    pub fn new(
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        context_server_registry: Entity<ContextServerRegistry>,
        templates: Arc<Templates>,
        model: Option<LanguageModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_internal(
            project.clone(),
            project_context,
            context_server_registry,
            templates,
            model,
            cx.new(|_cx| ActionLog::new(project)),
            cx,
        )
    }

    fn new_internal(
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        context_server_registry: Entity<ContextServerRegistry>,
        templates: Arc<Templates>,
        model: Option<LanguageModel>,
        action_log: Entity<ActionLog>,
        cx: &mut Context<Self>,
    ) -> Self {
        let NewThreadSettings {
            profile_id,
            thinking_enabled,
            thinking_effort,
            speed,
        } = NewThreadSettings::get(cx);
        let git_operations_enabled = AgentSettings::get_global(cx).git_operations;
        let sandbox_choice = project::agent_sandbox::project_default_sandbox(project.read(cx), cx);
        let network_choice = project::agent_sandbox::project_default_network(project.read(cx), cx);
        let (prompt_capabilities_tx, prompt_capabilities_rx) =
            watch::channel(Self::prompt_capabilities(model.as_ref()));
        let model = match model {
            Some(model) => ThreadModel::Ready(model),
            None => Self::user_configured_model_selection(cx)
                .map_or(ThreadModel::Unset, ThreadModel::Unresolved),
        };
        Self {
            id: acp_v2::SessionId::new(uuid::Uuid::new_v4().to_string()),
            prompt_id: PromptId::new(),
            updated_at: Utc::now(),
            title: None,
            pending_title_generation: None,
            title_generation_error: None,
            pending_summary_generation: None,
            summary: None,
            messages: Vec::new(),
            retained_history_revision: 0,
            user_store: project.read(cx).user_store(),
            running_turn: None,
            end_turn_at_next_boundary: false,
            pending_message: None,
            tools: BTreeMap::default(),
            request_token_usage: HashMap::default(),
            context_usage: None,
            cumulative_token_usage: TokenUsage::default(),
            current_request_token_usage: TokenUsage::default(),
            pending_compaction_telemetry: None,
            initial_project_snapshot: {
                let project_snapshot = Self::project_snapshot(project.clone(), cx);
                cx.foreground_executor()
                    .spawn(async move { Some(project_snapshot.await) })
                    .shared()
            },
            context_server_registry,
            profile_id,
            restricted_downgrade_exempt: false,
            project_context,
            templates,
            model,
            summarization_model: None,
            thinking_enabled,
            speed,
            thinking_effort,
            git_operations_enabled,
            mcp_selection: McpSelection::default(),
            sandbox_choice,
            network_choice,
            thread_only: false,
            prompt_capabilities_tx,
            prompt_capabilities_rx,
            project,
            action_log,
            subagent_context: None,
            draft_prompt: None,
            ui_scroll_position: None,
            running_subagents: Vec::new(),
            inherits_parent_model_settings: true,
            sandboxed_terminal_temp_dir: None,
            sandbox_grants: Rc::new(RefCell::new(ThreadSandboxGrants::default())),
            permission_judge: Rc::new(RefCell::new(ThreadPermissionJudge::default())),
            system_prompt_repo_map: None,
        }
    }

    /// Copies runtime-mutable settings from the parent thread so that
    /// subagents start with the same configuration the user selected.
    /// Every property that `set_*` propagates to `running_subagents`
    /// should be inherited here as well.
    fn inherit_parent_settings(&mut self, parent_thread: &Entity<Thread>, cx: &mut Context<Self>) {
        let parent = parent_thread.read(cx);
        self.speed = parent.speed;
        self.thinking_enabled = parent.thinking_enabled;
        self.git_operations_enabled = parent.git_operations_enabled;
        self.mcp_selection = parent.mcp_selection.clone();
        self.sandbox_choice = parent.sandbox_choice;
        self.network_choice = parent.network_choice;
        self.thinking_effort = parent.thinking_effort.clone();
        self.summarization_model = parent.summarization_model.clone();
        self.profile_id = parent.profile_id.clone();
        self.restricted_downgrade_exempt = parent.restricted_downgrade_exempt;
    }

    fn apply_model_selection(
        &mut self,
        selection: &LanguageModelSelection,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = Self::resolve_model_from_selection(selection, cx) else {
            log::warn!(
                "failed to resolve configured subagent model: {}/{}",
                selection.provider.0,
                selection.model
            );
            return;
        };

        self.thinking_enabled = selection.enable_thinking && model.supports_thinking();
        self.thinking_effort = selection.effort.clone();
        self.speed = selection.speed.filter(|speed| model.supports_speed(*speed));
        self.prompt_capabilities_tx
            .send(Self::prompt_capabilities(Some(&model)))
            .log_err();
        self.model = ThreadModel::Ready(model);
    }

    pub fn id(&self) -> &acp_v2::SessionId {
        &self.id
    }

    // Only used by Seatbelt-style sandboxes (macOS); Linux relies on bwrap's
    // tmpfs `/tmp` and Windows on the WSL bwrap tmpfs, so neither needs a
    // per-thread temp directory.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub(crate) fn sandboxed_terminal_temp_dir(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<PathBuf> {
        if let Some(temp_dir) = &self.sandboxed_terminal_temp_dir {
            std::fs::create_dir_all(temp_dir).with_context(|| {
                format!(
                    "failed to recreate sandboxed terminal temp directory {}",
                    temp_dir.display()
                )
            })?;
            return Ok(temp_dir.clone());
        }

        let temp_dir = tempfile::Builder::new()
            .prefix("zed-agent-terminal-")
            .tempdir()
            .context("failed to create sandboxed terminal temp directory")?;
        let temp_dir = temp_dir.keep();
        self.sandboxed_terminal_temp_dir = Some(temp_dir.clone());
        cx.notify();
        Ok(temp_dir)
    }

    pub fn replay(
        &mut self,
        cx: &mut Context<Self>,
    ) -> mpsc::UnboundedReceiver<Result<ThreadEvent>> {
        let (tx, rx) = mpsc::unbounded();
        let stream = ThreadEventStream::new(tx);
        for (message_ix, message) in self.messages.iter().enumerate() {
            match &**message {
                Message::User(user_message) => stream.send_user_message(user_message),
                Message::Agent(assistant_message) => {
                    for content in &assistant_message.content {
                        match content {
                            AgentMessageContent::Text(text) => stream.send_text(text),
                            AgentMessageContent::Thinking { text, .. } => {
                                stream.send_thinking(text)
                            }
                            AgentMessageContent::RedactedThinking(_) => {}
                            AgentMessageContent::ToolUse(tool_use) => {
                                self.replay_tool_call(
                                    tool_use,
                                    assistant_message.tool_results.get(&tool_use.id),
                                    message_ix,
                                    &stream,
                                    cx,
                                );
                            }
                        }
                    }
                }
                Message::Resume => {}
                Message::Compaction(info) => {
                    let compaction_id = acp_thread::ContextCompactionId(
                        format!("replay-compaction-{message_ix}").into(),
                    );
                    match info {
                        CompactionInfo::Summary(summary) => {
                            stream.send_context_compaction(
                                compaction_id.clone(),
                                acp_thread::ContextCompactionStatus::Completed,
                            );
                            stream.send_context_compaction_update(compaction_id, summary);
                        }
                        CompactionInfo::ProviderNative { .. } => {
                            stream.send_context_compaction(
                                compaction_id,
                                acp_thread::ContextCompactionStatus::Completed,
                            );
                        }
                    }
                }
            }
        }
        rx
    }

    fn replay_tool_call(
        &self,
        tool_use: &LanguageModelToolUse,
        tool_result: Option<&LanguageModelToolResult>,
        owning_message_ix: usize,
        stream: &ThreadEventStream,
        cx: &mut Context<Self>,
    ) {
        // A tool call left only with the canceled sentinel produced nothing useful
        // (the sentinel is model-facing only, and is inserted exactly when a tool
        // had no real result). Don't replay it into the UI at all.
        if tool_result.is_some_and(Self::is_canceled_tool_result) {
            return;
        }

        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use.id);
        // The judge's verdict is meta on the tool call, not part of the
        // model-facing tool use, so rebuilding the call from the tool use alone
        // would silently lose which calls ran without a human reviewing them
        // (ADR-F52).
        let permission_judge = self
            .permission_judge
            .borrow()
            .judgement(&tool_use.id)
            .map(|judgement| acp_thread::meta_with_permission_judge(judgement.to_details()));
        let output = tool_result
            .as_ref()
            .and_then(|result| result.output.clone());
        let replay_content = tool_result.and_then(Self::tool_result_content_for_replay);
        let status = tool_result
            .as_ref()
            .map_or(acp_v2::ToolCallStatus::Failed, |result| {
                if result.is_error {
                    acp_v2::ToolCallStatus::Failed
                } else {
                    acp_v2::ToolCallStatus::Completed
                }
            });

        // Recorded tool calls use the model-facing name, so a terminal call is
        // always keyed as `terminal` and resolves to the non-sandboxed
        // `TerminalTool` here, even if it originally ran under
        // `SandboxedTerminalTool`. That's safe because both variants share the
        // same `replay` behavior; replay only reconstructs UI state and never
        // re-runs the command or re-applies sandbox policy.
        let tool = self.tools.get(tool_use.name.as_ref()).cloned().or_else(|| {
            self.context_server_registry
                .read(cx)
                .servers()
                .find_map(|(_, tools)| {
                    if let Some(tool) = tools.get(tool_use.name.as_ref()) {
                        Some(tool.clone())
                    } else {
                        None
                    }
                })
        });

        let Some(tool) = tool else {
            // Tool not found (e.g., MCP server not connected after restart),
            // but still display the saved result if available.
            stream.send_tool_call(
                &tool_call_id,
                &tool_use.name,
                tool_use.name.to_string().into(),
                acp_v2::ToolKind::Other,
                tool_use.input.to_display_json(),
            );
            stream.update_tool_call_fields(&tool_call_id, |update| {
                let mut update = update.status(status);
                if let Some(output) = output {
                    update = update.raw_output(output);
                }
                if let Some(content) = replay_content {
                    update = update.content(content);
                }
                if let Some(permission_judge) = permission_judge {
                    update = update.meta(permission_judge);
                }
                update
            });
            return;
        };

        let Ok(input) = tool_use.input.clone().into_json() else {
            return;
        };
        let title = tool.initial_title(input.clone(), cx);
        let kind = tool.kind();
        stream.send_tool_call(&tool_call_id, &tool_use.name, title, kind, input.clone());

        if let Some(content) = replay_content {
            stream.update_tool_call_fields(&tool_call_id, |update| update.content(content));
        }

        if let Some(output) = output.clone() {
            // For replay, we use a dummy cancellation receiver since the tool already completed
            let (_cancellation_tx, cancellation_rx) = watch::channel(false);
            let tool_event_stream = ToolCallEventStream::new(
                tool_use.id.clone(),
                tool_call_id.clone(),
                stream.clone(),
                Some(self.project.read(cx).fs().clone()),
                cancellation_rx,
                self.sandbox_grants.clone(),
                self.permission_judge.clone(),
                Some(cx.weak_entity()),
            );
            tool.replay(input, output, tool_event_stream, cx).log_err();
        }

        stream.update_tool_call_fields(&tool_call_id, |update| {
            let mut update = update.status(status);
            if let Some(output) = output {
                update = update.raw_output(output);
            }
            if let Some(permission_judge) = permission_judge {
                update = update.meta(permission_judge);
            }
            update
        });
    }

    /// A canceled tool result carries only the model-facing `TOOL_CANCELED_MESSAGE`
    /// sentinel (inserted exactly when a tool had no real result). It's never
    /// meaningful to the user, so we detect it to skip replaying the tool call.
    fn is_canceled_tool_result(tool_result: &LanguageModelToolResult) -> bool {
        tool_result.is_error
            && matches!(
                tool_result.content.as_slice(),
                [LanguageModelToolResultContent::Text(text)]
                    if text.as_ref() == TOOL_CANCELED_MESSAGE
            )
    }

    fn tool_result_content_for_replay(
        tool_result: &LanguageModelToolResult,
    ) -> Option<Vec<acp_v2::ToolCallContent>> {
        let has_image = tool_result
            .content
            .iter()
            .any(|part| matches!(part, LanguageModelToolResultContent::Image(_)));
        if !has_image && tool_result.output.is_some() {
            return None;
        }

        let content = tool_result
            .content
            .iter()
            .filter_map(|part| match part {
                LanguageModelToolResultContent::Text(text) => {
                    if text.is_empty() {
                        None
                    } else {
                        Some(acp_v2::ToolCallContent::from(text.to_string()))
                    }
                }
                LanguageModelToolResultContent::Image(image) => {
                    Some(acp_v2::ToolCallContent::from(acp_v2::ContentBlock::Image(
                        acp_v2::ImageContent::new(image.source.clone(), "image/png"),
                    )))
                }
            })
            .collect::<Vec<_>>();

        if content.is_empty() {
            None
        } else {
            Some(content)
        }
    }

    pub fn from_db(
        id: acp_v2::SessionId,
        db_thread: DbThread,
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        context_server_registry: Entity<ContextServerRegistry>,
        templates: Arc<Templates>,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = AgentSettings::get_global(cx);
        let profile_id = db_thread
            .profile
            .unwrap_or_else(|| settings.default_profile.clone());
        // A thread saved before the Git switch existed starts as a new one would.
        let git_operations_enabled = db_thread
            .git_operations_enabled
            .unwrap_or(settings.git_operations);
        let sandbox_choice = project::agent_sandbox::project_default_sandbox(project.read(cx), cx);
        let network_choice = project::agent_sandbox::project_default_network(project.read(cx), cx);

        let saved_selection = db_thread.model.map(|model| SelectedModel {
            provider: model.provider.into(),
            model: model.model.into(),
        });

        let resolved_saved_model = LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
            saved_selection
                .as_ref()
                .and_then(|selection| registry.select_model(selection, cx))
        });

        let model = match (resolved_saved_model, saved_selection) {
            (Some(model), _) => ThreadModel::Ready(model),
            (None, Some(selection)) => ThreadModel::Unresolved(selection),
            (None, None) => Self::resolve_profile_model(&profile_id, cx)
                .or_else(|| {
                    LanguageModelRegistry::global(cx)
                        .update(cx, |registry, _cx| registry.default_model())
                })
                .map_or(ThreadModel::Unset, ThreadModel::Ready),
        };

        let (prompt_capabilities_tx, prompt_capabilities_rx) =
            watch::channel(Self::prompt_capabilities(model.as_model()));

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let context_usage =
            context_usage_from_history(&db_thread.messages, &db_thread.request_token_usage);

        Self {
            id,
            prompt_id: PromptId::new(),
            title: if db_thread.title.is_empty() {
                None
            } else {
                Some(db_thread.title.clone())
            },
            pending_title_generation: None,
            title_generation_error: None,
            pending_summary_generation: None,
            summary: db_thread.detailed_summary,
            messages: db_thread.messages,
            retained_history_revision: 0,
            user_store: project.read(cx).user_store(),
            running_turn: None,
            end_turn_at_next_boundary: false,
            pending_message: None,
            tools: BTreeMap::default(),
            request_token_usage: db_thread.request_token_usage.clone(),
            context_usage,
            cumulative_token_usage: db_thread.cumulative_token_usage,
            current_request_token_usage: TokenUsage::default(),
            pending_compaction_telemetry: None,
            initial_project_snapshot: Task::ready(db_thread.initial_project_snapshot).shared(),
            context_server_registry,
            profile_id,
            // An explicit "use write anyway" is not persisted, so a reloaded
            // thread is downgraded again while the workspace is still
            // restricted. Erring towards the downgrade is the safe direction,
            // and it lifts on its own once the folder is trusted.
            restricted_downgrade_exempt: false,
            project_context,
            templates,
            model,
            summarization_model: None,
            thinking_enabled: db_thread.thinking_enabled,
            thinking_effort: db_thread.thinking_effort,
            thread_only: db_thread.thread_only,
            speed: db_thread.speed,
            git_operations_enabled,
            mcp_selection: db_thread.mcp_selection,
            sandbox_choice,
            network_choice,
            project,
            action_log,
            updated_at: db_thread.updated_at,
            prompt_capabilities_tx,
            prompt_capabilities_rx,
            subagent_context: db_thread.subagent_context,
            draft_prompt: db_thread.draft_prompt,
            ui_scroll_position: db_thread.ui_scroll_position.map(|sp| gpui::ListOffset {
                item_ix: sp.item_ix,
                offset_in_item: gpui::px(sp.offset_in_item),
            }),
            running_subagents: Vec::new(),
            inherits_parent_model_settings: true,
            sandboxed_terminal_temp_dir: db_thread.sandboxed_terminal_temp_dir,
            sandbox_grants: Rc::new(RefCell::new(ThreadSandboxGrants::from_db(
                &db_thread.sandbox_grants,
            ))),
            permission_judge: Rc::new(RefCell::new(ThreadPermissionJudge::from_db(
                &db_thread.permission_judgements,
            ))),
            system_prompt_repo_map: None,
        }
    }

    pub fn sandbox_status(&self, cx: &App) -> Option<(ThreadSandbox, sandbox::SandboxPolicy)> {
        if !self.sandboxing_available(cx) {
            return None;
        }
        let (persistent, thread_policy) = self.sandbox_status_parts(cx);
        let git_dirs = sandbox_git_dirs(self.project.read(cx), cx);
        let settings = crate::sandboxing::thread_sandbox(&persistent, self.sandbox_turned_off(cx))
            .with_protected_paths(git_dirs.clone());
        let thread = crate::sandboxing::policy_with_protected_paths(thread_policy, git_dirs);
        Some((settings, thread))
    }

    pub fn refresh_verified_sandbox_status(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<(SandboxStatusKey, SandboxStatusRefresh)> {
        if !self.sandboxing_available(cx) {
            return None;
        }

        let (persistent, thread_policy) = self.sandbox_status_parts(cx);
        let settings_sandbox =
            crate::sandboxing::thread_sandbox(&persistent, self.sandbox_turned_off(cx));

        let project = self.project.read(cx);
        let baseline_writable_paths = sandbox_worktree_writable_paths(project, cx);
        let git_paths = sandbox_git_dirs(project, cx);

        let key = SandboxStatusKey {
            settings_sandbox: settings_sandbox.clone(),
            thread_policy: thread_policy.clone(),
            baseline_writable_paths: baseline_writable_paths.clone(),
            git_paths: git_paths.clone(),
        };

        Some((
            key,
            SandboxStatusRefresh::Ready(VerifiedSandboxStatus {
                settings_sandbox: settings_sandbox.with_protected_paths(git_paths.clone()),
                thread_policy: crate::sandboxing::policy_with_protected_paths(
                    thread_policy,
                    git_paths,
                ),
                baseline_writable_paths,
            }),
        ))
    }

    /// The two halves of the sandbox status: what the settings grant, and what
    /// this thread adds. A network restriction the thread's own choice lifted
    /// (ADR-F96 stage 2) shows in the thread's half; one it kept hides the
    /// settings' "any host", which no longer applies to it.
    fn sandbox_status_parts(
        &self,
        cx: &App,
    ) -> (agent_settings::SandboxPermissions, sandbox::SandboxPolicy) {
        let mut persistent = AgentSettings::get_global(cx).sandbox_permissions.clone();
        let mut thread_policy = self.sandbox_grants.borrow().to_policy();
        if self.network_choice.is_some() && self.network_choice_applies(cx) {
            persistent.allow_all_hosts = false;
            if self.network_restriction_turned_off(cx) {
                thread_policy.network = sandbox::SandboxNetPolicy::Unrestricted;
            }
        }
        (persistent, thread_policy)
    }

    /// Whether agent terminal commands are sandboxed for this thread's project,
    /// so the UI can decide whether to surface the sandbox status at all.
    pub fn sandboxing_enabled(&self, cx: &App) -> bool {
        sandboxing_enabled_for_thread(self.project.read(cx), self.sandbox_choice, cx)
    }

    /// Whether sandboxing is *applicable* for this thread's project (feature on,
    /// local project, supported platform), regardless of whether it's been
    /// turned off in settings. The UI shows the sandbox indicator whenever this
    /// is true, drawing it struck-out when sandboxing is disabled.
    pub fn sandboxing_available(&self, cx: &App) -> bool {
        sandboxing_available_for_project(self.project.read(cx), cx)
    }

    /// A field added here must also go in `StreamingSaveKey`, unless saving it
    /// can wait until the response finishes streaming.
    pub fn to_db(&self, cx: &App) -> Task<DbThread> {
        let initial_project_snapshot = self.initial_project_snapshot.clone();
        let mut thread = DbThread {
            title: self.title().unwrap_or_default(),
            messages: self.messages.clone(),
            updated_at: self.updated_at,
            detailed_summary: self.summary.clone(),
            initial_project_snapshot: None,
            cumulative_token_usage: self.cumulative_token_usage,
            request_token_usage: self.request_token_usage.clone(),
            model: (&self.model).into(),
            profile: Some(self.profile_id.clone()),
            subagent_context: self.subagent_context.clone(),
            speed: self.speed,
            thinking_enabled: self.thinking_enabled,
            thinking_effort: self.thinking_effort.clone(),
            git_operations_enabled: Some(self.git_operations_enabled),
            mcp_selection: self.mcp_selection.clone(),
            thread_only: self.thread_only,
            profile_downgraded_for_restricted_workspace: self.profile_was_downgraded(cx),
            draft_prompt: self.draft_prompt.clone(),
            ui_scroll_position: self.ui_scroll_position.map(|lo| {
                crate::db::SerializedScrollPosition {
                    item_ix: lo.item_ix,
                    offset_in_item: lo.offset_in_item.as_f32(),
                }
            }),
            sandboxed_terminal_temp_dir: self.sandboxed_terminal_temp_dir.clone(),
            sandbox_grants: self.sandbox_grants.borrow().to_db(),
            permission_judgements: self.permission_judge.borrow().to_db(),
        };

        cx.background_spawn(async move {
            let initial_project_snapshot = initial_project_snapshot.await;
            thread.initial_project_snapshot = initial_project_snapshot;
            thread
        })
    }

    pub(crate) fn is_streaming_message(&self) -> bool {
        self.pending_message.is_some()
    }

    pub(crate) fn streaming_save_key(&self) -> StreamingSaveKey {
        StreamingSaveKey {
            message_count: self.messages.len(),
            retained_history_revision: self.retained_history_revision,
            title: self.title.clone(),
            summary: self.summary.clone(),
            model: (&self.model).into(),
            profile_id: self.profile_id.clone(),
            speed: self.speed,
            thinking_enabled: self.thinking_enabled,
            thinking_effort: self.thinking_effort.clone(),
            thread_only: self.thread_only,
            sandboxed_terminal_temp_dir: self.sandboxed_terminal_temp_dir.clone(),
            sandbox_grants: self.sandbox_grants.borrow().to_db(),
        }
    }

    /// Create a snapshot of the current project state including git information and unsaved buffers.
    fn project_snapshot(
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Arc<ProjectSnapshot>> {
        let task = project::telemetry_snapshot::TelemetrySnapshot::new(&project, cx);
        cx.spawn(async move |_, _| {
            let snapshot = task.await;

            Arc::new(ProjectSnapshot {
                worktree_snapshots: snapshot.worktree_snapshots,
                timestamp: Utc::now(),
            })
        })
    }

    pub fn project_context(&self) -> &Entity<ProjectContext> {
        &self.project_context
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn action_log(&self) -> &Entity<ActionLog> {
        &self.action_log
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.title.is_none()
    }

    pub fn draft_prompt(&self) -> Option<&[acp_v2::ContentBlock]> {
        self.draft_prompt.as_deref()
    }

    pub fn set_draft_prompt(&mut self, prompt: Option<Vec<acp_v2::ContentBlock>>) {
        self.draft_prompt = prompt;
    }

    pub fn ui_scroll_position(&self) -> Option<gpui::ListOffset> {
        self.ui_scroll_position
    }

    pub fn set_ui_scroll_position(&mut self, position: Option<gpui::ListOffset>) {
        self.ui_scroll_position = position;
    }

    pub fn model(&self) -> Option<&LanguageModel> {
        self.model.as_model()
    }

    pub fn thread_model(&self) -> &ThreadModel {
        &self.model
    }

    pub(crate) fn ensure_model(
        &mut self,
        default_model: Option<&LanguageModel>,
        cx: &mut Context<Self>,
    ) {
        let resolved = match &self.model {
            ThreadModel::Ready(_) => return,
            ThreadModel::Unresolved(selection) => LanguageModelRegistry::global(cx)
                .update(cx, |registry, cx| registry.select_model(selection, cx)),
            ThreadModel::Unset => default_model.cloned(),
        };

        if let Some(model) = resolved {
            self.set_model(model, cx);
        }
    }

    pub fn set_model(&mut self, model: LanguageModel, cx: &mut Context<Self>) {
        let old_usage = self.latest_token_usage();
        self.model = ThreadModel::Ready(model.clone());
        let new_caps = Self::prompt_capabilities(self.model.as_model());
        let new_usage = self.latest_token_usage();
        if old_usage != new_usage {
            cx.emit(TokenUsageUpdated(new_usage));
        }
        self.prompt_capabilities_tx.send(new_caps).log_err();
        cx.emit(ModelChanged);

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_model(model.clone(), cx);
                    }
                })
                .ok();
        }

        cx.notify()
    }

    /// Re-selects this thread's model from its provider when that provider's
    /// state changes, so names and capabilities that update after a model is
    /// created (e.g. a local model finishing loading) reach the thread.
    pub fn refresh_model(&mut self, provider_id: &LanguageModelProviderId, cx: &mut Context<Self>) {
        let Some(current) = self.model() else {
            return;
        };
        if &current.provider_id != provider_id {
            return;
        }
        let Some(model) = LanguageModelRegistry::read_global(cx)
            .provider(provider_id)
            .into_iter()
            .flat_map(|provider| provider.provided_models(cx))
            .find(|model| model.id == current.id)
        else {
            return;
        };
        if model == *current {
            return;
        }
        self.set_model(model, cx);
    }

    pub fn summarization_model(&self) -> Option<&LanguageModel> {
        self.summarization_model.as_ref()
    }

    pub fn set_summarization_model(
        &mut self,
        model: Option<LanguageModel>,
        cx: &mut Context<Self>,
    ) {
        self.summarization_model = model.clone();

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.set_summarization_model(model.clone(), cx)
                })
                .ok();
        }
        cx.notify()
    }

    pub fn thinking_enabled(&self) -> bool {
        self.thinking_enabled
    }

    pub fn set_thinking_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.thinking_enabled = enabled;

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_thinking_enabled(enabled, cx);
                    }
                })
                .ok();
        }
        cx.notify();
    }

    pub fn git_operations_enabled(&self) -> bool {
        self.git_operations_enabled
    }

    /// Turns the `git` tool on or off for this thread and the subagents it
    /// is running, from the next request on.
    pub fn set_git_operations_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.git_operations_enabled = enabled;
        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.set_git_operations_enabled(enabled, cx);
                })
                .ok();
        }
        cx.notify();
    }

    pub fn mcp_selection(&self) -> &McpSelection {
        &self.mcp_selection
    }

    /// Turns MCP servers and the AI browser on or off for this thread and the
    /// subagents it is running (ADR-F102). A turn already running stops
    /// offering what went off from its next tool call on.
    pub fn set_mcp_selection(&mut self, selection: McpSelection, cx: &mut Context<Self>) {
        self.mcp_selection = selection.clone();
        self.refresh_turn_tools(cx);
        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.set_mcp_selection(selection.clone(), cx);
                })
                .ok();
        }
        cx.notify();
    }

    /// The configured MCP servers whose tools this thread's profile gives the
    /// model, for the chat input's MCP menu (ADR-F102), by their ids.
    pub fn mcp_menu_servers(&self, cx: &App) -> Vec<Arc<str>> {
        let Some(profile) = AgentSettings::get_global(cx)
            .profiles
            .get(&self.profile(cx))
        else {
            return Vec::new();
        };
        self.context_server_registry
            .read(cx)
            .servers()
            .filter(|(server_id, server_tools)| {
                server_tools.keys().any(|tool_name| {
                    profile.is_context_server_tool_enabled(&server_id.0, tool_name)
                })
            })
            .map(|(server_id, _)| server_id.0.clone())
            .collect()
    }

    pub fn sandbox_choice(&self) -> Option<bool> {
        self.sandbox_choice
    }

    /// Turns the sandbox on or off for this thread's terminal commands and the
    /// subagents it is running, from the next request on (ADR-F96).
    pub fn set_sandbox_choice(&mut self, sandbox: Option<bool>, cx: &mut Context<Self>) {
        self.sandbox_choice = sandbox;
        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.set_sandbox_choice(sandbox, cx);
                })
                .ok();
        }
        cx.notify();
    }

    /// Whether the sandbox is turned off for this thread, by its own choice
    /// or the settings (ADR-F96).
    pub fn sandbox_turned_off(&self, cx: &App) -> bool {
        crate::sandboxing::sandbox_turned_off(self.sandbox_choice, cx)
    }

    pub fn network_choice(&self) -> Option<bool> {
        self.network_choice
    }

    /// Whether this thread's own network choice counts in its project, rather
    /// than the settings alone (ADR-F96 stage 4).
    pub fn network_choice_applies(&self, cx: &App) -> bool {
        project::agent_sandbox::thread_network_choice_applies(self.project.read(cx), cx)
    }

    /// Keeps or lifts the network restriction for this thread's terminal
    /// commands and fetches, and for the subagents it is running, from the
    /// next command on (ADR-F96 stage 2).
    pub fn set_network_choice(&mut self, restricted: Option<bool>, cx: &mut Context<Self>) {
        self.network_choice = restricted;
        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.set_network_choice(restricted, cx);
                })
                .ok();
        }
        cx.notify();
    }

    /// ADR-F96: drops a choice to lift the network restriction once
    /// `allow_unrestricted_network` has been turned off. The choice already
    /// stopped counting then; dropping it keeps turning the setting on again
    /// from lifting this thread without anyone asking for it.
    pub fn drop_network_lift(&mut self, cx: &mut Context<Self>) {
        if self.network_choice == Some(false) {
            self.set_network_choice(None, cx);
        }
    }

    /// Whether this thread's network restriction is lifted, by its own choice
    /// or the settings (ADR-F96 stage 2).
    pub fn network_restriction_turned_off(&self, cx: &App) -> bool {
        crate::sandboxing::network_restriction_turned_off(
            self.network_choice,
            self.project.read(cx),
            cx,
        )
    }

    /// The sandbox permissions this thread's commands and fetches run under
    /// (ADR-F96 stage 2).
    pub(crate) fn sandbox_permissions(&self, cx: &App) -> agent_settings::SandboxPermissions {
        crate::sandboxing::thread_sandbox_permissions(
            &AgentSettings::get_global(cx).sandbox_permissions,
            self.network_restriction_turned_off(cx),
        )
    }

    pub fn thinking_effort(&self) -> Option<&String> {
        self.thinking_effort.as_ref()
    }

    pub fn set_thinking_effort(&mut self, effort: Option<String>, cx: &mut Context<Self>) {
        self.thinking_effort = effort.clone();

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_thinking_effort(effort.clone(), cx)
                    }
                })
                .ok();
        }
        cx.notify();
    }

    pub fn speed(&self) -> Option<Speed> {
        self.speed
    }

    pub fn set_speed(&mut self, speed: Option<Speed>, cx: &mut Context<Self>) {
        self.speed = speed;

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_speed(speed, cx);
                    }
                })
                .ok();
        }
        cx.notify();
    }

    pub fn is_thread_only(&self) -> bool {
        self.thread_only
    }

    pub fn mark_thread_only(&mut self, cx: &mut Context<Self>) {
        self.thread_only = true;
        cx.notify();
    }

    pub fn save_default_model(&self, cx: &App) {
        let Some(model) = self.model() else {
            return;
        };
        let selection = LanguageModelSelection {
            provider: model.provider_id().0.to_string().into(),
            model: model.id().0.to_string(),
            enable_thinking: self.thinking_enabled,
            effort: self.thinking_effort.clone(),
            speed: self.speed,
        };
        self.write_default(cx, move |settings| {
            settings.agent.get_or_insert_default().set_model(selection);
        });
    }

    pub fn save_default_profile(&self, cx: &App) {
        let profile_id = self.profile_id.clone();
        self.write_default(cx, move |settings| {
            settings
                .agent
                .get_or_insert_default()
                .set_profile(profile_id.0);
        });
    }

    /// Saves a change to the thread's thinking, effort or speed to the matching
    /// favorite model, and to the default model when the thread is on it.
    pub fn save_model_options(
        &self,
        cx: &App,
        update: impl 'static + Send + Fn(&mut LanguageModelSelection),
    ) {
        let Some(model) = self.model() else {
            return;
        };
        let provider_id = model.provider_id().0.to_string();
        let model_id = model.id().0.to_string();
        self.write_default(cx, move |settings| {
            let Some(agent) = settings.agent.as_mut() else {
                return;
            };
            agent.update_default_model(&provider_id, &model_id, &update);
            agent.update_favorite_model(&provider_id, &model_id, &update);
        });
    }

    /// Thread-only threads and subagents save no defaults. Nothing else checks
    /// that, so every default a thread saves has to go through here.
    fn write_default(&self, cx: &App, update: impl 'static + Send + FnOnce(&mut SettingsContent)) {
        if self.thread_only || self.is_subagent() {
            return;
        }
        update_settings_file(
            self.project.read(cx).fs().clone(),
            cx,
            move |settings, _cx| update(settings),
        );
    }

    pub fn last_message(&self) -> Option<&Message> {
        self.messages.last().map(std::ops::Deref::deref)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn last_received_or_pending_message(&self) -> Option<Arc<Message>> {
        if let Some(message) = self.pending_message.clone() {
            Some(Arc::new(Message::Agent(message)))
        } else {
            self.messages.last().cloned()
        }
    }

    pub fn add_default_tools(
        &mut self,
        environment: Rc<dyn ThreadEnvironment>,
        cx: &mut Context<Self>,
    ) {
        // Only update the agent location for the root thread, not for subagents.
        let update_agent_location = self.parent_thread_id().is_none();

        let language_registry = self.project.read(cx).languages().clone();
        self.add_tool(CopyPathTool::new(self.project.clone()));
        self.add_tool(CreateDirectoryTool::new(self.project.clone()));
        self.add_tool(DeletePathTool::new(
            self.project.clone(),
            self.action_log.clone(),
        ));
        self.add_tool(EditFileTool::new(
            self.project.clone(),
            cx.weak_entity(),
            self.action_log.clone(),
            language_registry.clone(),
        ));
        self.add_tool(WriteFileTool::new(
            self.project.clone(),
            cx.weak_entity(),
            self.action_log.clone(),
            language_registry,
        ));
        self.add_tool(FetchTool::new(self.project.read(cx).client().http_client()));
        self.add_tool(FindPathTool::new(self.project.clone()));
        self.add_tool(GrepTool::new(self.project.clone()));
        self.add_tool(ListDirectoryTool::new(self.project.clone()));
        self.add_tool(MovePathTool::new(self.project.clone()));
        self.add_tool(ReadFileTool::new(
            self.project.clone(),
            self.action_log.clone(),
            update_agent_location,
        ));
        self.add_tool(RepoMapTool::new(self.project.clone()));
        self.add_tool(GitDiffTool::new(self.project.clone()));
        self.add_tool(GitTool::new(self.project.clone(), cx.weak_entity()));
        // Register terminal tool variants; `enabled_tools` exposes the one
        // matching the current sandbox state to the model as `terminal`.
        self.add_tool(TerminalTool::new(self.project.clone(), environment.clone()));
        self.add_tool(SandboxedTerminalTool::new(
            self.project.clone(),
            environment.clone(),
        ));
        self.add_tool(WebSearchTool);

        self.add_tool(AskUserTool);

        self.add_tool(DiagnosticsTool::new(self.project.clone()));

        let code_action_store: CodeActionStore = cx.new(|_cx| None);
        self.add_tool(FindReferencesTool::new(self.project.clone()));
        self.add_tool(GetCodeActionsTool::new(
            self.project.clone(),
            code_action_store.clone(),
        ));
        self.add_tool(ApplyCodeActionTool::new(
            self.project.clone(),
            code_action_store,
        ));
        self.add_tool(GoToDefinitionTool::new(self.project.clone()));
        self.add_tool(RenameTool::new(self.project.clone()));

        self.add_tool(HoverTool::new(self.project.clone()));
        self.add_tool(SearchSymbolsTool::new(self.project.clone()));
        self.add_tool(CallHierarchyTool::new(self.project.clone()));
        self.add_tool(crate::TypeLayoutTool::new(self.project.clone()));
        let assist_source = AssistSource {
            id: self.id.0.clone().into(),
            label: ZED_AGENT_ASSIST_LABEL.into(),
        };
        self.add_tool(HighlightCodeTool::new(
            self.project.clone(),
            assist_source.clone(),
        ));
        self.add_tool(AnnotateCodeTool::new(
            self.project.clone(),
            assist_source.clone(),
        ));
        self.add_tool(CodeTourTool::new(
            self.project.clone(),
            assist_source.clone(),
        ));
        self.add_tool(ClearAnnotationsTool::new(
            self.project.clone(),
            assist_source,
        ));

        // Offered to the model only while `browser.ai_control` is on
        // (`tool_feature_flag_enabled`).
        crate::tools::add_browser_tools(self);

        if self.depth() < MAX_SUBAGENT_DEPTH {
            self.add_tool(SpawnAgentTool::new(environment.clone()));
        }

        // Sibling-thread tools are exposed at every depth: a subagent should
        // still be able to kick off independent sibling work on behalf of the
        // user, even when it can no longer nest further subagents. Visibility
        // to the model is gated by `CreateThreadToolFeatureFlag` in
        // `Thread::enabled_tools`.
        self.add_tool(CreateThreadTool::new(environment.clone()));
        self.add_tool(ListAgentsAndModelsTool::new(environment));
    }

    pub fn add_tool<T: AgentTool>(&mut self, tool: T) {
        debug_assert!(
            !self.tools.contains_key(T::NAME),
            "Duplicate tool name: {}",
            T::NAME,
        );
        self.tools.insert(T::NAME.into(), tool.erase());
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_tool(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    /// The profile the thread currently runs with: the user's choice, or
    /// `minimal` while the workspace is restricted (see
    /// [`Self::profile_for_restricted_workspace`]). Recomputed on every read so
    /// that trusting the folder mid-thread restores the tools immediately.
    pub fn profile(&self, cx: &App) -> AgentProfileId {
        if self.restricted_downgrade_exempt {
            return self.profile_id.clone();
        }
        Self::profile_for_restricted_workspace(self.profile_id.clone(), &self.project, cx).0
    }

    /// Whether the restricted workspace is currently forcing this thread down to
    /// `minimal`, i.e. the model has no tools at all.
    pub fn profile_was_downgraded(&self, cx: &App) -> bool {
        !self.restricted_downgrade_exempt
            && Self::profile_for_restricted_workspace(self.profile_id.clone(), &self.project, cx).1
    }

    /// Applies the restricted-workspace downgrade to the user's chosen profile.
    /// In a restricted workspace, the built-in `write`/`edit`/`ask` profiles
    /// are downgraded to `minimal` — but only when both the chosen profile and
    /// `minimal` are unmodified, shipped defaults, so we never override a user's
    /// custom or customized profiles.
    ///
    /// Returns the (possibly downgraded) profile and whether a downgrade
    /// happened.
    fn profile_for_restricted_workspace(
        profile_id: AgentProfileId,
        project: &Entity<Project>,
        cx: &App,
    ) -> (AgentProfileId, bool) {
        let is_write_or_ask = profile_id.as_str() == builtin_profiles::WRITE
            || profile_id.as_str() == builtin_profiles::EDIT
            || profile_id.as_str() == builtin_profiles::ASK;
        let minimal = AgentProfileId(builtin_profiles::MINIMAL.into());
        if is_write_or_ask
            && TrustedWorktrees::has_restricted_worktrees(&project.read(cx).worktree_store(), cx)
            && AgentProfileSettings::is_unmodified_default(&profile_id, cx)
            && AgentProfileSettings::is_unmodified_default(&minimal, cx)
        {
            (minimal, true)
        } else {
            (profile_id, false)
        }
    }

    pub fn set_profile(&mut self, profile_id: AgentProfileId, cx: &mut Context<Self>) {
        // An explicit selection means the automatic downgrade no longer
        // applies, even if the user re-selects the same profile.
        self.apply_profile(profile_id, true, cx);
    }

    /// `explicit` is false when the profile comes from the defaults rather than
    /// from the user's pick, so the restricted-workspace downgrade applies again.
    /// Running subagents get the same exemption, since they run with the
    /// parent's profile.
    fn apply_profile(
        &mut self,
        profile_id: AgentProfileId,
        explicit: bool,
        cx: &mut Context<Self>,
    ) {
        self.restricted_downgrade_exempt = explicit;

        if self.profile_id != profile_id {
            self.profile_id = profile_id.clone();

            // Swap to the profile's preferred model when available.
            if let Some(model) = Self::resolve_profile_model(&self.profile_id, cx) {
                self.set_model(model, cx);
            }
        }

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.apply_profile(profile_id.clone(), explicit, cx)
                })
                .ok();
        }
    }

    fn model_to_reset_to(&self, cx: &App) -> Option<LanguageModel> {
        if !self.thread_only {
            return None;
        }
        LanguageModelRegistry::read_global(cx).authenticated_default_model(cx)
    }

    /// Makes what a thread-only thread is on the user's defaults and ends
    /// thread-only mode.
    pub fn save_as_defaults(&mut self, cx: &mut Context<Self>) {
        if !self.thread_only {
            return;
        }
        self.thread_only = false;
        self.save_default_model(cx);
        let enable_thinking = self.thinking_enabled;
        let effort = self.thinking_effort.clone();
        let speed = self.speed;
        self.save_model_options(cx, move |model| {
            model.enable_thinking = enable_thinking;
            model.effort = effort.clone();
            model.speed = speed;
        });
        // An automatic downgrade isn't a profile the user chose.
        if !self.profile_was_downgraded(cx) {
            self.save_default_profile(cx);
        }
        cx.notify();
    }

    pub fn can_reset_to_defaults(&self, cx: &App) -> bool {
        self.model_to_reset_to(cx).is_some()
    }

    pub fn reset_to_defaults(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.model_to_reset_to(cx) else {
            return;
        };
        let NewThreadSettings {
            profile_id,
            thinking_enabled,
            thinking_effort,
            speed,
        } = NewThreadSettings::get(cx);
        self.apply_profile(profile_id, false, cx);
        self.set_thinking_enabled(thinking_enabled, cx);
        self.set_thinking_effort(thinking_effort, cx);
        self.set_speed(speed, cx);
        // Last, since a new thread doesn't start on its profile's preferred model.
        self.set_model(model, cx);
        self.thread_only = false;
        cx.notify();
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) -> Task<()> {
        for subagent in self.running_subagents.drain(..) {
            if let Some(subagent) = subagent.upgrade() {
                subagent
                    .update(cx, |thread, cx| thread.request_cancel(cx))
                    .detach();
            }
        }

        let Some(running_turn) = self.running_turn.take() else {
            self.flush_pending_message(cx);
            return Task::ready(());
        };

        let prompt_id = running_turn.prompt_id.clone();
        let turn_task = running_turn.cancel();

        cx.spawn(async move |this, cx| {
            turn_task.await;
            this.update(cx, |this, cx| {
                if this.prompt_id == prompt_id {
                    this.flush_pending_message(cx);
                }
            })
            .ok();
        })
    }

    pub(crate) fn request_cancel(&mut self, cx: &mut Context<Self>) -> Task<()> {
        // A native session can own work before there is a model turn to cancel.
        cx.emit(CancellationRequested);
        self.cancel(cx)
    }

    pub fn set_end_turn_at_next_boundary(&mut self, end_at_boundary: bool) {
        self.end_turn_at_next_boundary = end_at_boundary;
    }

    pub fn end_turn_at_next_boundary(&self) -> bool {
        self.end_turn_at_next_boundary
    }

    fn accumulate_token_usage(&mut self, update: language_model::TokenUsage) {
        let previous_accounted_usage = self.current_request_token_usage;
        let current_accounted_usage = TokenUsage {
            input_tokens: previous_accounted_usage
                .input_tokens
                .max(update.input_tokens),
            output_tokens: previous_accounted_usage
                .output_tokens
                .max(update.output_tokens),
            cache_creation_input_tokens: previous_accounted_usage
                .cache_creation_input_tokens
                .max(update.cache_creation_input_tokens),
            cache_read_input_tokens: previous_accounted_usage
                .cache_read_input_tokens
                .max(update.cache_read_input_tokens),
        };
        self.current_request_token_usage = current_accounted_usage;
        self.cumulative_token_usage = self.cumulative_token_usage
            + TokenUsage {
                input_tokens: current_accounted_usage
                    .input_tokens
                    .saturating_sub(previous_accounted_usage.input_tokens),
                output_tokens: current_accounted_usage
                    .output_tokens
                    .saturating_sub(previous_accounted_usage.output_tokens),
                cache_creation_input_tokens: current_accounted_usage
                    .cache_creation_input_tokens
                    .saturating_sub(previous_accounted_usage.cache_creation_input_tokens),
                cache_read_input_tokens: current_accounted_usage
                    .cache_read_input_tokens
                    .saturating_sub(previous_accounted_usage.cache_read_input_tokens),
            };
    }

    fn update_token_usage(&mut self, update: language_model::TokenUsage, cx: &mut Context<Self>) {
        self.accumulate_token_usage(update);
        self.record_request_usage(update, cx);
    }

    /// Records that the last request overflowed the model's context window so
    /// the token usage indicator reports `Exceeded` instead of the stale usage
    /// from the last successful request. Providers don't report usage for
    /// failed requests, so we synthesize one from the reported overflow (when
    /// available) or the model's context size.
    fn mark_token_limit_exceeded(&mut self, tokens: Option<u64>, cx: &mut Context<Self>) {
        let Some(model) = self.model() else {
            return;
        };
        let input_tokens = tokens.unwrap_or(0).max(model.max_token_count());
        self.record_request_usage(
            language_model::TokenUsage {
                input_tokens,
                ..Default::default()
            },
            cx,
        );
    }

    fn record_request_usage(&mut self, usage: language_model::TokenUsage, cx: &mut Context<Self>) {
        self.context_usage = Some(usage);
        let Some(last_user_message) = self.last_user_message() else {
            return;
        };

        self.request_token_usage
            .insert(last_user_message.id.clone(), usage);
        cx.emit(TokenUsageUpdated(self.latest_token_usage()));
        cx.notify();
    }

    pub fn truncate(
        &mut self,
        client_user_message_id: ClientUserMessageId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.cancel(cx).detach();
        self.advance_prompt_id();
        // Clear pending message since cancel will try to flush it asynchronously,
        // and we don't want that content to be added after we truncate
        self.pending_message.take();
        let Some(position) = self.messages.iter().position(|msg| {
            matches!(&**msg, Message::User(UserMessage { id, .. }) if id == &client_user_message_id)
        }) else {
            return Err(anyhow!("Message not found"));
        };

        self.remove_messages_from(position);
        self.clear_summary();
        cx.notify();
        Ok(())
    }

    fn remove_messages_from(&mut self, ix: usize) {
        let ix = ix.min(self.messages.len());
        for message in self.messages.drain(ix..) {
            match &*message {
                Message::User(message) => {
                    self.request_token_usage.remove(&message.id);
                }
                Message::Agent(_) | Message::Resume | Message::Compaction(_) => {}
            }
        }
        self.context_usage = context_usage_from_history(&self.messages, &self.request_token_usage);
    }

    pub fn latest_request_token_usage(&self) -> Option<language_model::TokenUsage> {
        let last_user_message = self.last_user_message()?;
        let tokens = self.request_token_usage.get(&last_user_message.id)?;
        Some(*tokens)
    }

    pub fn cumulative_token_usage(&self) -> language_model::TokenUsage {
        self.cumulative_token_usage
    }

    /// Maximum input after reserving the selected model's output allowance.
    pub fn input_token_capacity(&self) -> Option<u64> {
        let model = self.model()?;
        Some(compaction_input_capacity(
            model.max_input_tokens(),
            model.max_total_tokens(),
            model.max_output_tokens(),
        ))
    }

    pub fn latest_token_usage(&self) -> Option<acp_thread::TokenUsage> {
        let usage = self.latest_request_token_usage()?;
        let model = self.model()?;
        let input_tokens = total_input_tokens(usage);

        Some(acp_thread::TokenUsage {
            max_tokens: Some(model.max_token_count()),
            max_output_tokens: model.max_output_tokens(),
            used_tokens: Some(usage.total_tokens()),
            input_tokens,
            output_tokens: usage.output_tokens,
        })
    }

    /// Get the total input token count as of the message before the given message.
    ///
    /// Returns `None` if:
    /// - `target_id` is the first message (no previous message)
    /// - The previous message hasn't received a response yet (no usage data)
    /// - `target_id` is not found in the messages
    pub fn tokens_before_message(&self, target_id: &ClientUserMessageId) -> Option<u64> {
        let mut previous_user_message_id: Option<&ClientUserMessageId> = None;

        for message in &self.messages {
            if let Message::User(user_msg) = &**message {
                if &user_msg.id == target_id {
                    let prev_id = previous_user_message_id?;
                    let usage = self.request_token_usage.get(prev_id)?;
                    return Some(total_input_tokens(*usage));
                }
                previous_user_message_id = Some(&user_msg.id);
            }
        }
        None
    }

    /// Look up the active profile and resolve its preferred model if one is configured.
    fn resolve_profile_model(
        profile_id: &AgentProfileId,
        cx: &mut Context<Self>,
    ) -> Option<LanguageModel> {
        let selection = AgentSettings::get_global(cx)
            .profiles
            .get(profile_id)?
            .default_model
            .clone()?;
        Self::resolve_model_from_selection(&selection, cx)
    }

    fn user_configured_model_selection(cx: &App) -> Option<SelectedModel> {
        let selection = SettingsStore::global(cx)
            .raw_user_settings()?
            .content
            .agent
            .as_ref()?
            .default_model
            .as_ref()?;
        Some(SelectedModel {
            provider: LanguageModelProviderId::from(selection.provider.0.clone()),
            model: LanguageModelId::from(selection.model.clone()),
        })
    }

    /// Translate a stored model selection into the configured model from the registry.
    fn resolve_model_from_selection(
        selection: &LanguageModelSelection,
        cx: &mut Context<Self>,
    ) -> Option<LanguageModel> {
        let selected = SelectedModel {
            provider: LanguageModelProviderId::from(selection.provider.0.clone()),
            model: LanguageModelId::from(selection.model.clone()),
        };
        LanguageModelRegistry::global(cx)
            .update(cx, |registry, cx| registry.select_model(&selected, cx))
    }

    pub fn resume(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        self.advance_prompt_id();
        self.messages.push(Arc::new(Message::Resume));
        cx.notify();

        log::debug!("Total messages in thread: {}", self.messages.len());
        self.run_turn(cx)
    }

    /// Sending a message results in the model streaming a response, which could include tool calls.
    /// After calling tools, the model will stops and waits for any outstanding tool calls to be completed and their results sent.
    /// The returned channel will report all the occurrences in which the model stops before erroring or ending its turn.
    pub fn send<T>(
        &mut self,
        id: ClientUserMessageId,
        content: impl IntoIterator<Item = T>,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>>
    where
        T: Into<UserMessageContent>,
    {
        let content = content.into_iter().map(Into::into).collect::<Arc<_>>();
        log::debug!("Thread::send content: {:?}", content);

        self.upsert_user_message(id, content, cx);

        self.send_existing(cx)
    }

    pub(crate) fn upsert_user_message(
        &mut self,
        id: ClientUserMessageId,
        content: Arc<[UserMessageContent]>,
        cx: &mut Context<Self>,
    ) {
        let message = Arc::new(Message::User(UserMessage {
            id: id.clone(),
            content,
        }));
        if let Some(existing) = self
            .messages
            .iter_mut()
            .find(|message| matches!(message.as_ref(), Message::User(user) if user.id == id))
        {
            *existing = message;
            self.retained_history_revision += 1;
        } else {
            self.messages.push(message);
        }
        cx.notify();
    }

    pub(crate) fn last_user_message_id(&self) -> Option<ClientUserMessageId> {
        self.last_user_message().map(|message| message.id.clone())
    }

    pub(crate) fn has_user_message(&self, id: &ClientUserMessageId) -> bool {
        self.messages
            .iter()
            .any(|message| matches!(message.as_ref(), Message::User(user) if &user.id == id))
    }

    pub fn send_existing(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        let model = self
            .model()
            .ok_or_else(|| anyhow!(NoModelConfiguredError))?;

        log::info!("Thread::send called with model: {}", model.name().0);
        self.advance_prompt_id();

        log::debug!("Total messages in thread: {}", self.messages.len());
        self.run_turn(cx)
    }

    /// Force a manual context compaction using the summary strategy,
    /// regardless of the current token usage or context window size.
    pub fn compact(
        &mut self,
        id: ClientUserMessageId,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        let model = self
            .compaction_model(cx)
            .ok_or_else(|| anyhow!(NoModelConfiguredError))?;

        // Flush any pending message and cancel an in-flight turn before we
        // start, mirroring `run_turn` so a stray completion can't race with the
        // compaction we're about to perform.
        self.flush_pending_message(cx);
        self.cancel(cx).detach();

        let accepted_marker_index = self.messages.iter().position(
            |message| matches!(message.as_ref(), Message::User(user) if user.id == id && user.content.is_empty()),
        );
        let request_end_index = accepted_marker_index.unwrap_or(self.messages.len());
        let target = if accepted_marker_index.is_some_and(|index| {
            matches!(
                self.messages.get(index + 1).map(|message| message.as_ref()),
                Some(Message::Compaction(_))
            )
        }) {
            None
        } else if accepted_marker_index.is_some() {
            self.forced_compaction_target_ix_before(request_end_index)
        } else {
            self.forced_compaction_target_ix()
        };
        let compaction = target.map(|request_end_ix| {
            self.advance_prompt_id();
            let request = self.build_compaction_request(request_end_ix, &model, cx);
            self.current_request_token_usage = TokenUsage::default();
            (model.clone(), request)
        });

        if compaction.is_some() {
            self.pending_compaction_telemetry =
                self.build_compaction_telemetry("manual", &model, cx);
        }

        self.clear_summary();
        cx.notify();

        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let event_stream = ThreadEventStream::new(events_tx);
        let (cancellation_tx, mut cancellation_rx) = watch::channel(false);
        let task = cx.spawn({
            let prompt_id = self.prompt_id.clone();
            let event_stream = event_stream.clone();
            async move |this, cx| {
                let result = if let Some((model, request)) = compaction {
                    Self::stream_compaction(
                        &this,
                        &event_stream,
                        cancellation_rx.clone(),
                        model,
                        request,
                        CompactionInsertion::Manual { marker_id: id },
                        cx,
                    )
                    .await
                } else {
                    Ok(ControlFlow::Continue(()))
                };

                // If we were cancelled, `cancel()` already took `running_turn`
                // (possibly for a new turn), so leave it alone.
                if *cancellation_rx.borrow() {
                    this.update(cx, |this, _| {
                        if this.prompt_id == prompt_id {
                            this.emit_compaction_telemetry_outcome("canceled", None);
                        }
                    })
                    .log_err();
                    return;
                }

                match result {
                    // On success, the telemetry event is deferred until the next
                    // completion reports usage (see `handle_completion_event`),
                    // so we leave `pending_compaction_telemetry` in place here.
                    Ok(_) => event_stream.send_stop(acp_v2::StopReason::EndTurn),
                    Err(error) => {
                        log::error!("Manual compaction failed: {:?}", error);
                        this.update(cx, |this, _| {
                            this.emit_compaction_telemetry_outcome(
                                "failed",
                                Some(error.to_string()),
                            )
                        })
                        .log_err();
                        event_stream.send_error(error);
                    }
                }

                _ = this.update(cx, |this, _| this.running_turn.take());
            }
        });
        self.running_turn = Some(RunningTurn::new(
            self.prompt_id.clone(),
            event_stream,
            BTreeMap::default(),
            cancellation_tx,
            task,
        ));

        Ok(events_rx)
    }

    pub(crate) fn prepare_local_turn(&mut self, cx: &mut Context<Self>) {
        // Freeze the old partial before inserting a successor's user message,
        // and fence detached cleanup while its command is prepared.
        self.flush_pending_message(cx);
        self.advance_prompt_id();
    }

    pub fn push_acp_user_block(
        &mut self,
        id: ClientUserMessageId,
        blocks: impl IntoIterator<Item = acp_v2::ContentBlock>,
        path_style: PathStyle,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let content = blocks
            .into_iter()
            .map(|block| UserMessageContent::from_content_block(block, path_style))
            .collect::<Result<Arc<_>>>()?;
        self.upsert_user_message(id, content, cx);
        Ok(())
    }

    pub fn push_acp_agent_block(
        &mut self,
        block: acp_v2::ContentBlock,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let text = match block {
            acp_v2::ContentBlock::Text(text_content) => text_content.text,
            acp_v2::ContentBlock::Image(_) => "[image]".to_string(),
            acp_v2::ContentBlock::Audio(_) => "[audio]".to_string(),
            acp_v2::ContentBlock::ResourceLink(resource_link) => resource_link.uri,
            acp_v2::ContentBlock::Resource(resource) => match resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => resource.uri,
                acp_v2::EmbeddedResourceResource::BlobResourceContents(resource) => resource.uri,
                _ => anyhow::bail!("Native agent does not support this embedded resource variant"),
            },
            _ => anyhow::bail!("Native agent does not support this content block variant"),
        };

        self.messages.push(Arc::new(Message::Agent(AgentMessage {
            content: vec![AgentMessageContent::Text(text)],
            ..Default::default()
        })));
        cx.notify();
        Ok(())
    }

    fn run_turn(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        // Flush the old pending message synchronously before cancelling,
        // to avoid a race where the detached cancel task might flush the NEW
        // turn's pending message instead of the old one.
        self.flush_pending_message(cx);
        self.cancel(cx).detach();

        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let event_stream = ThreadEventStream::new(events_tx);
        let message_ix = self.messages.len().saturating_sub(1);
        self.clear_summary();
        let tools = self.enabled_tools(cx);
        let (cancellation_tx, mut cancellation_rx) = watch::channel(false);
        let task = cx.spawn({
            let prompt_id = self.prompt_id.clone();
            let user_message_id = self.last_user_message_id();
            let event_stream = event_stream.clone();
            async move |this, cx| {
                log::debug!("Starting agent turn execution");

                let turn_result = Self::run_turn_internal(
                    &this,
                    &event_stream,
                    &prompt_id,
                    user_message_id.as_ref(),
                    cancellation_rx.clone(),
                    cx,
                )
                .await;

                // Check if we were cancelled - if so, cancel() already took running_turn
                // and we shouldn't touch it (it might be a NEW turn now)
                let was_cancelled = *cancellation_rx.borrow();
                if was_cancelled {
                    log::debug!("Turn was cancelled, skipping cleanup");
                    return;
                }

                _ = this.update(cx, |this, cx| this.flush_pending_message(cx));

                match turn_result {
                    Ok(()) => {
                        log::debug!("Turn execution completed");
                        event_stream.send_stop(acp_v2::StopReason::EndTurn);
                    }
                    Err(error) => {
                        log::error!("Turn execution failed: {:?}", error);
                        match error.downcast::<CompletionError>() {
                            Ok(CompletionError::Refusal(_)) => {
                                event_stream.send_stop(acp_v2::StopReason::Refusal);
                                _ = this
                                    .update(cx, |this, _| this.remove_messages_from(message_ix));
                            }
                            Ok(CompletionError::MaxTokens) => {
                                event_stream.send_stop(acp_v2::StopReason::MaxTokens);
                            }
                            Ok(CompletionError::Other(error)) | Err(error) => {
                                event_stream.send_error(error);
                            }
                        }
                    }
                }

                _ = this.update(cx, |this, _| this.running_turn.take());
            }
        });
        self.running_turn = Some(RunningTurn::new(
            self.prompt_id.clone(),
            event_stream,
            tools,
            cancellation_tx,
            task,
        ));
        Ok(events_rx)
    }

    /// Rebuilds the system prompt's `<repo_map>` section when
    /// `agent.system_prompt_repo_map_bytes` is on and the project changed since
    /// the last build. Failures are logged and leave the previous map (or none)
    /// in place: a repository map is context, never a precondition for sending.
    async fn refresh_system_prompt_repo_map(this: &WeakEntity<Self>, cx: &mut AsyncApp) {
        let Ok(Some((project, key))) = this.update(cx, |this, cx| {
            let max_bytes = AgentSettings::get_global(cx).system_prompt_repo_map_bytes;
            if max_bytes == 0 {
                this.system_prompt_repo_map = None;
                return None;
            }
            let key = SystemPromptRepoMapKey {
                max_bytes,
                worktree_scan_ids: this
                    .project
                    .read(cx)
                    .worktrees(cx)
                    .map(|worktree| {
                        let worktree = worktree.read(cx);
                        (worktree.id(), worktree.scan_id())
                    })
                    .collect(),
            };
            if this
                .system_prompt_repo_map
                .as_ref()
                .is_some_and(|(cached_key, _)| *cached_key == key)
            {
                return None;
            }
            Some((this.project.clone(), key))
        }) else {
            return;
        };

        let map = RepoMapTool::build_map(
            project,
            RepoMapToolInput {
                path: None,
                max_bytes: Some(key.max_bytes),
            },
            cx,
        )
        .await;

        match map {
            Ok(map) => {
                this.update(cx, |this, _cx| {
                    this.system_prompt_repo_map = Some((key, map.into()));
                })
                .log_err();
            }
            Err(error) => {
                log::warn!("failed to build the system prompt repository map: {error:#}");
            }
        }
    }

    async fn run_turn_internal(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        prompt_id: &PromptId,
        user_message_id: Option<&ClientUserMessageId>,
        mut cancellation_rx: watch::Receiver<bool>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        Self::refresh_system_prompt_repo_map(this, cx).await;

        let mut attempt = 0;
        let mut intent = CompletionIntent::UserPrompt;
        // Set when a refusal fallback occurs so subsequent iterations use the fallback model.
        let mut refusal_fallback_model: Option<LanguageModel> = None;
        loop {
            if *cancellation_rx.borrow() {
                return Ok(());
            }
            match Self::perform_compaction_if_needed(
                this,
                event_stream,
                cancellation_rx.clone(),
                cx,
            )
            .await
            {
                // On success the telemetry event is deferred until the
                // completion below reports usage, so we can record an
                // accurate post-compaction context size (see
                // `handle_completion_event`).
                Ok(ControlFlow::Continue(())) => {}
                Ok(ControlFlow::Break(())) => {
                    this.update(cx, |this, _| {
                        if &this.prompt_id == prompt_id {
                            this.emit_compaction_telemetry_outcome("canceled", None);
                        }
                    })?;
                    return Ok(());
                }
                Err(error) => {
                    log::error!("Compaction failed: {}", error);
                    let error_message = error.to_string();
                    match error.downcast::<LanguageModelCompletionError>() {
                        Ok(error) => {
                            attempt += 1;
                            match Self::retry_completion_error(
                                this,
                                event_stream,
                                &mut cancellation_rx,
                                error,
                                attempt,
                                cx,
                            )
                            .await
                            {
                                Ok(ControlFlow::Break(())) => {
                                    this.update(cx, |this, _| {
                                        if &this.prompt_id == prompt_id {
                                            this.emit_compaction_telemetry_outcome(
                                                "canceled", None,
                                            );
                                        }
                                    })?;
                                    return Ok(());
                                }
                                Ok(ControlFlow::Continue(())) => {
                                    this.update(cx, |this, _| {
                                        if let Some(telemetry) =
                                            this.pending_compaction_telemetry.as_mut()
                                        {
                                            telemetry.retries += 1;
                                        }
                                    })?;
                                    continue;
                                }
                                Err(retry_error) => {
                                    this.update(cx, |this, _| {
                                        this.emit_compaction_telemetry_outcome(
                                            "failed",
                                            Some(error_message),
                                        )
                                    })?;
                                    return Err(
                                        retry_error.context("Automatic context compaction failed")
                                    );
                                }
                            }
                        }
                        Err(error) => {
                            this.update(cx, |this, _| {
                                this.emit_compaction_telemetry_outcome(
                                    "failed",
                                    Some(error_message),
                                )
                            })?;
                            return Err(error.context("Automatic context compaction failed"));
                        }
                    }
                }
            }

            if *cancellation_rx.borrow() {
                return Ok(());
            }
            // Re-read the model and refresh tools on each iteration so that
            // mid-turn changes (e.g. the user switches model, toggles tools,
            // or changes profile) take effect between tool-call rounds.
            // If a refusal fallback is active, use that model instead.
            let (model, provider, request) = this.update(cx, |this, cx| {
                let model = refusal_fallback_model
                    .clone()
                    .or_else(|| this.model().cloned())
                    .ok_or_else(|| anyhow!(NoModelConfiguredError))?;
                let provider = LanguageModelRegistry::read_global(cx).provider_for_model(&model);
                this.refresh_turn_tools(cx);
                let request = this.build_completion_request(intent, cx)?;
                this.current_request_token_usage = TokenUsage::default();
                anyhow::Ok((model, provider, request))
            })??;

            telemetry::event!(
                "Agent Thread Completion",
                thread_id = this.read_with(cx, |this, _| this.id.to_string())?,
                parent_thread_id = this.read_with(cx, |this, _| this
                    .parent_thread_id()
                    .map(|id| id.to_string()))?,
                prompt_id = this.read_with(cx, |this, _| this.prompt_id.to_string())?,
                model = model.telemetry_id(),
                model_provider = model.provider_id().to_string(),
                attempt
            );

            log::debug!("Calling model.stream_completion, attempt {}", attempt);

            let events = match provider {
                Ok(provider) => provider.stream_completion(&model, request, cx).await,
                Err(error) => Err(error),
            };
            let (mut events, mut error) = match events {
                Ok(events) => (events.fuse(), None),
                Err(err) => (stream::empty().boxed().fuse(), Some(err)),
            };
            let mut tool_results: FuturesUnordered<Task<(usize, LanguageModelToolResult)>> =
                FuturesUnordered::new();
            let mut early_tool_results: Vec<(usize, LanguageModelToolResult)> = Vec::new();
            let mut cancelled = false;
            let mut refusal_error = None;
            loop {
                // Race between getting the first event, tool completion, and cancellation.
                let first_event = futures::select_biased! {
                    _ = cancellation_rx.changed().fuse() => {
                        if *cancellation_rx.borrow() {
                            cancelled = true;
                            break;
                        }
                        continue;
                    }
                    event = events.next().fuse() => event,
                    tool_result = futures::StreamExt::select_next_some(&mut tool_results) => {
                        let (owning_message_ix, tool_result) = tool_result;
                        let is_error = tool_result.is_error;
                        let is_still_streaming = this
                            .read_with(cx, |this, _cx| {
                                this.running_turn
                                    .as_ref()
                                    .and_then(|turn| turn.streaming_tool_inputs.get(&tool_result.tool_use_id))
                                    .map_or(false, |inputs| !inputs.has_received_final())
                            })
                            .unwrap_or(false);

                        early_tool_results.push((owning_message_ix, tool_result));

                        // Only break if the tool errored and we are still
                        // streaming the input of the tool. If the tool errored
                        // but we are no longer streaming its input (i.e. there
                        // are parallel tool calls) we want to continue
                        // processing those tool inputs.
                        if is_error && is_still_streaming {
                            break;
                        }
                        continue;
                    }
                };
                let Some(first_event) = first_event else {
                    break;
                };

                // Collect all immediately available events to process as a batch
                let mut batch = vec![first_event];
                while let Some(event) = events.next().now_or_never().flatten() {
                    batch.push(event);
                }

                // Process the batch in a single update
                let batch_result = this.update(cx, |this, cx| {
                    let mut batch_tool_results = Vec::new();
                    let mut batch_error = None;

                    for event in batch {
                        log::trace!("Received completion event: {:?}", event);
                        match event {
                            Ok(event) => {
                                match this.handle_completion_event(
                                    event,
                                    event_stream,
                                    cancellation_rx.clone(),
                                    cx,
                                ) {
                                    Ok(Some(task)) => batch_tool_results.push(task),
                                    Ok(None) => {}
                                    Err(err) => {
                                        batch_error = Some(err);
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                batch_error = Some(err.into());
                                break;
                            }
                        }
                    }

                    cx.notify();
                    (batch_tool_results, batch_error)
                })?;

                tool_results.extend(batch_result.0);
                if let Some(err) = batch_result.1 {
                    let is_refusal = err
                        .downcast_ref::<CompletionError>()
                        .is_some_and(|e| matches!(e, CompletionError::Refusal(_)));
                    if is_refusal {
                        log::info!("Model refused request; checking for fallback model");
                        refusal_error = Some(err);
                        break;
                    }
                    error = Some(err.downcast()?);
                    break;
                }
            }

            // Drop the stream to release the rate limit permit before tool execution.
            // The stream holds a semaphore guard that limits concurrent requests.
            // Without this, the permit would be held during potentially long-running
            // tool execution, which could cause deadlocks when tools spawn subagents
            // that need their own permits.
            drop(events);

            // Drop streaming tool input senders that never received their final input.
            // This prevents deadlock when the LLM stream ends (e.g. because of an error)
            // before sending a tool use with `is_input_complete: true`.
            this.update(cx, |this, _cx| {
                if &this.prompt_id != prompt_id {
                    return;
                }
                if let Some(running_turn) = this.running_turn.as_mut() {
                    if running_turn.streaming_tool_inputs.is_empty() {
                        return;
                    }
                    log::warn!("Dropping partial tool inputs because the stream ended");
                    running_turn.streaming_tool_inputs.drain();
                }
            })?;

            if let Some(refusal_error) = refusal_error {
                let maybe_fallback = this.update(cx, |this, cx| -> Option<LanguageModel> {
                    let current_model = refusal_fallback_model
                        .as_ref()
                        .or(this.model())?;
                    let fallback_id = match current_model.refusal_fallback_model_id() {
                        Some(id) => id,
                        None => {
                            log::info!(
                                "Refusal fallback: no fallback configured for model {} (provider {})",
                                current_model.id().0,
                                current_model.provider_id()
                            );
                            return None;
                        }
                    };
                    let provider_id = current_model.provider_id();
                    let found = LanguageModelRegistry::global(cx)
                        .read(cx)
                        .available_models(cx)
                        .find(|m| {
                            m.provider_id() == provider_id && m.id().0.as_ref() == fallback_id
                        });
                    if found.is_none() {
                        log::info!(
                            "Refusal fallback: fallback model {}/{} not found in available models",
                            provider_id,
                            fallback_id
                        );
                    }
                    found
                })?;

                if let Some(fallback) = maybe_fallback {
                    log::info!("Refusal fallback: retrying with {}", fallback.id().0);
                    let fallback_name = fallback.name().0;
                    this.update(cx, |this, cx| {
                        this.pending_message = None;
                        this.set_model(fallback.clone(), cx);
                    })?;
                    event_stream.send_retry(acp_thread::RetryStatus {
                        last_error: "Safety filter triggered".into(),
                        attempt: 1,
                        max_attempts: 1,
                        started_at: Instant::now(),
                        duration: Duration::MAX,
                        meta: Some(acp_thread::meta_with_refusal_fallback(&fallback_name)),
                    });
                    refusal_fallback_model = Some(fallback);
                    continue;
                }
                log::info!("Request refused with no fallback model available");
                return Err(refusal_error);
            }

            let end_turn = tool_results.is_empty() && early_tool_results.is_empty();

            for (owning_message_ix, tool_result) in early_tool_results {
                Self::process_tool_result(
                    this,
                    event_stream,
                    prompt_id,
                    user_message_id,
                    cx,
                    owning_message_ix,
                    tool_result,
                )?;
            }
            while let Some((owning_message_ix, tool_result)) = tool_results.next().await {
                Self::process_tool_result(
                    this,
                    event_stream,
                    prompt_id,
                    user_message_id,
                    cx,
                    owning_message_ix,
                    tool_result,
                )?;
            }

            this.update(cx, |this, cx| {
                if &this.prompt_id == prompt_id {
                    this.flush_pending_message(cx);
                    if this.title.is_none()
                        && AgentSettings::get_global(cx).auto_generate_thread_titles
                    {
                        this.generate_title(cx);
                    }
                }
            })?;

            if cancelled || *cancellation_rx.borrow() {
                log::debug!("Turn cancelled by user, exiting");
                return Ok(());
            }

            if let Some(error) = error {
                attempt += 1;
                match Self::retry_completion_error(
                    this,
                    event_stream,
                    &mut cancellation_rx,
                    error,
                    attempt,
                    cx,
                )
                .await?
                {
                    ControlFlow::Break(_) => return Ok(()),
                    ControlFlow::Continue(_) => {}
                }
                if *cancellation_rx.borrow() {
                    return Ok(());
                }
                this.update(cx, |this, _cx| {
                    if let Some(Message::Agent(message)) = this.last_message() {
                        if message.tool_results.is_empty() {
                            intent = CompletionIntent::UserPrompt;
                            this.messages.push(Arc::new(Message::Resume));
                        }
                    }
                })?;
            } else if end_turn {
                return Ok(());
            } else {
                let end_at_boundary =
                    this.update(cx, |this, _| this.end_turn_at_next_boundary())?;
                if end_at_boundary {
                    log::debug!("Steering message queued, ending turn at message boundary");
                    return Ok(());
                }
                intent = CompletionIntent::ToolResults;
                attempt = 0;
            }
        }
    }

    /// Computes the retry status for a failed completion, notifies listeners,
    /// and waits out the backoff delay (or returns early if the turn is
    /// cancelled while waiting). Returns an error if the completion is not
    /// retryable or retries are exhausted.
    async fn retry_completion_error(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        cancellation_rx: &mut watch::Receiver<bool>,
        error: LanguageModelCompletionError,
        attempt: u8,
        cx: &mut AsyncApp,
    ) -> Result<ControlFlow<()>> {
        let retry = this.update(cx, |this, cx| {
            let user_store = this.user_store.read(cx);
            this.handle_completion_error(error, attempt, user_store.plan(), cx)
        })??;
        let timer = cx.background_executor().timer(retry.duration);
        event_stream.send_retry(retry);
        futures::select! {
            _ = timer.fuse() => {}
            _ = cancellation_rx.changed().fuse() => {
                if *cancellation_rx.borrow() {
                    log::debug!("Turn cancelled during retry delay, exiting");
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    async fn perform_compaction_if_needed(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut AsyncApp,
    ) -> Result<ControlFlow<()>> {
        let Some((model, request, insertion_ix)) = this.update(cx, |this, cx| {
            let insertion_ix = this.compaction_message_target_ix(cx)?;
            let model = this.compaction_model(cx)?;
            let request = this.build_compaction_request(insertion_ix, &model, cx);
            this.current_request_token_usage = TokenUsage::default();
            // Preserve telemetry across retries so the retry count keeps
            // accumulating rather than resetting on each attempt.
            if this.pending_compaction_telemetry.is_none() {
                this.pending_compaction_telemetry =
                    this.build_compaction_telemetry("auto", &model, cx);
            }
            Some((model, request, insertion_ix))
        })?
        else {
            return Ok(ControlFlow::Continue(()));
        };

        Self::stream_compaction(
            this,
            event_stream,
            cancellation_rx,
            model,
            request,
            CompactionInsertion::Auto { insertion_ix },
            cx,
        )
        .await
    }

    async fn stream_compaction(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        mut cancellation_rx: watch::Receiver<bool>,
        model: LanguageModel,
        request: LanguageModelRequest,
        insertion: CompactionInsertion,
        cx: &mut AsyncApp,
    ) -> Result<ControlFlow<()>> {
        if *cancellation_rx.borrow() {
            return Ok(ControlFlow::Break(()));
        }

        log::debug!("Running compaction");
        let compaction_id = acp_thread::ContextCompactionId(Uuid::new_v4().to_string().into());
        event_stream.send_context_compaction(
            compaction_id.clone(),
            acp_thread::ContextCompactionStatus::InProgress,
        );
        let result: Result<ControlFlow<()>> = async {
            let provider =
                cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))?;
            let stream = futures::select_biased! {
                _ = cancellation_rx.changed().fuse() => {
                    if *cancellation_rx.borrow() {
                        log::debug!("Compaction cancelled before request started");
                        return Ok(ControlFlow::Break(()));
                    }
                    return Ok(ControlFlow::Continue(()));
                }
                result = provider.stream_completion(&model, request, cx).fuse() => result,
            };
            let mut stream = stream?;

            let mut summary = String::new();
            loop {
                let event = futures::select_biased! {
                    _ = cancellation_rx.changed().fuse() => {
                        if *cancellation_rx.borrow() {
                            log::debug!("Compaction cancelled while summarizing");
                            return Ok(ControlFlow::Break(()));
                        }
                        continue;
                    }
                    event = stream.next().fuse() => event,
                };

                if *cancellation_rx.borrow() {
                    return Ok(ControlFlow::Break(()));
                }
                let Some(event) = event else {
                    break;
                };

                match event? {
                    LanguageModelCompletionEvent::Text(text) => {
                        summary.push_str(&text);
                        event_stream.send_context_compaction_update(compaction_id.clone(), &text);
                    }
                    LanguageModelCompletionEvent::UsageUpdate(usage) => {
                        this.update(cx, |this, _cx| {
                            this.accumulate_token_usage(usage);
                        })?;
                    }
                    LanguageModelCompletionEvent::Stop(_)
                    | LanguageModelCompletionEvent::Started
                    | LanguageModelCompletionEvent::Queued { .. }
                    | LanguageModelCompletionEvent::Thinking { .. }
                    | LanguageModelCompletionEvent::RedactedThinking { .. }
                    | LanguageModelCompletionEvent::ReasoningDetails(_)
                    | LanguageModelCompletionEvent::InputTransformations(_)
                    | LanguageModelCompletionEvent::ToolUse(_)
                    | LanguageModelCompletionEvent::ToolUseJsonParseError { .. }
                    | LanguageModelCompletionEvent::StartMessage { .. }
                    | LanguageModelCompletionEvent::Compaction(_) => {}
                }
            }

            if *cancellation_rx.borrow() {
                log::debug!("Compaction cancelled after summarizing");
                return Ok(ControlFlow::Break(()));
            }

            let summary = summary.trim().to_string();
            if summary.is_empty() {
                log::warn!("Compaction produced an empty summary");
                return Err(anyhow::anyhow!("Compaction produced an empty summary"));
            }

            log::debug!("Compaction succeeded:\n{summary}");
            event_stream.update_context_compaction_status(
                compaction_id.clone(),
                acp_thread::ContextCompactionStatus::Completed,
            );

            this.update(cx, |this, cx| {
                let compaction =
                    Arc::new(Message::Compaction(CompactionInfo::Summary(summary.into())));
                match insertion {
                    CompactionInsertion::Auto { insertion_ix } => {
                        if insertion_ix <= this.messages.len() {
                            this.messages.insert(insertion_ix, compaction);
                        } else {
                            this.messages.push(compaction);
                        }
                    }
                    CompactionInsertion::Manual { marker_id } => {
                        this.upsert_user_message(marker_id, Arc::from([]), cx);
                        this.messages.push(compaction);
                    }
                }
                this.context_usage = None;
                cx.notify();
            })?;

            Ok(ControlFlow::Continue(()))
        }
        .await;

        if result.is_err() {
            event_stream.update_context_compaction_status(
                compaction_id,
                acp_thread::ContextCompactionStatus::Failed,
            );
        }
        result
    }

    fn process_tool_result(
        this: &WeakEntity<Thread>,
        event_stream: &ThreadEventStream,
        prompt_id: &PromptId,
        user_message_id: Option<&ClientUserMessageId>,
        cx: &mut AsyncApp,
        owning_message_ix: usize,
        tool_result: LanguageModelToolResult,
    ) -> Result<(), anyhow::Error> {
        log::debug!("Tool finished {:?}", tool_result);

        event_stream.update_tool_call_fields(
            &scoped_tool_call_id(owning_message_ix, &tool_result.tool_use_id),
            |update| {
                let update = update.status(if tool_result.is_error {
                    acp_v2::ToolCallStatus::Failed
                } else {
                    acp_v2::ToolCallStatus::Completed
                });
                if let Some(output) = tool_result.output.clone() {
                    update.raw_output(output)
                } else {
                    update
                }
            },
        );
        this.update(cx, |this, cx| {
            // A cancelled turn can finish its tools after a successor has started.
            if &this.prompt_id == prompt_id {
                this.pending_message()
                    .tool_results
                    .insert(tool_result.tool_use_id.clone(), tool_result);
                return;
            }
            let Some(user_message_id) = user_message_id else {
                return;
            };
            let owning_user_message = this.messages.iter().take(owning_message_ix).rev().find_map(
                |message| match message.as_ref() {
                    Message::User(user) => Some(&user.id),
                    _ => None,
                },
            );
            if owning_user_message != Some(user_message_id) {
                return;
            }
            let Some(message) = this.messages.get_mut(owning_message_ix) else {
                return;
            };
            let Some(agent_message) = message.as_agent_message() else {
                return;
            };
            if !agent_message.content.iter().any(|content| {
                matches!(content, AgentMessageContent::ToolUse(tool_use)
                    if tool_use.id == tool_result.tool_use_id)
            }) {
                return;
            }
            // Keep late terminal output on its frozen owner, never on a reused
            // message index after rewind or on the successor's pending message.
            let mut agent_message = agent_message.clone();
            agent_message
                .tool_results
                .insert(tool_result.tool_use_id.clone(), tool_result);
            *message = Arc::new(Message::Agent(agent_message));
            this.retained_history_revision += 1;
            this.clear_summary();
            cx.notify();
        })?;
        Ok(())
    }

    fn handle_completion_error(
        &mut self,
        error: LanguageModelCompletionError,
        attempt: u8,
        plan: Option<Plan>,
        cx: &mut Context<Self>,
    ) -> Result<acp_thread::RetryStatus> {
        if let LanguageModelCompletionError::ProviderRejection {
            category: ProviderErrorCategory::PromptTooLarge { tokens },
            ..
        } = &error
        {
            self.mark_token_limit_exceeded(*tokens, cx);
        }

        let Some(model) = self.model() else {
            return Err(anyhow!(error));
        };

        let auto_retry = if model.provider_id() == ZED_CLOUD_PROVIDER_ID {
            plan.is_some()
        } else {
            true
        };

        if !auto_retry {
            return Err(anyhow!(error));
        }

        let Some(strategy) = Self::retry_strategy_for(&error) else {
            return Err(anyhow!(error));
        };

        let Some(delay) = strategy.delay_after(&error, attempt) else {
            return Err(anyhow!(error));
        };
        let delay = crate::jitter_retry_delay(delay);

        log::debug!("Retry attempt {attempt} with delay {delay:?}");

        Ok(acp_thread::RetryStatus {
            last_error: error.to_string().into(),
            attempt: attempt as usize,
            max_attempts: strategy.max_attempts() as usize,
            started_at: Instant::now(),
            duration: delay,
            meta: None,
        })
    }

    /// A helper method that's called on every streamed completion event.
    /// Returns an optional tool result task, which the main agentic loop will
    /// send back to the model when it resolves.
    fn handle_completion_event(
        &mut self,
        event: LanguageModelCompletionEvent,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Result<Option<Task<(usize, LanguageModelToolResult)>>> {
        log::trace!("Handling streamed completion event: {:?}", event);
        use LanguageModelCompletionEvent::*;

        match event {
            StartMessage { .. } => {
                self.flush_pending_message(cx);
                self.pending_message = Some(AgentMessage::default());
            }
            Text(new_text) => self.handle_text_event(new_text, event_stream),
            Thinking { text, signature } => {
                self.handle_thinking_event(text, signature, event_stream)
            }
            RedactedThinking { data } => self.handle_redacted_thinking_event(data),
            ReasoningDetails(details) => {
                let last_message = self.pending_message();
                // Store the last non-empty reasoning_details (overwrites earlier ones)
                // This ensures we keep the encrypted reasoning with signatures, not the early text reasoning
                if let serde_json::Value::Array(arr) = &details {
                    if !arr.is_empty() {
                        last_message.reasoning_details = Some(Arc::new(details));
                    }
                } else {
                    last_message.reasoning_details = Some(Arc::new(details));
                }
            }
            ToolUse(tool_use) => {
                return Ok(self.handle_tool_use_event(tool_use, event_stream, cancellation_rx, cx));
            }
            ToolUseJsonParseError {
                id,
                tool_name,
                raw_input,
                json_parse_error,
            } => {
                return Ok(self.handle_tool_use_json_parse_error_event(
                    id,
                    tool_name,
                    raw_input,
                    json_parse_error,
                    event_stream,
                    cancellation_rx,
                    cx,
                ));
            }
            UsageUpdate(usage) => {
                telemetry::event!(
                    "Agent Thread Completion Usage Updated",
                    thread_id = self.id.to_string(),
                    parent_thread_id = self.parent_thread_id().map(|id| id.to_string()),
                    prompt_id = self.prompt_id.to_string(),
                    model = self.model().map(|m| m.telemetry_id()),
                    model_provider = self.model().map(|m| m.provider_id().to_string()),
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_creation_input_tokens = usage.cache_creation_input_tokens,
                    cache_read_input_tokens = usage.cache_read_input_tokens,
                );
                // A successful compaction defers its telemetry until the first
                // completion that follows it, so `tokens_after` reflects the
                // real post-compaction context size.
                if let Some(telemetry) = self.pending_compaction_telemetry.take() {
                    telemetry.emit("succeeded", None, Some(total_input_tokens(usage)));
                }
                self.update_token_usage(usage, cx);
            }
            Stop(StopReason::Refusal(details)) => {
                return Err(CompletionError::Refusal(details).into());
            }
            Stop(StopReason::MaxTokens) => return Err(CompletionError::MaxTokens.into()),
            Stop(StopReason::ToolUse | StopReason::EndTurn) => {}
            Started | Queued { .. } | Compaction(_) | InputTransformations(_) => {}
        }

        Ok(None)
    }

    fn handle_text_event(&mut self, new_text: String, event_stream: &ThreadEventStream) {
        event_stream.send_text(&new_text);

        let last_message = self.pending_message();
        if let Some(AgentMessageContent::Text(text)) = last_message.content.last_mut() {
            text.push_str(&new_text);
        } else {
            last_message
                .content
                .push(AgentMessageContent::Text(new_text));
        }
    }

    fn handle_thinking_event(
        &mut self,
        new_text: String,
        new_signature: Option<String>,
        event_stream: &ThreadEventStream,
    ) {
        event_stream.send_thinking(&new_text);

        let last_message = self.pending_message();
        if let Some(AgentMessageContent::Thinking { text, signature }) =
            last_message.content.last_mut()
        {
            text.push_str(&new_text);
            *signature = new_signature.or(signature.take());
        } else {
            last_message.content.push(AgentMessageContent::Thinking {
                text: new_text,
                signature: new_signature,
            });
        }
    }

    fn handle_redacted_thinking_event(&mut self, data: String) {
        let last_message = self.pending_message();
        last_message
            .content
            .push(AgentMessageContent::RedactedThinking(data));
    }

    fn handle_tool_use_event(
        &mut self,
        tool_use: LanguageModelToolUse,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Option<Task<(usize, LanguageModelToolResult)>> {
        cx.notify();

        let owning_message_ix = self.messages.len();
        let tool = self.tool(tool_use.name.as_ref());
        let mut title = SharedString::from(&tool_use.name);
        let mut kind = acp_v2::ToolKind::Other;
        if let Some(tool) = tool.as_ref() {
            if let Ok(input) = tool_use.input.clone().into_json() {
                title = tool.initial_title(input, cx);
            }
            kind = tool.kind();
        }

        self.send_or_update_tool_use(&tool_use, title, kind, owning_message_ix, event_stream);

        let Some(tool) = tool else {
            let content = format!("No tool named {} exists", tool_use.name);
            return Some(Task::ready((
                owning_message_ix,
                LanguageModelToolResult {
                    content: vec![LanguageModelToolResultContent::Text(Arc::from(content))],
                    tool_use_id: tool_use.id,
                    tool_name: tool_use.name,
                    is_error: true,
                    output: None,
                    loaded_tools: Vec::new(),
                },
            )));
        };

        // Agent tools are JSON-schema tools. Custom text-tool deltas are rejected
        // before considering partial-vs-complete input for these local tools.
        let input = match tool_use.input.clone().into_json() {
            Ok(input) => input,
            Err(error) => {
                return Some(Task::ready((
                    owning_message_ix,
                    LanguageModelToolResult {
                        content: vec![LanguageModelToolResultContent::Text(Arc::from(
                            error.to_string(),
                        ))],
                        tool_use_id: tool_use.id,
                        tool_name: tool_use.name,
                        is_error: true,
                        output: None,
                        loaded_tools: Vec::new(),
                    },
                )));
            }
        };

        if !tool_use.is_input_complete {
            if tool.supports_input_streaming() {
                let running_turn = self.running_turn.as_mut()?;
                if let Some(sender) = running_turn.streaming_tool_inputs.get_mut(&tool_use.id) {
                    sender.send_partial(input);
                    return None;
                }

                let (mut sender, tool_input) = ToolInputSender::channel();
                sender.send_partial(input);
                running_turn
                    .streaming_tool_inputs
                    .insert(tool_use.id.clone(), sender);

                let tool = tool.clone();
                log::debug!("Running streaming tool {}", tool_use.name);
                return Some(self.run_tool(
                    tool,
                    tool_input,
                    tool_use.id,
                    tool_use.name,
                    owning_message_ix,
                    event_stream,
                    cancellation_rx,
                    cx,
                ));
            } else {
                return None;
            }
        }

        if let Some(mut sender) = self
            .running_turn
            .as_mut()?
            .streaming_tool_inputs
            .remove(&tool_use.id)
        {
            sender.send_full(input);
            return None;
        }

        log::debug!("Running tool {}", tool_use.name);
        let tool_input = ToolInput::ready(input);
        Some(self.run_tool(
            tool,
            tool_input,
            tool_use.id,
            tool_use.name,
            owning_message_ix,
            event_stream,
            cancellation_rx,
            cx,
        ))
    }

    fn run_tool(
        &self,
        tool: Arc<dyn AnyAgentTool>,
        tool_input: ToolInput<serde_json::Value>,
        tool_use_id: LanguageModelToolUseId,
        tool_name: Arc<str>,
        owning_message_ix: usize,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Task<(usize, LanguageModelToolResult)> {
        // A workspace can become restricted after a thread has already started.
        // Tools that aren't allowed in restricted workspaces must never run in
        // that state, even though they were exposed to the model earlier.
        if !tool.allow_in_restricted_mode()
            && TrustedWorktrees::has_restricted_worktrees(
                &self.project.read(cx).worktree_store(),
                cx,
            )
        {
            return Task::ready((
                owning_message_ix,
                LanguageModelToolResult {
                    tool_use_id,
                    tool_name,
                    is_error: true,
                    content: vec![LanguageModelToolResultContent::Text(Arc::from(
                        "workspace has become restricted",
                    ))],
                    output: None,
                    loaded_tools: Vec::new(),
                },
            ));
        }

        let fs = self.project.read(cx).fs().clone();
        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use_id);
        let tool_event_stream = ToolCallEventStream::new(
            tool_use_id.clone(),
            tool_call_id,
            event_stream.clone(),
            Some(fs),
            cancellation_rx,
            self.sandbox_grants.clone(),
            self.permission_judge.clone(),
            Some(cx.weak_entity()),
        );
        tool_event_stream.update_fields(|update| update.status(acp_v2::ToolCallStatus::InProgress));
        let supports_images = self.model().is_some_and(|model| model.supports_images());
        let tool_result = tool.run(tool_input, tool_event_stream, cx);
        cx.foreground_executor().spawn(async move {
            let (is_error, output) = match tool_result.await {
                Ok(mut output) => {
                    let contains_image = output
                        .llm_output
                        .iter()
                        .any(|part| matches!(part, LanguageModelToolResultContent::Image(_)));
                    if contains_image && !supports_images {
                        // Replace each image part with an inline placeholder so
                        // any accompanying text is still presented to the model.
                        // If there's nothing else in the output, surface an error
                        // to match the pre-multi-part behavior for image-only
                        // tool results.
                        let placeholder = LanguageModelToolResultContent::Text(Arc::from(
                            "[Tool responded with an image, but this model doesn't support images]",
                        ));
                        let has_non_image = output
                            .llm_output
                            .iter()
                            .any(|part| !matches!(part, LanguageModelToolResultContent::Image(_)));
                        if has_non_image {
                            output.llm_output = output
                                .llm_output
                                .into_iter()
                                .map(|part| match part {
                                    LanguageModelToolResultContent::Image(_) => placeholder.clone(),
                                    other => other,
                                })
                                .collect();
                            (false, output)
                        } else {
                            let output = anyhow::anyhow!(
                                "Attempted to read an image, but this model doesn't support it.",
                            )
                            .into();
                            (true, output)
                        }
                    } else {
                        (false, output)
                    }
                }
                Err(output) => (true, output),
            };

            (
                owning_message_ix,
                LanguageModelToolResult {
                    tool_use_id,
                    tool_name,
                    is_error,
                    content: output.llm_output,
                    output: Some(output.raw_output),
                    loaded_tools: Vec::new(),
                },
            )
        })
    }

    fn handle_tool_use_json_parse_error_event(
        &mut self,
        tool_use_id: LanguageModelToolUseId,
        tool_name: Arc<str>,
        raw_input: Arc<str>,
        json_parse_error: String,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Option<Task<(usize, LanguageModelToolResult)>> {
        let owning_message_ix = self.messages.len();
        let tool_use = LanguageModelToolUse {
            id: tool_use_id,
            name: tool_name,
            raw_input: raw_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(serde_json::json!({})),
            is_input_complete: true,
            thought_signature: None,
        };
        self.send_or_update_tool_use(
            &tool_use,
            SharedString::from(&tool_use.name),
            acp_v2::ToolKind::Other,
            owning_message_ix,
            event_stream,
        );

        let tool = self.tool(tool_use.name.as_ref());

        let Some(tool) = tool else {
            let content = format!("No tool named {} exists", tool_use.name);
            return Some(Task::ready((
                owning_message_ix,
                LanguageModelToolResult {
                    content: vec![LanguageModelToolResultContent::Text(Arc::from(content))],
                    tool_use_id: tool_use.id,
                    tool_name: tool_use.name,
                    is_error: true,
                    output: None,
                    loaded_tools: Vec::new(),
                },
            )));
        };

        let error_message = format!("Error parsing input JSON: {json_parse_error}");

        if tool.supports_input_streaming()
            && let Some(mut sender) = self
                .running_turn
                .as_mut()?
                .streaming_tool_inputs
                .remove(&tool_use.id)
        {
            sender.send_invalid_json(error_message);
            return None;
        }

        log::debug!("Running tool {}. Received invalid JSON", tool_use.name);
        let tool_input = ToolInput::invalid_json(error_message);
        Some(self.run_tool(
            tool,
            tool_input,
            tool_use.id,
            tool_use.name,
            owning_message_ix,
            event_stream,
            cancellation_rx,
            cx,
        ))
    }

    fn send_or_update_tool_use(
        &mut self,
        tool_use: &LanguageModelToolUse,
        title: SharedString,
        kind: acp_v2::ToolKind,
        owning_message_ix: usize,
        event_stream: &ThreadEventStream,
    ) {
        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use.id);

        // Ensure the last message ends in the current tool use
        let last_message = self.pending_message();

        let has_tool_use = last_message.content.iter_mut().rev().any(|content| {
            if let AgentMessageContent::ToolUse(last_tool_use) = content {
                if last_tool_use.id == tool_use.id {
                    *last_tool_use = tool_use.clone();
                    return true;
                }
            }
            false
        });

        if !has_tool_use {
            event_stream.send_tool_call(
                &tool_call_id,
                &tool_use.name,
                title,
                kind,
                tool_use.input.to_display_json(),
            );
            last_message
                .content
                .push(AgentMessageContent::ToolUse(tool_use.clone()));
        } else {
            event_stream.update_tool_call_fields(&tool_call_id, |update| {
                update
                    .title(title.as_str())
                    .kind(kind)
                    .raw_input(tool_use.input.to_display_json())
            });
        }
    }

    pub fn title(&self) -> Option<SharedString> {
        self.title.clone()
    }

    pub fn is_generating_title(&self) -> bool {
        self.pending_title_generation.is_some()
    }

    pub fn cancel_title_generation(&mut self, cx: &mut Context<Self>) {
        if self.pending_title_generation.take().is_some() {
            cx.notify();
        }
    }

    pub fn has_failed_title_generation(&self) -> bool {
        self.title_generation_error.is_some()
    }

    pub fn title_generation_error(&self) -> Option<SharedString> {
        self.title_generation_error.clone()
    }

    pub fn can_generate_title(&self) -> bool {
        self.pending_title_generation.is_none() && self.summarization_model.is_some()
    }

    pub fn summary(&mut self, cx: &mut Context<Self>) -> Shared<Task<Option<SharedString>>> {
        if let Some(summary) = self.summary.as_ref() {
            return Task::ready(Some(summary.clone())).shared();
        }
        if let Some(task) = self.pending_summary_generation.clone() {
            return task;
        }
        let Some(model) = self.summarization_model.clone() else {
            log::error!("No summarization model available");
            return Task::ready(None).shared();
        };
        let mut request = LanguageModelRequest {
            thread_id: Some(self.id.to_string()),
            intent: Some(CompletionIntent::ThreadContextSummarization),
            temperature: AgentSettings::temperature_for_model(&model, cx),
            ..Default::default()
        };

        self.extend_request_history_until(&mut request.messages, self.messages.len());

        request.messages.push(LanguageModelRequestMessage {
            role: Role::User,
            content: vec![SUMMARIZE_THREAD_DETAILED_PROMPT.into()],
            cache: false,
            reasoning_details: None,
        });

        let task = cx
            .spawn(async move |this, cx| {
                let mut summary = String::new();
                let provider = cx
                    .update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))
                    .log_err()?;
                let mut messages = provider
                    .stream_completion(&model, request, cx)
                    .await
                    .log_err()?;
                while let Some(event) = messages.next().await {
                    let event = event.log_err()?;
                    let text = match event {
                        LanguageModelCompletionEvent::Text(text) => text,
                        _ => continue,
                    };

                    let mut lines = text.lines();
                    summary.extend(lines.next());
                }

                log::debug!("Setting summary: {}", summary);
                let summary = SharedString::from(summary);

                this.update(cx, |this, cx| {
                    this.summary = Some(summary.clone());
                    this.pending_summary_generation = None;
                    cx.notify()
                })
                .ok()?;

                Some(summary)
            })
            .shared();
        self.pending_summary_generation = Some(task.clone());
        task
    }

    pub fn generate_title(&mut self, cx: &mut Context<Self>) {
        if !self.can_generate_title() {
            return;
        }
        let Some(model) = self.summarization_model.clone() else {
            return;
        };
        self.spawn_title_generation(model, None, cx);
    }

    pub fn regenerate_title(&mut self, cx: &mut Context<Self>) -> bool {
        self.regenerate_title_with_callback(cx, |_title, _cx| {})
    }

    pub fn regenerate_title_with_callback(
        &mut self,
        cx: &mut Context<Self>,
        on_generated_title: impl FnOnce(SharedString, &mut Context<Self>) + 'static,
    ) -> bool {
        if self.pending_title_generation.is_some() {
            return false;
        }

        let Some(model) = self.summarization_model.clone() else {
            return false;
        };

        self.spawn_title_generation(model, Some(Box::new(on_generated_title)), cx);

        true
    }

    fn spawn_title_generation(
        &mut self,
        model: LanguageModel,
        on_generated_title: Option<Box<dyn FnOnce(SharedString, &mut Context<Self>)>>,
        cx: &mut Context<Self>,
    ) {
        self.title_generation_error = None;
        log::debug!("Generating title with model: {:?}", model.name());

        let temperature = AgentSettings::temperature_for_model(&model, cx);
        let request = build_thread_title_request(&self.id, &self.messages, temperature);

        let title_generation = cx.spawn(async move |_this, cx| {
            stream_thread_title(model, request, cx)
                .await
                .context("failed to generate thread title")
                .map(SharedString::from)
        });

        self.pending_title_generation = Some(cx.spawn(async move |this, cx| {
            let title = title_generation.await;
            _ = this.update(cx, |this, cx| {
                this.pending_title_generation = None;
                match title {
                    Ok(title) => {
                        this.set_title(title.clone(), cx);
                        if let Some(on_generated_title) = on_generated_title {
                            on_generated_title(title, cx);
                        }
                    }
                    Err(error) => {
                        let error = format!("{error:#}");
                        log::error!("{error}");
                        this.title_generation_error = Some(error.into());
                        cx.emit(TitleUpdated);
                        cx.notify();
                    }
                }
            });
        }));
        cx.notify();
    }

    pub fn set_title(&mut self, title: SharedString, cx: &mut Context<Self>) {
        self.pending_title_generation = None;
        self.title_generation_error = None;
        if Some(&title) != self.title.as_ref() {
            self.title = Some(title);
            cx.emit(TitleUpdated);
            cx.notify();
        }
    }

    fn clear_summary(&mut self) {
        self.summary = None;
        self.pending_summary_generation = None;
    }

    fn last_user_message(&self) -> Option<&UserMessage> {
        self.messages
            .iter()
            .rev()
            .find_map(|message| match &**message {
                Message::User(user_message) => Some(user_message),
                Message::Agent(_) | Message::Resume | Message::Compaction(_) => None,
            })
    }

    fn pending_message(&mut self) -> &mut AgentMessage {
        self.pending_message.get_or_insert_default()
    }

    fn flush_pending_message(&mut self, cx: &mut Context<Self>) {
        let Some(mut message) = self.pending_message.take() else {
            return;
        };

        if message.content.is_empty() {
            // Saves are skipped while a message streams, so notify to save
            // anything that changed meanwhile, like token usage.
            cx.notify();
            return;
        }

        for content in &message.content {
            let AgentMessageContent::ToolUse(tool_use) = content else {
                continue;
            };

            if !message.tool_results.contains_key(&tool_use.id) {
                message.tool_results.insert(
                    tool_use.id.clone(),
                    LanguageModelToolResult {
                        tool_use_id: tool_use.id.clone(),
                        tool_name: tool_use.name.clone(),
                        is_error: true,
                        content: vec![LanguageModelToolResultContent::Text(
                            TOOL_CANCELED_MESSAGE.into(),
                        )],
                        output: None,
                        loaded_tools: Vec::new(),
                    },
                );
            }
        }

        self.messages.push(Arc::new(Message::Agent(message)));
        self.updated_at = Utc::now();
        self.clear_summary();
        cx.notify()
    }

    pub(crate) fn build_completion_request(
        &self,
        completion_intent: CompletionIntent,
        cx: &App,
    ) -> Result<LanguageModelRequest> {
        let completion_intent =
            if self.is_subagent() && completion_intent == CompletionIntent::UserPrompt {
                CompletionIntent::Subagent
            } else {
                completion_intent
            };

        let model = self
            .model()
            .ok_or_else(|| anyhow!(NoModelConfiguredError))?;
        let tools = if let Some(turn) = self.running_turn.as_ref() {
            build_request_tools(&turn.tools, cx)
        } else {
            Vec::new()
        };

        log::debug!("Building completion request");
        log::debug!("Completion intent: {:?}", completion_intent);

        let available_tools: Vec<_> = self
            .running_turn
            .as_ref()
            .map(|turn| turn.tools.keys().cloned().collect())
            .unwrap_or_default();

        log::debug!("Request includes {} tools", available_tools.len());
        let messages = self.build_request_messages(available_tools, cx);
        log::debug!("Request will include {} messages", messages.len());

        let request = LanguageModelRequest {
            thread_id: Some(self.id.to_string()),
            prompt_cache_key: None,
            prompt_id: Some(self.prompt_id.to_string()),
            intent: Some(completion_intent),
            messages,
            tools,
            tool_choice: None,
            stop: Vec::new(),
            temperature: AgentSettings::temperature_for_model(model, cx),
            // Models that can't run with thinking disabled ignore the
            // toggle state, which may be stale from a previously selected
            // model that could.
            thinking_allowed: self.thinking_enabled
                || !model.supports_disabling_thinking_at_effort(self.thinking_effort.as_deref()),
            thinking_effort: self.thinking_effort.clone(),
            speed: self.speed().filter(|speed| model.supports_speed(*speed)),
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        log::debug!("Completion request built successfully");
        Ok(request)
    }

    fn enabled_tools(&self, cx: &App) -> BTreeMap<SharedString, Arc<dyn AnyAgentTool>> {
        let Some(model) = self.model() else {
            return BTreeMap::new();
        };
        let Some(profile) = AgentSettings::get_global(cx)
            .profiles
            .get(&self.profile(cx))
        else {
            return BTreeMap::new();
        };
        // Terminal variants are configured by users under the canonical
        // `terminal` name. Expose the one matching the current sandbox state
        // to the model under that name.
        let use_sandboxed_terminal = self.sandboxing_enabled(cx);

        // Tools that aren't allowed in restricted workspaces must never be
        // provided to the model while the workspace is restricted, regardless
        // of what the active profile enables.
        let is_restricted =
            TrustedWorktrees::has_restricted_worktrees(&self.project.read(cx).worktree_store(), cx);

        let mut tools = self
            .tools
            .iter()
            .filter(|(_, tool)| !is_restricted || tool.allow_in_restricted_mode())
            // The thread's Git switch, whatever the profile enables (ADR-F90).
            .filter(|(tool_name, _)| {
                self.git_operations_enabled || tool_name.as_ref() != GitTool::NAME
            })
            // The thread's MCP menu (ADR-F102).
            .filter(|(tool_name, _)| {
                self.mcp_selection.browser_enabled() || !crate::is_browser_tool(tool_name)
            })
            .filter_map(|(tool_name, tool)| {
                let terminal_variant = matches!(
                    tool_name.as_ref(),
                    TerminalTool::NAME | SandboxedTerminalTool::NAME
                );
                let profile_tool_name = if terminal_variant {
                    TerminalTool::NAME
                } else {
                    tool_name.as_ref()
                };

                if tool.supports_provider(&model.provider_id())
                    && profile.is_tool_enabled(profile_tool_name)
                {
                    match (tool_name.as_ref(), use_sandboxed_terminal) {
                        (TerminalTool::NAME, false) | (SandboxedTerminalTool::NAME, true) => {
                            Some((SharedString::from(TerminalTool::NAME), tool.clone()))
                        }
                        (TerminalTool::NAME | SandboxedTerminalTool::NAME, _) => None,
                        _ => Some((
                            provider_compatible_tool_name(tool_name.as_ref()).into(),
                            tool.clone(),
                        )),
                    }
                } else {
                    None
                }
            })
            .filter(|(tool_name, _)| crate::tools::tool_feature_flag_enabled(tool_name, cx))
            .collect::<BTreeMap<_, _>>();

        let mut context_server_tools = Vec::new();
        let mut seen_tools = tools.keys().cloned().collect::<HashSet<_>>();
        let mut duplicate_tool_names = HashSet::default();
        for (server_id, server_tools) in self.context_server_registry.read(cx).servers() {
            if !self.mcp_selection.server_enabled(&server_id.0) {
                continue;
            }
            for (tool_name, tool) in server_tools {
                if profile.is_context_server_tool_enabled(&server_id.0, &tool_name) {
                    let tool_name: SharedString =
                        provider_compatible_tool_name(tool_name.as_ref()).into();
                    if !seen_tools.insert(tool_name.clone()) {
                        duplicate_tool_names.insert(tool_name.clone());
                    }
                    context_server_tools.push((server_id.clone(), tool_name, tool.clone()));
                }
            }
        }

        // When there are duplicate tool names, disambiguate by prefixing them
        // with the server ID (converted to snake_case for API compatibility).
        // In the rare case there isn't enough space for the disambiguated tool
        // name, keep only the last tool with this name.
        for (server_id, tool_name, tool) in context_server_tools {
            if duplicate_tool_names.contains(&tool_name) {
                let available = MAX_TOOL_NAME_LENGTH.saturating_sub(tool_name.len());
                if available >= 2 {
                    let mut disambiguated =
                        provider_compatible_tool_name(&server_id.0.to_snake_case());
                    disambiguated.truncate(available - 1);
                    disambiguated.push('_');
                    disambiguated.push_str(&tool_name);
                    tools.insert(disambiguated.into(), tool.clone());
                } else {
                    tools.insert(tool_name, tool.clone());
                }
            } else {
                tools.insert(tool_name, tool.clone());
            }
        }

        tools
    }

    fn refresh_turn_tools(&mut self, cx: &App) {
        let tools = self.enabled_tools(cx);
        if let Some(turn) = self.running_turn.as_mut() {
            turn.tools = tools;
        }
    }

    fn tool(&self, name: &str) -> Option<Arc<dyn AnyAgentTool>> {
        self.running_turn.as_ref()?.tools.get(name).cloned()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.running_turn
            .as_ref()
            .is_some_and(|turn| turn.tools.contains_key(name))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_registered_tool(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn registered_tool_kinds(&self) -> Vec<(SharedString, acp_v2::ToolKind)> {
        self.tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.kind()))
            .collect()
    }

    pub(crate) fn register_running_subagent(&mut self, subagent: WeakEntity<Thread>) {
        self.running_subagents.push(subagent);
    }

    pub(crate) fn unregister_running_subagent(
        &mut self,
        subagent_session_id: &acp_v2::SessionId,
        cx: &App,
    ) {
        self.running_subagents.retain(|s| {
            s.upgrade()
                .map_or(false, |s| s.read(cx).id() != subagent_session_id)
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn running_subagent_ids(&self, cx: &App) -> Vec<acp_v2::SessionId> {
        self.running_subagents
            .iter()
            .filter_map(|s| s.upgrade().map(|s| s.read(cx).id().clone()))
            .collect()
    }

    pub fn is_subagent(&self) -> bool {
        self.subagent_context.is_some()
    }

    pub fn parent_thread_id(&self) -> Option<acp_v2::SessionId> {
        self.subagent_context
            .as_ref()
            .map(|c| c.parent_thread_id.clone())
    }

    pub fn depth(&self) -> u8 {
        self.subagent_context.as_ref().map(|c| c.depth).unwrap_or(0)
    }

    pub fn subagent_outcomes(&self) -> &[SubagentOutcome] {
        self.subagent_context
            .as_ref()
            .map_or(&[], |context| context.outcomes.as_slice())
    }

    pub fn record_subagent_outcome(&mut self, outcome: SubagentOutcome, cx: &mut Context<Self>) {
        let Some(context) = self.subagent_context.as_mut() else {
            return;
        };
        match context.outcomes.last_mut() {
            Some(last) if last.entry_count == outcome.entry_count => *last = outcome,
            _ => context.outcomes.push(outcome),
        }
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_subagent_context(&mut self, context: SubagentContext) {
        self.subagent_context = Some(context);
    }

    pub fn is_turn_complete(&self) -> bool {
        self.running_turn.is_none()
    }

    pub(crate) fn auto_compaction_enabled(&self, cx: &App) -> bool {
        AgentSettings::get_global(cx).auto_compact.enabled
            && self.input_token_capacity().is_some_and(|max_input_tokens| {
                // Models with a small context window don't leave enough headroom for a
                // compaction pass; the UI warns the user about the token limit instead.
                max_input_tokens >= min_compaction_context_window(cx)
            })
    }

    pub(crate) fn subagent_partial_output(&self) -> String {
        subagent_partial_output_from_messages(&self.messages, self.pending_message.as_ref())
    }

    fn build_request_messages(
        &self,
        available_tools: Vec<SharedString>,
        cx: &App,
    ) -> Vec<LanguageModelRequestMessage> {
        let mut messages =
            self.build_request_messages_until(available_tools, self.messages.len(), cx);

        if let Some(message) = self.pending_message.as_ref() {
            messages.extend(message.to_request());
        }

        messages
    }

    fn build_request_messages_until(
        &self,
        available_tools: Vec<SharedString>,
        end_ix: usize,
        cx: &App,
    ) -> Vec<LanguageModelRequestMessage> {
        let end_ix = end_ix.min(self.messages.len());
        log::trace!("Building request messages from {} thread messages", end_ix);

        let user_agents_md = UserAgentsMd::global(cx).and_then(|s| s.content().cloned());
        let system_prompt = SystemPromptTemplate {
            project: self.project_context.read(cx),
            available_tools,
            model_name: self.model().map(|m| m.name().0.to_string()),
            date: Local::now().format("%Y-%m-%d").to_string(),
            user_agents_md,
            sandboxing: self.sandboxing_enabled(cx),
            is_linux: cfg!(target_os = "linux"),
            is_windows: cfg!(target_os = "windows"),
            windows_native_sandbox: crate::sandboxing::windows_sandbox_backend(
                self.project.read(cx),
                cx,
            ) == sandbox::WindowsSandboxBackend::Native,
            restricted_workspace: TrustedWorktrees::has_restricted_worktrees(
                &self.project.read(cx).worktree_store(),
                cx,
            ),
            repo_map: self
                .system_prompt_repo_map
                .as_ref()
                .map(|(_key, map)| map.clone()),
            code_display: ide_query::code_display(cx).is_some(),
            git_operations_enabled: self.git_operations_enabled,
            network_unrestricted: self.network_restriction_turned_off(cx),
            shell: crate::sandboxing::terminal_shell_name(self.project.read(cx), cx),
        }
        .render(&self.templates)
        .context("failed to build system prompt")
        .expect("Invalid template");
        let mut messages = vec![LanguageModelRequestMessage {
            role: Role::System,
            content: vec![system_prompt.into()],
            cache: false,
            reasoning_details: None,
        }];
        self.extend_request_history_until(&mut messages, end_ix);

        if let Some(last_message) = messages.last_mut() {
            last_message.cache = true;
        }

        messages
    }

    fn extend_request_history_until(
        &self,
        request_messages: &mut Vec<LanguageModelRequestMessage>,
        end_ix: usize,
    ) {
        extend_request_history_until(&self.messages, request_messages, end_ix);
    }

    fn build_compaction_telemetry(
        &self,
        trigger: &'static str,
        compaction_model: &LanguageModel,
        cx: &App,
    ) -> Option<CompactionTelemetry> {
        let model = self.model()?;
        let auto_compact = AgentSettings::get_global(cx).auto_compact;
        let max_tokens = model.max_token_count();
        let max_input_tokens = self.input_token_capacity()?;
        let tokens_before = self
            .latest_request_token_usage()
            .map(|usage| total_input_tokens(usage).saturating_add(usage.output_tokens));
        Some(CompactionTelemetry {
            trigger,
            thread_id: self.id.to_string(),
            parent_thread_id: self.parent_thread_id().map(|id| id.to_string()),
            prompt_id: self.prompt_id.to_string(),
            model: model.telemetry_id.to_string(),
            compaction_model: compaction_model.telemetry_id.to_string(),
            thinking_effort: self.thinking_effort.clone(),
            max_tokens,
            tokens_before,
            auto_compact_enabled: auto_compact.enabled,
            auto_compact_threshold: auto_compact.threshold.to_string(),
            auto_compact_threshold_tokens: auto_compact_threshold_token_count(
                auto_compact.threshold,
                max_input_tokens,
            ),
            retries: 0,
        })
    }

    /// Emits a pending compaction telemetry event for a non-success outcome
    /// (`"failed"` or `"canceled"`), with no post-compaction token count. A
    /// no-op if no compaction telemetry is pending.
    fn emit_compaction_telemetry_outcome(&mut self, status: &'static str, error: Option<String>) {
        if let Some(telemetry) = self.pending_compaction_telemetry.take() {
            telemetry.emit(status, error, None);
        }
    }

    fn compaction_message_target_ix(&self, cx: &App) -> Option<usize> {
        if !self.auto_compaction_enabled(cx) {
            return None;
        }

        let auto_compact = AgentSettings::get_global(cx).auto_compact;
        let max_input_tokens = self.input_token_capacity()?;
        let usage = self.context_usage?;
        let active_tokens = total_input_tokens(usage).saturating_add(usage.output_tokens);
        let compaction_threshold =
            auto_compact_threshold_token_count(auto_compact.threshold, max_input_tokens);
        if active_tokens < compaction_threshold {
            return None;
        }

        // Even with usage (reported before the stream failed), a trailing prompt has no reply yet, so keep it out of the summary.
        let insertion_ix = match self.messages.last().map(|message| &**message) {
            Some(Message::User(_)) => self.messages.len().saturating_sub(1),
            _ => self.messages.len(),
        };
        if insertion_ix == 0 {
            return None;
        }
        log::info!(
            "Auto-compacting thread {}: {active_tokens} tokens used, threshold is {compaction_threshold} of {max_input_tokens}",
            self.id
        );
        Some(insertion_ix)
    }

    /// Insertion point for a manually-triggered compaction.
    /// Returns `None` only when there is nothing to summarize (no messages, or the thread already ends in a compaction).
    fn forced_compaction_target_ix(&self) -> Option<usize> {
        self.forced_compaction_target_ix_before(self.messages.len())
    }

    fn forced_compaction_target_ix_before(&self, mut end_index: usize) -> Option<usize> {
        while end_index > 0
            && matches!(
                self.messages.get(end_index - 1).map(|message| message.as_ref()),
                Some(Message::User(user)) if user.content.is_empty()
            )
        {
            end_index -= 1;
        }
        if matches!(
            end_index
                .checked_sub(1)
                .and_then(|index| self.messages.get(index))
                .map(|message| &**message),
            None | Some(Message::Compaction(_))
        ) {
            return None;
        }
        Some(end_index)
    }

    fn compaction_model(&self, cx: &App) -> Option<LanguageModel> {
        LanguageModelRegistry::read_global(cx)
            .compaction_model()
            .or_else(|| self.model().cloned())
    }

    fn build_compaction_request(
        &self,
        insertion_ix: usize,
        model: &LanguageModel,
        cx: &App,
    ) -> LanguageModelRequest {
        let uses_thread_model = self.model().is_some_and(|thread_model| {
            thread_model.provider_id == model.provider_id && thread_model.id == model.id
        });
        let preserves_request_prefix = uses_thread_model
            && model.prompt_compaction_strategy()
                == PromptCompactionStrategy::PreserveRequestPrefix;
        let enabled_tools = if preserves_request_prefix
            && model.supports_tools()
            && model.supports_tool_choice(LanguageModelToolChoice::None)
        {
            self.enabled_tools(cx)
        } else {
            BTreeMap::new()
        };
        let available_tools = enabled_tools.keys().cloned().collect();
        let tools = build_request_tools(&enabled_tools, cx);
        // Keeping the tool definitions preserves the cached prefix, but
        // compaction can't execute or retain tool calls.
        let tool_choice = (!tools.is_empty()).then_some(LanguageModelToolChoice::None);
        let (thinking_allowed, thinking_effort) = if preserves_request_prefix {
            (
                self.thinking_enabled || !model.supports_disabling_thinking(),
                self.thinking_effort.clone(),
            )
        } else {
            (false, None)
        };

        let mut request = LanguageModelRequest {
            thread_id: Some(self.id.to_string()),
            prompt_cache_key: None,
            prompt_id: Some(self.prompt_id.to_string()),
            intent: Some(CompletionIntent::ThreadContextSummarization),
            messages: self.build_request_messages_until(available_tools, insertion_ix, cx),
            tools,
            tool_choice,
            stop: Vec::new(),
            temperature: AgentSettings::temperature_for_model(&model, cx),
            thinking_allowed,
            thinking_effort,
            speed: if preserves_request_prefix {
                self.speed().filter(|speed| model.supports_speed(*speed))
            } else {
                None
            },
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        request.messages.push(LanguageModelRequestMessage {
            role: Role::User,
            content: vec![COMPACTION_PROMPT.into()],
            cache: false,
            reasoning_details: None,
        });

        request
    }

    pub fn to_markdown(&self) -> String {
        let mut markdown = messages_to_markdown(&self.messages);

        if let Some(message) = self.pending_message.as_ref() {
            markdown.push_str("\n## Assistant\n\n");
            markdown.push_str(&message.to_markdown());
        }

        markdown
    }

    fn advance_prompt_id(&mut self) {
        self.prompt_id = PromptId::new();
    }

    fn retry_strategy_for(error: &LanguageModelCompletionError) -> Option<RetryStrategy> {
        use LanguageModelCompletionError::*;

        match error {
            // A rejection with no status (e.g. a content-policy rejection
            // like `cyber_policy`) is permanent: retrying sends the same
            // request and gets the same answer. A rejection with a
            // non-retryable status (auth, payload too large, ...) is
            // permanent for the same reason. Otherwise, honor the
            // provider's requested delay when it gave one, and fall back to
            // exponential backoff when it didn't.
            ProviderRejection { retry_after, .. } => {
                if !error.is_transient() {
                    return None;
                }
                Some(match retry_after {
                    Some(delay) => RetryStrategy::FixedDelay {
                        delay: *delay,
                        max_attempts: MAX_RETRY_ATTEMPTS,
                    },
                    None => RetryStrategy::ExponentialBackoff,
                })
            }
            ApiReadResponseError { .. } | HttpSend { .. } | DeserializeResponse { .. } => {
                Some(RetryStrategy::FixedDelay {
                    delay: BASE_RETRY_DELAY,
                    max_attempts: 3,
                })
            }
            // Retrying these errors definitely shouldn't help.
            NoApiKey { .. } => None,
            // These errors might be transient, so retry them
            SerializeRequest { .. } | BuildRequestBody { .. } | StreamEndedUnexpectedly { .. } => {
                Some(RetryStrategy::FixedDelay {
                    delay: BASE_RETRY_DELAY,
                    max_attempts: 1,
                })
            }
            // Retrying won't help until the user consents to data retention
            // or switches models.
            DataRetentionConsentRequired { .. } => None,
            // Retrying won't help until the thread picks another model.
            ModelUnavailable { .. } => None,
            // `Other` includes mid-stream mapping failures that can be caused by
            // a transient malformed or interrupted provider event.
            Other(..) => Some(RetryStrategy::FixedDelay {
                delay: BASE_RETRY_DELAY,
                max_attempts: 2,
            }),
        }
    }
}

fn subagent_partial_output_from_messages(
    messages: &[Arc<Message>],
    pending_message: Option<&AgentMessage>,
) -> String {
    let Some(user_message_ix) = messages
        .iter()
        .rposition(|message| matches!(&**message, Message::User(_)))
    else {
        return String::new();
    };

    let mut text_messages = pending_message
        .into_iter()
        .chain(
            messages
                .iter()
                .skip(user_message_ix + 1)
                .rev()
                .filter_map(|message| message.as_agent_message()),
        )
        .filter_map(|message| {
            let characters = message
                .content
                .iter()
                .rev()
                .filter_map(|content| match content {
                    AgentMessageContent::Text(text) => Some(text),
                    _ => None,
                })
                .flat_map(|text| text.chars().rev())
                .take(4096)
                .collect::<Vec<_>>();
            if characters.is_empty() {
                None
            } else {
                Some(characters.into_iter().rev().collect::<String>())
            }
        })
        .take(3)
        .collect::<Vec<_>>();
    text_messages.reverse();
    text_messages.join("\n\n")
}

fn total_input_tokens(usage: language_model::TokenUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.cache_creation_input_tokens)
        .saturating_add(usage.cache_read_input_tokens)
}

fn build_request_tools(
    tools: &BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
    cx: &App,
) -> Vec<LanguageModelRequestTool> {
    let sandboxing_enabled = crate::sandboxing::sandboxing_enabled(cx);
    tools
        .iter()
        .map(|(tool_name, tool)| {
            log::trace!("Including tool: {}", tool_name);
            let mut description = tool.description().to_string();
            let mut schema = tool.input_schema();
            // TEMPORARY (sandboxing feature flag): with the flag off,
            // the fetch and create_directory descriptions/schemas must
            // not advertise sandbox-dependent behavior (host grants,
            // out-of-project creation via the `reason` field), since
            // the corresponding runtime paths are disabled. Restore
            // the pre-sandboxing model-facing surface here rather than
            // forking the tools; delete this when the flag is removed
            // again.
            if !sandboxing_enabled {
                if tool_name.as_ref() == FetchTool::NAME {
                    description = "Fetches a URL and returns the content as Markdown.".to_string();
                } else if tool_name.as_ref() == CreateDirectoryTool::NAME {
                    description = "Creates a new directory at the specified path within \
                        the project. Returns confirmation that the directory was \
                        created.\n\nThis tool creates a directory and all necessary \
                        parent directories. It should be used whenever you need to \
                        create new directories within the project.\nThe only supported \
                        path outside the project is `~/.agents/skills` or a descendant, \
                        for global agent skills."
                        .to_string();
                    if let Some(properties) = schema
                        .get_mut("properties")
                        .and_then(|value| value.as_object_mut())
                    {
                        properties.remove("reason");
                    }
                }
            }
            LanguageModelRequestTool::function(
                tool_name.to_string(),
                description,
                schema,
                tool.supports_input_streaming(),
            )
        })
        .collect()
}

/// Reserves output without subtracting it from an independent input ceiling.
fn compaction_input_capacity(
    input_limit: u64,
    combined_limit: Option<u64>,
    output_limit: Option<u64>,
) -> u64 {
    combined_limit.map_or(input_limit, |combined| {
        input_limit.min(combined.saturating_sub(output_limit.unwrap_or(0)))
    })
}

fn auto_compact_threshold_token_count(
    threshold: AutoCompactThreshold,
    max_token_count: u64,
) -> u64 {
    match threshold {
        AutoCompactThreshold::Percentage(percent) => {
            ((max_token_count as f64) * percent).ceil() as u64
        }
        AutoCompactThreshold::TokensUsed(tokens) => tokens,
        AutoCompactThreshold::TokensRemaining(tokens) => {
            max_token_count.saturating_sub(tokens).saturating_add(1)
        }
    }
}

/// Snapshot of the data needed to report an `"Agent Compaction Completed"`
/// telemetry event, captured when a compaction starts.
struct CompactionTelemetry {
    /// `"auto"` for threshold-triggered compaction, `"manual"` for `/compact`.
    trigger: &'static str,
    thread_id: String,
    parent_thread_id: Option<String>,
    prompt_id: String,
    model: String,
    compaction_model: String,
    thinking_effort: Option<String>,
    max_tokens: u64,
    /// Tokens in the context window immediately before compaction.
    tokens_before: Option<u64>,
    auto_compact_enabled: bool,
    auto_compact_threshold: String,
    auto_compact_threshold_tokens: u64,
    /// Number of times the compaction request was retried before the final
    /// outcome.
    retries: u32,
}

impl CompactionTelemetry {
    fn emit(self, status: &'static str, error: Option<String>, tokens_after: Option<u64>) {
        telemetry::event!(
            "Agent Compaction Completed",
            trigger = self.trigger,
            status = status,
            error = error,
            thread_id = self.thread_id,
            parent_thread_id = self.parent_thread_id,
            prompt_id = self.prompt_id,
            model = self.model,
            compaction_model = self.compaction_model,
            thinking_effort = self.thinking_effort,
            max_tokens = self.max_tokens,
            tokens_before = self.tokens_before,
            tokens_after = tokens_after,
            auto_compact_enabled = self.auto_compact_enabled,
            auto_compact_threshold = self.auto_compact_threshold,
            auto_compact_threshold_tokens = self.auto_compact_threshold_tokens,
            retries = self.retries,
        );
    }
}

fn user_message_byte_len(message: &LanguageModelRequestMessage) -> usize {
    message
        .content
        .iter()
        .map(|content| match content {
            MessageContent::Text(text) => text.len(),
            MessageContent::Image(image) => image.len(),
            // These can never occur in a user message
            MessageContent::Thinking { .. }
            | MessageContent::RedactedThinking(_)
            | MessageContent::ToolResult(_)
            | MessageContent::ToolUse(_)
            | MessageContent::Compaction(_)
            | MessageContent::ReasoningEffort { .. } => 0,
        })
        .sum()
}

fn truncate_user_message_to_byte_budget(
    mut message: LanguageModelRequestMessage,
    byte_budget: usize,
) -> Option<LanguageModelRequestMessage> {
    let mut remaining_bytes = byte_budget;
    let mut content = Vec::with_capacity(message.content.len());

    for item in message.content {
        match item {
            MessageContent::Text(text) => {
                let fits = text.len() <= remaining_bytes;
                if let Some(text) = take_text_within_byte_budget(text, &mut remaining_bytes) {
                    content.push(MessageContent::Text(text));
                }
                if !fits {
                    break;
                }
            }
            MessageContent::Image(image) => {
                let byte_len = image.len();
                if let Some(bytes) = remaining_bytes.checked_sub(byte_len) {
                    remaining_bytes = bytes;
                    content.push(MessageContent::Image(image));
                } else {
                    break;
                }
            }
            // These can never occur in a user message
            MessageContent::Thinking { .. }
            | MessageContent::RedactedThinking(_)
            | MessageContent::ToolResult(_)
            | MessageContent::ToolUse(_)
            | MessageContent::Compaction(_)
            | MessageContent::ReasoningEffort { .. } => {}
        }
    }

    if content.is_empty() {
        None
    } else {
        message.content = content;
        Some(message)
    }
}

fn take_text_within_byte_budget(text: String, remaining_bytes: &mut usize) -> Option<String> {
    if text.is_empty() || *remaining_bytes == 0 {
        return None;
    }

    if let Some(bytes) = remaining_bytes.checked_sub(text.len()) {
        *remaining_bytes = bytes;
        return Some(text);
    }

    let end = text.floor_char_boundary((*remaining_bytes).min(text.len()));
    *remaining_bytes = 0;

    let text = text[..end].to_string();

    if text.is_empty() { None } else { Some(text) }
}

/// Describes where a streamed compaction summary should land in the thread
/// once it completes successfully.
enum CompactionInsertion {
    /// Automatic compaction inserts the summary at an index computed up front
    /// (which may be before a trailing not-yet-answered user message).
    Auto { insertion_ix: usize },
    /// Manual `/compact` appends a zero-content user message followed by the summary.
    Manual { marker_id: ClientUserMessageId },
}

struct RunningTurn {
    prompt_id: PromptId,
    /// Holds the task that handles agent interaction until the end of the turn.
    /// Survives across multiple requests as the model performs tool calls and
    /// we run tools, report their results.
    _task: Task<()>,
    /// The current event stream for the running turn. Used to report a final
    /// cancellation event if we cancel the turn.
    event_stream: ThreadEventStream,
    /// The tools that are enabled for the current iteration of the turn.
    /// Refreshed at the start of each iteration via `refresh_turn_tools`.
    tools: BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
    /// Sender to signal tool cancellation. When cancel is called, this is
    /// set to true so all tools can detect user-initiated cancellation.
    cancellation_tx: watch::Sender<bool>,
    /// Senders for tools that support input streaming and have already been
    /// started but are still receiving input from the LLM.
    streaming_tool_inputs: HashMap<LanguageModelToolUseId, ToolInputSender>,
}

impl RunningTurn {
    fn new(
        prompt_id: PromptId,
        event_stream: ThreadEventStream,
        tools: BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
        cancellation_tx: watch::Sender<bool>,
        task: Task<()>,
    ) -> Self {
        Self {
            prompt_id,
            _task: task,
            event_stream,
            tools,
            cancellation_tx,
            streaming_tool_inputs: HashMap::default(),
        }
    }

    fn cancel(mut self) -> Task<()> {
        log::debug!("Cancelling in progress turn");
        self.cancellation_tx.send(true).ok();
        self.event_stream.send_canceled();
        self._task
    }
}

pub(crate) fn messages_to_markdown(messages: &[Arc<Message>]) -> String {
    let mut markdown = String::new();
    for (ix, message) in messages.iter().enumerate() {
        if ix > 0 {
            markdown.push('\n');
        }
        match &**message {
            Message::User(_) => markdown.push_str("## User\n\n"),
            Message::Agent(_) => markdown.push_str("## Assistant\n\n"),
            Message::Resume | Message::Compaction(_) => {}
        }
        markdown.push_str(&message.to_markdown());
    }
    markdown
}

fn extend_request_history_until(
    messages: &[Arc<Message>],
    request_messages: &mut Vec<LanguageModelRequestMessage>,
    end_ix: usize,
) {
    let end_ix = end_ix.min(messages.len());
    let Some(compaction_ix) = latest_compaction_message_ix_before(messages, end_ix) else {
        for message in &messages[..end_ix] {
            request_messages.extend(message.to_request());
        }
        return;
    };

    if matches!(
        &*messages[compaction_ix],
        Message::Compaction(CompactionInfo::Summary(_))
    ) {
        request_messages.extend(retained_user_request_messages_before(
            messages,
            compaction_ix,
        ));
    }

    for message in &messages[compaction_ix..end_ix] {
        request_messages.extend(message.to_request());
    }
}

fn latest_compaction_message_ix_before(messages: &[Arc<Message>], end_ix: usize) -> Option<usize> {
    messages[..end_ix]
        .iter()
        .rposition(|message| matches!(&**message, Message::Compaction(_)))
}

/// Only for rebuilding `Thread::context_usage`. Checking this before every
/// request limits auto-compaction to once per turn.
fn context_usage_from_history(
    messages: &[Arc<Message>],
    request_token_usage: &HashMap<ClientUserMessageId, TokenUsage>,
) -> Option<TokenUsage> {
    let (usage_ix, usage) = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(ix, message)| {
            let Message::User(user_message) = &**message else {
                return None;
            };
            request_token_usage
                .get(&user_message.id)
                .map(|usage| (ix, *usage))
        })?;
    if latest_compaction_message_ix_before(messages, messages.len())
        .is_some_and(|compaction_ix| compaction_ix > usage_ix)
    {
        return None;
    }
    Some(usage)
}

fn retained_user_request_messages_before(
    messages: &[Arc<Message>],
    compaction_ix: usize,
) -> Vec<LanguageModelRequestMessage> {
    let mut remaining_bytes = COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET;
    let mut retained_messages = Vec::new();

    for message in messages[..compaction_ix].iter().rev() {
        let Message::User(user_message) = &**message else {
            continue;
        };
        if user_message.content.is_empty() {
            continue;
        }

        let request_message = user_message.to_request();
        let byte_count = user_message_byte_len(&request_message);
        if let Some(bytes) = remaining_bytes.checked_sub(byte_count) {
            remaining_bytes = bytes;
            retained_messages.push(request_message);
        } else {
            if remaining_bytes > 0
                && let Some(request_message) =
                    truncate_user_message_to_byte_budget(request_message, remaining_bytes)
            {
                retained_messages.push(request_message);
            }
            break;
        }
    }

    retained_messages.reverse();
    retained_messages
}

pub fn build_thread_title_request(
    thread_id: &acp_v2::SessionId,
    messages: &[Arc<Message>],
    temperature: Option<f32>,
) -> LanguageModelRequest {
    let mut request = LanguageModelRequest {
        thread_id: Some(thread_id.to_string()),
        intent: Some(CompletionIntent::ThreadSummarization),
        temperature,
        ..Default::default()
    };
    extend_request_history_until(messages, &mut request.messages, messages.len());
    request.messages.push(LanguageModelRequestMessage {
        role: Role::User,
        content: vec![SUMMARIZE_THREAD_PROMPT.into()],
        cache: false,
        reasoning_details: None,
    });
    request
}

pub async fn stream_thread_title(
    model: LanguageModel,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> Result<String> {
    let mut title = String::new();
    let provider =
        cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))?;
    let mut events = provider.stream_completion(&model, request, cx).await?;
    while let Some(event) = events.next().await {
        let LanguageModelCompletionEvent::Text(text) = event? else {
            continue;
        };
        if let Some(newline_ix) = text.find(|ch| ch == '\n' || ch == '\r') {
            title.push_str(&text[..newline_ix]);
            break;
        }
        title.push_str(&text);
    }
    Ok(title)
}

/// Collects the permission judge model's answer (ADR-F52). Only the first two
/// non-empty lines matter, so the response is capped well below anything a
/// judge that follows the format would produce.
async fn stream_permission_judge_response(
    model: LanguageModel,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> Result<String> {
    const RESPONSE_BYTE_LIMIT: usize = 2048;

    let mut response = String::new();
    let provider =
        cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))?;
    let mut events = provider.stream_completion(&model, request, cx).await?;
    while let Some(event) = events.next().await {
        if let LanguageModelCompletionEvent::Text(text) = event? {
            response.push_str(&text);
            if response.len() >= RESPONSE_BYTE_LIMIT {
                break;
            }
        }
    }
    Ok(response)
}

pub struct TokenUsageUpdated(pub Option<acp_thread::TokenUsage>);

impl EventEmitter<TokenUsageUpdated> for Thread {}

pub(crate) struct CancellationRequested;

impl EventEmitter<CancellationRequested> for Thread {}

pub struct TitleUpdated;

impl EventEmitter<TitleUpdated> for Thread {}

pub struct ModelChanged;

impl EventEmitter<ModelChanged> for Thread {}

/// A channel-based wrapper that delivers tool input to a running tool.
///
/// For non-streaming tools, created via `ToolInput::ready()` so `.recv()` resolves immediately.
/// For streaming tools, partial JSON snapshots arrive via `.recv_partial()` as the LLM streams
/// them, followed by the final complete input available through `.recv()`.
pub struct ToolInput<T> {
    rx: mpsc::UnboundedReceiver<ToolInputPayload<serde_json::Value>>,
    _phantom: PhantomData<T>,
}

impl<T: DeserializeOwned> ToolInput<T> {
    #[cfg(any(test, feature = "test-support"))]
    pub fn resolved(input: impl Serialize) -> Self {
        let value = serde_json::to_value(input).expect("failed to serialize tool input");
        Self::ready(value)
    }

    pub fn ready(value: serde_json::Value) -> Self {
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send(ToolInputPayload::Full(value)).ok();
        Self {
            rx,
            _phantom: PhantomData,
        }
    }

    pub fn invalid_json(error_message: String) -> Self {
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send(ToolInputPayload::InvalidJson { error_message })
            .ok();
        Self {
            rx,
            _phantom: PhantomData,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test() -> (ToolInputSender, Self) {
        let (sender, input) = ToolInputSender::channel();
        (sender, input.cast())
    }

    /// Wait for the final deserialized input, ignoring all partial updates.
    /// Non-streaming tools can use this to wait until the whole input is available.
    pub async fn recv(mut self) -> Result<T> {
        loop {
            match self.next().await {
                Ok(ToolInputPayload::Full(value)) => return Ok(value),
                Ok(ToolInputPayload::Partial(_)) => {}
                Ok(ToolInputPayload::InvalidJson { error_message }) => {
                    return Err(anyhow!(error_message));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn next(&mut self) -> Result<ToolInputPayload<T>> {
        let value = self
            .rx
            .next()
            .await
            .ok_or_else(|| anyhow!("tool input was not fully received"))?;

        Ok(match value {
            ToolInputPayload::Partial(payload) => ToolInputPayload::Partial(payload),
            ToolInputPayload::Full(payload) => {
                ToolInputPayload::Full(serde_json::from_value(payload)?)
            }
            ToolInputPayload::InvalidJson { error_message } => {
                ToolInputPayload::InvalidJson { error_message }
            }
        })
    }

    fn cast<U: DeserializeOwned>(self) -> ToolInput<U> {
        ToolInput {
            rx: self.rx,
            _phantom: PhantomData,
        }
    }
}

pub enum ToolInputPayload<T> {
    Partial(serde_json::Value),
    Full(T),
    InvalidJson { error_message: String },
}

pub struct ToolInputSender {
    has_received_final: bool,
    tx: mpsc::UnboundedSender<ToolInputPayload<serde_json::Value>>,
}

impl ToolInputSender {
    pub(crate) fn channel() -> (Self, ToolInput<serde_json::Value>) {
        let (tx, rx) = mpsc::unbounded();
        let sender = Self {
            tx,
            has_received_final: false,
        };
        let input = ToolInput {
            rx,
            _phantom: PhantomData,
        };
        (sender, input)
    }

    pub(crate) fn has_received_final(&self) -> bool {
        self.has_received_final
    }

    pub fn send_partial(&mut self, payload: serde_json::Value) {
        self.tx
            .unbounded_send(ToolInputPayload::Partial(payload))
            .ok();
    }

    pub fn send_full(&mut self, payload: serde_json::Value) {
        self.has_received_final = true;
        self.tx.unbounded_send(ToolInputPayload::Full(payload)).ok();
    }

    pub fn send_invalid_json(&mut self, error_message: String) {
        self.has_received_final = true;
        self.tx
            .unbounded_send(ToolInputPayload::InvalidJson { error_message })
            .ok();
    }
}

pub trait AgentTool
where
    Self: 'static + Sized,
{
    type Input: for<'de> Deserialize<'de> + Serialize + JsonSchema;
    type Output: for<'de> Deserialize<'de> + Serialize + Into<LanguageModelToolResultContent>;

    const NAME: &'static str;

    fn description() -> SharedString {
        let schema = schemars::schema_for!(Self::Input);
        SharedString::new(
            schema
                .get("description")
                .and_then(|description| description.as_str())
                .unwrap_or_default(),
        )
    }

    fn kind() -> acp_v2::ToolKind;

    /// The initial tool title to display. Can be updated during the tool run.
    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        cx: &mut App,
    ) -> SharedString;

    /// Returns the JSON schema that describes the tool's input.
    fn input_schema() -> Schema {
        language_model::tool_schema::root_schema_for::<Self::Input>()
    }

    /// Returns whether the tool supports streaming of tool use parameters.
    fn supports_input_streaming() -> bool {
        false
    }

    /// The parts of the tool result the model receives. A tool whose result is text with an
    /// image (a browser screenshot with its viewport size) overrides this to send both.
    fn llm_output(output: Self::Output) -> Vec<LanguageModelToolResultContent> {
        vec![output.into()]
    }

    /// Some tools rely on a provider for the underlying billing or other reasons.
    /// Allow the tool to check if they are compatible, or should be filtered out.
    fn supports_provider(_provider: &LanguageModelProviderId) -> bool {
        true
    }

    /// Whether this tool may be provided to an agent in a restricted workspace.
    ///
    /// Tools that return `false` are never exposed to the model while the
    /// workspace is restricted, and will fail if invoked in that state.
    fn allow_in_restricted_mode() -> bool {
        true
    }

    /// Runs the tool with the provided input.
    ///
    /// Returns `Result<Self::Output, Self::Output>` rather than `Result<Self::Output, anyhow::Error>`
    /// because tool errors are sent back to the model as tool results. This means error output must
    /// be structured and readable by the agent — not an arbitrary `anyhow::Error`. Returning the
    /// same `Output` type for both success and failure lets tools provide structured data while
    /// still signaling whether the invocation succeeded or failed.
    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>>;

    /// Emits events for a previous execution of the tool.
    fn replay(
        &self,
        _input: Self::Input,
        _output: Self::Output,
        _event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        Ok(())
    }

    fn erase(self) -> Arc<dyn AnyAgentTool> {
        Arc::new(Erased(Arc::new(self)))
    }
}

pub struct Erased<T>(T);

pub struct AgentToolOutput {
    pub llm_output: Vec<LanguageModelToolResultContent>,
    pub raw_output: serde_json::Value,
}

impl From<anyhow::Error> for AgentToolOutput {
    fn from(error: anyhow::Error) -> Self {
        let llm_output = vec![error.into()];
        let raw_output = serde_json::to_value(&llm_output).unwrap_or_else(|e| {
            log::error!("Failed to serialize tool output: {e}");
            serde_json::Value::Null
        });
        Self {
            raw_output,
            llm_output,
        }
    }
}

pub trait AnyAgentTool {
    fn name(&self) -> SharedString;
    fn description(&self) -> SharedString;
    fn kind(&self) -> acp_v2::ToolKind;
    fn initial_title(&self, input: serde_json::Value, _cx: &mut App) -> SharedString;
    fn input_schema(&self) -> serde_json::Value;
    fn supports_input_streaming(&self) -> bool {
        false
    }
    fn supports_provider(&self, _provider: &LanguageModelProviderId) -> bool {
        true
    }
    fn allow_in_restricted_mode(&self) -> bool {
        true
    }
    /// See [`AgentTool::run`] for why this returns `Result<AgentToolOutput, AgentToolOutput>`.
    fn run(
        self: Arc<Self>,
        input: ToolInput<serde_json::Value>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<AgentToolOutput, AgentToolOutput>>;
    fn replay(
        &self,
        input: serde_json::Value,
        output: serde_json::Value,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Result<()>;
}

impl<T> AnyAgentTool for Erased<Arc<T>>
where
    T: AgentTool,
{
    fn name(&self) -> SharedString {
        T::NAME.into()
    }

    fn description(&self) -> SharedString {
        T::description()
    }

    fn kind(&self) -> acp_v2::ToolKind {
        T::kind()
    }

    fn supports_input_streaming(&self) -> bool {
        T::supports_input_streaming()
    }

    fn initial_title(&self, input: serde_json::Value, _cx: &mut App) -> SharedString {
        let parsed_input = serde_json::from_value(input.clone()).map_err(|_| input);
        self.0.initial_title(parsed_input, _cx)
    }

    fn input_schema(&self) -> serde_json::Value {
        let mut schema = T::input_schema().to_value();
        language_model::tool_schema::normalize_tool_schema(&mut schema);
        schema
    }

    fn supports_provider(&self, provider: &LanguageModelProviderId) -> bool {
        T::supports_provider(provider)
    }

    fn allow_in_restricted_mode(&self) -> bool {
        T::allow_in_restricted_mode()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<serde_json::Value>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
        let tool_input: ToolInput<T::Input> = input.cast();
        let task = self.0.clone().run(tool_input, event_stream, cx);
        cx.spawn(async move |_cx| match task.await {
            Ok(output) => {
                let raw_output = serde_json::to_value(&output).unwrap_or_else(|e| {
                    log::error!("Failed to serialize tool output: {e}");
                    serde_json::Value::Null
                });
                Ok(AgentToolOutput {
                    raw_output,
                    llm_output: T::llm_output(output),
                })
            }
            Err(error_output) => {
                let raw_output = serde_json::to_value(&error_output).unwrap_or_else(|e| {
                    log::error!("Failed to serialize tool error output: {e}");
                    serde_json::Value::Null
                });
                Err(AgentToolOutput {
                    llm_output: T::llm_output(error_output),
                    raw_output,
                })
            }
        })
    }

    fn replay(
        &self,
        input: serde_json::Value,
        output: serde_json::Value,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Result<()> {
        let input = serde_json::from_value(input)?;
        let output = serde_json::from_value(output)?;
        self.0.replay(input, output, event_stream, cx)
    }
}

/// Builds the ACP-facing tool call id for a tool use in the message at
/// `message_ix`.
///
/// Provider-issued `tool_use` ids aren't guaranteed unique across separate
/// request/response cycles in the same turn -- some providers reset a
/// per-request counter (e.g. `call_1`, `call_2`, ...), so the same raw id
/// can recur. Scoping by message index keeps the id stable for one tool
/// call's lifetime while preventing it from colliding with an unrelated one.
pub(crate) fn scoped_tool_call_id(
    message_ix: usize,
    tool_use_id: &LanguageModelToolUseId,
) -> acp_v2::ToolCallId {
    // `message_ix` is non-zero-padded decimal, so the `:` delimiter is always
    // unambiguous -- this would break if the index were zero-padded.
    acp_v2::ToolCallId::new(format!("{message_ix}:{tool_use_id}"))
}

#[derive(Clone)]
struct ThreadEventStream {
    sender: mpsc::UnboundedSender<Result<ThreadEvent>>,
    active_compaction: Rc<RefCell<Option<acp_thread::ContextCompactionId>>>,
}

impl ThreadEventStream {
    fn new(sender: mpsc::UnboundedSender<Result<ThreadEvent>>) -> Self {
        Self {
            sender,
            active_compaction: Rc::default(),
        }
    }

    fn send_user_message(&self, message: &UserMessage) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::UserMessage(message.clone())))
            .ok();
    }

    fn send_text(&self, text: &str) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::AgentText(text.to_string())))
            .ok();
    }

    fn send_thinking(&self, text: &str) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::AgentThinking(text.to_string())))
            .ok();
    }

    fn send_tool_call(
        &self,
        id: &acp_v2::ToolCallId,
        tool_name: &str,
        title: SharedString,
        kind: acp_v2::ToolKind,
        input: serde_json::Value,
    ) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallUpdate(
                Self::initial_tool_call(id, tool_name, title.to_string(), kind, input).into(),
            )))
            .ok();
    }

    fn initial_tool_call(
        id: &acp_v2::ToolCallId,
        tool_name: &str,
        title: String,
        kind: acp_v2::ToolKind,
        input: serde_json::Value,
    ) -> acp_v2::ToolCallUpdate {
        acp_v2::ToolCallUpdate::new(id.clone())
            .title(title)
            .name(tool_name)
            .kind(kind)
            .status(acp_v2::ToolCallStatus::Pending)
            .raw_input(input)
    }

    fn update_tool_call_fields(
        &self,
        tool_call_id: &acp_v2::ToolCallId,
        update: impl FnOnce(acp_v2::ToolCallUpdate) -> acp_v2::ToolCallUpdate,
    ) {
        let mut update = update(acp_v2::ToolCallUpdate::new(tool_call_id.clone()));
        update.tool_call_id = tool_call_id.clone();
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallUpdate(update.into())))
            .ok();
    }

    fn resolve_tool_call_authorization(
        &self,
        tool_call_id: &acp_v2::ToolCallId,
        outcome: acp_thread::SelectedPermissionOutcome,
    ) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallAuthorizationResolved {
                tool_call_id: tool_call_id.clone(),
                outcome,
            }))
            .ok();
    }

    fn send_retry(&self, status: acp_thread::RetryStatus) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::Retry(status)))
            .ok();
    }

    fn send_context_compaction(
        &self,
        id: acp_thread::ContextCompactionId,
        status: acp_thread::ContextCompactionStatus,
    ) {
        if status == acp_thread::ContextCompactionStatus::InProgress {
            self.active_compaction.replace(Some(id.clone()));
        }
        self.sender
            .unbounded_send(Ok(ThreadEvent::ContextCompaction(
                acp_thread::ContextCompaction {
                    id,
                    status,
                    error: None,
                    summary: acp_thread::MessageContent::default(),
                    meta: None,
                },
            )))
            .ok();
    }

    fn send_context_compaction_update(
        &self,
        id: acp_thread::ContextCompactionId,
        summary_delta: &str,
    ) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::ContextCompactionUpdate(
                acp_thread::ContextCompactionUpdate {
                    id,
                    summary_delta: summary_delta.to_string(),
                    status: None,
                },
            )))
            .ok();
    }

    fn update_context_compaction_status(
        &self,
        id: acp_thread::ContextCompactionId,
        status: acp_thread::ContextCompactionStatus,
    ) {
        if status != acp_thread::ContextCompactionStatus::InProgress
            && self.active_compaction.borrow().as_ref() == Some(&id)
        {
            self.active_compaction.replace(None);
        }
        self.sender
            .unbounded_send(Ok(ThreadEvent::ContextCompactionUpdate(
                acp_thread::ContextCompactionUpdate {
                    id,
                    summary_delta: String::new(),
                    status: Some(status),
                },
            )))
            .ok();
    }

    fn send_stop(&self, reason: acp_v2::StopReason) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::Stop(reason)))
            .ok();
    }

    fn send_canceled(&self) {
        // The bridge stops consuming at Stop, and its entry cancellation scan
        // may have run before the queued compaction-start event was applied.
        let compaction_id = self.active_compaction.replace(None);
        if let Some(compaction_id) = compaction_id {
            self.update_context_compaction_status(
                compaction_id,
                acp_thread::ContextCompactionStatus::Canceled,
            );
        }
        self.send_stop(acp_v2::StopReason::Cancelled);
    }

    fn send_error(&self, error: impl Into<anyhow::Error>) {
        self.sender.unbounded_send(Err(error.into())).ok();
    }
}

/// The user's choice on the card shown when the OS sandbox could not be
/// created for a command (see
/// [`ToolCallEventStream::ask_to_retry_sandbox_creation`]). Only the Bubblewrap
/// sandboxes (Linux directly, Windows via WSL) can fail to be created, so this
/// is gated to those platforms.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SandboxRetryDecision {
    /// Probe the environment again (e.g. after the user installed `bwrap`).
    Retry,
    /// Don't run the command.
    Cancel,
}

/// The choices on the card shown when the OS sandbox could not be created
/// (ADR-F46): try again after fixing the environment, or cancel. Running the
/// command without a sandbox is deliberately not one of them.
///
/// `retries` is how many times the user already pressed Retry for this
/// command; the label numbers the next attempt so repeated presses visibly
/// advance.
pub fn sandbox_retry_permission_options(retries: usize) -> acp_thread::PermissionOptions {
    let retry_label = if retries == 0 {
        i18n::t!("Retry").to_string()
    } else {
        i18n::t!("Retry (attempt {})", retries + 1)
    };
    acp_thread::PermissionOptions::Flat(vec![
        // Retry isn't an allow/deny choice and the UI dispatches on its id.
        // `RejectAlways` has no keyboard shortcut, so neither allow shortcut
        // can press it.
        acp_v2::PermissionOption::new(
            acp_v2::PermissionOptionId::new(acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID),
            retry_label,
            acp_v2::PermissionOptionKind::RejectAlways,
        ),
        acp_v2::PermissionOption::new(
            acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
            i18n::t!("Cancel"),
            acp_v2::PermissionOptionKind::RejectOnce,
        ),
    ])
}

// Shared with the cards Zed shows for external agents' commands and writes
// (ADR-F49), so both offer exactly the same two choices.
use acp_thread::UNSANDBOXED_COMMAND_ALLOW_OPTION_ID;
pub use acp_thread::unsandboxed_command_permission_options;

/// Writes the permission judge's state (ADR-F52) to both places that need it:
/// the tool card's meta, and the thread's own record, which is what gets saved.
///
/// Deliberately usable without a `cx`, because
/// [`PermissionJudgeInProgress`] has to write from `Drop`.
struct PermissionJudgeRecorder {
    stream: ThreadEventStream,
    tool_call_id: acp_v2::ToolCallId,
    tool_use_id: LanguageModelToolUseId,
    permission_judge: Rc<RefCell<ThreadPermissionJudge>>,
    /// Filled in once the judge model has been resolved; stays empty when
    /// there was nothing to judge with.
    judge_model_id: RefCell<String>,
}

impl PermissionJudgeRecorder {
    fn set_judge_model_id(&self, model_id: String) {
        *self.judge_model_id.borrow_mut() = model_id;
    }

    fn record(&self, state: acp_thread::PermissionJudgeState, reason: String, reused: bool) {
        let details = acp_thread::PermissionJudgeDetails {
            state,
            reason,
            reused,
        };
        // Only a finished judgement is worth saving: a thread saved while one
        // was still running would come back saying 「AI が判定中…」 about a
        // call that ended long ago.
        let judgement = (state != acp_thread::PermissionJudgeState::Judging).then(|| {
            DbPermissionJudgement::new(
                &details,
                self.judge_model_id.borrow().clone(),
                chrono::Utc::now(),
            )
        });
        self.permission_judge
            .borrow_mut()
            .record_judgement(self.tool_use_id.clone(), judgement);
        self.stream
            .update_tool_call_fields(&self.tool_call_id, |update| {
                update.meta(acp_thread::meta_with_permission_judge(details))
            });
    }
}

/// Marks a tool call as being judged, and — if the judgement is dropped before
/// it produces a verdict — says so on the card instead of leaving 「AI が判定
/// 中…」 there forever (ADR-F52).
///
/// Cancelling a turn drops the whole authorization task, so this is the only
/// place the abandoned judgement can be noticed from the agent's side.
struct PermissionJudgeInProgress<'a> {
    recorder: &'a PermissionJudgeRecorder,
    armed: bool,
}

impl<'a> PermissionJudgeInProgress<'a> {
    fn arm(recorder: &'a PermissionJudgeRecorder) -> Self {
        recorder.record(
            acp_thread::PermissionJudgeState::Judging,
            String::new(),
            false,
        );
        Self {
            recorder,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PermissionJudgeInProgress<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.recorder.record(
                acp_thread::PermissionJudgeState::Superseded,
                i18n::tr(acp_thread::PERMISSION_JUDGE_CANCELED_REASON).to_string(),
                false,
            );
        }
    }
}

/// Whether a tool's arguments carry anything the permission judge could weigh
/// (ADR-F52). An absent, empty or argument-less input leaves only the tool's
/// own name, which is not something the judge may approve a call on.
fn tool_input_says_something(input: &serde_json::Value) -> bool {
    match input {
        serde_json::Value::Null => false,
        serde_json::Value::Object(fields) => !fields.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        _ => true,
    }
}

#[derive(Clone)]
pub struct ToolCallEventStream {
    tool_use_id: LanguageModelToolUseId,
    /// The ACP-facing id for this tool call (see [`scoped_tool_call_id`]).
    /// Distinct from `tool_use_id`, which is the raw, provider-issued id.
    tool_call_id: acp_v2::ToolCallId,
    stream: ThreadEventStream,
    fs: Option<Arc<dyn Fs>>,
    cancellation_rx: watch::Receiver<bool>,
    /// Shared, thread-scoped sandbox grants (see [`Thread::sandbox_grants`]).
    sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
    /// Shared, thread-scoped permission judge memory (see
    /// [`Thread::permission_judge`]).
    permission_judge: Rc<RefCell<ThreadPermissionJudge>>,
    /// The owning thread, used to trigger a save when a "for this thread"
    /// sandbox grant is recorded so it survives reopening. `None` in tests and
    /// for streams not tied to a live thread.
    thread: Option<WeakEntity<Thread>>,
}

impl ToolCallEventStream {
    #[cfg(any(test, feature = "test-support"))]
    pub fn test() -> (Self, ToolCallEventStreamReceiver) {
        let (stream, receiver, _cancellation_tx) = Self::test_with_cancellation();
        (stream, receiver)
    }

    /// Like [`Self::test`], but the returned stream shares the provided
    /// thread-scoped sandbox grants. This mirrors how a real [`Thread`] builds a
    /// distinct event stream per tool call while sharing one set of grants, so
    /// tests can exercise sequences of tool calls within the same conversation.
    #[cfg(test)]
    pub(crate) fn test_with_grants(
        sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
    ) -> (Self, ToolCallEventStreamReceiver) {
        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let (_cancellation_tx, cancellation_rx) = watch::channel(false);

        // The raw and scoped ids deliberately differ (mirroring
        // `scoped_tool_call_id`) so that conflating them fails tests instead
        // of silently passing.
        let stream = ToolCallEventStream::new(
            "test_id".into(),
            acp_v2::ToolCallId::new("0:test_id"),
            ThreadEventStream::new(events_tx),
            None,
            cancellation_rx,
            sandbox_grants,
            Rc::new(RefCell::new(ThreadPermissionJudge::default())),
            None,
        );

        (stream, ToolCallEventStreamReceiver(events_rx))
    }

    /// Like [`Self::test`], but tied to `thread` as a real tool call's stream
    /// is: it shares the thread's sandbox grants and reads its choices.
    #[cfg(test)]
    pub(crate) fn test_for_thread(
        thread: &Entity<Thread>,
        cx: &App,
    ) -> (Self, ToolCallEventStreamReceiver) {
        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let (_cancellation_tx, cancellation_rx) = watch::channel(false);
        let stream = ToolCallEventStream::new(
            "test_id".into(),
            acp_v2::ToolCallId::new("0:test_id"),
            ThreadEventStream::new(events_tx),
            None,
            cancellation_rx,
            thread.read(cx).sandbox_grants.clone(),
            Rc::new(RefCell::new(ThreadPermissionJudge::default())),
            Some(thread.downgrade()),
        );
        (stream, ToolCallEventStreamReceiver(events_rx))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_cancellation() -> (Self, ToolCallEventStreamReceiver, watch::Sender<bool>) {
        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let (cancellation_tx, cancellation_rx) = watch::channel(false);

        // The raw and scoped ids deliberately differ (mirroring
        // `scoped_tool_call_id`) so that conflating them fails tests instead
        // of silently passing.
        let stream = ToolCallEventStream::new(
            "test_id".into(),
            acp_v2::ToolCallId::new("0:test_id"),
            ThreadEventStream::new(events_tx),
            None,
            cancellation_rx,
            Rc::new(RefCell::new(ThreadSandboxGrants::default())),
            Rc::new(RefCell::new(ThreadPermissionJudge::default())),
            None,
        );

        (
            stream,
            ToolCallEventStreamReceiver(events_rx),
            cancellation_tx,
        )
    }

    /// Signal cancellation for this event stream. Only available in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn signal_cancellation_with_sender(cancellation_tx: &mut watch::Sender<bool>) {
        cancellation_tx.send(true).ok();
    }

    fn new(
        tool_use_id: LanguageModelToolUseId,
        tool_call_id: acp_v2::ToolCallId,
        stream: ThreadEventStream,
        fs: Option<Arc<dyn Fs>>,
        cancellation_rx: watch::Receiver<bool>,
        sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
        permission_judge: Rc<RefCell<ThreadPermissionJudge>>,
        thread: Option<WeakEntity<Thread>>,
    ) -> Self {
        Self {
            tool_use_id,
            tool_call_id,
            stream,
            fs,
            cancellation_rx,
            sandbox_grants,
            permission_judge,
            thread,
        }
    }

    /// The sandbox choice of the owning thread's chat input (ADR-F96), `None`
    /// where it made none or the stream is not tied to a live thread.
    pub(crate) fn thread_sandbox_choice(&self, cx: &App) -> Option<bool> {
        self.thread
            .as_ref()
            .and_then(|thread| thread.upgrade())
            .and_then(|thread| thread.read(cx).sandbox_choice())
    }

    /// Whether the owning thread's commands run in the sandbox in `project`
    /// (ADR-F96).
    pub(crate) fn sandboxing_enabled(&self, project: &Project, cx: &App) -> bool {
        crate::sandboxing::sandboxing_enabled_for_thread(
            project,
            self.thread_sandbox_choice(cx),
            cx,
        )
    }

    /// Whether the sandbox is turned off for the owning thread (ADR-F96); for
    /// a stream not tied to a live thread, whether the settings turn it off.
    pub(crate) fn sandbox_turned_off(&self, cx: &App) -> bool {
        match self.thread.as_ref().and_then(|thread| thread.upgrade()) {
            Some(thread) => thread.read(cx).sandbox_turned_off(cx),
            None => {
                AgentSettings::get_global(cx)
                    .sandbox_permissions
                    .allow_unsandboxed
            }
        }
    }

    /// The sandbox permissions the owning thread's commands and fetches run
    /// under (ADR-F96 stage 2); for a stream not tied to a live thread, the
    /// settings'.
    pub(crate) fn sandbox_permissions(&self, cx: &App) -> agent_settings::SandboxPermissions {
        thread_sandbox_permissions(&self.thread, cx)
    }

    /// Whether the owning thread's own choice lifted its network restriction
    /// (ADR-F96 stage 2), rather than the settings.
    pub(crate) fn network_restriction_turned_off_by_thread(&self, cx: &App) -> bool {
        self.thread
            .as_ref()
            .and_then(|thread| thread.upgrade())
            .is_some_and(|thread| {
                let thread = thread.read(cx);
                crate::sandboxing::network_restriction_turned_off_by_thread_choice(
                    thread.network_choice(),
                    thread.project().read(cx),
                    cx,
                )
            })
    }

    /// Whether the owning thread is a subagent, so prompts can say "for this
    /// subagent" instead of "for this thread".
    fn is_subagent(&self, cx: &App) -> bool {
        self.thread
            .as_ref()
            .and_then(|thread| thread.upgrade())
            .is_some_and(|thread| thread.read(cx).is_subagent())
    }

    /// Persist the thread so a freshly recorded "for this thread" sandbox grant
    /// survives a reopen. Saving is driven by the agent's `observe` on the
    /// thread entity, so a no-op `notify` is enough to schedule it.
    fn persist_thread_grants(thread: &Option<WeakEntity<Thread>>, cx: &AsyncApp) {
        let Some(thread) = thread else { return };
        cx.update(|cx| {
            thread.update(cx, |_thread, cx| cx.notify()).ok();
        });
    }

    /// Returns a future that resolves when the user cancels the tool call.
    /// Tools should select on this alongside their main work to detect user cancellation.
    pub fn cancelled_by_user(&self) -> impl std::future::Future<Output = ()> + '_ {
        let mut rx = self.cancellation_rx.clone();
        async move {
            loop {
                if *rx.borrow() {
                    return;
                }
                if rx.changed().await.is_err() {
                    // Sender dropped, will never be cancelled
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    /// Returns true if the user has cancelled this tool call.
    /// This is useful for checking cancellation state after an operation completes,
    /// to determine if the completion was due to user cancellation.
    pub fn was_cancelled_by_user(&self) -> bool {
        *self.cancellation_rx.clone().borrow()
    }

    pub fn tool_use_id(&self) -> &LanguageModelToolUseId {
        &self.tool_use_id
    }

    /// The ACP-facing id for this tool call (see [`scoped_tool_call_id`]).
    pub fn tool_call_id(&self) -> &acp_v2::ToolCallId {
        &self.tool_call_id
    }

    pub fn update_fields(
        &self,
        update: impl FnOnce(acp_v2::ToolCallUpdate) -> acp_v2::ToolCallUpdate,
    ) {
        self.stream
            .update_tool_call_fields(&self.tool_call_id, update);
    }

    pub fn resolve_authorization(&self, outcome: acp_thread::SelectedPermissionOutcome) {
        self.stream
            .resolve_tool_call_authorization(&self.tool_call_id, outcome);
    }

    pub fn update_diff(&self, diff: Entity<acp_thread::Diff>) {
        self.stream
            .sender
            .unbounded_send(Ok(ThreadEvent::ToolCallUpdate(
                acp_thread::ToolCallUpdateDiff {
                    id: self.tool_call_id.clone(),
                    diff,
                }
                .into(),
            )))
            .ok();
    }

    /// Authorize a third-party tool (e.g., MCP tool from a context server).
    ///
    /// Unlike built-in tools, third-party tools don't support pattern-based permissions.
    /// They only support `default` (allow/deny/confirm) per tool.
    ///
    /// Uses the dropdown authorization flow with two granularities:
    /// - 「MCP ツール <display_name> は常に」 → sets `tools.<tool_id>.default = "allow"` or "deny"
    /// - 「今回のみ」 → allow/deny once
    ///
    /// Each label names only the scope: the dropdown shows it next to both the
    /// 許可 and 拒否 buttons.
    ///
    /// `judge_input` is the tool's actual arguments, for the "AI が判定" mode
    /// (ADR-F52). Callers pass `None` when the arguments never arrived, and the
    /// judge then refuses to answer rather than approving a call nobody — not
    /// it, not the user — has seen. Arguments that say nothing (`null`, `{}`,
    /// `[]`) are treated the same way.
    pub fn authorize_third_party_tool(
        &self,
        title: impl Into<String>,
        tool_id: String,
        display_name: String,
        judge_input: Option<&serde_json::Value>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = title.into();
        // The judge is told the tool's full id (`mcp:<server>:<tool>`), which
        // says which server would run it, and the arguments as the server will
        // receive them. Without arguments only the name is left to go on, and
        // approving a name is exactly how an MCP server got past this gate
        // before, so the judge is not asked and the user decides.
        let judge_context = judge_input
            .filter(|input| tool_input_says_something(input))
            .map(|input| PermissionJudgeContext::new(tool_id.clone(), vec![input.to_string()]));
        let always_label = i18n::t!("Always for {display_name} MCP tool");
        let options = acp_thread::PermissionOptions::Dropdown(vec![
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(format!("always_allow_mcp:{tool_id}")),
                    always_label.clone(),
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(format!("always_deny_mcp:{tool_id}")),
                    always_label,
                    acp_v2::PermissionOptionKind::RejectAlways,
                ),
                sub_patterns: vec![],
            },
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    i18n::t!("Only this time"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    i18n::t!("Only this time"),
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
                sub_patterns: vec![],
            },
        ]);

        // MCP tools are gated only by tool id (no per-input pattern
        // matching), so we pass a single empty input value just to satisfy
        // `decide_permission_from_settings`' signature.
        let check_settings: Box<dyn Fn(&App) -> ToolPermissionDecision> =
            Box::new(move |cx: &App| {
                let settings = agent_settings::AgentSettings::get_global(cx);
                decide_permission_from_settings(&tool_id, &[String::new()], settings)
            });

        self.run_authorization_loop(
            title,
            options,
            None,
            Some(check_settings),
            judge_context,
            cx,
        )
    }

    /// Gate a tool call on user permission, driven by the agent's
    /// tool-permission settings.
    ///
    /// Evaluates the current settings up-front: returns `Ok(())` immediately
    /// if the tool is already allowed, an error if it is denied, and
    /// otherwise prompts the user for a decision. While a prompt is pending,
    /// a subscription to `SettingsStore` watches for changes (for example,
    /// when the user clicks "Always for …" on a sibling tool call and the
    /// new rule becomes globally visible). When settings change, the current
    /// prompt is dismissed and the decision is re-evaluated. This closes the
    /// gap where an "Always for …" decision on one pending tool call would
    /// not propagate to other pending tool calls in the same turn or in
    /// subagent turns.
    ///
    /// For authorizations that must always prompt regardless of settings
    /// (e.g. symlink-escape confirmations, sensitive settings-file edits),
    /// use [`Self::prompt`] instead.
    pub fn authorize(
        &self,
        title: impl Into<String>,
        context: ToolPermissionContext,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = title.into();
        let options = context.build_permission_options();

        let judge_context =
            PermissionJudgeContext::new(context.tool_name.clone(), context.input_values.clone());
        let tool_name = context.tool_name.clone();
        let input_values = context.input_values.clone();
        let terminal_execution = context.terminal_execution;
        let check_settings: Box<dyn Fn(&App) -> ToolPermissionDecision> =
            Box::new(move |cx: &App| {
                let settings = agent_settings::AgentSettings::get_global(cx);
                match terminal_execution {
                    Some(execution) => decide_terminal_permission(
                        &input_values,
                        &settings.tool_permissions,
                        util::shell::ShellKind::system(),
                        execution,
                    ),
                    None => decide_permission_from_settings(&tool_name, &input_values, settings),
                }
            });

        self.run_authorization_loop(
            title,
            options,
            Some(context),
            Some(check_settings),
            Some(judge_context),
            cx,
        )
    }

    /// Like [`Self::authorize`], but always prompts the user without
    /// consulting settings. Use this for authorizations that must be
    /// confirmed even when the user has configured `always_allow` rules —
    /// for example, symlink-escape confirmations or edits that target
    /// sensitive settings files.
    pub fn authorize_always_prompt(
        &self,
        title: impl Into<String>,
        context: ToolPermissionContext,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = title.into();
        let options = context.build_permission_options();
        self.run_authorization_loop(title, options, Some(context), None, None, cx)
    }

    /// Like [`Self::authorize`], but for a path that lies outside every
    /// worktree root of the project (決定 3).
    ///
    /// Blanket approval reaches as far as the project, not the whole disk, so
    /// "allow everything" mode cannot approve this call on its own: only the
    /// user, or a pattern they wrote that names this path, can
    /// (see [`decide_permission_for_paths_outside_project`]). A deny default
    /// or a deny pattern still refuses it without asking, and a standing allow
    /// the user adds while the prompt is open still resolves it.
    ///
    /// Its choices are narrowed to the ones that mean what the card says
    /// (see [`Self::drop_choices_binding_more_than_this_path`]).
    pub fn authorize_outside_project(
        &self,
        title: impl Into<String>,
        context: ToolPermissionContext,
        cx: &mut App,
    ) -> Task<Result<()>> {
        // The card is the only place the user learns why a mode that approves
        // everything is asking, so the reason is part of the title rather than
        // left to the path for them to work out.
        self.authorize_with_note(title, i18n::t!("outside the project"), context, cx)
    }

    /// Like [`Self::authorize_outside_project`], but with the card's own
    /// reason for asking in place of "outside the project" — for a relative
    /// path that would land inside the project but names no worktree in
    /// particular (決定 1). The permission rules are the same, because the
    /// reason blanket approval can't reach it is the same: we would have to
    /// pick a worktree on the user's behalf.
    pub fn authorize_with_note(
        &self,
        title: impl Into<String>,
        note: &str,
        context: ToolPermissionContext,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = format!("{} ({note})", title.into());
        let mut options = context.build_permission_options();
        Self::drop_choices_binding_more_than_this_path(&mut options);
        let tool_name = context.tool_name.clone();
        let input_values = context.input_values.clone();
        let check_settings: Box<dyn Fn(&App) -> ToolPermissionDecision> =
            Box::new(move |cx: &App| {
                decide_permission_for_paths_outside_project(
                    &tool_name,
                    &input_values,
                    agent_settings::AgentSettings::get_global(cx),
                )
            });

        // No judge context: out here the settings never hand the decision to
        // the judge, which is told to refuse writes outside the worktree
        // roots anyway.
        self.run_authorization_loop(
            title,
            options,
            Some(context),
            Some(check_settings),
            None,
            cx,
        )
    }

    /// Removes the "always" choice that writes the tool's own default rather
    /// than a pattern (決定 3).
    ///
    /// On a card about one path outside the project that choice means
    /// something else than it says: allowing sets the tool's default to
    /// "allow", which out here is read back as "ask" — so it neither runs this
    /// call unprompted nor stops the next one — while quietly approving every
    /// call of that tool inside the project; denying likewise turns the tool
    /// off everywhere. What is left is the choice that names this path, which
    /// writes a pattern and so binds exactly what the card is about, and the
    /// once-only pair (which the auto-resolution path in
    /// [`Self::run_authorization_loop`] also needs).
    fn drop_choices_binding_more_than_this_path(options: &mut acp_thread::PermissionOptions) {
        // A path card is always a plain dropdown: the pattern-picking variant
        // is built for the terminal tool only.
        if let acp_thread::PermissionOptions::Dropdown(choices) = options {
            choices.retain(|choice| {
                let writes_the_tools_default = choice.sub_patterns.is_empty()
                    && (matches!(choice.allow.kind, acp_v2::PermissionOptionKind::AllowAlways)
                        || matches!(choice.deny.kind, acp_v2::PermissionOptionKind::RejectAlways));
                !writes_the_tools_default
            });
        }
    }

    /// Gate an agent terminal command that will run outside any sandbox, with
    /// Zed's own permissions, or inside one that may write anywhere but the
    /// protected paths (`writes_anywhere`), which is nearly the same (ADR-F46).
    ///
    /// Auto-approval only applies inside the sandbox (see
    /// [`decide_terminal_permission`]): deny rules and the built-in safety rules
    /// still refuse the command without asking, and anything else, including
    /// what the tool permissions would have approved, shows a card that says
    /// the command runs outside the sandbox and why (`outside_sandbox_reason`). The card
    /// offers only a one-time allow or a denial. Nothing chosen here is
    /// persisted, and unlike [`Self::authorize`] a later settings change never
    /// resolves the card.
    pub(crate) fn authorize_unsandboxed_command(
        &self,
        command: String,
        outside_sandbox_reason: String,
        writes_anywhere: bool,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let decision = decide_terminal_permission(
            std::slice::from_ref(&command),
            &AgentSettings::get_global(cx).tool_permissions,
            util::shell::ShellKind::system(),
            TerminalExecution::Unsandboxed,
        );
        if let ToolPermissionDecision::Deny(reason) = decision {
            return Task::ready(Err(anyhow!(reason)));
        }

        let details = acp_thread::SandboxAuthorizationDetails {
            command: None,
            network_hosts: Vec::new(),
            network_all_hosts: false,
            allow_fs_write_all: writes_anywhere,
            write_paths: Vec::new(),
            warn_windows_fs: false,
            reason: String::new(),
            outside_sandbox_reason: Some(outside_sandbox_reason),
        };
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        cx.spawn(async move |_cx| {
            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(
                        ToolCallAuthorization {
                            tool_call: acp_v2::ToolCallUpdate::new(tool_call_id)
                                .title(command)
                                .meta(acp_thread::meta_with_sandbox_authorization(details)),
                            options: unsandboxed_command_permission_options(),
                            response: response_tx,
                            context: None,
                            kind: acp_thread::AuthorizationKind::PermissionGrant,
                        },
                    )))
            {
                log::error!("Failed to send unsandboxed command authorization: {error}");
                return Err(anyhow!(
                    "Failed to send unsandboxed command authorization: {error}"
                ));
            }

            let outcome = response_rx
                .await
                .map_err(|_| anyhow!("authorization channel closed"))?;
            ensure_tool_call_authorization_not_interrupted(&outcome)?;
            // Anything but the one-time allow, including an "always" choice some
            // other surface might send, is a denial and is never persisted: no
            // allow rule may cover commands that run outside the sandbox.
            if outcome.option_id.0.as_ref() == UNSANDBOXED_COMMAND_ALLOW_OPTION_ID {
                Ok(())
            } else {
                Err(anyhow!("Permission to run tool denied by user"))
            }
        })
    }

    /// Gate a sandbox *escalation* (network access, per-path writes, or full
    /// filesystem write access) on user approval.
    ///
    /// Offers the user three grant lifetimes — "once", "for the rest of this
    /// thread", and "always". Thread grants live in the shared, in-memory
    /// [`ThreadSandboxGrants`]. Always grants are persisted in agent settings
    /// and are also observed while a prompt is pending, matching the
    /// settings-driven authorization flow for regular tools.
    pub(crate) fn authorize_sandbox(
        &self,
        request: SandboxRequest,
        reason: String,
        cx: &mut App,
    ) -> Task<Result<()>> {
        if Self::sandbox_request_covered_by_grants(&request, &self.sandbox_grants, &self.thread, cx)
        {
            return Task::ready(Ok(()));
        }

        let (network_hosts, network_all_hosts) = match &request.network {
            crate::sandboxing::NetworkRequest::None => (Vec::new(), false),
            crate::sandboxing::NetworkRequest::AnyHost => (Vec::new(), true),
            crate::sandboxing::NetworkRequest::Hosts(hosts) => {
                (hosts.iter().map(|host| host.to_string()).collect(), false)
            }
        };
        let sandbox_authorization_details = acp_thread::SandboxAuthorizationDetails {
            // The command stays in the tool-call title (set by the terminal
            // tool), so the approval card keeps showing it; the details only
            // describe the requested access and the agent's reason.
            command: None,
            network_hosts,
            network_all_hosts,
            allow_fs_write_all: request.allow_fs_write_all,
            write_paths: request.write_paths.clone(),
            // The Windows-drive warning is a separate pre-prompt
            // (`authorize_windows_fs_warning`), never part of the escalation
            // prompt, so this stays off here.
            warn_windows_fs: false,
            reason,
            outside_sandbox_reason: None,
        };
        let options = if request.allow_fs_write_all {
            // Writing anywhere but the protected paths is nearly the same as
            // running outside the sandbox, so like an unsandboxed command it can
            // only be allowed once (ADR-F46).
            unsandboxed_command_permission_options()
        } else {
            let allow_thread_label = if self.is_subagent(cx) {
                i18n::t!("Allow for this subagent")
            } else {
                i18n::t!("Allow for this thread")
            };
            acp_thread::PermissionOptions::Flat(vec![
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(
                        acp_thread::SandboxPermission::AllowOnce.as_id(),
                    ),
                    i18n::t!("Allow once"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(
                        acp_thread::SandboxPermission::AllowThread.as_id(),
                    ),
                    allow_thread_label,
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(
                        acp_thread::SandboxPermission::AllowAlways.as_id(),
                    ),
                    i18n::t!("Allow always"),
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                    i18n::t!("Deny"),
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
            ])
        };

        let fs = self.fs.clone();
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let sandbox_grants = self.sandbox_grants.clone();
        let thread = self.thread.clone();
        let auto_allow_outcome = match auto_resolve_permission_outcome(&options, true) {
            Ok(outcome) => outcome,
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(async move |cx| {
            let (response_tx, mut response_rx) = oneshot::channel();
            if let Err(error) = stream
                .sender
                .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(
                    ToolCallAuthorization {
                        // Leave the title untouched so the card keeps showing
                        // the command (matching the retry card).
                        tool_call: acp_v2::ToolCallUpdate::new(tool_call_id.clone()).meta(
                            acp_thread::meta_with_sandbox_authorization(
                                sandbox_authorization_details,
                            ),
                        ),
                        options,
                        response: response_tx,
                        context: None,
                        kind: acp_thread::AuthorizationKind::PermissionGrant,
                    },
                )))
            {
                log::error!("Failed to send sandbox authorization: {error}");
                return Err(anyhow!("Failed to send sandbox authorization: {error}"));
            }

            let (mut settings_tx, mut settings_rx) = watch::channel(());
            let _settings_subscription = cx.update(|cx| {
                cx.observe_global::<SettingsStore>(move |_cx| {
                    settings_tx.send(()).ok();
                })
            });

            loop {
                let settings_changed = async {
                    if settings_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                futures::select_biased! {
                    outcome = (&mut response_rx).fuse() => {
                        let outcome = outcome.map_err(|_| anyhow!("authorization channel closed"))?;
                        ensure_tool_call_authorization_not_interrupted(&outcome)?;
                        return Self::handle_sandbox_permission_outcome(
                            &outcome,
                            &request,
                            sandbox_grants.clone(),
                            thread.clone(),
                            fs.clone(),
                            cx,
                        );
                    }
                    _ = settings_changed.fuse() => {
                        // Unrestricted writes are only ever allowed once
                        // (ADR-F46), so a settings change never approves them.
                        if !request.allow_fs_write_all && cx.update(|cx| Self::sandbox_request_covered_by_grants(
                            &request,
                            &sandbox_grants,
                            &thread,
                            cx,
                        )) {
                            drop(response_rx);
                            stream.resolve_tool_call_authorization(
                                &tool_call_id,
                                auto_allow_outcome.clone(),
                            );
                            return Ok(());
                        }
                    }
                }
            }
        })
    }

    /// Confirm, before running a command whose sandbox will contain a Windows
    /// drive (DrvFs) path, that the user accepts the weaker integrity
    /// guarantees. This is a transient gate *in front of* the normal sandbox
    /// flow — it is never persisted or recorded as a grant. 「続行」 answers it
    /// for the rest of the thread (in memory only, 決定 1), because the caveat
    /// is a property of the project's location rather than of the command:
    /// asked per command it fired on every single one. 「中止」 is not
    /// remembered, so the next command asks again. Returns `Ok(())` on 「続行」
    /// (after which the caller proceeds to any escalation prompt) and `Err` on
    /// 「中止」.
    pub(crate) fn authorize_windows_fs_warning(&self, cx: &mut App) -> Task<Result<()>> {
        // If the warning is already disabled, don't prompt.
        if !AgentSettings::get_global(cx)
            .sandbox_permissions
            .warn_ntfs_grants
        {
            return Task::ready(Ok(()));
        }

        if self.sandbox_grants.borrow().windows_fs_warning_accepted() {
            return Task::ready(Ok(()));
        }

        let details = acp_thread::SandboxAuthorizationDetails {
            command: None,
            network_hosts: Vec::new(),
            network_all_hosts: false,
            allow_fs_write_all: false,
            write_paths: Vec::new(),
            warn_windows_fs: true,
            reason: String::new(),
            outside_sandbox_reason: None,
        };
        let options = acp_thread::PermissionOptions::Flat(vec![
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                i18n::t!("Continue"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                i18n::t!("Abort"),
                acp_v2::PermissionOptionKind::RejectOnce,
            ),
        ]);

        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let sandbox_grants = self.sandbox_grants.clone();
        cx.spawn(async move |_cx| {
            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(
                        ToolCallAuthorization {
                            tool_call: acp_v2::ToolCallUpdate::new(tool_call_id)
                                .meta(acp_thread::meta_with_sandbox_authorization(details)),
                            options,
                            response: response_tx,
                            context: None,
                            kind: acp_thread::AuthorizationKind::PermissionGrant,
                        },
                    )))
            {
                log::error!("Failed to send Windows-drive sandbox warning: {error}");
                return Err(anyhow!(
                    "Failed to send Windows-drive sandbox warning: {error}"
                ));
            }

            let outcome = response_rx
                .await
                .map_err(|_| anyhow!("authorization channel closed"))?;
            ensure_tool_call_authorization_not_interrupted(&outcome)?;
            match acp_thread::SandboxPermission::from_id(outcome.option_id.0.as_ref()) {
                Some(acp_thread::SandboxPermission::AllowOnce) => {
                    sandbox_grants.borrow_mut().accept_windows_fs_warning();
                    Ok(())
                }
                _ => Err(anyhow!("Windows-drive write aborted by user")),
            }
        })
    }

    fn sandbox_request_covered_by_grants(
        request: &SandboxRequest,
        sandbox_grants: &Rc<RefCell<ThreadSandboxGrants>>,
        thread: &Option<WeakEntity<Thread>>,
        cx: &App,
    ) -> bool {
        sandbox_grants
            .borrow()
            .covers_with_persistent(request, &thread_sandbox_permissions(thread, cx))
    }

    fn handle_sandbox_permission_outcome(
        outcome: &acp_thread::SelectedPermissionOutcome,
        request: &SandboxRequest,
        sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
        thread: Option<WeakEntity<Thread>>,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) -> Result<()> {
        debug_assert!(
            outcome.params.is_none(),
            "unexpected params for sandbox permission"
        );

        let permission = acp_thread::SandboxPermission::from_id(outcome.option_id.0.as_ref());
        // The card for unrestricted writes only offers a one-time allow
        // (ADR-F46); a standing choice some other surface might send is a
        // denial, so it is never recorded or persisted.
        if request.allow_fs_write_all
            && matches!(
                permission,
                Some(
                    acp_thread::SandboxPermission::AllowThread
                        | acp_thread::SandboxPermission::AllowAlways
                )
            )
        {
            return Err(anyhow!("Permission to run tool denied by user"));
        }
        match permission {
            Some(acp_thread::SandboxPermission::AllowOnce) => Ok(()),
            Some(acp_thread::SandboxPermission::AllowThread) => {
                sandbox_grants.borrow_mut().record(request);
                Self::persist_thread_grants(&thread, cx);
                Ok(())
            }
            Some(acp_thread::SandboxPermission::AllowAlways) => {
                Self::persist_sandbox_always_permission(request, fs, cx);
                Ok(())
            }
            Some(acp_thread::SandboxPermission::Deny) => {
                Err(anyhow!("Permission to run tool denied by user"))
            }
            None => {
                let other = outcome.option_id.0.as_ref();
                debug_assert!(false, "unexpected sandbox permission option_id: {other}");
                Err(anyhow!("Permission to run tool denied by user"))
            }
        }
    }

    fn persist_sandbox_always_permission(
        request: &SandboxRequest,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) {
        let Some(fs) = fs else {
            log::error!(
                "Cannot persist \"allow always\" sandbox permission: no filesystem available"
            );
            return;
        };

        let request = request.clone();
        cx.update(|cx| {
            update_settings_file(fs, cx, move |settings, _| {
                let agent = settings.agent.get_or_insert_default();
                match &request.network {
                    crate::sandboxing::NetworkRequest::None => {}
                    crate::sandboxing::NetworkRequest::AnyHost => {
                        agent.allow_sandbox_all_hosts();
                    }
                    crate::sandboxing::NetworkRequest::Hosts(hosts) => {
                        // Rebuild the persisted list with subsumption pruning
                        // so granting `*.github.com` retires a previously
                        // persisted `api.github.com` instead of accumulating
                        // redundant entries. Unparsable hand-edited entries
                        // are preserved untouched.
                        let mut patterns = Vec::new();
                        let mut unparsable = Vec::new();
                        for raw in agent.sandbox_network_hosts() {
                            match http_proxy::HostPattern::parse(raw) {
                                Ok(pattern) => {
                                    crate::sandboxing::insert_host_pattern(&mut patterns, pattern)
                                }
                                Err(_) => unparsable.push(raw.clone()),
                            }
                        }
                        for host in hosts {
                            crate::sandboxing::insert_host_pattern(&mut patterns, host.clone());
                        }
                        let mut host_strings = unparsable;
                        host_strings.extend(patterns.iter().map(|pattern| pattern.to_string()));
                        agent.set_sandbox_network_hosts(host_strings);
                    }
                }

                for granted in request.write_paths {
                    // Persist the full (requested, resolved-canonical) pair so a
                    // persistent grant is rebuilt from the vetted canonical
                    // across restarts, not re-resolved by path string.
                    agent.add_sandbox_write_path(settings::GrantedWritePathContent {
                        requested: granted.requested,
                        resolved: granted.resolved,
                        on_windows_fs: granted.on_windows_fs,
                    });
                }
            });
        });
    }

    /// The sandbox permissions to actually enforce for a command: the union
    /// of this command's `request`, everything granted "for the rest of the
    /// conversation", and persistent "allow always" sandbox grants.
    ///
    /// Callers must apply this to the enforced sandbox policy (rather than
    /// the raw `request`) so standing grants keep working for later commands
    /// that write to a previously approved path without re-requesting it.
    pub(crate) fn effective_sandbox_request(
        &self,
        request: &SandboxRequest,
        persistent: &agent_settings::SandboxPermissions,
    ) -> SandboxRequest {
        self.sandbox_grants
            .borrow()
            .effective_with_persistent(request, persistent)
    }

    /// Ask the user to fix the environment and retry when the OS sandbox could
    /// not be created for a command (for example, `bwrap` is missing or user
    /// namespaces are disabled).
    ///
    /// Unlike [`Self::authorize_sandbox`], which gates a model-requested
    /// *escalation*, this surfaces a *system limitation*: the card explains why
    /// the sandbox failed (`reason`) and offers only to try again or to cancel.
    /// There is no way to run the command without a sandbox (ADR-F46), and
    /// nothing is recorded or persisted. Only the Bubblewrap sandboxes (Linux
    /// directly, Windows via WSL) can fail to be created, so this is gated to
    /// those platforms.
    ///
    /// `retries` is how many times the user has already pressed Retry for this
    /// command (see [`sandbox_retry_permission_options`]).
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn ask_to_retry_sandbox_creation(
        &self,
        command: Option<String>,
        reason: String,
        docs_section: Option<String>,
        retries: usize,
        cx: &mut App,
    ) -> Task<Result<SandboxRetryDecision>> {
        let details = acp_thread::SandboxFallbackAuthorizationDetails {
            command,
            reason,
            docs_section,
        };
        let options = sandbox_retry_permission_options(retries);
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        cx.spawn(async move |_cx| {
            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(
                        ToolCallAuthorization {
                            // Leave the title untouched so the card keeps showing
                            // the command that is waiting for the sandbox; the
                            // failure reason comes with the details.
                            tool_call: acp_v2::ToolCallUpdate::new(tool_call_id).meta(
                                acp_thread::meta_with_sandbox_fallback_authorization(details),
                            ),
                            options,
                            response: response_tx,
                            context: None,
                            kind: acp_thread::AuthorizationKind::ActionChoice,
                        },
                    )))
            {
                log::error!("Failed to send sandbox retry prompt: {error}");
                return Err(anyhow!("Failed to send sandbox retry prompt: {error}"));
            }

            let outcome = response_rx
                .await
                .map_err(|_| anyhow!("authorization channel closed"))?;
            ensure_tool_call_authorization_not_interrupted(&outcome)?;

            if outcome.option_id.0.as_ref() == acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID {
                Ok(SandboxRetryDecision::Retry)
            } else {
                Ok(SandboxRetryDecision::Cancel)
            }
        })
    }

    /// Prompts the user to choose between an explicit set of actions and
    /// returns the chosen `option_id`.
    ///
    /// Unlike [`Self::authorize`] / [`Self::authorize_always_prompt`], this
    /// does not interpret the user's choice as a permission grant — callers
    /// are responsible for handling each `option_id` explicitly. Use this
    /// when a tool needs the user to pick between several side-effecting
    /// actions (for example, "Save" vs "Discard" for a dirty buffer).
    pub fn prompt_for_decision(
        &self,
        title: Option<String>,
        message: Option<String>,
        options: Vec<acp_v2::PermissionOption>,
        cx: &mut App,
    ) -> Task<Result<acp_v2::PermissionOptionId>> {
        let options = acp_thread::PermissionOptions::Flat(options);
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        cx.spawn(async move |_cx| {
            let mut update = acp_v2::ToolCallUpdate::new(tool_call_id.clone());
            if let Some(title) = title {
                update = update.title(title);
            }
            if let Some(message) = message {
                update = update.content(vec![acp_v2::ToolCallContent::from(message)]);
            }

            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(
                        ToolCallAuthorization {
                            tool_call: update,
                            options,
                            response: response_tx,
                            context: None,
                            kind: acp_thread::AuthorizationKind::ActionChoice,
                        },
                    )))
            {
                log::error!("Failed to send tool call decision prompt: {error}");
                return Err(anyhow!("Failed to send tool call decision prompt: {error}"));
            }

            let outcome = response_rx
                .await
                .map_err(|_| anyhow!("authorization channel closed"))?;
            ensure_tool_call_authorization_not_interrupted(&outcome)?;
            Ok(outcome.option_id)
        })
    }

    /// Requests structured input from the user via an elicitation form and
    /// returns the raw response (accept with content, decline, or cancel).
    ///
    /// Unlike [`Self::prompt_for_decision`], which presents a fixed set of
    /// buttons, this renders a form from the provided JSON schema — so callers
    /// can offer free-text fields, single-select enums, and typed inputs. The
    /// session scope is attached by the connection layer.
    pub fn request_elicitation(
        &self,
        message: String,
        schema: acp_v2::ElicitationSchema,
        cx: &mut App,
    ) -> Task<Result<acp_v2::CreateElicitationResponse>> {
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        cx.spawn(async move |_cx| {
            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::Elicitation(ElicitationRequest {
                        tool_call_id,
                        message,
                        schema,
                        response: response_tx,
                    })))
            {
                log::error!("Failed to send elicitation request: {error}");
                return Err(anyhow!("Failed to send elicitation request: {error}"));
            }

            response_rx
                .await
                .map_err(|_| anyhow!("elicitation channel closed"))
        })
    }

    /// What the permission judge model is told about the project the tool
    /// action targets (ADR-F52): the worktree roots, so it can tell "inside the
    /// project" from "outside" it, and whether the user trusts the project.
    ///
    /// Read from the owning thread only once the authorization task is running:
    /// an MCP tool call authorizes itself from inside a `Thread` update, and
    /// reading the thread again there would panic. A stream with no thread
    /// (tests, streams not tied to a live thread) reports no roots and an
    /// untrusted project, which is the safe direction.
    fn permission_judge_project_context(
        thread: &Option<WeakEntity<Thread>>,
        cx: &App,
    ) -> (Vec<String>, bool) {
        let Some(thread) = thread.as_ref().and_then(|thread| thread.upgrade()) else {
            return (Vec::new(), false);
        };
        let project = thread.read(cx).project().clone();
        let project = project.read(cx);
        let worktree_roots = project
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned())
            .collect();
        let project_trusted =
            !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx);
        (worktree_roots, project_trusted)
    }

    /// Builds the recorder the judge writes its state through, for one tool
    /// call.
    fn permission_judge_recorder(&self) -> PermissionJudgeRecorder {
        PermissionJudgeRecorder {
            stream: self.stream.clone(),
            tool_call_id: self.tool_call_id.clone(),
            tool_use_id: self.tool_use_id.clone(),
            permission_judge: self.permission_judge.clone(),
            judge_model_id: RefCell::new(String::new()),
        }
    }

    /// Asks the permission judge model whether this tool action is safe
    /// (ADR-F52).
    ///
    /// Returns `Some(result)` when the call was decided without asking the
    /// user — either the judge approved it, or the user changed the settings
    /// mid-judgement into a definitive allow/deny — and `None` when the user
    /// has to be prompted after all. Anything short of an explicit `SAFE`
    /// (no model, an error, the 10-second timeout, an unparsable answer)
    /// returns `None`, so a judge that cannot answer costs a prompt rather
    /// than an unreviewed tool call.
    async fn run_permission_judge(
        recorder: &PermissionJudgeRecorder,
        judge_context: Option<PermissionJudgeContext>,
        thread: &Option<WeakEntity<Thread>>,
        check_settings: &dyn Fn(&App) -> ToolPermissionDecision,
        settings_rx: &mut watch::Receiver<()>,
        cx: &mut AsyncApp,
    ) -> Option<Result<()>> {
        let Some(mut judge_context) = judge_context else {
            recorder.record(
                acp_thread::PermissionJudgeState::Unsafe,
                i18n::tr(acp_thread::PERMISSION_JUDGE_NO_ARGUMENTS_REASON).to_string(),
                false,
            );
            return None;
        };

        // Both the worktree roots and the judge model are read here, inside the
        // task: an MCP tool call authorizes itself from inside a `Thread`
        // update, and reading the thread at that point would panic.
        let (worktree_roots, project_trusted) =
            cx.update(|cx| Self::permission_judge_project_context(thread, cx));
        judge_context.worktree_roots = worktree_roots;
        judge_context.project_trusted = project_trusted;

        let configured_model =
            cx.update(|cx| LanguageModelRegistry::read_global(cx).permission_judge_model(cx));
        if let Some(configured) = configured_model.as_ref() {
            recorder.set_judge_model_id(configured.id().0.to_string());
        }

        // A verdict this thread already gave for exactly the same question is
        // reused rather than paid for again (ADR-F52). With no model there is
        // nothing to remember or to reuse, and an input too large for the judge
        // to have been shown in full is deliberately not remembered either
        // (see [`PermissionJudgeCacheKey::new`]); both fall through to a fresh
        // judgement.
        let cache_key = configured_model.as_ref().and_then(|configured| {
            PermissionJudgeCacheKey::new(&judge_context, configured.id().0.to_string())
        });
        if let Some(cache_key) = cache_key.as_ref() {
            let remembered = recorder
                .permission_judge
                .borrow()
                .remembered_safe_reason(cache_key);
            if let Some(reason) = remembered {
                recorder.record(acp_thread::PermissionJudgeState::Safe, reason, true);
                return Some(Ok(()));
            }
        }

        // Armed only once the verdict can no longer come from memory: dropping
        // the task from here on (the user cancels the turn) must leave the card
        // saying the judgement was abandoned rather than still running.
        let mut in_progress = PermissionJudgeInProgress::arm(recorder);

        let mut judgement = std::pin::pin!(
            Self::permission_judge_verdict(configured_model, judge_context, cx.clone()).fuse()
        );
        let verdict = loop {
            let settings_changed = async {
                if settings_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            futures::select_biased! {
                verdict = judgement => break verdict,
                _ = settings_changed.fuse() => {
                    // The user changed the permission settings while the judge
                    // was thinking; the settings win and its answer is dropped.
                    let decision = cx.update(|cx| check_settings(cx));
                    let mut superseded = |reason: &str| {
                        in_progress.disarm();
                        recorder.record(
                            acp_thread::PermissionJudgeState::Superseded,
                            reason.to_string(),
                            false,
                        );
                    };
                    match decision {
                        ToolPermissionDecision::Allow => {
                            superseded(i18n::t!("The review was stopped because the settings changed"));
                            return Some(Ok(()));
                        }
                        ToolPermissionDecision::Deny(reason) => {
                            superseded(i18n::t!("The review was stopped because the settings changed"));
                            return Some(Err(anyhow!(reason)));
                        }
                        ToolPermissionDecision::Confirm => {
                            superseded(i18n::t!("The review was stopped because the settings changed"));
                            return None;
                        }
                        ToolPermissionDecision::Judge => continue,
                    }
                }
            }
        };
        in_progress.disarm();

        match verdict {
            PermissionJudgeVerdict::Safe { reason } => {
                if let Some(cache_key) = cache_key {
                    let permission_judge = recorder.permission_judge.clone();
                    let reason = reason.clone();
                    cx.update(|cx| {
                        ThreadPermissionJudge::remember_safe(
                            &permission_judge,
                            cache_key,
                            reason,
                            cx,
                        )
                    });
                }
                recorder.record(acp_thread::PermissionJudgeState::Safe, reason, false);
                Some(Ok(()))
            }
            PermissionJudgeVerdict::Unsafe { reason } => {
                recorder.record(acp_thread::PermissionJudgeState::Unsafe, reason, false);
                None
            }
        }
    }

    /// One non-conversational request to the judge model, bounded by
    /// [`PERMISSION_JUDGE_TIMEOUT`]. The audit line names the tool, the verdict,
    /// the model and how long it took, but never the input, which can carry
    /// secrets.
    async fn permission_judge_verdict(
        configured_model: Option<LanguageModel>,
        judge_context: PermissionJudgeContext,
        cx: AsyncApp,
    ) -> PermissionJudgeVerdict {
        let Some(model) = configured_model else {
            log::info!(
                "permission judge: tool={} verdict=UNSAFE model=<none> elapsed=0ms",
                judge_context.tool_name
            );
            return PermissionJudgeVerdict::Unsafe {
                reason: i18n::tr(PERMISSION_JUDGE_NO_MODEL_REASON).to_string(),
            };
        };
        let model_id = model.id().0.to_string();

        let request = LanguageModelRequest {
            intent: Some(CompletionIntent::PermissionJudge),
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![permission_judge_system_prompt().into()],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![build_permission_judge_prompt(&judge_context).into()],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            temperature: Some(0.0),
            ..Default::default()
        };

        let started_at = std::time::Instant::now();
        let mut completion =
            std::pin::pin!(stream_permission_judge_response(model, request, &cx).fuse());
        let mut timeout = std::pin::pin!(
            cx.background_executor()
                .timer(PERMISSION_JUDGE_TIMEOUT)
                .fuse()
        );
        let verdict = futures::select_biased! {
            response = completion => match response {
                Ok(response) => parse_permission_judge_response(&response),
                Err(error) => {
                    log::warn!("permission judge request failed: {error:#}");
                    PermissionJudgeVerdict::Unsafe {
                        reason: i18n::tr(PERMISSION_JUDGE_ERROR_REASON).to_string(),
                    }
                }
            },
            _ = timeout => PermissionJudgeVerdict::Unsafe {
                reason: i18n::tr(PERMISSION_JUDGE_TIMEOUT_REASON).to_string(),
            },
        };

        log::info!(
            "permission judge: tool={} verdict={} model={} elapsed={}ms",
            judge_context.tool_name,
            verdict.log_word(),
            model_id,
            started_at.elapsed().as_millis()
        );
        verdict
    }

    /// Prompts the user for authorization.
    ///
    /// When `check_settings` is `Some`, this gate is settings-driven: the
    /// settings are evaluated up-front (an Allow or Deny result resolves the
    /// task immediately without prompting), and while a prompt is pending a
    /// `SettingsStore` subscription watches for changes. A subsequent Allow
    /// or Deny dismisses the prompt UI and resolves the task without user
    /// interaction.
    ///
    /// When `check_settings` is `None`, the user is always prompted and
    /// settings changes are ignored. This suits prompts that aren't
    /// settings-driven (e.g. symlink-escape confirmations).
    fn run_authorization_loop(
        &self,
        title: String,
        options: acp_thread::PermissionOptions,
        context: Option<ToolPermissionContext>,
        check_settings: Option<Box<dyn Fn(&App) -> ToolPermissionDecision>>,
        judge_context: Option<PermissionJudgeContext>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        // Short-circuit when current settings yield a definitive answer.
        let mut needs_judge = false;
        if let Some(check) = check_settings.as_ref() {
            match check(cx) {
                ToolPermissionDecision::Allow => return Task::ready(Ok(())),
                ToolPermissionDecision::Deny(reason) => {
                    return Task::ready(Err(anyhow!(reason)));
                }
                ToolPermissionDecision::Confirm => {}
                ToolPermissionDecision::Judge => needs_judge = true,
            }
        }

        let card_meta = context
            .as_ref()
            .is_some_and(|context| context.network_unrestricted_for_thread)
            .then(|| {
                acp_thread::meta_with_sandbox_authorization(
                    acp_thread::SandboxAuthorizationDetails {
                        command: None,
                        network_hosts: Vec::new(),
                        network_all_hosts: true,
                        allow_fs_write_all: false,
                        write_paths: Vec::new(),
                        warn_windows_fs: false,
                        reason: i18n::t!("The network restriction is turned off for this thread")
                            .to_string(),
                        outside_sandbox_reason: None,
                    },
                )
            });
        let fs = self.fs.clone();
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let thread = self.thread.clone();
        let judge_recorder = needs_judge.then(|| self.permission_judge_recorder());
        let auto_resolution_outcomes = if check_settings.is_some() {
            match (
                auto_resolve_permission_outcome(&options, true),
                auto_resolve_permission_outcome(&options, false),
            ) {
                (Ok(allow), Ok(deny)) => Some((allow, deny)),
                (Err(error), _) | (_, Err(error)) => return Task::ready(Err(error)),
            }
        } else {
            None
        };
        cx.spawn(async move |cx| {
            // The settings watch is armed before the judge runs, so a settings
            // change during judgement is seen by the same `check_settings` path
            // that resolves a pending prompt.
            let (mut settings_tx, mut settings_rx) = watch::channel(());
            let _settings_subscription = check_settings.as_ref().map(|_| {
                cx.update(|cx| {
                    cx.observe_global::<SettingsStore>(move |_cx| {
                        settings_tx.send(()).ok();
                    })
                })
            });

            if let Some(judge_recorder) = judge_recorder.as_ref() {
                let Some(check) = check_settings.as_ref() else {
                    return Err(anyhow!(
                        "the permission judge can only run for a settings-driven authorization"
                    ));
                };
                if let Some(result) = Self::run_permission_judge(
                    judge_recorder,
                    judge_context,
                    &thread,
                    check.as_ref(),
                    &mut settings_rx,
                    cx,
                )
                .await
                {
                    return result;
                }
            }

            let (response_tx, mut response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(
                        ToolCallAuthorization {
                            tool_call: {
                                let tool_call =
                                    acp_v2::ToolCallUpdate::new(tool_call_id.clone()).title(title);
                                match card_meta {
                                    Some(card_meta) => tool_call.meta(card_meta),
                                    None => tool_call,
                                }
                            },
                            options,
                            response: response_tx,
                            context,
                            kind: acp_thread::AuthorizationKind::PermissionGrant,
                        },
                    )))
            {
                log::error!("Failed to send tool call authorization: {error}");
                return Err(anyhow!("Failed to send tool call authorization: {error}"));
            }

            let Some(check_settings) = check_settings else {
                let outcome = response_rx
                    .await
                    .map_err(|_| anyhow!("authorization channel closed"))?;
                ensure_tool_call_authorization_not_interrupted(&outcome)?;

                return Self::persist_permission_outcome(&outcome, fs, cx);
            };
            let Some((auto_allow_outcome, auto_deny_outcome)) = auto_resolution_outcomes else {
                return Err(anyhow!("missing auto-resolution outcomes"));
            };

            // Race the user's response against settings changes. On each
            // settings change, re-evaluate `check_settings`: if it now
            // yields a definitive Allow or Deny, resolve the prompt
            // without user interaction. Otherwise keep waiting on the
            // same prompt.
            loop {
                let settings_changed = async {
                    if settings_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                futures::select_biased! {
                    outcome = (&mut response_rx).fuse() => {
                        let outcome = outcome.map_err(|_| anyhow!("authorization channel closed"))?;
                        ensure_tool_call_authorization_not_interrupted(&outcome)?;
                        return Self::persist_permission_outcome(&outcome, fs.clone(), cx);
                    }
                    _ = settings_changed.fuse() => {
                        // On auto-resolve, we dismiss the prompt UI by
                        // resolving the tool call's `WaitingForConfirmation`
                        // status with an internal selected outcome. Dropping
                        // `response_rx` prevents the synthetic response from
                        // being delivered back into this loop.
                        match cx.update(|cx| check_settings(cx)) {
                            ToolPermissionDecision::Allow => {
                                drop(response_rx);
                                stream.resolve_tool_call_authorization(
                                    &tool_call_id,
                                    auto_allow_outcome.clone(),
                                );
                                return Ok(());
                            }
                            ToolPermissionDecision::Deny(reason) => {
                                drop(response_rx);
                                stream.resolve_tool_call_authorization(
                                    &tool_call_id,
                                    auto_deny_outcome.clone(),
                                );
                                return Err(anyhow!(reason));
                            }
                            // Switching into "AI が判定" while a prompt is up
                            // leaves the prompt up: re-judging on every edit of
                            // settings.json would be a burst of model calls, and
                            // the user is already looking at the decision.
                            ToolPermissionDecision::Confirm
                            | ToolPermissionDecision::Judge => continue,
                        }
                    }
                }
            }
        })
    }

    /// Interprets a `SelectedPermissionOutcome` and persists any settings changes.
    /// Returns `true` if the tool call should be allowed, `false` if denied.
    fn persist_permission_outcome(
        outcome: &acp_thread::SelectedPermissionOutcome,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) -> Result<()> {
        let option_id = outcome.option_id.0.as_ref();
        let err = || Err(anyhow!("Permission to run tool denied by user"));

        let always_permission = option_id
            .strip_prefix("always_allow:")
            .map(|tool| (tool, ToolPermissionMode::Allow))
            .or_else(|| {
                option_id
                    .strip_prefix("always_deny:")
                    .map(|tool| (tool, ToolPermissionMode::Deny))
            })
            .or_else(|| {
                option_id
                    .strip_prefix("always_allow_mcp:")
                    .map(|tool| (tool, ToolPermissionMode::Allow))
            })
            .or_else(|| {
                option_id
                    .strip_prefix("always_deny_mcp:")
                    .map(|tool| (tool, ToolPermissionMode::Deny))
            });

        if let Some((tool, mode)) = always_permission {
            let params = outcome.params.as_ref();
            Self::persist_always_permission(tool, mode, params, fs, cx);
            return if mode == ToolPermissionMode::Allow {
                Ok(())
            } else {
                err()
            };
        }

        // Handle simple "allow" / "deny" (once, no persistence)
        if option_id == "allow" || option_id == "deny" {
            debug_assert!(
                outcome.params.is_none(),
                "unexpected params for once-only permission"
            );
            return if option_id == "allow" { Ok(()) } else { err() };
        }

        debug_assert!(false, "unexpected permission option_id: {option_id}");

        err()
    }

    /// Persists an "always allow" or "always deny" permission, using sub_patterns
    /// from params when present.
    fn persist_always_permission(
        tool: &str,
        mode: ToolPermissionMode,
        params: Option<&acp_thread::SelectedPermissionParams>,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) {
        let Some(fs) = fs else {
            return;
        };

        match params {
            Some(acp_thread::SelectedPermissionParams::Terminal {
                patterns: sub_patterns,
            }) => {
                debug_assert!(
                    !sub_patterns.is_empty(),
                    "empty sub_patterns for tool {tool} — callers should pass None instead"
                );
                let tool = tool.to_string();
                let sub_patterns = sub_patterns.clone();
                cx.update(|cx| {
                    update_settings_file(fs, cx, move |settings, _| {
                        let agent = settings.agent.get_or_insert_default();
                        for pattern in sub_patterns {
                            match mode {
                                ToolPermissionMode::Allow => {
                                    agent.add_tool_allow_pattern(&tool, pattern);
                                }
                                ToolPermissionMode::Deny => {
                                    agent.add_tool_deny_pattern(&tool, pattern);
                                }
                                // If there's no matching pattern this will
                                // default to confirm (or to the judge), so
                                // falling through is fine here. An "always"
                                // choice never writes a judged default: the
                                // user already made the call themselves.
                                ToolPermissionMode::Confirm | ToolPermissionMode::Auto => (),
                            }
                        }
                    });
                });
            }
            None => {
                let tool = tool.to_string();
                cx.update(|cx| {
                    update_settings_file(fs, cx, move |settings, _| {
                        settings
                            .agent
                            .get_or_insert_default()
                            .set_tool_default_permission(&tool, mode);
                    });
                });
            }
        }
    }
}

/// The sandbox permissions of `thread`'s commands and fetches (ADR-F96 stage
/// 2), or the settings' where there is no live thread.
fn thread_sandbox_permissions(
    thread: &Option<WeakEntity<Thread>>,
    cx: &App,
) -> agent_settings::SandboxPermissions {
    match thread.as_ref().and_then(|thread| thread.upgrade()) {
        Some(thread) => thread.read(cx).sandbox_permissions(cx),
        None => AgentSettings::get_global(cx).sandbox_permissions.clone(),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub struct ToolCallEventStreamReceiver(mpsc::UnboundedReceiver<Result<ThreadEvent>>);

#[cfg(any(test, feature = "test-support"))]
impl ToolCallEventStreamReceiver {
    /// Panics if any event delivered so far is a permission card. The other
    /// events (field updates, diffs) are expected and skipped, so a test can
    /// assert that a tool ran without asking.
    #[track_caller]
    pub fn expect_no_authorization(&mut self) {
        while let Ok(event) = self.0.try_recv() {
            if let Ok(ThreadEvent::ToolCallAuthorization(authorization)) = event {
                panic!("確認カードが出た: {:?}", authorization.tool_call.title);
            }
        }
    }

    pub async fn expect_authorization(&mut self) -> ToolCallAuthorization {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallAuthorization(auth))) = event {
            auth
        } else {
            panic!("Expected ToolCallAuthorization but got: {:?}", event);
        }
    }

    pub async fn expect_elicitation(&mut self) -> ElicitationRequest {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::Elicitation(request))) = event {
            request
        } else {
            panic!("Expected Elicitation but got: {:?}", event);
        }
    }

    pub async fn expect_update_fields(&mut self) -> acp_v2::ToolCallUpdate {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))) = event
        {
            update
        } else {
            panic!("Expected update fields but got: {:?}", event);
        }
    }

    /// The permission judge state recorded on the tool call (ADR-F52).
    pub async fn expect_permission_judge(&mut self) -> acp_thread::PermissionJudgeDetails {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))) =
            &event
            && let Some(details) =
                acp_thread::permission_judge_from_meta(&update.meta.clone().take())
        {
            return details;
        }
        panic!("Expected a permission judge update but got: {:?}", event);
    }

    /// The next permission judge update, if one is already queued. Used to
    /// assert that no *further* update follows a verdict.
    pub fn try_next_permission_judge(&mut self) -> Option<acp_thread::PermissionJudgeDetails> {
        while let Ok(event) = self.0.try_recv() {
            if let Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update))) = &event
                && let Some(details) =
                    acp_thread::permission_judge_from_meta(&update.meta.clone().take())
            {
                return Some(details);
            }
        }
        None
    }

    pub async fn expect_authorization_resolved(
        &mut self,
    ) -> (acp_v2::ToolCallId, acp_thread::SelectedPermissionOutcome) {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallAuthorizationResolved {
            tool_call_id,
            outcome,
        })) = event
        {
            (tool_call_id, outcome)
        } else {
            panic!("Expected authorization resolved but got: {:?}", event);
        }
    }

    pub async fn expect_diff(&mut self) -> Entity<acp_thread::Diff> {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::UpdateDiff(
            update,
        )))) = event
        {
            update.diff
        } else {
            panic!("Expected diff but got: {:?}", event);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::Deref for ToolCallEventStreamReceiver {
    type Target = mpsc::UnboundedReceiver<Result<ThreadEvent>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::DerefMut for ToolCallEventStreamReceiver {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<&str> for UserMessageContent {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl From<String> for UserMessageContent {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl UserMessageContent {
    pub fn validate_content_block(value: &acp_v2::ContentBlock) -> Result<()> {
        match value {
            acp_v2::ContentBlock::Text(_)
            | acp_v2::ContentBlock::Image(_)
            | acp_v2::ContentBlock::Audio(_)
            | acp_v2::ContentBlock::ResourceLink(_) => Ok(()),
            acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(_)
                | acp_v2::EmbeddedResourceResource::BlobResourceContents(_) => Ok(()),
                _ => anyhow::bail!("Native agent does not support this embedded resource variant"),
            },
            _ => anyhow::bail!("Native agent does not support this content block variant"),
        }
    }

    pub fn from_content_block(value: acp_v2::ContentBlock, path_style: PathStyle) -> Result<Self> {
        Ok(match value {
            acp_v2::ContentBlock::Text(text_content) => Self::Text(text_content.text),
            acp_v2::ContentBlock::Image(image_content) => Self::Image(LanguageModelImage {
                source: image_content.data.into(),
            }),
            acp_v2::ContentBlock::Audio(_) => {
                // TODO
                Self::Text("[audio]".to_string())
            }
            acp_v2::ContentBlock::ResourceLink(resource_link) => {
                match MentionUri::parse(&resource_link.uri, path_style) {
                    Ok(uri) => Self::Mention {
                        uri,
                        content: SharedString::default(),
                    },
                    Err(err) => {
                        log::error!("Failed to parse mention link: {}", err);
                        Self::Text(format!("[{}]({})", resource_link.name, resource_link.uri))
                    }
                }
            }
            acp_v2::ContentBlock::Resource(resource) => match resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => {
                    match MentionUri::parse(&resource.uri, path_style) {
                        Ok(uri) => Self::Mention {
                            uri,
                            content: resource.text.into(),
                        },
                        Err(err) => {
                            log::error!("Failed to parse mention link: {}", err);
                            Self::Text(
                                MarkdownCodeBlock {
                                    tag: &resource.uri,
                                    text: &resource.text,
                                }
                                .to_string(),
                            )
                        }
                    }
                }
                acp_v2::EmbeddedResourceResource::BlobResourceContents(_) => {
                    // TODO
                    Self::Text("[blob]".to_string())
                }
                _ => anyhow::bail!("Native agent does not support this embedded resource variant"),
            },
            _ => anyhow::bail!("Native agent does not support this content block variant"),
        })
    }
}

impl From<UserMessageContent> for acp_v2::ContentBlock {
    fn from(content: UserMessageContent) -> Self {
        match content {
            UserMessageContent::Text(text) => text.into(),
            UserMessageContent::Image(image) => {
                acp_v2::ContentBlock::Image(acp_v2::ImageContent::new(image.source, "image/png"))
            }
            UserMessageContent::Mention { uri, content } => {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(content, uri.to_uri().to_string()),
                    ),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::test_tools::EchoTool;
    use agent_client_protocol::schema::MaybeUndefined;
    use gpui::TestAppContext;
    use language_model::fake_provider::FakeLanguageModelProvider;
    use language_model::{LanguageModelProviderName, LanguageModelToolUseId};
    use serde_json::json;
    use settings::LanguageModelProviderSetting;
    use std::sync::Arc;

    #[gpui::test]
    async fn test_tool_call_events_preserve_opaque_id_storage(cx: &mut TestAppContext) {
        let storage: Arc<str> = Arc::from("  call/雪:\"quoted\"\\opaque  ");
        let tool_call_id = acp_v2::ToolCallId::new(storage.clone());
        let (sender, mut receiver) = mpsc::unbounded();
        let stream = ThreadEventStream::new(sender);

        stream.send_tool_call(
            &tool_call_id,
            "test_tool",
            "Test tool".into(),
            acp_v2::ToolKind::Unknown("_native".into()),
            json!(null),
        );
        let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call)) = receiver
            .next()
            .await
            .expect("tool call event exists")
            .expect("tool call event succeeded")
        else {
            panic!("expected native tool call payload");
        };
        assert_eq!(tool_call.tool_call_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&tool_call.tool_call_id.0, &storage));
        assert_eq!(tool_call.title, MaybeUndefined::Value("Test tool".into()));
        assert_eq!(tool_call.name, MaybeUndefined::Value("test_tool".into()));
        assert_eq!(
            tool_call.kind,
            MaybeUndefined::Value(acp_v2::ToolKind::Unknown("_native".into()))
        );
        assert_eq!(
            tool_call.status,
            MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending)
        );
        assert_eq!(tool_call.raw_input, MaybeUndefined::Value(json!(null)));
        assert!(tool_call.raw_output.is_undefined());
        assert!(tool_call.content.is_undefined());
        assert!(tool_call.locations.is_undefined());
        assert!(tool_call.meta.is_undefined());

        stream.update_tool_call_fields(&tool_call_id, |update| update);
        let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) = receiver
            .next()
            .await
            .expect("update event exists")
            .expect("update event succeeded")
        else {
            panic!("expected native tool call update payload");
        };
        assert_eq!(update.tool_call_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&update.tool_call_id.0, &storage));
        assert!(update.title.is_undefined());
        assert!(update.name.is_undefined());
        assert!(update.kind.is_undefined());
        assert!(update.status.is_undefined());
        assert!(update.content.is_undefined());
        assert!(update.locations.is_undefined());
        assert!(update.raw_input.is_undefined());
        assert!(update.raw_output.is_undefined());
        assert!(update.meta.is_undefined());

        let (_cancellation_tx, cancellation_rx) = watch::channel(false);
        let tool_stream = ToolCallEventStream::new(
            "provider_id".into(),
            tool_call_id.clone(),
            stream.clone(),
            None,
            cancellation_rx,
            Rc::default(),
            Rc::default(),
            None,
        );
        let authorize = cx.update(|cx| {
            tool_stream.authorize_always_prompt(
                "Confirm tool",
                ToolPermissionContext::new("test_tool", vec![]),
                cx,
            )
        });
        let ThreadEvent::ToolCallAuthorization(authorization) = receiver
            .next()
            .await
            .expect("authorization exists")
            .expect("authorization succeeded")
        else {
            panic!("expected native authorization payload");
        };
        assert!(Arc::ptr_eq(
            &authorization.tool_call.tool_call_id.0,
            &storage
        ));
        assert_eq!(
            authorization.tool_call.title,
            MaybeUndefined::Value("Confirm tool".into())
        );
        assert!(authorization.tool_call.content.is_undefined());
        assert_eq!(
            authorization.kind,
            acp_thread::AuthorizationKind::PermissionGrant
        );
        assert!(
            authorization
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ))
                .is_ok()
        );
        authorize.await.expect("once-only approval succeeds");

        stream.resolve_tool_call_authorization(
            &tool_call_id,
            acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
        );
        let ThreadEvent::ToolCallAuthorizationResolved { tool_call_id, .. } = receiver
            .next()
            .await
            .expect("authorization resolution exists")
            .expect("authorization resolution succeeded")
        else {
            panic!("expected shared authorization resolution");
        };
        assert_eq!(tool_call_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&tool_call_id.0, &storage));
    }

    #[gpui::test]
    async fn test_native_tool_updates_preserve_source_fields() {
        let (stream, mut receiver) = ToolCallEventStream::test();
        let meta = acp_v2::Meta::from_iter([("extension".into(), json!({"opaque": null}))]);
        let content = vec![acp_v2::ToolCallContent::Content(Box::new(
            acp_v2::Content::new(acp_v2::ContentBlock::Image(
                acp_v2::ImageContent::new("image payload", "image/png").meta(meta.clone()),
            ))
            .meta(meta.clone()),
        ))];
        let locations = vec![
            acp_v2::ToolCallLocation::new(PathBuf::from("/repo/雪.rs"))
                .line(7)
                .meta(meta.clone()),
        ];
        stream.update_fields(|update| {
            update
                .kind(acp_v2::ToolKind::Unknown("_native".into()))
                .status(acp_v2::ToolCallStatus::Other("_paused".into()))
                .content(content.clone())
                .locations(locations.clone())
                .raw_input(json!(null))
                .raw_output(json!(null))
                .meta(meta.clone())
        });
        let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) = receiver
            .next()
            .await
            .expect("native update exists")
            .expect("native update succeeded")
        else {
            panic!("expected native tool call update");
        };
        assert!(Arc::ptr_eq(
            &update.tool_call_id.0,
            &stream.tool_call_id().0
        ));
        assert_eq!(
            update.kind,
            MaybeUndefined::Value(acp_v2::ToolKind::Unknown("_native".into()))
        );
        assert_eq!(
            update.status,
            MaybeUndefined::Value(acp_v2::ToolCallStatus::Other("_paused".into()))
        );
        assert_eq!(update.content, MaybeUndefined::Value(content));
        assert_eq!(update.locations, MaybeUndefined::Value(locations));
        assert_eq!(update.raw_input, MaybeUndefined::Value(json!(null)));
        assert_eq!(update.raw_output, MaybeUndefined::Value(json!(null)));
        assert_eq!(update.meta, MaybeUndefined::Value(meta));
        assert!(update.title.is_undefined());

        stream.update_fields(|update| update.meta(MaybeUndefined::Null));
        assert!(receiver.expect_update_fields().await.meta.is_null());

        stream.update_fields(|_| acp_v2::ToolCallUpdate::new("another_tool_call"));
        let update = receiver.expect_update_fields().await;
        assert_eq!(update.tool_call_id, *stream.tool_call_id());
        assert!(update.meta.is_undefined());
    }

    #[gpui::test]
    async fn test_native_decision_prompt_preserves_action_choice_and_interruption(
        cx: &mut TestAppContext,
    ) {
        let (stream, mut receiver) = ToolCallEventStream::test();
        for option_id in ["discard", FOLLOW_UP_PERMISSION_DENIED_OPTION_ID] {
            let decision = cx.update(|cx| {
                stream.prompt_for_decision(
                    None,
                    Some("Choose an action".into()),
                    vec![acp_v2::PermissionOption::new(
                        acp_v2::PermissionOptionId::new("discard"),
                        "Discard",
                        acp_v2::PermissionOptionKind::RejectOnce,
                    )],
                    cx,
                )
            });
            let authorization = receiver.expect_authorization().await;
            assert!(Arc::ptr_eq(
                &authorization.tool_call.tool_call_id.0,
                &stream.tool_call_id().0
            ));
            assert!(authorization.tool_call.title.is_undefined());
            assert!(authorization.tool_call.status.is_undefined());
            assert_eq!(
                authorization.tool_call.content,
                MaybeUndefined::Value(vec![acp_v2::ToolCallContent::from("Choose an action")])
            );
            assert_eq!(
                authorization.kind,
                acp_thread::AuthorizationKind::ActionChoice
            );
            assert!(
                authorization
                    .response
                    .send(acp_thread::SelectedPermissionOutcome::new(
                        acp_v2::PermissionOptionId::new(option_id),
                        acp_v2::PermissionOptionKind::RejectOnce,
                    ))
                    .is_ok()
            );
            let result = decision.await;
            if option_id == FOLLOW_UP_PERMISSION_DENIED_OPTION_ID {
                assert_eq!(
                    result
                        .expect_err("follow-up interrupts decision")
                        .to_string(),
                    TOOL_CALL_INTERRUPTED_BY_FOLLOW_UP_MESSAGE
                );
            } else {
                assert_eq!(
                    result
                        .expect("action choice is not a permission denial")
                        .0
                        .as_ref(),
                    "discard"
                );
            }
        }
    }

    #[test]
    fn compaction_capacity_respects_prompt_and_combined_limits() {
        assert_eq!(
            compaction_input_capacity(90_000, Some(200_000), Some(16_384)),
            90_000
        );
        assert_eq!(
            compaction_input_capacity(128_000, Some(128_000), Some(64_000)),
            64_000
        );
        assert_eq!(
            compaction_input_capacity(90_000, None, Some(64_000)),
            90_000
        );
        assert_eq!(
            compaction_input_capacity(2_000, Some(2_000), Some(3_000)),
            0
        );
        assert_eq!(
            compaction_input_capacity(128_000, Some(128_000), None),
            128_000
        );
    }

    async fn setup_thread_for_test(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Thread>,
        ThreadEventStream,
        Arc<FakeLanguageModelProvider>,
    ) {
        let fake = cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);

            LanguageModelRegistry::test(cx)
        });

        let fs = fs::FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs.clone(), [], cx).await;
        let thread = cx.update(|cx| new_thread_for_test(project, cx));

        let (event_tx, _event_rx) = mpsc::unbounded();
        let event_stream = ThreadEventStream::new(event_tx);

        (thread, event_stream, fake)
    }

    fn new_thread_for_test(project: Entity<Project>, cx: &mut App) -> Entity<Thread> {
        let project_context = cx.new(|_cx| prompt_store::ProjectContext::default());
        let context_server_store = project.read(cx).context_server_store();
        let context_server_registry =
            cx.new(|cx| ContextServerRegistry::new(context_server_store, cx));
        cx.new(|cx| {
            Thread::new(
                project,
                project_context,
                context_server_registry,
                Templates::new(),
                None,
                cx,
            )
        })
    }

    fn set_auto_compact_settings(cx: &mut App, auto_compact: agent_settings::AutoCompactSettings) {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.auto_compact = auto_compact;
        AgentSettings::override_global(settings, cx);
    }

    fn insert_request_token_usage(
        thread: &mut Thread,
        user_message_id: ClientUserMessageId,
        usage: TokenUsage,
    ) {
        thread.request_token_usage.insert(user_message_id, usage);
        thread.context_usage =
            context_usage_from_history(&thread.messages, &thread.request_token_usage);
    }

    fn enable_echo_tool(thread: &Entity<Thread>, cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            for profile in settings.profiles.values_mut() {
                profile
                    .tools
                    .insert(EchoTool::NAME.to_string().into(), true);
            }
            AgentSettings::override_global(settings, cx);
            thread.update(cx, |thread, _| thread.add_tool(EchoTool));
        });
    }

    fn finish_tool_round(
        fake: &FakeLanguageModelProvider,
        model: &LanguageModel,
        input_tokens: Option<u64>,
        cx: &mut TestAppContext,
    ) {
        if let Some(input_tokens) = input_tokens {
            fake.send_last_event(
                model,
                LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                    input_tokens,
                    ..Default::default()
                }),
            );
        }
        fake.send_last_event(
            model,
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id: "echo".into(),
                name: EchoTool::NAME.into(),
                raw_input: r#"{"text":"tool output"}"#.to_string(),
                input: language_model::LanguageModelToolUseInput::Json(
                    json!({"text": "tool output"}),
                ),
                is_input_complete: true,
                thought_signature: None,
            }),
        );
        fake.end_last(model);
        cx.run_until_parked();
    }

    fn finish_compaction(
        fake: &FakeLanguageModelProvider,
        model: &LanguageModel,
        summary: &str,
        cx: &mut TestAppContext,
    ) {
        assert_eq!(
            last_pending_intent(fake),
            Some(CompletionIntent::ThreadContextSummarization)
        );
        fake.send_last_text(model, summary);
        fake.end_last(model);
        cx.run_until_parked();
    }

    fn last_pending_intent(fake: &FakeLanguageModelProvider) -> Option<CompletionIntent> {
        fake.pending_completions()
            .last()
            .and_then(|request| request.intent)
    }

    fn fail_transiently_and_retry(
        fake: &FakeLanguageModelProvider,
        model: &LanguageModel,
        cx: &mut TestAppContext,
    ) {
        let retry_after = Duration::from_secs(3);
        fake.send_last_error(
            model,
            LanguageModelCompletionError::from_http_status(
                LanguageModelProviderName::new("test"),
                http_client::StatusCode::SERVICE_UNAVAILABLE,
                "overloaded".to_string(),
                Some(retry_after),
            ),
        );
        fake.end_last(model);
        cx.run_until_parked();
        cx.executor()
            .advance_clock(crate::maximum_retry_delay_with_jitter(retry_after));
        cx.run_until_parked();
    }

    async fn start_turn_and_compact(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Thread>,
        Arc<FakeLanguageModelProvider>,
        LanguageModel,
        mpsc::UnboundedReceiver<Result<ThreadEvent>>,
    ) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        enable_echo_tool(&thread, cx);

        let events = thread
            .update(cx, |thread, cx| {
                thread.send(ClientUserMessageId::new(), vec!["prompt"], cx)
            })
            .unwrap();
        cx.run_until_parked();

        finish_tool_round(&fake, &model, Some(900_000), cx);
        finish_compaction(&fake, &model, "summary", cx);
        (thread, fake, model, events)
    }

    fn set_registry_compaction_model(cx: &mut App, model: Option<LanguageModel>) {
        LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
            registry.set_compaction_model(model, cx);
        });
    }

    #[test]
    fn test_reduced_attachments_keep_the_context_tags() {
        let file_path = if cfg!(windows) {
            "C:\\project\\big.rs"
        } else {
            "/project/big.rs"
        };
        let file_uri = MentionUri::File {
            abs_path: file_path.into(),
        };
        let outline = "# `big.rs` (900 lines, 40.0 KB). Its full content was not attached.\n\
                       fn main [L1-20]\n";
        let diff_uri = MentionUri::GitDiff {
            base_ref: "main".into(),
        };
        let diff_summary = "Changes since the merge base with `main`: 1 file changed, +1 -0.\n\n\
                            | File | + | - |\n| --- | ---: | ---: |\n| `big.rs` | 1 | 0 |\n";
        let message = UserMessage {
            id: ClientUserMessageId::new(),
            content: vec![
                UserMessageContent::Text("Look at ".into()),
                UserMessageContent::from_content_block(
                    acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                        acp_v2::EmbeddedResourceResource::TextResourceContents(
                            acp_v2::TextResourceContents::new(
                                outline,
                                file_uri.to_uri().to_string(),
                            ),
                        ),
                    )),
                    PathStyle::local(),
                )
                .expect("a text resource is a valid user message"),
                UserMessageContent::from_content_block(
                    acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                        acp_v2::EmbeddedResourceResource::TextResourceContents(
                            acp_v2::TextResourceContents::new(
                                diff_summary,
                                diff_uri.to_uri().to_string(),
                            ),
                        ),
                    )),
                    PathStyle::local(),
                )
                .expect("a text resource is a valid user message"),
            ]
            .into(),
        };

        let request = message.to_request();
        let context = request
            .content
            .iter()
            .filter_map(|content| match content {
                language_model::MessageContent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        let files_start = context.find("<files>").expect("a <files> section");
        let files_end = context
            .find("</files>")
            .expect("the <files> section is closed");
        assert!(
            context[files_start..files_end].contains("Its full content was not attached."),
            "{context}"
        );
        let diffs_start = context.find("<diffs>").expect("a <diffs> section");
        let diffs_end = context
            .find("</diffs>")
            .expect("the <diffs> section is closed");
        assert!(
            context[diffs_start..diffs_end].contains("Branch diff against main:"),
            "{context}"
        );
        assert!(
            context[diffs_start..diffs_end].contains("| `big.rs` | 1 | 0 |"),
            "{context}"
        );
        assert!(context.contains("<context>\n"), "{context}");
        assert!(context.ends_with("</context>"), "{context}");
    }

    #[test]
    fn test_summary_compaction_renders_for_request_and_markdown() {
        let message = Message::Compaction(CompactionInfo::Summary("Older context".into()));

        assert_eq!(message.role(), Role::User);
        assert_eq!(
            message.to_markdown(),
            "## Context Compaction (Completed)\n\nOlder context\n\n"
        );

        let request_messages = message.to_request();
        assert_eq!(request_messages.len(), 1);
        assert_eq!(request_messages[0].role, Role::User);
        assert!(!request_messages[0].cache);
        assert_eq!(request_messages[0].reasoning_details, None);
        assert_eq!(request_messages[0].content.len(), 1);
        let language_model::MessageContent::Text(text) = &request_messages[0].content[0] else {
            panic!("expected text summary context");
        };
        assert_eq!(
            text.as_str(),
            "The previous conversation was compacted. Use this summary as context:\n\nOlder context"
        );
    }

    fn user_text_message(id: ClientUserMessageId, text: &str) -> Arc<Message> {
        Arc::new(Message::User(UserMessage {
            id,
            content: vec![UserMessageContent::Text(text.to_string())].into(),
        }))
    }

    fn agent_text_message(text: &str) -> Arc<Message> {
        Arc::new(Message::Agent(AgentMessage {
            content: vec![AgentMessageContent::Text(text.to_string())],
            ..Default::default()
        }))
    }

    fn summary_compaction(summary: &str) -> Arc<Message> {
        Arc::new(Message::Compaction(CompactionInfo::Summary(summary.into())))
    }

    fn summary_request_text(summary: &str) -> String {
        format!(
            "The previous conversation was compacted. Use this summary as context:\n\n{summary}"
        )
    }

    fn request_texts_after_system(messages: &[LanguageModelRequestMessage]) -> Vec<String> {
        messages
            .iter()
            .skip(1)
            .map(LanguageModelRequestMessage::string_contents)
            .collect()
    }

    fn request_texts(messages: &[LanguageModelRequestMessage]) -> Vec<String> {
        messages
            .iter()
            .map(LanguageModelRequestMessage::string_contents)
            .collect()
    }

    #[test]
    fn test_subagent_partial_output_filters_non_text() {
        let tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("tool"),
            name: Arc::from("echo"),
            raw_input: "{}".to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        };
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_use.id.clone(),
            tool_name: tool_use.name.clone(),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from(
                "tool result",
            ))],
            output: Some(json!("raw tool result")),
            loaded_tools: Vec::new(),
        };
        let messages = [
            user_text_message(ClientUserMessageId::new(), "old task"),
            agent_text_message("old output"),
            user_text_message(ClientUserMessageId::new(), "current task"),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![
                    AgentMessageContent::Text("first".to_string()),
                    AgentMessageContent::Thinking {
                        text: "hidden thinking".to_string(),
                        signature: None,
                    },
                    AgentMessageContent::Text(" part".to_string()),
                    AgentMessageContent::RedactedThinking("redacted thinking".to_string()),
                ],
                ..AgentMessage::default()
            })),
            Arc::new(Message::Resume),
            summary_compaction("compaction summary"),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![AgentMessageContent::ToolUse(tool_use)],
                tool_results: IndexMap::from_iter([(tool_result.tool_use_id.clone(), tool_result)]),
                ..AgentMessage::default()
            })),
            agent_text_message(""),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![AgentMessageContent::Thinking {
                    text: "more thinking".to_string(),
                    signature: None,
                }],
                ..AgentMessage::default()
            })),
            agent_text_message("second part"),
        ];
        let pending_message = AgentMessage {
            content: vec![
                AgentMessageContent::Text("pending".to_string()),
                AgentMessageContent::Thinking {
                    text: "pending thinking".to_string(),
                    signature: None,
                },
                AgentMessageContent::Text(" part".to_string()),
            ],
            ..AgentMessage::default()
        };

        assert_eq!(
            subagent_partial_output_from_messages(&messages, Some(&pending_message)),
            "first part\n\nsecond part\n\npending part"
        );
        assert_eq!(subagent_partial_output_from_messages(&[], None), "");
        assert_eq!(
            subagent_partial_output_from_messages(&[], Some(&pending_message)),
            ""
        );
        let mut messages = messages.to_vec();
        messages.push(user_text_message(ClientUserMessageId::new(), "next task"));
        assert_eq!(subagent_partial_output_from_messages(&messages, None), "");
    }

    #[test]
    fn test_subagent_partial_output_bounds_messages_and_unicode_characters() {
        let first = "🦀".repeat(4096);
        let second_prefix = "🚀".repeat(2048);
        let second_suffix = "🦀".repeat(2048);
        let third_prefix = "🌍".repeat(4095);
        let messages = [
            user_text_message(ClientUserMessageId::new(), "current task"),
            agent_text_message("discarded message"),
            agent_text_message(&format!("discarded prefix{first}")),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![
                    AgentMessageContent::Text(format!("discarded prefix{second_prefix}")),
                    AgentMessageContent::Thinking {
                        text: "hidden thinking".to_string(),
                        signature: None,
                    },
                    AgentMessageContent::Text(second_suffix.clone()),
                ],
                ..AgentMessage::default()
            })),
        ];
        let pending_message = AgentMessage {
            content: vec![
                AgentMessageContent::Text(format!("discarded prefix{third_prefix}")),
                AgentMessageContent::Thinking {
                    text: "pending thinking".to_string(),
                    signature: None,
                },
                AgentMessageContent::Text("🦀".to_string()),
            ],
            ..AgentMessage::default()
        };

        let output = subagent_partial_output_from_messages(&messages, Some(&pending_message));
        assert_eq!(
            output,
            format!("{first}\n\n{second_prefix}{second_suffix}\n\n{third_prefix}🦀")
        );
        assert_eq!(output.chars().count(), 12_292);
        assert_eq!(output.len(), 49_156);
    }

    #[gpui::test]
    async fn test_thread_summary_request_uses_compacted_history(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_id = thread.read_with(cx, |thread, _| thread.id().to_string());
        let summary_model = fake.model("summary");

        let summary_task = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_summarization_model(Some(summary_model.clone()), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                thread.messages.push(summary_compaction("first summary"));
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "between user",
                ));
                thread
                    .messages
                    .push(agent_text_message("between assistant"));
                thread.messages.push(summary_compaction("latest summary"));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "after user"));
                thread.messages.push(agent_text_message("after assistant"));

                thread.summary(cx)
            })
        });
        cx.run_until_parked();

        let summary_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            summary_request.thread_id.as_deref(),
            Some(thread_id.as_str())
        );
        assert_eq!(
            summary_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        assert_eq!(
            request_texts(&summary_request.messages),
            vec![
                "old user".to_string(),
                "between user".to_string(),
                summary_request_text("latest summary"),
                "after user".to_string(),
                "after assistant".to_string(),
                SUMMARIZE_THREAD_DETAILED_PROMPT.to_string(),
            ]
        );

        fake.send_text(&summary_model, &summary_request, "thread summary");
        fake.end_stream(&summary_model, &summary_request);
        assert_eq!(summary_task.await.as_deref(), Some("thread summary"));
    }

    #[test]
    fn test_thread_title_request_uses_compacted_history() {
        let messages = vec![
            user_text_message(ClientUserMessageId::new(), "old user"),
            agent_text_message("old assistant"),
            summary_compaction("first summary"),
            user_text_message(ClientUserMessageId::new(), "between user"),
            agent_text_message("between assistant"),
            summary_compaction("latest summary"),
            user_text_message(ClientUserMessageId::new(), "after user"),
            agent_text_message("after assistant"),
        ];

        let request =
            build_thread_title_request(&acp_v2::SessionId::new("thread-id"), &messages, Some(0.2));

        assert_eq!(request.thread_id.as_deref(), Some("thread-id"));
        assert_eq!(request.intent, Some(CompletionIntent::ThreadSummarization));
        assert_eq!(request.temperature, Some(0.2));
        assert_eq!(
            request_texts(&request.messages),
            vec![
                "old user".to_string(),
                "between user".to_string(),
                summary_request_text("latest summary"),
                "after user".to_string(),
                "after assistant".to_string(),
                SUMMARIZE_THREAD_PROMPT.to_string(),
            ]
        );
    }

    #[gpui::test]
    async fn test_compaction_threshold_uses_percentage_setting(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "below limit"));
                thread.messages.push(agent_text_message("answer"));
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 899_999,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 900_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(2));
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_accounts_for_max_output_tokens(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| model.max_output_tokens = Some(32_000));
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    user_message_id.clone(),
                    "near input limit",
                ));
                thread.messages.push(agent_text_message("answer"));
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 871_199,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 871_200,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(2));

                set_auto_compact_settings(
                    cx,
                    agent_settings::AutoCompactSettings {
                        enabled: true,
                        threshold: AutoCompactThreshold::TokensRemaining(20_000),
                    },
                );
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 948_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 948_001,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(2));
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_respects_independent_input_limit(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            model.max_token_count = 200_000;
            model.max_input_tokens = 90_000;
            model.max_output_tokens = Some(16_384);
        });
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: true,
                    threshold: AutoCompactThreshold::Percentage(0.9),
                },
            );
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    user_message_id.clone(),
                    "near the independent input limit",
                ));
                thread.messages.push(agent_text_message("answer"));
                for (input_tokens, expected_target) in [(80_999, None), (81_000, Some(2))] {
                    insert_request_token_usage(
                        thread,
                        user_message_id.clone(),
                        language_model::TokenUsage {
                            input_tokens,
                            ..Default::default()
                        },
                    );

                    assert_eq!(thread.compaction_message_target_ix(cx), expected_target);
                    assert_eq!(thread.input_token_capacity(), Some(90_000));
                    assert_eq!(
                        thread.latest_token_usage().unwrap().max_tokens,
                        Some(200_000)
                    );
                }
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_respects_enabled_setting(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: false,
                    threshold: AutoCompactThreshold::Percentage(0.9),
                },
            );
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "near limit"));
                thread.messages.push(agent_text_message("answer"));
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 960_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_respects_token_settings(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: true,
                    threshold: AutoCompactThreshold::TokensUsed(100_000),
                },
            );
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    user_message_id.clone(),
                    "fixed token limit",
                ));
                thread.messages.push(agent_text_message("answer"));
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 99_999,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 100_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(2));

                set_auto_compact_settings(
                    cx,
                    agent_settings::AutoCompactSettings {
                        enabled: true,
                        threshold: AutoCompactThreshold::TokensRemaining(20_000),
                    },
                );
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 980_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 980_001,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(2));
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_unavailable_for_small_context_window(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        // A context window below the minimum disables auto-compaction.
        let model = fake.update_model("fake", |model| {
            model.max_token_count = agent_settings::DEFAULT_AUTO_COMPACT_MIN_CONTEXT_WINDOW - 1;
            model.max_input_tokens = agent_settings::DEFAULT_AUTO_COMPACT_MIN_CONTEXT_WINDOW - 1;
        });
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "near limit"));
                thread.messages.push(agent_text_message("answer"));
                insert_request_token_usage(
                    thread,
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: u64::MAX,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_inserts_before_new_user_and_requests_compacted_window(
        cx: &mut TestAppContext,
    ) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let old_user_message_id = ClientUserMessageId::new();
        let new_user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(old_user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                insert_request_token_usage(
                    thread,
                    old_user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 960_000,
                        ..Default::default()
                    },
                );
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(new_user_message_id, vec!["new prompt"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        let compaction_texts = request_texts_after_system(&compaction_request.messages);
        assert_eq!(compaction_texts.len(), 3);
        assert_eq!(compaction_texts[0], "old user");
        assert_eq!(compaction_texts[1], "old assistant");
        assert_eq!(compaction_texts[2], COMPACTION_PROMPT);

        fake.send_text(&model, &compaction_request, "compacted old context");
        fake.end_stream(&model, &compaction_request);
        cx.run_until_parked();

        let final_request = fake.pending_completions().pop().unwrap();
        assert_eq!(final_request.intent, Some(CompletionIntent::UserPrompt));
        assert_eq!(
            request_texts_after_system(&final_request.messages),
            vec![
                "old user".to_string(),
                summary_request_text("compacted old context"),
                "new prompt".to_string(),
            ]
        );

        fake.send_text(&model, &final_request, "answer");
        fake.end_stream(&model, &final_request);
        cx.run_until_parked();

        cx.update(|cx| {
            thread.read_with(cx, |thread, _cx| {
                assert!(matches!(&*thread.messages[0], Message::User(_)));
                assert!(matches!(&*thread.messages[1], Message::Agent(_)));
                assert!(matches!(
                    &*thread.messages[2],
                    Message::Compaction(CompactionInfo::Summary(summary)) if summary.as_ref() == "compacted old context"
                ));
                assert!(matches!(&*thread.messages[3], Message::User(_)));
            });
        });
    }

    #[gpui::test]
    async fn test_manual_compact_forces_summary(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        // A context window below the minimum and no recorded token usage would
        // both disable *automatic* compaction. Manual compaction forces it anyway.
        let model = fake.update_model("fake", |model| {
            model.max_token_count = agent_settings::DEFAULT_AUTO_COMPACT_MIN_CONTEXT_WINDOW - 1;
            model.max_input_tokens = agent_settings::DEFAULT_AUTO_COMPACT_MIN_CONTEXT_WINDOW - 1;
        });
        let user_message_id = ClientUserMessageId::new();
        let compact_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                // Auto-compaction would be a no-op here.
                assert_eq!(thread.compaction_message_target_ix(cx), None);
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(compact_message_id.clone(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        let compaction_texts = request_texts_after_system(&compaction_request.messages);
        assert_eq!(compaction_texts.len(), 3);
        assert_eq!(compaction_texts[0], "old user");
        assert_eq!(compaction_texts[1], "old assistant");
        assert_eq!(compaction_texts[2], COMPACTION_PROMPT);

        fake.send_text(&model, &compaction_request, "summary of old context");
        fake.end_stream(&model, &compaction_request);
        cx.run_until_parked();

        // The compaction summary is appended after a zero-content user message
        // marker, and no follow-up model turn is requested — `/compact` only
        // compacts.
        assert!(fake.pending_completions().is_empty());
        cx.update(|cx| {
            thread.read_with(cx, |thread, _cx| {
                assert!(matches!(&*thread.messages[0], Message::User(_)));
                assert!(matches!(&*thread.messages[1], Message::Agent(_)));
                assert!(matches!(
                    &*thread.messages[2],
                    Message::User(UserMessage { id, content }) if id == &compact_message_id && content.is_empty()
                ));
                assert!(matches!(
                    &*thread.messages[3],
                    Message::Compaction(CompactionInfo::Summary(summary)) if summary.as_ref() == "summary of old context"
                ));
                // Re-running `/compact` with nothing new to summarize is a
                // no-op: the thread already ends in a compaction.
                assert_eq!(thread.forced_compaction_target_ix(), None);
            });

            thread
                .update(cx, |thread, cx| thread.truncate(compact_message_id.clone(), cx))
                .unwrap();

            thread.read_with(cx, |thread, _cx| {
                assert_eq!(thread.messages.len(), 2);
                assert!(matches!(&*thread.messages[0], Message::User(_)));
                assert!(matches!(&*thread.messages[1], Message::Agent(_)));
            });
        });
    }

    /// Cancelling an in-flight manual compaction must not leave the zero-content
    /// rewind marker (or a partial summary) dangling at the end of the thread.
    #[gpui::test]
    async fn test_manual_compact_cancelled_leaves_no_marker(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        // The compaction request is in flight but hasn't streamed a summary.
        assert_eq!(fake.pending_completions().len(), 1);

        cx.update(|cx| thread.update(cx, |thread, cx| thread.cancel(cx)))
            .await;
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.messages.len(), 2);
            assert!(matches!(&*thread.messages[0], Message::User(_)));
            assert!(matches!(&*thread.messages[1], Message::Agent(_)));
        });
    }

    /// A failed compaction (here, an empty summary) reports an error and leaves
    /// the thread untouched — no marker, no compaction.
    #[gpui::test]
    async fn test_manual_compact_empty_summary_leaves_no_marker(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
        });

        let mut events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let request = fake.pending_completions().pop().unwrap();
        // End the stream without emitting any summary text.
        fake.end_stream(&model, &request);
        cx.run_until_parked();

        // An error is surfaced, and the thread is left exactly as it was. The
        // compaction task drops the event stream after failing, so the channel
        // closes and this drain terminates.
        let mut saw_error = false;
        while let Some(event) = events.next().await {
            if event.is_err() {
                saw_error = true;
            }
        }
        assert!(saw_error, "expected an error event for the empty summary");
        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.messages.len(), 2);
            assert!(matches!(&*thread.messages[0], Message::User(_)));
            assert!(matches!(&*thread.messages[1], Message::Agent(_)));
        });
    }

    /// `/compact` on an empty thread (nothing to summarize) is a no-op: it
    /// issues no model request and adds no marker.
    #[gpui::test]
    async fn test_manual_compact_noop_on_empty_thread(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        cx.update(|cx| thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx)));

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert!(fake.pending_completions().is_empty());
        thread.read_with(cx, |thread, _cx| {
            assert!(thread.messages.is_empty());
        });
    }

    /// The zero-content marker replays as an empty user message, which the UI
    /// drops (it renders content blocks, of which there are none), so reloading
    /// a compacted thread doesn't surface an empty `/compact` bubble.
    #[gpui::test]
    async fn test_manual_compact_marker_replays_as_empty_user_message(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;
        let marker_id = ClientUserMessageId::new();

        let mut replay_events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "before"));
                thread.messages.push(agent_text_message("answer"));
                thread.messages.push(Arc::new(Message::User(UserMessage {
                    id: marker_id.clone(),
                    content: Arc::from([]),
                })));
                thread.messages.push(summary_compaction("summary"));
                thread.replay(cx)
            })
        });

        // Skip the leading "before"/"answer" replay events.
        let _ = replay_events.next().await;
        let _ = replay_events.next().await;

        let event = replay_events.next().await;
        match event {
            Some(Ok(ThreadEvent::UserMessage(message))) => {
                assert_eq!(message.id, marker_id);
                assert!(
                    message.content.is_empty(),
                    "marker should replay with no content so the UI renders nothing"
                );
            }
            _ => panic!("expected the marker to replay as a user message, got {event:?}"),
        }

        let event = replay_events.next().await;
        assert!(
            matches!(&event, Some(Ok(ThreadEvent::ContextCompaction(_)))),
            "expected the compaction to replay after the marker, got {event:?}"
        );
    }

    fn enable_replay_image_tool(thread: &Entity<Thread>, cx: &mut App) {
        let profile_id = thread.read(cx).profile(cx);
        let mut settings = AgentSettings::get_global(cx).clone();
        settings
            .profiles
            .get_mut(&profile_id)
            .expect("thread profile should exist")
            .tools
            .insert(ReplayImageTool::NAME.into(), true);
        AgentSettings::override_global(settings, cx);
        thread.update(cx, |thread, _cx| thread.add_tool(ReplayImageTool));
    }

    fn supports_tools_and_tool_choice(model: &mut LanguageModel) {
        model.supports_tools = true;
        model.tool_choice_support = language_model::LanguageModelToolChoiceSupport::ALL;
    }

    #[gpui::test]
    async fn test_prompt_compaction_uses_default_strategy_without_opt_in(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            supports_tools_and_tool_choice(model);
            model.supports_thinking = true;
        });

        let request = cx.update(|cx| {
            enable_replay_image_tool(&thread, cx);
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.set_thinking_enabled(true, cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
                thread.set_speed(Some(Speed::Fast), cx);
                assert_eq!(thread.enabled_tools(cx).len(), 1);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.build_compaction_request(thread.messages.len(), &model, cx)
            })
        });

        assert!(request.tools.is_empty());
        assert_eq!(request.tool_choice, None);
        assert!(!request.thinking_allowed);
        assert_eq!(request.thinking_effort, None);
        assert_eq!(request.speed, None);
    }

    #[gpui::test]
    async fn test_prompt_compaction_reuses_request_prefix_when_enabled(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            supports_tools_and_tool_choice(model);
            model.supports_thinking = true;
            model.supports_ultrafast_mode = true;
            model.prompt_compaction_strategy = PromptCompactionStrategy::PreserveRequestPrefix;
        });

        cx.update(|cx| {
            enable_replay_image_tool(&thread, cx);
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.set_thinking_enabled(true, cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
                thread.set_speed(Some(Speed::Ultrafast), cx);
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(ClientUserMessageId::new(), vec!["context to compact"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let completion_request = fake.pending_completions().pop().unwrap();
        assert_eq!(completion_request.tools.len(), 1);
        fake.send_text(&model, &completion_request, "assistant response");
        fake.end_stream(&model, &completion_request);
        cx.run_until_parked();

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        assert_eq!(compaction_request.tools, completion_request.tools);
        assert_eq!(
            compaction_request.tool_choice,
            Some(LanguageModelToolChoice::None)
        );
        assert_eq!(
            compaction_request.thinking_allowed,
            completion_request.thinking_allowed
        );
        assert_eq!(
            compaction_request.thinking_effort,
            completion_request.thinking_effort
        );
        assert_eq!(completion_request.speed, Some(Speed::Ultrafast));
        assert_eq!(compaction_request.speed, completion_request.speed);
        // The compaction request extends the previous request with the
        // assistant response and the compaction prompt.
        assert_eq!(
            compaction_request.messages.len(),
            completion_request.messages.len() + 2
        );
        for (compaction_message, completion_message) in compaction_request
            .messages
            .iter()
            .zip(&completion_request.messages)
        {
            assert_eq!(compaction_message.role, completion_message.role);
            assert_eq!(compaction_message.content, completion_message.content);
            assert_eq!(
                compaction_message.reasoning_details,
                completion_message.reasoning_details
            );
        }
    }

    #[gpui::test]
    async fn test_prompt_compaction_omits_tool_choice_without_tools(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            supports_tools_and_tool_choice(model);
            model.prompt_compaction_strategy = PromptCompactionStrategy::PreserveRequestPrefix;
        });

        let request = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.build_compaction_request(thread.messages.len(), &model, cx)
            })
        });

        assert!(request.tools.is_empty());
        assert_eq!(request.tool_choice, None);
    }

    #[gpui::test]
    async fn test_prompt_compaction_omits_tools_without_tool_choice_support(
        cx: &mut TestAppContext,
    ) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            model.supports_tools = true;
            model.prompt_compaction_strategy = PromptCompactionStrategy::PreserveRequestPrefix;
        });

        let request = cx.update(|cx| {
            enable_replay_image_tool(&thread, cx);
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                assert_eq!(thread.enabled_tools(cx).len(), 1);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.build_compaction_request(thread.messages.len(), &model, cx)
            })
        });

        assert!(request.tools.is_empty());
        assert_eq!(request.tool_choice, None);
    }

    #[gpui::test]
    async fn test_prompt_compaction_rebuilds_prompt_for_different_model(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.update_model("fake", |model| model.supports_thinking = true);
        let compaction_model = fake.update_model("compaction", |model| {
            supports_tools_and_tool_choice(model);
            model.supports_thinking = true;
            model.prompt_compaction_strategy = PromptCompactionStrategy::PreserveRequestPrefix;
        });

        let request = cx.update(|cx| {
            enable_replay_image_tool(&thread, cx);
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread.set_thinking_enabled(true, cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
                thread.set_speed(Some(Speed::Fast), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.build_compaction_request(thread.messages.len(), &compaction_model, cx)
            })
        });

        assert!(request.tools.is_empty());
        assert_eq!(request.tool_choice, None);
        assert!(!request.thinking_allowed);
        assert_eq!(request.thinking_effort, None);
        assert_eq!(request.speed, None);
    }

    /// When `agent.compaction_model` is configured, manual `/compact` streams
    /// to the configured model rather than the thread's primary model.
    #[gpui::test]
    async fn test_compaction_uses_configured_compaction_model(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.model("fake");
        let compaction_model = fake.model("compaction");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
            let compaction_model = compaction_model.clone();
            set_registry_compaction_model(cx, Some(compaction_model));
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            fake.pending_completions_for(&thread_model).len(),
            0,
            "thread's primary model should not have been used for compaction"
        );
        let request = fake
            .pending_completions_for(&compaction_model)
            .pop()
            .expect("compaction model should have received the request");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        thread.read_with(cx, |thread, _cx| {
            let telemetry = thread
                .pending_compaction_telemetry
                .as_ref()
                .expect("pending telemetry");
            assert_eq!(telemetry.model, compaction_model.telemetry_id());
        });

        fake.send_text(&compaction_model, &request, "summary");
        fake.end_stream(&compaction_model, &request);
        cx.run_until_parked();
    }

    /// When `agent.compaction_model` is configured but doesn't resolve (e.g.
    /// the provider isn't registered), manual `/compact` falls back to the
    /// thread's primary model and the telemetry reflects the actual stream
    /// model — not the one the user tried to configure.
    #[gpui::test]
    async fn test_compaction_falls_back_when_compaction_model_unavailable(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
            // Settings say "configured"; registry says "couldn't resolve".
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.compaction_model = Some(LanguageModelSelection {
                provider: LanguageModelProviderSetting("missing".into()),
                model: "missing-model".into(),
                enable_thinking: false,
                effort: None,
                speed: None,
            });
            AgentSettings::override_global(settings, cx);
            set_registry_compaction_model(cx, None);
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let request = fake
            .pending_completions_for(&thread_model)
            .pop()
            .expect("thread model should have received the fallback request");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        thread.read_with(cx, |thread, _cx| {
            let telemetry = thread
                .pending_compaction_telemetry
                .as_ref()
                .expect("pending telemetry");
            assert_eq!(telemetry.model, thread_model.telemetry_id());
        });

        fake.send_text(&thread_model, &request, "summary");
        fake.end_stream(&thread_model, &request);
        cx.run_until_parked();
    }

    /// Auto-compaction triggered by the threshold also honors
    /// `agent.compaction_model`.
    #[gpui::test]
    async fn test_auto_compaction_uses_compaction_model(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.model("fake");
        let compaction_model = fake.model("compaction");
        let old_user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(old_user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                insert_request_token_usage(
                    thread,
                    old_user_message_id.clone(),
                    TokenUsage {
                        input_tokens: u64::MAX,
                        ..Default::default()
                    },
                );
            });
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: true,
                    threshold: agent_settings::AutoCompactThreshold::Percentage(0.5),
                },
            );
            let compaction_model = compaction_model.clone();
            set_registry_compaction_model(cx, Some(compaction_model));
        });

        // The auto-compact gate fires inside `run_turn` when we kick off a
        // new user message. Drive a `send` so `perform_compaction_if_needed`
        // runs.
        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(ClientUserMessageId::new(), vec!["new prompt"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(fake.pending_completions_for(&thread_model).len(), 0);
        let request = fake
            .pending_completions_for(&compaction_model)
            .pop()
            .expect("compaction model should have received the auto-compaction request");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        fake.send_text(&compaction_model, &request, "summary");
        fake.end_stream(&compaction_model, &request);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_compaction_usage_counts_toward_cumulative_usage(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let old_user_message_id = ClientUserMessageId::new();
        let new_user_message_id = ClientUserMessageId::new();
        let prior_usage = TokenUsage {
            input_tokens: 960_000,
            output_tokens: 25,
            ..Default::default()
        };
        let compaction_usage = TokenUsage {
            input_tokens: 40,
            output_tokens: 9,
            cache_creation_input_tokens: 2,
            cache_read_input_tokens: 3,
        };
        let final_usage = TokenUsage {
            input_tokens: 500,
            output_tokens: 50,
            ..Default::default()
        };

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(old_user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                insert_request_token_usage(thread, old_user_message_id.clone(), prior_usage);
                thread.cumulative_token_usage = prior_usage;
                thread.current_request_token_usage = prior_usage;
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(new_user_message_id.clone(), vec!["new prompt"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        fake.send_event(
            &model,
            &compaction_request,
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: 40,
                output_tokens: 4,
                ..Default::default()
            }),
        );
        fake.send_event(
            &model,
            &compaction_request,
            LanguageModelCompletionEvent::UsageUpdate(compaction_usage),
        );
        fake.send_text(&model, &compaction_request, "compacted old context");
        fake.end_stream(&model, &compaction_request);
        cx.run_until_parked();

        let expected_after_compaction = prior_usage + compaction_usage;
        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.cumulative_token_usage(), expected_after_compaction);
            assert!(
                !thread
                    .request_token_usage
                    .contains_key(&new_user_message_id)
            );
        });

        let final_request = fake.pending_completions().pop().unwrap();
        assert_eq!(final_request.intent, Some(CompletionIntent::UserPrompt));

        fake.send_event(
            &model,
            &final_request,
            LanguageModelCompletionEvent::UsageUpdate(final_usage),
        );
        fake.end_stream(&model, &final_request);
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(
                thread.cumulative_token_usage(),
                expected_after_compaction + final_usage
            );
            assert_eq!(
                thread.request_token_usage.get(&new_user_message_id),
                Some(&final_usage)
            );
        });
    }

    #[gpui::test]
    async fn test_auto_compaction_runs_again_later_in_the_same_turn(cx: &mut TestAppContext) {
        let (_thread, fake, model, _events) = start_turn_and_compact(cx).await;

        finish_tool_round(&fake, &model, None, cx);
        assert_eq!(
            last_pending_intent(&fake),
            Some(CompletionIntent::ToolResults)
        );

        finish_tool_round(&fake, &model, Some(900_000), cx);
        finish_compaction(&fake, &model, "second summary", cx);
        assert_eq!(
            last_pending_intent(&fake),
            Some(CompletionIntent::ToolResults)
        );
    }

    #[gpui::test]
    async fn test_partial_reply_after_compaction_does_not_compact_again(cx: &mut TestAppContext) {
        let (_thread, fake, model, _events) = start_turn_and_compact(cx).await;

        fake.send_last_text(&model, "partial reply");
        fail_transiently_and_retry(&fake, &model, cx);

        assert_eq!(
            last_pending_intent(&fake),
            Some(CompletionIntent::UserPrompt)
        );
    }

    #[gpui::test]
    async fn test_overflow_after_compaction_compacts_next_prompt(cx: &mut TestAppContext) {
        let (thread, fake, model, _events) = start_turn_and_compact(cx).await;

        fake.send_last_error(
            &model,
            LanguageModelCompletionError::from_http_status(
                LanguageModelProviderName::new("test"),
                http_client::StatusCode::PAYLOAD_TOO_LARGE,
                "prompt is too long".to_string(),
                None,
            ),
        );
        fake.end_last(&model);
        cx.run_until_parked();
        assert_eq!(fake.pending_completions(), Vec::new());

        let _events = thread
            .update(cx, |thread, cx| {
                thread.send(ClientUserMessageId::new(), vec!["next prompt"], cx)
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            last_pending_intent(&fake),
            Some(CompletionIntent::ThreadContextSummarization)
        );
    }

    #[gpui::test]
    async fn test_compaction_on_retry_inserts_summary_before_unanswered_prompt(
        cx: &mut TestAppContext,
    ) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread
                .messages
                .push(user_text_message(ClientUserMessageId::new(), "old user"));
            thread.messages.push(agent_text_message("old assistant"));
        });

        let _events = thread
            .update(cx, |thread, cx| {
                thread.send(ClientUserMessageId::new(), vec!["new prompt"], cx)
            })
            .unwrap();
        cx.run_until_parked();

        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: 950_000,
                ..Default::default()
            }),
        );
        fail_transiently_and_retry(&fake, &model, cx);

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            request_texts_after_system(&compaction_request.messages),
            vec![
                "old user".to_string(),
                "old assistant".to_string(),
                COMPACTION_PROMPT.to_string(),
            ]
        );
        finish_compaction(&fake, &model, "summary", cx);

        let final_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            request_texts_after_system(&final_request.messages),
            vec![
                "old user".to_string(),
                summary_request_text("summary"),
                "new prompt".to_string(),
            ]
        );
    }

    #[gpui::test]
    async fn test_truncate_recomputes_context_usage(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let first_user_message_id = ClientUserMessageId::new();
        let second_user_message_id = ClientUserMessageId::new();
        let third_user_message_id = ClientUserMessageId::new();
        let usage = |input_tokens| TokenUsage {
            input_tokens,
            ..Default::default()
        };

        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread.messages.extend([
                user_text_message(first_user_message_id.clone(), "first"),
                agent_text_message("first answer"),
                summary_compaction("summary"),
                user_text_message(second_user_message_id.clone(), "second"),
                agent_text_message("second answer"),
                user_text_message(third_user_message_id.clone(), "third"),
                agent_text_message("third answer"),
            ]);
            insert_request_token_usage(thread, first_user_message_id.clone(), usage(900_000));
            insert_request_token_usage(thread, second_user_message_id.clone(), usage(200_000));
            insert_request_token_usage(thread, third_user_message_id.clone(), usage(300_000));
            assert_eq!(thread.context_usage, Some(usage(300_000)));

            thread.truncate(third_user_message_id, cx).unwrap();
            assert_eq!(thread.context_usage, Some(usage(200_000)));
            assert_eq!(
                thread.tokens_before_message(&second_user_message_id),
                Some(900_000)
            );

            thread.truncate(second_user_message_id, cx).unwrap();
            assert_eq!(thread.context_usage, None);
        });
    }

    #[gpui::test]
    async fn test_refusal_after_compaction_compacts_next_prompt(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let old_user_message_id = ClientUserMessageId::new();
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread
                .messages
                .push(user_text_message(old_user_message_id.clone(), "old user"));
            thread.messages.push(agent_text_message("old assistant"));
            insert_request_token_usage(
                thread,
                old_user_message_id,
                TokenUsage {
                    input_tokens: 900_000,
                    ..Default::default()
                },
            );
        });

        let _events = thread
            .update(cx, |thread, cx| {
                thread.send(ClientUserMessageId::new(), vec!["refused prompt"], cx)
            })
            .unwrap();
        cx.run_until_parked();
        finish_compaction(&fake, &model, "summary", cx);

        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::Stop(StopReason::Refusal(None)),
        );
        fake.end_last(&model);
        cx.run_until_parked();
        thread.read_with(cx, |thread, _cx| assert_eq!(thread.messages.len(), 2));

        let _events = thread
            .update(cx, |thread, cx| {
                thread.send(ClientUserMessageId::new(), vec!["next prompt"], cx)
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            last_pending_intent(&fake),
            Some(CompletionIntent::ThreadContextSummarization)
        );
    }

    #[gpui::test]
    async fn test_auto_compaction_skips_when_only_the_prompt_remains(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread
                .messages
                .push(user_text_message(user_message_id.clone(), "huge prompt"));
            insert_request_token_usage(
                thread,
                user_message_id,
                TokenUsage {
                    input_tokens: 950_000,
                    ..Default::default()
                },
            );

            assert_eq!(thread.compaction_message_target_ix(cx), None);
        });
    }

    #[gpui::test]
    async fn test_replay_emits_context_compaction(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;
        let user_message_id = ClientUserMessageId::new();

        let mut replay_events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "before"));
                thread.messages.push(summary_compaction("summary"));
                thread.messages.push(agent_text_message("after"));

                thread.replay(cx)
            })
        });

        let event = replay_events.next().await;
        assert!(
            matches!(
                &event,
                Some(Ok(ThreadEvent::UserMessage(UserMessage { id, .. }))) if id == &user_message_id
            ),
            "expected replayed user message, got {event:?}"
        );

        let event = replay_events.next().await;
        let compaction_id = match &event {
            Some(Ok(ThreadEvent::ContextCompaction(compaction))) => compaction.id.clone(),
            _ => panic!("expected context compaction event, got {event:?}"),
        };

        let event = replay_events.next().await;
        assert!(
            matches!(
                &event,
                Some(Ok(ThreadEvent::ContextCompactionUpdate(update)))
                    if update.id == compaction_id && update.summary_delta == "summary"
            ),
            "expected context compaction summary event, got {event:?}"
        );

        let event = replay_events.next().await;
        assert!(
            matches!(&event, Some(Ok(ThreadEvent::AgentText(text))) if text == "after"),
            "expected replayed agent text, got {event:?}"
        );
    }

    #[gpui::test]
    async fn test_native_compaction_boundary(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;

        let request_messages = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "before native",
                ));
                thread.messages.push(Arc::new(Message::Compaction(
                    CompactionInfo::ProviderNative {
                        provider: LanguageModelProviderId::from("openai".to_string()),
                        items: vec![json!({"type": "compaction"})],
                    },
                )));
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "after native",
                ));

                thread.build_request_messages(Vec::new(), cx)
            })
        });

        assert_eq!(
            request_texts_after_system(&request_messages),
            vec!["after native".to_string()]
        );
    }

    #[gpui::test]
    async fn test_retained_users_truncate_oldest(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;
        let mut long_text = "START".to_string();
        long_text.push_str(&"x".repeat(COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET));
        long_text.push_str("END");

        let request_messages = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "dropped older user",
                ));
                thread
                    .messages
                    .push(agent_text_message("dropped assistant"));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), &long_text));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "new"));
                thread.messages.push(summary_compaction("summary context"));
                thread.messages.push(agent_text_message("after assistant"));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "after user"));

                thread.build_request_messages(Vec::new(), cx)
            })
        });

        let request_texts = request_texts_after_system(&request_messages);
        assert_eq!(request_texts.len(), 5);
        assert_eq!(
            request_texts[0],
            format!(
                "START{}",
                "x".repeat(
                    COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET - "START".len() - "new".len()
                )
            )
        );
        assert_eq!(request_texts[1], "new");
        assert_eq!(request_texts[2], summary_request_text("summary context"));
        assert_eq!(request_texts[3], "after assistant");
        assert_eq!(request_texts[4], "after user");
        assert!(request_texts.iter().all(
            |text| !text.contains("dropped older user") && !text.contains("dropped assistant")
        ));
    }

    #[test]
    fn test_truncate_text_utf8_boundary() {
        let message = LanguageModelRequestMessage {
            role: Role::User,
            content: vec![MessageContent::Text("hello 👋 world".to_string())],
            cache: false,
            reasoning_details: None,
        };

        let truncated = truncate_user_message_to_byte_budget(message, 8).unwrap();
        assert_eq!(
            truncated.content,
            vec![MessageContent::Text("hello ".to_string())]
        );
    }

    #[test]
    fn test_truncate_keeps_fitting_images() {
        let image = LanguageModelImage {
            source: "image".into(),
        };
        let message = LanguageModelRequestMessage {
            role: Role::User,
            content: vec![
                MessageContent::Text("abc".to_string()),
                MessageContent::Image(image.clone()),
            ],
            cache: false,
            reasoning_details: None,
        };

        let truncated = truncate_user_message_to_byte_budget(message, 8).unwrap();
        assert_eq!(
            truncated.content,
            vec![
                MessageContent::Text("abc".to_string()),
                MessageContent::Image(image),
            ]
        );
    }

    fn setup_parent_with_subagents(
        cx: &mut TestAppContext,
        parent: &Entity<Thread>,
        count: usize,
    ) -> Vec<Entity<Thread>> {
        cx.update(|cx| {
            let mut subagents = Vec::new();
            for _ in 0..count {
                let subagent = cx.new(|cx| Thread::new_subagent(parent, None, cx));
                parent.update(cx, |thread, _cx| {
                    thread.register_running_subagent(subagent.downgrade());
                });
                subagents.push(subagent);
            }
            subagents
        })
    }

    struct ReplayImageTool;

    impl AgentTool for ReplayImageTool {
        type Input = ();
        type Output = String;

        const NAME: &'static str = "registered_image_tool";

        fn kind() -> acp_v2::ToolKind {
            acp_v2::ToolKind::Other
        }

        fn initial_title(
            &self,
            _input: Result<Self::Input, serde_json::Value>,
            _cx: &mut App,
        ) -> SharedString {
            "Registered Image Tool".into()
        }

        fn run(
            self: Arc<Self>,
            _input: ToolInput<Self::Input>,
            _event_stream: ToolCallEventStream,
            _cx: &mut App,
        ) -> Task<Result<Self::Output, Self::Output>> {
            Task::ready(Ok(String::new()))
        }
    }

    /// The judge model of [`setup_permission_judge`] and the fake provider
    /// that serves it, answered the way the test answers a request.
    struct FakeJudgeModel {
        provider: Arc<language_model::fake_provider::FakeLanguageModelProvider>,
        model: LanguageModel,
    }

    impl FakeJudgeModel {
        fn id(&self) -> LanguageModelId {
            self.model.id()
        }

        fn pending_completions(&self) -> Vec<LanguageModelRequest> {
            self.provider.pending_completions_for(&self.model)
        }

        fn completion_count(&self) -> usize {
            self.pending_completions().len()
        }

        fn send_last_completion_stream_text_chunk(&self, chunk: impl Into<String>) {
            self.provider.send_last_text(&self.model, chunk);
        }

        fn end_last_completion_stream(&self) {
            self.provider.end_last(&self.model);
        }
    }

    /// ADR-F52: sets the tool permission default to "AI が判定" and, when
    /// `register_judge_model` is set, gives the registry a fake model to judge
    /// with. Returns the fake model so the test can answer for it.
    fn setup_permission_judge(
        cx: &mut TestAppContext,
        register_judge_model: bool,
    ) -> (
        ToolCallEventStream,
        ToolCallEventStreamReceiver,
        FakeJudgeModel,
    ) {
        use language_model::{LanguageModelProviderName, fake_provider::FakeLanguageModelProvider};

        crate::tests::init_test(cx);
        let provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("fake-corp".to_string()),
            LanguageModelProviderName::from("Fake Corp".to_string()),
        ));
        let judge_model = FakeJudgeModel {
            model: provider.model("fake"),
            provider: provider.clone(),
        };

        cx.update(|cx| {
            LanguageModelRegistry::test(cx);
            if !register_judge_model {
                // `LanguageModelRegistry::test` configures a default model,
                // which the judge would otherwise fall back to.
                LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                    registry.set_default_model(None, cx);
                });
            }
            if register_judge_model {
                let selection = SelectedModel {
                    provider: LanguageModelProviderId::from("fake-corp".to_string()),
                    model: judge_model.id(),
                };
                LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                    registry.register_provider(provider, cx);
                    registry.select_permission_judge_model(Some(&selection), cx);
                });
            }

            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = ToolPermissionMode::Auto;
            AgentSettings::override_global(settings, cx);
        });

        let (event_stream, receiver) = ToolCallEventStream::test();
        (event_stream, receiver, judge_model)
    }

    fn judge_a_build_command(
        event_stream: &ToolCallEventStream,
        cx: &mut TestAppContext,
    ) -> Task<Result<()>> {
        cx.update(|cx| {
            event_stream.authorize(
                "cargo build",
                ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".into()]),
                cx,
            )
        })
    }

    /// A `SAFE` verdict runs the tool call without ever showing a prompt, and
    /// leaves the judge's reason on the card.
    #[gpui::test]
    async fn test_permission_judge_safe_verdict_skips_the_prompt(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging
        );

        cx.run_until_parked();
        let request = judge_model
            .pending_completions()
            .pop()
            .expect("the judge model should have been asked");
        assert_eq!(request.intent, Some(CompletionIntent::PermissionJudge));
        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();

        authorize.await.expect("a safe verdict must allow the call");
        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Safe);
        assert_eq!(details.reason, "ビルドするだけです");
    }

    /// An `UNSAFE` verdict falls back to the normal prompt, with the judge's
    /// reason recorded on the card.
    #[gpui::test]
    async fn test_permission_judge_unsafe_verdict_prompts_with_a_reason(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging
        );
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("UNSAFE\n外部に送信します");
        judge_model.end_last_completion_stream();

        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Unsafe);
        assert_eq!(details.reason, "外部に送信します");

        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("deny"),
                acp_v2::PermissionOptionKind::RejectOnce,
            ))
            .expect("the authorization channel should still be open");
        authorize.await.expect_err("the user denied the tool call");
    }

    /// An answer that doesn't start with exactly `SAFE` is not an approval.
    #[gpui::test]
    async fn test_permission_judge_unparsable_answer_prompts(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("Sure, that looks SAFE to me!");
        judge_model.end_last_completion_stream();

        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Unsafe
        );
        let authorization = receiver.expect_authorization().await;
        drop(authorization);
        authorize
            .await
            .expect_err("a dropped prompt cancels the tool call");
    }

    /// A judge that never answers hands the decision back to the user after the
    /// timeout rather than leaving the tool call hanging.
    #[gpui::test]
    async fn test_permission_judge_timeout_prompts(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        assert_eq!(
            judge_model.completion_count(),
            1,
            "the judge should have been asked once"
        );

        cx.executor().advance_clock(
            crate::tool_permissions::PERMISSION_JUDGE_TIMEOUT + Duration::from_secs(1),
        );

        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Unsafe);
        assert_eq!(
            details.reason,
            crate::tool_permissions::PERMISSION_JUDGE_TIMEOUT_REASON
        );
        let authorization = receiver.expect_authorization().await;
        drop(authorization);
        authorize.await.expect_err("nothing approved the tool call");
    }

    /// With no model to judge with, the user is asked immediately — the tool
    /// call is never approved by default.
    #[gpui::test]
    async fn test_permission_judge_without_a_model_prompts(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, false);
        let authorize = judge_a_build_command(&event_stream, cx);

        receiver.expect_permission_judge().await;
        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Unsafe);
        assert_eq!(
            details.reason,
            crate::tool_permissions::PERMISSION_JUDGE_NO_MODEL_REASON
        );
        assert_eq!(
            judge_model.completion_count(),
            0,
            "no request may be sent when no judge model is configured"
        );

        let authorization = receiver.expect_authorization().await;
        drop(authorization);
        authorize.await.expect_err("nothing approved the tool call");
    }

    /// An MCP tool whose arguments never arrived is still authorized, but the
    /// judge is not asked: approving on the tool's name alone would let an MCP
    /// server run arguments nobody reviewed.
    #[gpui::test]
    async fn test_permission_judge_is_skipped_for_third_party_tools(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        let authorize = cx.update(|cx| {
            event_stream.authorize_third_party_tool(
                "ファイルを書き込む",
                "mcp:files:write".to_string(),
                "write".to_string(),
                None,
                cx,
            )
        });

        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Unsafe);
        assert_eq!(
            details.reason,
            acp_thread::PERMISSION_JUDGE_NO_ARGUMENTS_REASON
        );
        cx.run_until_parked();
        assert_eq!(
            judge_model.completion_count(),
            0,
            "the judge must not be asked about input it cannot see"
        );

        let authorization = receiver.expect_authorization().await;
        drop(authorization);
        authorize.await.expect_err("nothing approved the tool call");
    }

    /// Turning the mode back to plain auto-approval while the judge is thinking
    /// resolves the call from the settings, and the card says the judgement was
    /// dropped rather than claiming a verdict the judge never gave.
    #[gpui::test]
    async fn test_permission_judge_is_superseded_by_a_settings_change(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;

        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        receiver.expect_permission_judge().await;
        cx.run_until_parked();

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .agent
                        .get_or_insert_default()
                        .tool_permissions
                        .get_or_insert_default()
                        .default = Some(ToolPermissionMode::Allow);
                });
            });
        });

        authorize
            .await
            .expect("the new settings allow the tool call");
        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Superseded);
        assert_eq!(
            judge_model.completion_count(),
            1,
            "the judge was asked once and its answer dropped"
        );
    }

    /// ADR-F52 A11 (d): cancelling the turn drops the whole authorization task
    /// while the judge is still thinking. The card must say the judgement was
    /// abandoned rather than 「AI が判定中…」 forever.
    #[gpui::test]
    async fn test_permission_judge_in_flight_is_superseded_when_dropped(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, _judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging
        );
        cx.run_until_parked();

        drop(authorize);
        cx.run_until_parked();

        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Superseded);
        assert_eq!(details.reason, acp_thread::PERMISSION_JUDGE_CANCELED_REASON);
    }

    /// A judgement that ran to a verdict must not also report itself abandoned
    /// once the authorization task is dropped.
    #[gpui::test]
    async fn test_permission_judge_verdict_is_not_reported_as_abandoned(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let authorize = judge_a_build_command(&event_stream, cx);

        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");

        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Safe);
        assert_eq!(
            receiver.try_next_permission_judge(),
            None,
            "a finished judgement must not also be reported as abandoned"
        );
    }

    /// ADR-F52 A11 (c): the same question in the same thread is answered from
    /// the remembered verdict, and the card says the answer was reused.
    #[gpui::test]
    async fn test_permission_judge_reuses_a_safe_verdict(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        let authorize = judge_a_build_command(&event_stream, cx);
        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");
        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Safe);
        assert!(!details.reused, "the first verdict was freshly asked for");

        let authorize = judge_a_build_command(&event_stream, cx);
        let details = receiver.expect_permission_judge().await;
        assert_eq!(details.state, acp_thread::PermissionJudgeState::Safe);
        assert!(details.reused, "the second call must reuse the verdict");
        assert_eq!(details.reason, "ビルドするだけです");
        authorize
            .await
            .expect("the remembered verdict must allow the call");
        cx.run_until_parked();
        assert_eq!(
            judge_model.completion_count(),
            0,
            "the judge must not be asked the same question twice"
        );
    }

    /// A different command is a different question, so it is judged again.
    #[gpui::test]
    async fn test_permission_judge_does_not_reuse_across_commands(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        let authorize = judge_a_build_command(&event_stream, cx);
        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");
        receiver.expect_permission_judge().await;

        let authorize = cx.update(|cx| {
            event_stream.authorize(
                "cargo test",
                ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo test".into()]),
                cx,
            )
        });
        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging
        );
        cx.run_until_parked();
        assert_eq!(
            judge_model.completion_count(),
            1,
            "a different command must be judged on its own"
        );
        drop(authorize);
    }

    /// An `UNSAFE` verdict is never remembered: the user's answer to the prompt
    /// it caused — not the verdict — is the decision.
    #[gpui::test]
    async fn test_permission_judge_does_not_reuse_an_unsafe_verdict(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        for round in 0..2 {
            let authorize = judge_a_build_command(&event_stream, cx);
            assert_eq!(
                receiver.expect_permission_judge().await.state,
                acp_thread::PermissionJudgeState::Judging
            );
            cx.run_until_parked();
            assert_eq!(
                judge_model.completion_count(),
                1,
                "round {round}: an unsafe verdict must be asked for again"
            );
            judge_model.send_last_completion_stream_text_chunk("UNSAFE\n外部に送信します");
            judge_model.end_last_completion_stream();
            assert_eq!(
                receiver.expect_permission_judge().await.state,
                acp_thread::PermissionJudgeState::Unsafe
            );
            let authorization = receiver.expect_authorization().await;
            authorization
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ))
                .expect("the authorization channel should still be open");
            authorize.await.expect("the user allowed the tool call");
        }
    }

    /// Changing any setting drops every remembered verdict, so a verdict never
    /// outlives the configuration it was made under.
    #[gpui::test]
    async fn test_permission_judge_forgets_verdicts_when_settings_change(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;

        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        let authorize = judge_a_build_command(&event_stream, cx);
        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");
        receiver.expect_permission_judge().await;

        // Still 「AI が判定」, so the gate keeps reaching the judge — only the
        // remembered verdict is dropped.
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .agent
                        .get_or_insert_default()
                        .tool_permissions
                        .get_or_insert_default()
                        .default = Some(ToolPermissionMode::Auto);
                });
            });
        });

        let authorize = judge_a_build_command(&event_stream, cx);
        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging,
            "the verdict must not survive a settings change"
        );
        cx.run_until_parked();
        assert_eq!(
            judge_model.completion_count(),
            1,
            "the judge must be asked again after the settings changed"
        );
        drop(authorize);
    }

    /// ADR-F52 A11 (b): an MCP tool's real arguments reach the judge, so
    /// 「AI が判定」 decides on what the server will actually be asked to do.
    #[gpui::test]
    async fn test_permission_judge_reads_third_party_tool_input(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        let input = serde_json::json!({ "path": "/repo/notes.md", "contents": "hello" });
        let authorize = cx.update(|cx| {
            event_stream.authorize_third_party_tool(
                "MCP ツール `write` を実行",
                "mcp:files:write".to_string(),
                "write".to_string(),
                Some(&input),
                cx,
            )
        });

        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging
        );
        cx.run_until_parked();
        let request = judge_model
            .pending_completions()
            .pop()
            .expect("the judge model should have been asked");
        let prompt = request
            .messages
            .last()
            .expect("the judge prompt has a user message")
            .string_contents();
        assert!(
            prompt.contains("/repo/notes.md") && prompt.contains("hello"),
            "the judge must see the tool's real arguments: {prompt}"
        );
        assert!(
            prompt.contains("mcp:files:write"),
            "the judge must be told which server's tool it is: {prompt}"
        );

        judge_model.send_last_completion_stream_text_chunk("SAFE\nプロジェクト内の編集です");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");
        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Safe
        );
    }

    /// An MCP tool called with no arguments gives the judge nothing but the
    /// tool's own name to go on, and a name is what an MCP server once talked
    /// its way past this gate with. Every empty shape of input is asked about
    /// instead of judged (ADR-F52).
    #[gpui::test]
    async fn test_permission_judge_is_not_asked_about_an_empty_third_party_input(
        cx: &mut TestAppContext,
    ) {
        for input in [
            serde_json::json!({}),
            serde_json::Value::Null,
            serde_json::json!([]),
        ] {
            let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
            let authorize = cx.update(|cx| {
                event_stream.authorize_third_party_tool(
                    "MCP ツール `list` を実行",
                    "mcp:files:list".to_string(),
                    "list".to_string(),
                    Some(&input),
                    cx,
                )
            });

            let details = receiver.expect_permission_judge().await;
            assert_eq!(
                details.state,
                acp_thread::PermissionJudgeState::Unsafe,
                "{input} carries nothing to judge"
            );
            assert_eq!(
                details.reason,
                acp_thread::PERMISSION_JUDGE_NO_ARGUMENTS_REASON
            );
            cx.run_until_parked();
            assert_eq!(
                judge_model.completion_count(),
                0,
                "the judge must not be asked to approve a tool's name: {input}"
            );

            let authorization = receiver.expect_authorization().await;
            drop(authorization);
            authorize
                .await
                .expect_err("nothing approved the tool call: {input}");
        }
    }

    /// The judge's memory is thread-scoped, so another thread asking exactly
    /// the same question pays for its own verdict (ADR-F52).
    #[gpui::test]
    async fn test_permission_judge_does_not_reuse_across_threads(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);

        let authorize = judge_a_build_command(&event_stream, cx);
        receiver.expect_permission_judge().await;
        cx.run_until_parked();
        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");
        receiver.expect_permission_judge().await;

        let (other_thread_stream, mut other_receiver) = ToolCallEventStream::test();
        let authorize = judge_a_build_command(&other_thread_stream, cx);
        assert_eq!(
            other_receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging,
            "another thread must not inherit this thread's verdicts"
        );
        cx.run_until_parked();
        assert_eq!(
            judge_model.completion_count(),
            1,
            "another thread must ask for its own verdict"
        );
        drop(authorize);
    }

    /// A judgement still in flight is deliberately left out of what the thread
    /// saves: a thread saved mid-judgement would come back saying 「AI が判定
    /// 中…」 about a call that ended long ago. The finished verdict is saved.
    #[gpui::test]
    async fn test_permission_judge_saves_only_a_finished_judgement(cx: &mut TestAppContext) {
        let (event_stream, mut receiver, judge_model) = setup_permission_judge(cx, true);
        let permission_judge = event_stream.permission_judge.clone();

        let authorize = judge_a_build_command(&event_stream, cx);
        assert_eq!(
            receiver.expect_permission_judge().await.state,
            acp_thread::PermissionJudgeState::Judging
        );
        cx.run_until_parked();
        assert!(
            permission_judge.borrow().to_db().is_empty(),
            "a judgement still running must not reach the thread's row"
        );

        judge_model.send_last_completion_stream_text_chunk("SAFE\nビルドするだけです");
        judge_model.end_last_completion_stream();
        authorize.await.expect("a safe verdict must allow the call");
        receiver.expect_permission_judge().await;

        let saved = permission_judge.borrow().to_db();
        let judgement = saved
            .get(&LanguageModelToolUseId::from("test_id"))
            .expect("the finished verdict must reach the thread's row");
        assert_eq!(judgement.state, acp_thread::PermissionJudgeState::Safe);
        assert_eq!(judgement.reason, "ビルドするだけです");
        assert!(!judgement.reused);
        assert_eq!(
            judgement.model_id,
            judge_model.id().0.to_string(),
            "the row names the model that judged"
        );
    }

    #[gpui::test]
    async fn test_authorize_sandbox_allow_always_does_not_cache_thread_grant(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let request = SandboxRequest {
            network: crate::sandboxing::NetworkRequest::None,
            allow_fs_write_all: false,
            write_paths: vec![
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/build")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/cache")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/logs")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/secret")),
            ],
        };

        let authorize = cx.update(|cx| {
            event_stream.authorize_sandbox(
                request.clone(),
                "needs to write build artifacts".to_string(),
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.value().cloned(),
        )
        .expect("sandbox authorization should include request details");
        assert!(details.network_hosts.is_empty());
        assert!(!details.network_all_hosts);
        assert_eq!(details.allow_fs_write_all, request.allow_fs_write_all);
        assert_eq!(details.write_paths, request.write_paths);
        assert!(authorization.tool_call.title.is_undefined());
        assert!(authorization.tool_call.content.is_undefined());
        assert_eq!(
            authorization.kind,
            acp_thread::AuthorizationKind::PermissionGrant
        );

        let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
            panic!("expected flat sandbox permission options");
        };
        let options = options
            .iter()
            .map(|option| {
                (
                    option.option_id.0.as_ref(),
                    option.name.as_ref(),
                    option.kind.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            vec![
                (
                    "allow",
                    "Allow once",
                    acp_v2::PermissionOptionKind::AllowOnce
                ),
                (
                    "allow_thread",
                    "Allow for this thread",
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                (
                    "allow_always",
                    "Allow always",
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                ("deny", "Deny", acp_v2::PermissionOptionKind::RejectOnce),
            ]
        );

        let send_result = authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow_always"),
                acp_v2::PermissionOptionKind::AllowAlways,
            ));
        assert!(send_result.is_ok());
        authorize.await.unwrap();

        // 「常に許可」 persists to settings only
        let effective = event_stream.effective_sandbox_request(
            &SandboxRequest::default(),
            &agent_settings::SandboxPermissions::default(),
        );
        assert!(
            effective.write_paths.is_empty(),
            "allow always should not record an in-memory thread grant: {:?}",
            effective.write_paths
        );
    }

    /// ADR-F46: when the sandbox can't be created, the card explains why and
    /// offers exactly two choices, neither of which runs the command without a
    /// sandbox.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[gpui::test]
    async fn test_sandbox_retry_prompt_offers_only_retry_and_cancel(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let decision = cx.update(|cx| {
            event_stream.ask_to_retry_sandbox_creation(
                Some("cargo build".to_string()),
                "bwrap not found on PATH".to_string(),
                Some("installing-bubblewrap".to_string()),
                0,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        assert!(
            authorization.tool_call.title.is_undefined(),
            "the card must keep showing the command"
        );
        let details = acp_thread::sandbox_fallback_authorization_details_from_meta(
            &authorization.tool_call.meta.value().cloned(),
        )
        .expect("the retry prompt should include the failure details");
        assert_eq!(details.command.as_deref(), Some("cargo build"));
        assert_eq!(details.reason, "bwrap not found on PATH");
        assert_eq!(
            details.docs_section.as_deref(),
            Some("installing-bubblewrap")
        );
        assert!(authorization.tool_call.title.is_undefined());
        assert!(authorization.tool_call.content.is_undefined());
        assert_eq!(
            authorization.kind,
            acp_thread::AuthorizationKind::ActionChoice
        );

        let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
            panic!("expected flat retry options");
        };
        let options = options
            .iter()
            .map(|option| {
                (
                    option.option_id.0.as_ref(),
                    option.name.as_ref(),
                    option.kind.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            vec![
                ("retry", "Retry", acp_v2::PermissionOptionKind::RejectAlways),
                ("deny", "Cancel", acp_v2::PermissionOptionKind::RejectOnce),
            ]
        );

        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID),
                acp_v2::PermissionOptionKind::RejectAlways,
            ))
            .unwrap();
        assert_eq!(decision.await.unwrap(), SandboxRetryDecision::Retry);
    }

    #[test]
    fn test_sandbox_retry_label_numbers_the_next_attempt() {
        let retry_label = |retries: usize| {
            let acp_thread::PermissionOptions::Flat(options) =
                sandbox_retry_permission_options(retries)
            else {
                panic!("expected flat retry options");
            };
            options
                .into_iter()
                .find(|option| {
                    option.option_id.0.as_ref() == acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID
                })
                .expect("retry option present")
                .name
        };

        assert_eq!(retry_label(0), "Retry");
        assert_eq!(retry_label(1), "Retry (attempt 2)");
        assert_eq!(retry_label(2), "Retry (attempt 3)");
    }

    /// Cancelling records nothing for the thread: the next command gets the
    /// sandbox (or the same card) again.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[gpui::test]
    async fn test_sandbox_retry_prompt_cancel_records_nothing(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let grants = Rc::new(RefCell::new(ThreadSandboxGrants::default()));
        let (event_stream, mut receiver) = ToolCallEventStream::test_with_grants(grants.clone());
        let decision = cx.update(|cx| {
            event_stream.ask_to_retry_sandbox_creation(
                None,
                "bwrap probe failed".to_string(),
                None,
                0,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                acp_v2::PermissionOptionKind::RejectOnce,
            ))
            .unwrap();
        assert_eq!(decision.await.unwrap(), SandboxRetryDecision::Cancel);
        assert_eq!(
            grants.borrow().to_db(),
            crate::db::DbSandboxGrants::default()
        );
    }

    fn set_tool_permissions(
        cx: &mut TestAppContext,
        tool_permissions: agent_settings::ToolPermissions,
    ) {
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions = tool_permissions;
            AgentSettings::override_global(settings, cx);
        });
    }

    /// ADR-F46: auto-approval doesn't reach a command outside the sandbox. The
    /// card says so, and offers only a one-time allow or a denial.
    #[gpui::test]
    async fn test_unsandboxed_command_asks_even_with_auto_approve(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        set_tool_permissions(
            cx,
            agent_settings::ToolPermissions {
                default: ToolPermissionMode::Allow,
                tools: Default::default(),
            },
        );

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| {
            event_stream.authorize_unsandboxed_command(
                "cargo build".to_string(),
                "設定でサンドボックスが無効になっています".to_string(),
                false,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        assert_eq!(
            authorization.tool_call.title.value().map(String::as_str),
            Some("cargo build")
        );
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.clone().take(),
        )
        .expect("the card should say the command runs outside the sandbox");
        assert_eq!(
            details.outside_sandbox_reason.as_deref(),
            Some("設定でサンドボックスが無効になっています")
        );

        let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
            panic!("expected flat options");
        };
        let options = options
            .iter()
            .map(|option| {
                (
                    option.option_id.0.as_ref(),
                    option.name.as_ref(),
                    option.kind.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            vec![
                (
                    "allow",
                    "Allow once",
                    acp_v2::PermissionOptionKind::AllowOnce
                ),
                ("deny", "Deny", acp_v2::PermissionOptionKind::RejectOnce),
            ]
        );

        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();
        authorize.await.expect("a one-time allow runs the command");
    }

    /// Nothing but the one-time allow runs the command: an "always" outcome
    /// (which this card never offers) is treated as a denial, not persisted.
    #[gpui::test]
    async fn test_unsandboxed_command_treats_an_always_outcome_as_denial(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| {
            event_stream.authorize_unsandboxed_command(
                "cargo build".to_string(),
                "設定でサンドボックスが無効になっています".to_string(),
                false,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(format!("always_allow:{}", TerminalTool::NAME)),
                acp_v2::PermissionOptionKind::AllowAlways,
            ))
            .unwrap();
        assert!(authorize.await.is_err());
    }

    #[gpui::test]
    async fn test_unsandboxed_command_deny_rule_refuses_without_asking(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let mut tools = HashMap::default();
        tools.insert(
            Arc::from(TerminalTool::NAME),
            agent_settings::ToolRules {
                default: None,
                always_allow: vec![],
                always_deny: vec![
                    agent_settings::CompiledRegex::new(r"^rm\b", false)
                        .expect("valid deny pattern"),
                ],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        set_tool_permissions(
            cx,
            agent_settings::ToolPermissions {
                default: ToolPermissionMode::Allow,
                tools,
            },
        );

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| {
            event_stream.authorize_unsandboxed_command(
                "rm build.log".to_string(),
                "設定でサンドボックスが無効になっています".to_string(),
                false,
                cx,
            )
        });
        assert!(authorize.await.is_err());
        assert!(
            receiver.try_recv().is_err(),
            "a denied command must not show a card"
        );
    }

    /// A command that may write anywhere but the protected paths is nearly the
    /// same as one outside the sandbox (ADR-F46): the card says so and, like
    /// the unsandboxed card, only offers a one-time allow.
    #[gpui::test]
    async fn test_unsandboxed_command_card_for_unrestricted_writes(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let _authorize = cx.update(|cx| {
            event_stream.authorize_unsandboxed_command(
                "cargo build".to_string(),
                "設定でファイルシステムへの書き込みがすべて許可されています".to_string(),
                true,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.take(),
        )
        .expect("the card should carry the sandbox details");
        assert!(details.allow_fs_write_all);
        assert_eq!(
            details.outside_sandbox_reason.as_deref(),
            Some("設定でファイルシステムへの書き込みがすべて許可されています")
        );
    }

    /// ADR-F46: a model-requested `allow_fs_write_all` is nearly the same as
    /// running outside the sandbox, so its card only offers a one-time allow,
    /// and a standing choice (which the card never offers) is refused and
    /// recorded nowhere.
    #[gpui::test]
    async fn test_unrestricted_write_request_can_only_be_allowed_once(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let request = SandboxRequest {
            allow_fs_write_all: true,
            ..Default::default()
        };
        for standing_choice in [
            acp_thread::SandboxPermission::AllowThread,
            acp_thread::SandboxPermission::AllowAlways,
        ] {
            let grants = Rc::new(RefCell::new(ThreadSandboxGrants::default()));
            let (event_stream, mut receiver) =
                ToolCallEventStream::test_with_grants(grants.clone());
            let authorize = cx.update(|cx| {
                event_stream.authorize_sandbox(request.clone(), "rebuild".to_string(), cx)
            });
            let authorization = receiver.expect_authorization().await;
            let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
                panic!("expected flat options");
            };
            assert_eq!(
                options
                    .iter()
                    .map(|option| option.option_id.0.as_ref())
                    .collect::<Vec<_>>(),
                vec!["allow", "deny"]
            );
            authorization
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new(standing_choice.as_id()),
                    acp_v2::PermissionOptionKind::AllowAlways,
                ))
                .unwrap();
            assert!(authorize.await.is_err(), "{standing_choice:?}");
            assert_eq!(
                grants.borrow().to_db(),
                crate::db::DbSandboxGrants::default()
            );
        }

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| {
            event_stream.authorize_sandbox(request.clone(), "rebuild".to_string(), cx)
        });
        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();
        authorize.await.expect("a one-time allow runs the command");
    }

    /// Regression test: the Windows-drive (DrvFs) warning prompt must target
    /// the ACP-facing *scoped* tool-call id. When it used the raw provider id,
    /// the update matched no existing tool call, the ACP layer rejected the
    /// resulting title-less insert ("title is required for a tool call"), the
    /// event stream was torn down, and every terminal command was auto-declined
    /// without the user ever seeing a prompt.
    #[gpui::test]
    async fn test_windows_fs_warning_targets_scoped_tool_call_id(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| event_stream.authorize_windows_fs_warning(cx));

        let authorization = receiver.expect_authorization().await;
        assert_eq!(
            &authorization.tool_call.tool_call_id.0,
            &event_stream.tool_call_id().0,
            "the warning prompt must reference the scoped ACP tool-call id, \
             not the raw provider id"
        );
        assert!(Arc::ptr_eq(
            &authorization.tool_call.tool_call_id.0,
            &event_stream.tool_call_id().0,
        ));
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.value().cloned(),
        )
        .expect("warning authorization should include sandbox details");
        assert!(details.warn_windows_fs);

        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();
        authorize.await.unwrap();
    }

    /// 決定 4: the read-and-edit profile hands the model the file tools and
    /// nothing that runs a command or reaches the network. Both terminal
    /// variants are configured under the single `terminal` name, so leaving
    /// that name out has to drop the sandboxed variant too.
    #[gpui::test]
    async fn test_edit_profile_enables_file_tools_only(cx: &mut TestAppContext) {
        use feature_flags::FeatureFlagAppExt as _;

        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model, cx);
                thread
                    .add_default_tools(Rc::new(crate::tests::FakeThreadEnvironment::default()), cx);
            });
        });

        let tool_names = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                thread.read_with(cx, |thread, cx| {
                    thread
                        .enabled_tools(cx)
                        .keys()
                        .map(|name| name.to_string())
                        .collect::<Vec<_>>()
                })
            })
        };

        // Only one terminal variant exists at a time and both are exposed
        // under the `terminal` name, so the profile has to drop it in either
        // sandbox state.
        for sandboxing in [false, true] {
            cx.update(|cx| cx.update_flags(sandboxing, vec!["sandboxing".to_string()]));

            cx.update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx)
                });
            });
            assert!(
                tool_names(cx).iter().any(|name| name == TerminalTool::NAME),
                "with sandboxing {sandboxing} the write profile still hands over a terminal, \
                 so the edit profile's missing one is that profile's doing"
            );

            cx.update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.set_profile(AgentProfileId(builtin_profiles::EDIT.into()), cx)
                });
            });
            let tools = tool_names(cx);
            let enabled = |name: &str| tools.iter().any(|tool| tool == name);

            for name in [
                EditFileTool::NAME,
                WriteFileTool::NAME,
                CreateDirectoryTool::NAME,
                ReadFileTool::NAME,
                GrepTool::NAME,
                ListDirectoryTool::NAME,
                FindPathTool::NAME,
                DiagnosticsTool::NAME,
                RepoMapTool::NAME,
                GitDiffTool::NAME,
            ] {
                assert!(
                    enabled(name),
                    "{name} should be enabled by the edit profile"
                );
            }
            for name in [
                TerminalTool::NAME,
                SandboxedTerminalTool::NAME,
                FetchTool::NAME,
                WebSearchTool::NAME,
                DeletePathTool::NAME,
                MovePathTool::NAME,
                CopyPathTool::NAME,
                SpawnAgentTool::NAME,
                GitTool::NAME,
            ] {
                assert!(
                    !enabled(name),
                    "{name} should be disabled by the edit profile"
                );
            }
        }
    }

    /// ADR-F96 stage 2: the system prompt is built for every request, so lifting a thread's
    /// network restriction tells the model from the next turn on, and keeping it again takes
    /// that back. A choice the settings do not allow changes nothing in the prompt either.
    #[gpui::test]
    async fn test_system_prompt_follows_the_thread_network_choice(cx: &mut TestAppContext) {
        use feature_flags::FeatureFlagAppExt as _;
        use gpui::UpdateGlobal as _;

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["sandboxing".to_string()]);
        });
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({})).await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let thread = cx.update(|cx| {
            cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    cx.new(|_cx| prompt_store::ProjectContext::default()),
                    cx.new(|cx| {
                        ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                    }),
                    Templates::new(),
                    None,
                    cx,
                )
            })
        });
        let system_prompt = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let messages = thread
                    .read(cx)
                    .build_request_messages(vec!["terminal".into()], cx);
                let system = messages.first().expect("a system message");
                assert_eq!(system.role, Role::System);
                system.string_contents()
            })
        };
        let says_lifted = |cx: &mut TestAppContext| {
            let prompt = system_prompt(cx);
            assert!(prompt.contains("## Terminal sandbox"));
            let lifted = prompt.contains("the network restriction is lifted for this thread");
            assert_eq!(
                prompt.contains("outbound network access is blocked"),
                !lifted
            );
            lifted
        };
        let choose = |choice: Option<bool>, cx: &mut TestAppContext| {
            cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(choice, cx)));
        };

        assert!(!says_lifted(cx));
        choose(Some(false), cx);
        assert!(
            !says_lifted(cx),
            "lifting the restriction is not allowed in the settings"
        );

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{ "agent": { "sandbox_permissions": { "allow_unrestricted_network": true } } }"#,
                        cx,
                    )
                    .result()
                    .expect("valid user settings");
            });
        });
        assert!(says_lifted(cx));
        choose(Some(true), cx);
        assert!(
            !says_lifted(cx),
            "keeping the restriction again takes it back"
        );
    }

    /// ADR-F96: the chat input's sandbox switch turns the sandbox off for its thread only while
    /// running outside the sandbox is allowed (ADR-F92), and back on whatever the settings say.
    /// A new thread starts from the project's default, and without one the settings decide; a
    /// project of several folders leaves the sandbox only when every folder's default says so.
    #[gpui::test]
    async fn test_thread_sandbox_choice(cx: &mut TestAppContext) {
        use feature_flags::FeatureFlagAppExt as _;
        use gpui::UpdateGlobal as _;
        use util::path;

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["sandboxing".to_string()]);
        });
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/a"), json!({})).await;
        fs.insert_tree(path!("/b"), json!({})).await;
        let project = Project::test(fs, [path!("/a").as_ref(), path!("/b").as_ref()], cx).await;
        let (thread, subagent) = cx.update(|cx| {
            let project_context = cx.new(|_cx| prompt_store::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| ContextServerRegistry::new(context_server_store, cx));
            let thread = cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    project_context,
                    context_server_registry,
                    Templates::new(),
                    None,
                    cx,
                )
            });
            let subagent = cx.new(|cx| {
                let mut subagent = Thread::new(
                    project.clone(),
                    cx.new(|_cx| prompt_store::ProjectContext::default()),
                    cx.new(|cx| {
                        ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                    }),
                    Templates::new(),
                    None,
                    cx,
                );
                subagent.inherit_parent_settings(&thread, cx);
                subagent
            });
            thread.update(cx, |thread, _| {
                thread.running_subagents.push(subagent.downgrade())
            });
            (thread, subagent)
        });
        let set_user_settings = |json: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                settings::SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_user_settings(json, cx)
                        .result()
                        .expect("valid user settings");
                });
            });
        };
        let new_thread = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                cx.new(|cx| {
                    Thread::new(
                        project.clone(),
                        cx.new(|_cx| prompt_store::ProjectContext::default()),
                        cx.new(|cx| {
                            ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                        }),
                        Templates::new(),
                        None,
                        cx,
                    )
                })
            })
        };
        let sandboxed_in = |thread: &Entity<Thread>, cx: &mut TestAppContext| {
            cx.update(|cx| {
                let thread = thread.read(cx);
                assert_eq!(
                    thread.sandboxing_enabled(cx),
                    !thread.sandbox_turned_off(cx)
                );
                thread.sandboxing_enabled(cx)
            })
        };
        let sandboxed = |cx: &mut TestAppContext| sandboxed_in(&thread, cx);
        let choose = |choice: Option<bool>, cx: &mut TestAppContext| {
            cx.update(|cx| thread.update(cx, |thread, cx| thread.set_sandbox_choice(choice, cx)));
        };

        assert!(sandboxed(cx));
        choose(Some(false), cx);
        assert!(sandboxed(cx), "running outside the sandbox is not allowed");

        set_user_settings(
            r#"{ "agent": { "sandbox_permissions": { "allow_outside_sandbox": true } } }"#,
            cx,
        );
        assert!(!sandboxed(cx));
        assert!(
            !cx.update(|cx| subagent.read(cx).sandboxing_enabled(cx)),
            "the subagent follows"
        );

        set_user_settings(
            r#"{ "agent": { "sandbox_permissions": { "allow_outside_sandbox": true, "allow_unsandboxed": true } } }"#,
            cx,
        );
        choose(Some(true), cx);
        assert!(sandboxed(cx), "the thread's choice wins over the settings");
        choose(None, cx);
        assert!(!sandboxed(cx), "without a choice the settings decide");

        let (key_a, key_b) = cx.update(|cx| {
            let keys = project::agent_sandbox::project_thread_defaults_keys(project.read(cx), cx);
            (keys[0].clone(), keys[1].clone())
        });
        let with_defaults = |a: serde_json::Value, b: serde_json::Value| {
            let mut defaults = serde_json::Map::new();
            defaults.insert(key_a.clone(), a);
            defaults.insert(key_b.clone(), b);
            json!({ "agent": {
                "sandbox_permissions": { "allow_outside_sandbox": true },
                "project_thread_defaults": defaults,
            }})
            .to_string()
        };
        set_user_settings(&with_defaults(json!({ "sandbox": false }), json!({})), cx);
        assert!(
            sandboxed_in(&new_thread(cx), cx),
            "a folder that says nothing keeps the sandbox"
        );
        set_user_settings(
            &with_defaults(json!({ "sandbox": false }), json!({ "sandbox": false })),
            cx,
        );
        assert!(
            sandboxed(cx),
            "the default is for new threads, not this one"
        );
        let new = new_thread(cx);
        assert!(!sandboxed_in(&new, cx), "every folder says so");
        cx.update(|cx| new.update(cx, |thread, cx| thread.set_sandbox_choice(Some(true), cx)));
        assert!(
            sandboxed_in(&new, cx),
            "the thread's choice wins over the project's default"
        );
    }

    /// ADR-F96 stage 2: the chat input's network switch lifts its thread's network restriction
    /// (and its subagents') only while `allow_unrestricted_network` allows it. Lifted, the
    /// thread's commands get the sandbox's unrestricted network and no host needs asking for;
    /// kept, a thread restricts even where the settings allow every host. A new thread starts
    /// from the project's default, which every folder has to agree on.
    #[gpui::test]
    async fn test_thread_network_choice(cx: &mut TestAppContext) {
        use feature_flags::FeatureFlagAppExt as _;
        use gpui::UpdateGlobal as _;
        use util::path;

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["sandboxing".to_string()]);
        });
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/a"), json!({})).await;
        fs.insert_tree(path!("/b"), json!({})).await;
        let project = Project::test(fs, [path!("/a").as_ref(), path!("/b").as_ref()], cx).await;
        let new_thread = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                cx.new(|cx| {
                    Thread::new(
                        project.clone(),
                        cx.new(|_cx| prompt_store::ProjectContext::default()),
                        cx.new(|cx| {
                            ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                        }),
                        Templates::new(),
                        None,
                        cx,
                    )
                })
            })
        };
        let thread = new_thread(cx);
        let subagent = new_thread(cx);
        cx.update(|cx| {
            subagent.update(cx, |subagent, cx| {
                subagent.inherit_parent_settings(&thread, cx)
            });
            thread.update(cx, |thread, _| {
                thread.running_subagents.push(subagent.downgrade())
            });
        });
        let set_user_settings = |json: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                settings::SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_user_settings(json, cx)
                        .result()
                        .expect("valid user settings");
                });
            });
        };
        let unrestricted_in = |thread: &Entity<Thread>, cx: &mut TestAppContext| {
            cx.update(|cx| {
                let thread = thread.read(cx);
                let unrestricted = thread.network_restriction_turned_off(cx);
                let permissions = thread.sandbox_permissions(cx);
                assert_eq!(permissions.allow_all_hosts, unrestricted);
                assert_eq!(
                    crate::sandboxing::settings_sandbox_policy(&permissions).network
                        == sandbox::SandboxNetPolicy::Unrestricted,
                    unrestricted,
                    "lifting the restriction is the sandbox's own unrestricted network"
                );
                unrestricted
            })
        };
        let unrestricted = |cx: &mut TestAppContext| unrestricted_in(&thread, cx);
        let choose = |choice: Option<bool>, cx: &mut TestAppContext| {
            cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(choice, cx)));
        };
        // Whether a host this thread never granted can be reached without a card.
        let host_needs_no_card = |cx: &mut TestAppContext| {
            let (event_stream, mut receiver) =
                cx.update(|cx| ToolCallEventStream::test_for_thread(&thread, cx));
            let request = SandboxRequest {
                network: crate::sandboxing::NetworkRequest::Hosts(vec![
                    http_proxy::HostPattern::parse("example.com").expect("a host pattern"),
                ]),
                ..Default::default()
            };
            let authorization =
                cx.update(|cx| event_stream.authorize_sandbox(request, String::new(), cx));
            cx.run_until_parked();
            let asked = matches!(
                receiver.0.try_recv(),
                Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))
            );
            drop(authorization);
            !asked
        };

        assert!(!unrestricted(cx));
        assert!(!host_needs_no_card(cx));
        choose(Some(false), cx);
        assert!(
            !unrestricted(cx),
            "lifting the restriction is not allowed in the settings"
        );
        assert!(!host_needs_no_card(cx));

        set_user_settings(
            r#"{ "agent": { "sandbox_permissions": { "allow_unrestricted_network": true } } }"#,
            cx,
        );
        assert!(unrestricted(cx));
        assert!(host_needs_no_card(cx));
        assert!(unrestricted_in(&subagent, cx), "the subagent follows");
        cx.update(|cx| {
            let (event_stream, _receiver) = ToolCallEventStream::test_for_thread(&thread, cx);
            assert!(event_stream.network_restriction_turned_off_by_thread(cx));
            assert_eq!(
                event_stream
                    .effective_sandbox_request(
                        &SandboxRequest::default(),
                        &event_stream.sandbox_permissions(cx)
                    )
                    .network,
                crate::sandboxing::NetworkRequest::AnyHost,
                "every command of the thread may reach any host"
            );
        });

        choose(Some(true), cx);
        assert!(!unrestricted(cx));
        assert!(!unrestricted_in(&subagent, cx), "the subagent follows back");

        set_user_settings(
            r#"{ "agent": { "sandbox_permissions": { "allow_unrestricted_network": true, "allow_all_hosts": true } } }"#,
            cx,
        );
        assert!(
            !unrestricted(cx),
            "the thread's choice wins over the settings"
        );
        choose(None, cx);
        assert!(unrestricted(cx), "without a choice the settings decide");

        let (key_a, key_b) = cx.update(|cx| {
            let keys = project::agent_sandbox::project_thread_defaults_keys(project.read(cx), cx);
            (keys[0].clone(), keys[1].clone())
        });
        let with_defaults = |a: serde_json::Value, b: serde_json::Value| {
            let mut defaults = serde_json::Map::new();
            defaults.insert(key_a.clone(), a);
            defaults.insert(key_b.clone(), b);
            json!({ "agent": {
                "sandbox_permissions": { "allow_unrestricted_network": true },
                "project_thread_defaults": defaults,
            }})
            .to_string()
        };
        set_user_settings(&with_defaults(json!({ "network": false }), json!({})), cx);
        assert!(
            !unrestricted_in(&new_thread(cx), cx),
            "a folder that says nothing keeps the restriction"
        );
        set_user_settings(
            &with_defaults(json!({ "network": false }), json!({ "network": false })),
            cx,
        );
        let new = new_thread(cx);
        assert!(unrestricted_in(&new, cx), "every folder says so");
        assert_eq!(cx.update(|cx| new.read(cx).network_choice()), Some(false));
    }

    /// ADR-F96 stage 2: `allow_unrestricted_network` counts only where the user's own settings
    /// file has it and the merged settings agree, so that settings layered over the user's file
    /// can neither turn it on behind the user's back nor be overruled by it.
    #[gpui::test]
    async fn test_unrestricted_network_needs_the_user_file_and_the_merged_settings(
        cx: &mut TestAppContext,
    ) {
        use feature_flags::FeatureFlagAppExt as _;
        use gpui::UpdateGlobal as _;

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["sandboxing".to_string()]);
        });
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({})).await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let thread = cx.update(|cx| {
            cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    cx.new(|_cx| prompt_store::ProjectContext::default()),
                    cx.new(|cx| {
                        ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                    }),
                    Templates::new(),
                    None,
                    cx,
                )
            })
        });
        cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(Some(false), cx)));
        let set_settings = |user: &str, server: &str, cx: &mut TestAppContext| {
            cx.update(|cx| {
                settings::SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_user_settings(user, cx)
                        .result()
                        .expect("valid user settings");
                    store
                        .set_server_settings(server, cx)
                        .expect("valid server settings");
                });
            });
        };
        let unrestricted = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let allowed = project::agent_sandbox::unrestricted_network_allowed(cx);
                assert_eq!(thread.read(cx).network_restriction_turned_off(cx), allowed);
                allowed
            })
        };
        const ON: &str =
            r#"{ "agent": { "sandbox_permissions": { "allow_unrestricted_network": true } } }"#;
        const OFF: &str =
            r#"{ "agent": { "sandbox_permissions": { "allow_unrestricted_network": false } } }"#;

        set_settings(ON, "", cx);
        assert!(unrestricted(cx));
        set_settings("{}", ON, cx);
        assert!(
            !unrestricted(cx),
            "settings over the user's file cannot turn it on"
        );
        set_settings(ON, OFF, cx);
        assert!(
            !unrestricted(cx),
            "settings over the user's file that keep it off win"
        );
    }

    /// ADR-F96 stage 2: with its thread's network restriction lifted, a fetch reaches a host
    /// nobody granted without a card, while loopback and private addresses stay refused (SSRF);
    /// a sandboxed command's card says why it may reach any host, and asking for particular
    /// hosts is refused as pointless.
    #[gpui::test]
    async fn test_thread_network_choice_in_fetch_and_terminal(cx: &mut TestAppContext) {
        use feature_flags::FeatureFlagAppExt as _;
        use gpui::UpdateGlobal as _;

        crate::tests::init_test(cx);
        let set_default_permission =
            |mode: settings::ToolPermissionMode, cx: &mut TestAppContext| {
                cx.update(|cx| {
                    settings::SettingsStore::update_global(cx, |store, cx| {
                        store.update_user_settings(cx, |content| {
                            let agent = content.agent.get_or_insert_default();
                            agent
                                .sandbox_permissions
                                .get_or_insert_default()
                                .allow_unrestricted_network = Some(true);
                            agent.tool_permissions.get_or_insert_default().default = Some(mode);
                        });
                    });
                });
            };
        cx.update(|cx| cx.update_flags(true, vec!["sandboxing".to_string()]));
        set_default_permission(settings::ToolPermissionMode::Allow, cx);
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/root", json!({})).await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let thread = cx.update(|cx| {
            cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    cx.new(|_cx| prompt_store::ProjectContext::default()),
                    cx.new(|cx| {
                        ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                    }),
                    Templates::new(),
                    None,
                    cx,
                )
            })
        });
        let choose = |choice: Option<bool>, cx: &mut TestAppContext| {
            cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(choice, cx)));
        };

        let http_client = gpui::http_client::FakeHttpClient::create(|request| async move {
            let uri = request.uri().to_string();
            assert!(
                !uri.contains("10.0.0.5") && !uri.contains("localhost"),
                "a local or private address must never be requested, but saw {uri}"
            );
            Ok(gpui::http_client::Response::builder()
                .status(200)
                .header("content-type", "text/plain")
                .body("hello".into())
                .expect("a response"))
        });
        #[allow(clippy::arc_with_non_send_sync)]
        let fetch = Arc::new(crate::FetchTool::new(http_client));
        let fetch_asks = |url: &str, cx: &mut TestAppContext| {
            let (event_stream, mut receiver) =
                cx.update(|cx| ToolCallEventStream::test_for_thread(&thread, cx));
            let input: crate::FetchToolInput =
                serde_json::from_value(json!({ "url": url })).expect("a fetch input");
            let task = cx.update(|cx| {
                fetch
                    .clone()
                    .run(crate::ToolInput::resolved(input), event_stream, cx)
            });
            cx.run_until_parked();
            let asked = matches!(
                receiver.0.try_recv(),
                Ok(Ok(ThreadEvent::ToolCallAuthorization(_)))
            );
            drop(task);
            asked
        };
        let fetch_error = |url: &str, cx: &mut TestAppContext| {
            let (event_stream, _receiver) =
                cx.update(|cx| ToolCallEventStream::test_for_thread(&thread, cx));
            let input: crate::FetchToolInput =
                serde_json::from_value(json!({ "url": url })).expect("a fetch input");
            cx.update(|cx| {
                fetch
                    .clone()
                    .run(crate::ToolInput::resolved(input), event_stream, cx)
            })
        };

        assert!(
            fetch_asks("https://example.com/page", cx),
            "a restricted thread asks for the host"
        );
        choose(Some(false), cx);
        assert!(
            !fetch_asks("https://example.com/page", cx),
            "a lifted restriction asks for no host"
        );
        for url in ["http://10.0.0.5/internal", "http://localhost:3000/api"] {
            let error = fetch_error(url, cx)
                .await
                .expect_err("a local or private address stays refused");
            assert!(error.contains("isn't allowed"), "{url}: {error}");
        }

        let environment = Rc::new(cx.update(|cx| {
            crate::tests::FakeThreadEnvironment::default().with_terminal(
                crate::tests::FakeTerminalHandle::new_with_immediate_exit(cx, 0),
            )
        }));
        #[allow(clippy::arc_with_non_send_sync)]
        let terminal = Arc::new(SandboxedTerminalTool::new(
            project.clone(),
            environment.clone(),
        ));
        let run_terminal = |input: serde_json::Value, cx: &mut TestAppContext| {
            let (event_stream, receiver) =
                cx.update(|cx| ToolCallEventStream::test_for_thread(&thread, cx));
            let input: crate::SandboxedTerminalToolInput =
                serde_json::from_value(input).expect("a terminal input");
            let task = cx.update(|cx| {
                terminal
                    .clone()
                    .run(crate::ToolInput::resolved(input), event_stream, cx)
            });
            (task, receiver)
        };

        let (task, _receiver) = run_terminal(
            json!({
                "command": "curl https://github.com",
                "cd": "root",
                "allow_hosts": ["github.com"],
                "reason": "fetch from github",
            }),
            cx,
        );
        let error = task
            .await
            .expect_err("asking for particular hosts is pointless");
        assert!(
            error.contains("Unrestricted network access is enabled for this thread"),
            "{error}"
        );
        assert_eq!(environment.terminal_creation_count(), 0);

        set_default_permission(settings::ToolPermissionMode::Confirm, cx);
        let (task, mut receiver) = run_terminal(json!({ "command": "echo hi", "cd": "root" }), cx);
        let authorization = receiver.expect_authorization().await;
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.clone().take(),
        )
        .expect("the card says the network restriction is off");
        assert!(details.network_all_hosts);
        assert_eq!(
            details.reason,
            "The network restriction is turned off for this thread"
        );
        drop(authorization);
        assert!(task.await.is_err(), "an unanswered card runs nothing");
        assert_eq!(environment.terminal_creation_count(), 0);

        choose(Some(true), cx);
        let (task, mut receiver) = run_terminal(json!({ "command": "echo hi", "cd": "root" }), cx);
        let authorization = receiver.expect_authorization().await;
        assert!(
            acp_thread::sandbox_authorization_details_from_meta(
                &authorization.tool_call.meta.clone().take()
            )
            .is_none(),
            "a restricted thread's card is as before"
        );
        drop(authorization);
        assert!(task.await.is_err());
    }

    /// ADR-F89: the browser tools reach the model only while the built-in
    /// browser is there and `browser.ai_control` is on, and turning it on or
    /// off takes effect on the thread's next request. The `ask` profile gets
    /// only the tools that read the page.
    #[gpui::test]
    async fn test_browser_tools_follow_the_ai_control_setting(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ToggledBrowser(AtomicBool);

        impl browser_control::BrowserControl for ToggledBrowser {
            fn is_enabled(&self, _cx: &App) -> bool {
                self.0.load(Ordering::SeqCst)
            }

            fn run(
                &self,
                _project: &Entity<Project>,
                _command: browser_control::BrowserCommand,
                _cx: &mut App,
            ) -> Task<Result<browser_control::BrowserOutput>> {
                Task::ready(Ok(browser_control::BrowserOutput::default()))
            }
        }

        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model, cx);
                thread
                    .add_default_tools(Rc::new(crate::tests::FakeThreadEnvironment::default()), cx);
                thread.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx);
            });
        });
        let browser_tools = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                thread.read_with(cx, |thread, cx| {
                    thread
                        .enabled_tools(cx)
                        .keys()
                        .filter(|name| crate::is_browser_tool(name))
                        .map(|name| name.to_string())
                        .collect::<Vec<_>>()
                })
            })
        };
        let all_browser_tools = || {
            let mut names = crate::BROWSER_TOOL_NAMES
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>();
            names.sort();
            names
        };

        assert_eq!(
            browser_tools(cx),
            Vec::<String>::new(),
            "no browser has registered itself"
        );
        let browser = Arc::new(ToggledBrowser(AtomicBool::new(false)));
        cx.update(|cx| cx.set_global(browser_control::GlobalBrowserControl(browser.clone())));
        assert_eq!(
            browser_tools(cx),
            Vec::<String>::new(),
            "the setting is off"
        );

        browser.0.store(true, Ordering::SeqCst);
        assert_eq!(browser_tools(cx), all_browser_tools());

        // ADR-F102: the thread's MCP menu turns them off on its own.
        let browser_off = McpSelection {
            browser_off: true,
            ..McpSelection::default()
        };
        cx.update(|cx| thread.update(cx, |thread, cx| thread.set_mcp_selection(browser_off, cx)));
        assert_eq!(browser_tools(cx), Vec::<String>::new());
        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_mcp_selection(McpSelection::default(), cx)
            })
        });
        assert_eq!(browser_tools(cx), all_browser_tools());

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_profile(AgentProfileId(builtin_profiles::ASK.into()), cx)
            });
        });
        let mut reading = vec![
            "browser_tabs",
            "browser_page_text",
            "browser_snapshot",
            "browser_find",
            "browser_screenshot",
            "browser_console",
            "browser_network",
            "browser_wait_for",
        ];
        reading.sort_unstable();
        assert_eq!(browser_tools(cx), reading);

        browser.0.store(false, Ordering::SeqCst);
        assert_eq!(browser_tools(cx), Vec::<String>::new());
    }

    /// 決定 3: every choice on the card for a path outside the project has to
    /// mean what it says. The choice that names the path writes a pattern and
    /// is kept; the tool-wide one writes the tool's default, which out here
    /// wouldn't stop the next prompt while it silently approved the tool
    /// everywhere inside the project, so it is gone.
    #[gpui::test]
    async fn test_outside_project_card_offers_only_path_scoped_choices(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let outside = "/etc/hosts".to_string();
        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let context = ToolPermissionContext::new(EditFileTool::NAME, vec![outside.clone()]);
        let _authorize =
            cx.update(|cx| event_stream.authorize_outside_project("編集", context, cx));
        let authorization = receiver.expect_authorization().await;

        let acp_thread::PermissionOptions::Dropdown(choices) = &authorization.options else {
            panic!("a path card is a plain dropdown");
        };

        // The builder does offer that choice for this very context, so the
        // card's not having it is this code's doing.
        let offered_by_the_builder =
            ToolPermissionContext::new(EditFileTool::NAME, vec![outside.clone()])
                .build_permission_options();
        let acp_thread::PermissionOptions::Dropdown(offered_by_the_builder) =
            &offered_by_the_builder
        else {
            panic!("a path card is a plain dropdown");
        };
        assert!(
            offered_by_the_builder
                .iter()
                .any(|choice| choice.sub_patterns.is_empty()
                    && matches!(choice.allow.kind, acp_v2::PermissionOptionKind::AllowAlways)),
            "the tool-wide choice is what this card has to drop"
        );

        assert!(
            !choices.iter().any(|choice| choice.sub_patterns.is_empty()
                && matches!(choice.allow.kind, acp_v2::PermissionOptionKind::AllowAlways)),
            "no choice may write the tool's own default here, but the card offers {:?}",
            choices
                .iter()
                .map(|choice| choice.label())
                .collect::<Vec<_>>()
        );
        // The once-only pair `run_authorization_loop` auto-resolves against is
        // untouched.
        for kind in [
            acp_v2::PermissionOptionKind::AllowOnce,
            acp_v2::PermissionOptionKind::RejectOnce,
        ] {
            assert!(
                authorization
                    .options
                    .first_option_of_kind(kind.clone())
                    .is_some(),
                "{kind:?} has to stay on the card"
            );
        }

        let standing = choices
            .iter()
            .find(|choice| !choice.sub_patterns.is_empty())
            .expect("the choice that names this path is still offered");
        assert!(
            matches!(
                standing.allow.kind,
                acp_v2::PermissionOptionKind::AllowAlways
            ),
            "the surviving standing choice is the always-allow one"
        );
        assert!(
            matches!(
                standing.build_outcome(true).params,
                Some(acp_thread::SelectedPermissionParams::Terminal { .. })
            ),
            "it carries patterns, so pressing it writes a pattern instead of the tool's default"
        );

        // Pressing it has to lift the prompt for what it named — and for
        // nothing else. The label is the containing directory, so that is the
        // scope asserted here.
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            settings.tool_permissions.tools.insert(
                Arc::from(EditFileTool::NAME),
                agent_settings::ToolRules {
                    default: None,
                    always_allow: standing
                        .sub_patterns
                        .iter()
                        .map(|pattern| {
                            agent_settings::CompiledRegex::new(pattern, false)
                                .expect("the offered pattern compiles")
                        })
                        .collect(),
                    always_deny: Vec::new(),
                    always_confirm: Vec::new(),
                    invalid_patterns: Vec::new(),
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);

            let settings = agent_settings::AgentSettings::get_global(cx);
            assert_eq!(
                decide_permission_for_paths_outside_project(
                    EditFileTool::NAME,
                    std::slice::from_ref(&outside),
                    settings,
                ),
                ToolPermissionDecision::Allow,
                "the path the choice named no longer prompts"
            );
            assert_eq!(
                decide_permission_for_paths_outside_project(
                    EditFileTool::NAME,
                    &["/var/tmp/notes".to_string()],
                    settings,
                ),
                ToolPermissionDecision::Confirm,
                "another place outside the project still prompts"
            );
            assert_eq!(
                crate::decide_permission_for_paths(
                    EditFileTool::NAME,
                    &["root/src/main.rs".to_string()],
                    settings,
                ),
                ToolPermissionDecision::Confirm,
                "and the tool's default is untouched, so nothing inside the project \
                 was approved along the way"
            );
        });
    }

    /// 決定 1: the Windows-drive (DrvFs) warning is a property of where the
    /// project lives, not of the command, so 「続行」 answers it for the rest of
    /// the thread. 「中止」 is not remembered, and another thread is asked on
    /// its own.
    #[gpui::test]
    async fn test_windows_fs_warning_is_asked_once_per_thread(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let accept = |authorization: ToolCallAuthorization| {
            authorization
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new(
                        acp_thread::SandboxPermission::AllowOnce.as_id(),
                    ),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ))
                .expect("the warning prompt should still be waiting");
        };

        let grants = Rc::new(RefCell::new(ThreadSandboxGrants::default()));
        let (event_stream, mut receiver) = ToolCallEventStream::test_with_grants(grants.clone());
        let authorize = cx.update(|cx| event_stream.authorize_windows_fs_warning(cx));
        accept(receiver.expect_authorization().await);
        authorize.await.expect("continuing runs the command");

        let (event_stream, mut receiver) = ToolCallEventStream::test_with_grants(grants.clone());
        cx.update(|cx| event_stream.authorize_windows_fs_warning(cx))
            .await
            .expect("the accepted warning no longer gates the thread's commands");
        assert!(
            receiver.try_recv().is_err(),
            "the warning must not be shown twice in the same thread"
        );

        // The acknowledgement is not a grant: nothing was recorded, so a
        // reopened thread (which restores only the persisted grants) asks
        // again.
        assert_eq!(
            grants.borrow().to_db(),
            crate::db::DbSandboxGrants::default()
        );

        let other_thread = Rc::new(RefCell::new(ThreadSandboxGrants::default()));
        let (event_stream, mut receiver) =
            ToolCallEventStream::test_with_grants(other_thread.clone());
        let authorize = cx.update(|cx| event_stream.authorize_windows_fs_warning(cx));
        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                acp_v2::PermissionOptionKind::RejectOnce,
            ))
            .unwrap();
        assert!(
            authorize.await.is_err(),
            "another thread is asked on its own, and aborting cancels the command"
        );

        let (event_stream, mut receiver) = ToolCallEventStream::test_with_grants(other_thread);
        let authorize = cx.update(|cx| event_stream.authorize_windows_fs_warning(cx));
        accept(receiver.expect_authorization().await);
        authorize
            .await
            .expect("an abort must not be remembered, so the next command asks again");
    }

    #[test]
    fn test_auto_resolve_permission_outcome_uses_once_only_options() {
        let options = acp_thread::PermissionOptions::Dropdown(vec![
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("always_allow:test_tool"),
                    "Always allow",
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("always_deny:test_tool"),
                    "Always deny",
                    acp_v2::PermissionOptionKind::RejectAlways,
                ),
                sub_patterns: vec![],
            },
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    "Allow once",
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    "Deny once",
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
                sub_patterns: vec![],
            },
        ]);

        let allow = auto_resolve_permission_outcome(&options, true)
            .expect("allow auto-resolve should use once-only option");
        assert_eq!(allow.option_id, acp_v2::PermissionOptionId::new("allow"));
        assert_eq!(allow.option_kind, acp_v2::PermissionOptionKind::AllowOnce);

        let deny = auto_resolve_permission_outcome(&options, false)
            .expect("deny auto-resolve should use once-only option");
        assert_eq!(deny.option_id, acp_v2::PermissionOptionId::new("deny"));
        assert_eq!(deny.option_kind, acp_v2::PermissionOptionKind::RejectOnce);
    }

    #[test]
    fn test_retry_strategy_does_not_retry_status_less_provider_rejection() {
        // A rejection like OpenAI's `cyber_policy` content-policy error has
        // no HTTP status of its own (it arrives as a Zed cloud upstream
        // error code); retrying sends the identical request and gets the
        // identical rejection, so it must not retry.
        let error = LanguageModelCompletionError::from_provider_response(
            language_model::OPEN_AI_PROVIDER_NAME,
            None,
            Some("cyber_policy".to_string()),
            "This content was flagged as potentially violating our terms of use.".to_string(),
            None,
            language_model::ProviderErrorCategory::Other,
        );
        let LanguageModelCompletionError::ProviderRejection {
            category,
            code,
            message,
            ..
        } = &error
        else {
            panic!("expected a ProviderRejection, got {error:?}");
        };
        assert_eq!(*category, language_model::ProviderErrorCategory::Other);
        assert_eq!(code.as_deref(), Some("cyber_policy"));
        assert_eq!(
            message,
            "This content was flagged as potentially violating our terms of use."
        );

        assert!(Thread::retry_strategy_for(&error).is_none());
    }

    #[test]
    fn test_retry_strategy_does_not_retry_non_retryable_status() {
        // 401 Unauthorized is permanent: retrying with the same credentials
        // fails the same way.
        let error = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("Anthropic"),
            http_client::StatusCode::UNAUTHORIZED,
            "invalid x-api-key".to_string(),
            None,
        );
        assert!(Thread::retry_strategy_for(&error).is_none());
    }

    #[test]
    fn test_retry_strategy_retries_status_less_transient_category() {
        let error = LanguageModelCompletionError::from_provider_response(
            language_model::ANTHROPIC_PROVIDER_NAME,
            None,
            Some("rate_limit_error".to_string()),
            "Rate limit exceeded".to_string(),
            None,
            language_model::ProviderErrorCategory::RateLimit,
        );

        assert_eq!(
            Thread::retry_strategy_for(&error),
            Some(RetryStrategy::ExponentialBackoff)
        );
    }

    #[test]
    fn test_retry_strategy_uses_exponential_backoff_without_retry_after() {
        for status in [
            http_client::StatusCode::TOO_MANY_REQUESTS,
            http_client::StatusCode::INTERNAL_SERVER_ERROR,
            http_client::StatusCode::SERVICE_UNAVAILABLE,
            http_client::StatusCode::from_u16(529).unwrap(),
        ] {
            let error = LanguageModelCompletionError::from_http_status(
                language_model::LanguageModelProviderName::new("Anthropic"),
                status,
                "upstream failure".to_string(),
                None,
            );
            let strategy = Thread::retry_strategy_for(&error)
                .unwrap_or_else(|| panic!("expected a retry strategy for status {status}"));
            assert_eq!(
                strategy,
                RetryStrategy::ExponentialBackoff,
                "status {status} should use exponential backoff when no retry_after is given"
            );
            assert_eq!(strategy.delay_after(&error, 0), None);
            assert_eq!(
                strategy.delay_after(&error, 1),
                Some(BASE_RETRY_DELAY),
                "first retry should use the base delay"
            );
            assert_eq!(
                strategy.delay_after(&error, 2),
                Some(BASE_RETRY_DELAY * 2),
                "second retry should double the delay"
            );
            assert_eq!(
                strategy.delay_after(&error, MAX_RETRY_ATTEMPTS + 1),
                None,
                "retrying should stop once attempts are exhausted"
            );
        }
    }

    #[test]
    fn test_retry_strategy_honors_retry_after_with_a_fixed_delay() {
        let retry_after = Duration::from_secs(3);
        let error = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("Anthropic"),
            http_client::StatusCode::TOO_MANY_REQUESTS,
            "rate limited".to_string(),
            Some(retry_after),
        );
        let strategy = Thread::retry_strategy_for(&error).expect("429 should retry");
        assert_eq!(
            strategy,
            RetryStrategy::FixedDelay {
                delay: retry_after,
                max_attempts: MAX_RETRY_ATTEMPTS,
            }
        );
        // The delay stays fixed across attempts, unlike exponential backoff.
        assert_eq!(strategy.delay_after(&error, 1), Some(retry_after));
        assert_eq!(
            strategy.delay_after(&error, MAX_RETRY_ATTEMPTS),
            Some(retry_after)
        );
        assert_eq!(strategy.delay_after(&error, MAX_RETRY_ATTEMPTS + 1), None);
    }

    #[gpui::test]
    async fn test_replay_tool_call_replays_image_content(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;

        let registered_tool_use_id = LanguageModelToolUseId::from("registered_tool_id");
        let missing_tool_use_id = LanguageModelToolUseId::from("missing_tool_id");
        let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
        let image = LanguageModelImage {
            source: image_data.into(),
        };

        let mut replay_events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.add_tool(ReplayImageTool);

                let registered_tool_use = LanguageModelToolUse {
                    id: registered_tool_use_id.clone(),
                    name: ReplayImageTool::NAME.into(),
                    raw_input: "null".to_string(),
                    input: language_model::LanguageModelToolUseInput::Json(json!(null)),
                    is_input_complete: true,
                    thought_signature: None,
                };
                let missing_tool_use = LanguageModelToolUse {
                    id: missing_tool_use_id.clone(),
                    name: "missing_image_tool".into(),
                    raw_input: "{}".to_string(),
                    input: language_model::LanguageModelToolUseInput::Json(json!({})),
                    is_input_complete: true,
                    thought_signature: None,
                };

                let mut tool_results = IndexMap::default();
                tool_results.insert(
                    registered_tool_use_id.clone(),
                    LanguageModelToolResult {
                        tool_use_id: registered_tool_use_id.clone(),
                        tool_name: ReplayImageTool::NAME.into(),
                        is_error: false,
                        content: vec![
                            LanguageModelToolResultContent::Text("before".into()),
                            LanguageModelToolResultContent::Image(image.clone()),
                            LanguageModelToolResultContent::Text("after".into()),
                        ],
                        output: Some(json!("raw output")),
                        loaded_tools: Vec::new(),
                    },
                );
                tool_results.insert(
                    missing_tool_use_id.clone(),
                    LanguageModelToolResult {
                        tool_use_id: missing_tool_use_id.clone(),
                        tool_name: "missing_image_tool".into(),
                        is_error: false,
                        content: vec![LanguageModelToolResultContent::Image(image.clone())],
                        output: Some(json!("raw output")),
                        loaded_tools: Vec::new(),
                    },
                );

                thread.messages.push(Arc::new(Message::Agent(AgentMessage {
                    content: vec![
                        AgentMessageContent::ToolUse(registered_tool_use),
                        AgentMessageContent::ToolUse(missing_tool_use),
                    ],
                    tool_results,
                    reasoning_details: None,
                })));

                thread.replay(cx)
            })
        });

        let registered_tool_call_id = scoped_tool_call_id(0, &registered_tool_use_id).to_string();
        let missing_tool_call_id = scoped_tool_call_id(0, &missing_tool_use_id).to_string();
        let mut tool_names_by_id = HashMap::default();
        let mut raw_inputs_by_id = HashMap::default();
        let mut content_by_id = HashMap::default();
        let mut statuses_by_id = HashMap::default();
        while let Some(event) = replay_events.next().await {
            let event = event.unwrap();
            match event {
                ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) => {
                    if let MaybeUndefined::Value(name) = update.name {
                        tool_names_by_id.insert(update.tool_call_id.to_string(), name);
                    }
                    if let MaybeUndefined::Value(input) = update.raw_input {
                        raw_inputs_by_id.insert(update.tool_call_id.to_string(), input);
                    }
                    if let MaybeUndefined::Value(content) = update.content {
                        content_by_id.insert(update.tool_call_id.to_string(), content);
                    }
                    if let MaybeUndefined::Value(status) = update.status {
                        statuses_by_id.insert(update.tool_call_id.to_string(), status);
                    }
                }
                _ => {}
            }
        }

        let image_content = acp_v2::ToolCallContent::from(acp_v2::ContentBlock::Image(
            acp_v2::ImageContent::new(image_data, "image/png"),
        ));
        assert_eq!(
            content_by_id.get(&registered_tool_call_id),
            Some(&vec![
                acp_v2::ToolCallContent::from("before"),
                image_content.clone(),
                acp_v2::ToolCallContent::from("after"),
            ])
        );
        assert_eq!(
            content_by_id.get(&missing_tool_call_id),
            Some(&vec![image_content])
        );
        for tool_call_id in [&registered_tool_call_id, &missing_tool_call_id] {
            assert_eq!(
                statuses_by_id.get(tool_call_id),
                Some(&acp_v2::ToolCallStatus::Completed)
            );
        }
        assert_eq!(
            raw_inputs_by_id.get(&registered_tool_call_id),
            Some(&json!(null))
        );
        assert_eq!(
            raw_inputs_by_id.get(&missing_tool_call_id),
            Some(&json!({}))
        );
        assert_eq!(
            tool_names_by_id
                .get(&registered_tool_call_id)
                .map(String::as_str),
            Some(ReplayImageTool::NAME)
        );
        assert_eq!(
            tool_names_by_id
                .get(&missing_tool_call_id)
                .map(String::as_str),
            Some("missing_image_tool")
        );
    }

    #[gpui::test]
    async fn test_refresh_model_picks_up_provider_capability_changes(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let provider_id = model.provider_id.clone();
        let model_changes = Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|cx| {
            thread.update(cx, |thread, cx| thread.set_model(model, cx));
            let model_changes = model_changes.clone();
            cx.subscribe(&thread, move |_, _: &ModelChanged, _| {
                model_changes.set(model_changes.get() + 1)
            })
        });

        thread.update(cx, |thread, cx| thread.refresh_model(&provider_id, cx));
        assert_eq!(model_changes.get(), 0, "an unchanged model is not re-set");

        fake.update_model("fake", |model| model.supports_images = true);
        thread.update(cx, |thread, cx| {
            thread.refresh_model(&LanguageModelProviderId::from("other".to_string()), cx);
            assert!(!thread.model().unwrap().supports_images());

            thread.refresh_model(&provider_id, cx);
            assert!(thread.model().unwrap().supports_images());
        });
        assert_eq!(model_changes.get(), 1);
    }

    #[gpui::test]
    async fn test_set_model_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, fake) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        let new_model = fake.model("new-model");

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_model(new_model.clone(), cx);
            });

            for subagent in &subagents {
                let subagent_model_id = subagent.read(cx).model().unwrap().id();
                assert_eq!(
                    subagent_model_id.0.as_ref(),
                    "new-model",
                    "Subagent model should match parent model after set_model"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_set_summarization_model_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, fake) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        let summary_model = fake.model("summary-model");

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_summarization_model(Some(summary_model.clone()), cx);
            });

            for subagent in &subagents {
                let subagent_summary_id = subagent.read(cx).summarization_model().unwrap().id();
                assert_eq!(
                    subagent_summary_id.0.as_ref(),
                    "summary-model",
                    "Subagent summarization model should match parent after set_summarization_model"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_set_thinking_enabled_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_thinking_enabled(true, cx);
            });

            for subagent in &subagents {
                assert!(
                    subagent.read(cx).thinking_enabled(),
                    "Subagent thinking should be enabled after parent enables it"
                );
            }

            parent.update(cx, |thread, cx| {
                thread.set_thinking_enabled(false, cx);
            });

            for subagent in &subagents {
                assert!(
                    !subagent.read(cx).thinking_enabled(),
                    "Subagent thinking should be disabled after parent disables it"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_set_thinking_effort_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_thinking_effort(Some("high".to_string()), cx);
            });

            for subagent in &subagents {
                assert_eq!(
                    subagent.read(cx).thinking_effort().map(|s| s.as_str()),
                    Some("high"),
                    "Subagent thinking effort should match parent"
                );
            }

            parent.update(cx, |thread, cx| {
                thread.set_thinking_effort(None, cx);
            });

            for subagent in &subagents {
                assert_eq!(
                    subagent.read(cx).thinking_effort(),
                    None,
                    "Subagent thinking effort should be None after parent clears it"
                );
            }
        });
    }

    // A workspace with untrusted worktrees downgrades `write` to `minimal`,
    // which enables no tools at all — the model then has no way to read files
    // and improvises an explanation. The downgrade has to lift the moment the
    // folder is trusted, so the user does not have to re-pick the profile or
    // open a new thread after answering the trust prompt.
    #[gpui::test]
    async fn test_restricted_workspace_profile_downgrade_is_reversible(cx: &mut TestAppContext) {
        use project::trusted_worktrees::{PathTrust, TrustedWorktrees};

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            project::trusted_worktrees::init(Default::default(), cx);
        });

        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            util::path!("/project"),
            json!({ "main.rs": "fn main() {}" }),
        )
        .await;
        let templates = Templates::new();
        let project = Project::test(fs.clone(), [util::path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let thread = cx.update(|cx| {
            let project_context = cx.new(|_cx| prompt_store::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| ContextServerRegistry::new(context_server_store, cx));
            cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    project_context,
                    context_server_registry,
                    templates,
                    None,
                    cx,
                )
            })
        });

        cx.update(|cx| {
            assert_eq!(
                AgentSettings::get_global(cx).default_profile.as_str(),
                builtin_profiles::WRITE,
                "this test assumes the shipped default profile"
            );

            let trusted = TrustedWorktrees::try_get_global(cx).unwrap();
            let worktree_store = project.read(cx).worktree_store();

            assert!(
                !trusted.update(cx, |trusted, cx| {
                    trusted.can_trust(&worktree_store, worktree_id, cx)
                }),
                "a worktree that was never trusted should start out restricted"
            );

            assert!(thread.read(cx).profile_was_downgraded(cx));
            assert_eq!(
                thread.read(cx).profile(cx).as_str(),
                builtin_profiles::MINIMAL,
            );

            // 決定 4: the read-and-edit profile hands out edit tools, so a
            // restricted workspace downgrades it as well.
            let (downgraded, was_downgraded) = Thread::profile_for_restricted_workspace(
                AgentProfileId(builtin_profiles::EDIT.into()),
                &project,
                cx,
            );
            assert!(was_downgraded);
            assert_eq!(downgraded.as_str(), builtin_profiles::MINIMAL);

            trusted.update(cx, |trusted, cx| {
                trusted.trust(
                    &worktree_store,
                    HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                    cx,
                );
            });

            assert!(!thread.read(cx).profile_was_downgraded(cx));
            assert_eq!(
                thread.read(cx).profile(cx).as_str(),
                builtin_profiles::WRITE,
                "trusting the folder must restore the user's profile in the running thread"
            );
        });
    }

    // A settings file written by an earlier version holds copies of the built-in profiles under
    // the Japanese names those versions shipped. They are still the shipped profiles, so a
    // restricted workspace must downgrade them just the same.
    #[gpui::test]
    async fn test_restricted_workspace_downgrades_copies_with_earlier_default_names(
        cx: &mut TestAppContext,
    ) {
        use gpui::UpdateGlobal as _;

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            project::trusted_worktrees::init(Default::default(), cx);
        });

        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            util::path!("/project"),
            json!({ "main.rs": "fn main() {}" }),
        )
        .await;
        let project = Project::test(fs.clone(), [util::path!("/project").as_ref()], cx).await;
        cx.run_until_parked();

        let set_user_names = |write_name: &str, cx: &mut App| {
            let copy = |id: &str, name: &str, cx: &App| {
                let mut profile = cx
                    .global::<settings::SettingsStore>()
                    .raw_default_settings()
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.profiles.as_ref())
                    .and_then(|profiles| profiles.get(id))
                    .cloned()
                    .expect("the profile ships in default.json");
                profile.name = name.into();
                serde_json::to_value(profile).expect("a profile serializes")
            };
            let settings = json!({ "agent": { "profiles": {
                "write": copy("write", write_name, cx),
                "minimal": copy("minimal", "最小", cx),
            } } })
            .to_string();
            settings::SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(&settings, cx)
                    .expect("valid user settings");
            });
        };

        cx.update(|cx| {
            set_user_names("書き込み", cx);
            let (profile, was_downgraded) = Thread::profile_for_restricted_workspace(
                AgentProfileId(builtin_profiles::WRITE.into()),
                &project,
                cx,
            );
            assert!(was_downgraded);
            assert_eq!(profile.as_str(), builtin_profiles::MINIMAL);

            // A name the user gave the profile makes it theirs, so it is left alone.
            set_user_names("書き込み (自分用)", cx);
            let (profile, was_downgraded) = Thread::profile_for_restricted_workspace(
                AgentProfileId(builtin_profiles::WRITE.into()),
                &project,
                cx,
            );
            assert!(!was_downgraded);
            assert_eq!(profile.as_str(), builtin_profiles::WRITE);
        });
    }

    #[gpui::test]
    async fn test_reset_to_defaults_lets_running_subagents_be_downgraded_again(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            project::trusted_worktrees::init(HashMap::default(), cx);
        });
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/a", json!({})).await;
        let project = Project::test_with_worktree_trust(fs.clone(), ["/a".as_ref()], cx).await;

        let parent = cx.update(|cx| new_thread_for_test(project, cx));
        let subagents = setup_parent_with_subagents(cx, &parent, 1);
        let profiles = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                (
                    parent.read(cx).profile(cx).as_str().to_string(),
                    subagents[0].read(cx).profile(cx).as_str().to_string(),
                )
            })
        };
        assert_eq!(
            profiles(cx),
            (
                builtin_profiles::MINIMAL.to_string(),
                builtin_profiles::MINIMAL.to_string()
            )
        );

        parent.update(cx, |thread, cx| {
            thread.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx);
        });
        assert_eq!(
            profiles(cx),
            (
                builtin_profiles::WRITE.to_string(),
                builtin_profiles::WRITE.to_string()
            ),
            "an explicit pick exempts the parent and its running subagents"
        );

        parent.update(cx, |thread, cx| {
            thread.mark_thread_only(cx);
            assert!(thread.can_reset_to_defaults(cx));
            thread.reset_to_defaults(cx);
        });
        assert_eq!(
            profiles(cx),
            (
                builtin_profiles::MINIMAL.to_string(),
                builtin_profiles::MINIMAL.to_string()
            ),
            "the defaults are not a pick, so the restricted workspace downgrades both again"
        );
    }

    #[gpui::test]
    async fn test_subagent_inherits_settings_at_creation(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_speed(Some(Speed::Fast), cx);
                thread.set_thinking_enabled(true, cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
                assert!(!thread.is_thread_only());
                thread.set_profile(AgentProfileId("custom-profile".into()), cx);
                thread.mark_thread_only(cx);
            });
        });

        let subagents = setup_parent_with_subagents(cx, &parent, 1);

        cx.update(|cx| {
            let sub = subagents[0].read(cx);
            assert_eq!(sub.speed(), Some(Speed::Fast));
            assert!(sub.thinking_enabled());
            assert_eq!(sub.thinking_effort().map(|s| s.as_str()), Some("high"));
            assert_eq!(sub.profile(cx), AgentProfileId("custom-profile".into()));
            assert!(!sub.is_thread_only());
        });
    }

    #[gpui::test]
    async fn test_subagents_and_thread_only_threads_save_no_defaults(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 1);
        let fs = parent.read_with(cx, |thread, cx| thread.project().read(cx).fs().clone());
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        fs.write(paths::settings_file(), b"{}").await.unwrap();

        subagents[0].update(cx, |thread, cx| thread.save_default_profile(cx));
        cx.run_until_parked();
        assert_eq!(fs.load(paths::settings_file()).await.unwrap(), "{}");

        for (profile, thread_only) in [("ask", false), ("minimal", true)] {
            parent.update(cx, |thread, cx| {
                if thread_only {
                    thread.mark_thread_only(cx);
                }
                thread.set_profile(AgentProfileId(profile.into()), cx);
                thread.save_default_profile(cx);
            });
            cx.run_until_parked();
            let settings: serde_json::Value =
                serde_json::from_str(&fs.load(paths::settings_file()).await.unwrap()).unwrap();
            assert_eq!(settings["agent"]["default_profile"], "ask");
        }
    }

    #[gpui::test]
    async fn test_reloaded_thread_keeps_automatic_profile_downgrade_out_of_defaults(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            LanguageModelRegistry::test(cx);
            project::trusted_worktrees::init(HashMap::default(), cx);
        });
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree("/a", json!({})).await;
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        fs.write(paths::settings_file(), b"{}").await.unwrap();
        let project = Project::test_with_worktree_trust(fs.clone(), ["/a".as_ref()], cx).await;

        let thread = cx.update(|cx| new_thread_for_test(project, cx));
        thread.update(cx, |thread, cx| {
            assert!(thread.profile_was_downgraded(cx));
            thread.mark_thread_only(cx);
        });

        let db_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        let reloaded = cx.update(|cx| {
            let thread = thread.read(cx);
            let project = thread.project.clone();
            let project_context = thread.project_context.clone();
            let context_server_registry = thread.context_server_registry.clone();
            let templates = thread.templates.clone();
            cx.new(|cx| {
                Thread::from_db(
                    acp_v2::SessionId::new("reloaded"),
                    db_thread,
                    project,
                    project_context,
                    context_server_registry,
                    templates,
                    cx,
                )
            })
        });
        reloaded.update(cx, |thread, cx| {
            assert!(thread.profile_was_downgraded(cx));
            thread.save_as_defaults(cx);
            assert!(!thread.is_thread_only());
        });
        cx.run_until_parked();
        let settings: serde_json::Value =
            serde_json::from_str(&fs.load(paths::settings_file()).await.unwrap()).unwrap();
        assert_eq!(settings["agent"]["default_model"]["model"], "fake");
        assert_eq!(settings["agent"]["default_profile"], json!(null));
    }

    #[gpui::test]
    async fn test_set_speed_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_speed(Some(Speed::Fast), cx);
            });

            for subagent in &subagents {
                assert_eq!(
                    subagent.read(cx).speed(),
                    Some(Speed::Fast),
                    "Subagent speed should match parent after set_speed"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_dropped_subagent_does_not_panic(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 1);

        // Drop the subagent so the WeakEntity can no longer be upgraded
        drop(subagents);

        // Should not panic even though the subagent was dropped
        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_thinking_enabled(true, cx);
                thread.set_speed(Some(Speed::Fast), cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
            });
        });
    }

    #[gpui::test]
    async fn test_handle_tool_use_json_parse_error_adds_tool_use_to_content(
        cx: &mut TestAppContext,
    ) {
        let (thread, event_stream, _) = setup_thread_for_test(cx).await;

        let tool_use_id = LanguageModelToolUseId::from("test_tool_id");
        let tool_name: Arc<str> = Arc::from("test_tool");
        let raw_input: Arc<str> = Arc::from("{invalid json");
        let json_parse_error = "expected value at line 1 column 1".to_string();

        let (_cancellation_tx, cancellation_rx) = watch::channel(false);

        let (_owning_message_ix, result) = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    // Call the function under test
                    thread
                        .handle_tool_use_json_parse_error_event(
                            tool_use_id.clone(),
                            tool_name.clone(),
                            raw_input.clone(),
                            json_parse_error,
                            &event_stream,
                            cancellation_rx,
                            cx,
                        )
                        .unwrap()
                })
            })
            .await;

        // Verify the result is an error
        assert!(result.is_error);
        assert_eq!(result.tool_use_id, tool_use_id);
        assert_eq!(result.tool_name, tool_name);
        assert!(matches!(
            result.content.as_slice(),
            [LanguageModelToolResultContent::Text(_)]
        ));

        thread.update(cx, |thread, _cx| {
            // Verify the tool use was added to the message content
            {
                let last_message = thread.pending_message();
                assert_eq!(
                    last_message.content.len(),
                    1,
                    "Should have one tool_use in content"
                );

                match &last_message.content[0] {
                    AgentMessageContent::ToolUse(tool_use) => {
                        assert_eq!(tool_use.id, tool_use_id);
                        assert_eq!(tool_use.name, tool_name);
                        assert_eq!(tool_use.raw_input, raw_input.to_string());
                        assert!(tool_use.is_input_complete);
                        // Should fall back to empty object for invalid JSON
                        assert_eq!(
                            tool_use.input,
                            language_model::LanguageModelToolUseInput::Json(json!({}))
                        );
                    }
                    _ => panic!("Expected ToolUse content"),
                }
            }

            // Insert the tool result (simulating what the caller does)
            thread
                .pending_message()
                .tool_results
                .insert(result.tool_use_id.clone(), result);

            // Verify the tool result was added
            let last_message = thread.pending_message();
            assert_eq!(
                last_message.tool_results.len(),
                1,
                "Should have one tool_result"
            );
            assert!(last_message.tool_results.contains_key(&tool_use_id));
        })
    }
}
