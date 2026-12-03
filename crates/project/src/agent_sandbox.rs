//! ADR-F49 第 2a 段: what an external agent needs from the sandbox it runs in —
//! its profile (where its configuration lives, which environment points it
//! there, which hosts it talks to) and its per-project configuration folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use collections::HashMap;
use fs::Fs;
use gpui::App;
use sha2::{Digest as _, Sha256};
use util::ResultExt as _;

use crate::Project;
use crate::worktree_store::WorktreeStore;

/// How many bytes of the SHA-256 of a project's folders name its directory.
const PROJECT_KEY_BYTES: usize = 8;

/// Inside an agent's configuration folder: the directory given to it as
/// `HOME`. Everything the agent keeps below its home goes here rather than at
/// the top of the folder, which the remote helper keeps from taking new
/// entries when it cannot bind the names it protects there read-only.
const AGENT_HOME_FOLDER_NAME: &str = "home";

const CLAUDE_REGISTRY_ID: &str = "claude-acp";
const CODEX_REGISTRY_ID: &str = "codex-acp";
const GEMINI_REGISTRY_ID: &str = "gemini";

/// ADR-F55: the folder the sandboxed Claude Code CLI session is pointed at,
/// inside the project's directory (`agent_ui`'s `CONFIG_DIR_NAME`). The ACP
/// Claude agent shares it, so that one sign-in serves both; a test there
/// fails if the two spellings ever drift apart.
pub const CLI_SESSION_FOLDER: &str = "config";

/// The project's directory name among the sandboxed agents' projects, from
/// the canonical paths of all its folders: the same folders, however they were
/// opened and in whatever order, always get the same configuration, and a
/// project with a folder more, fewer or other gets its own.
pub fn project_key(canonical_roots: &[PathBuf]) -> String {
    let mut roots = canonical_roots
        .iter()
        .map(|root| root.to_string_lossy())
        .collect::<Vec<_>>();
    roots.sort();
    roots.dedup();
    let mut hasher = Sha256::new();
    for root in roots {
        hasher.update(root.as_bytes());
        // No path holds a NUL, so each list hashes one way only.
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .take(PROJECT_KEY_BYTES)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn is_project_key(key: &str) -> bool {
    key.len() == PROJECT_KEY_BYTES * 2
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// ADR-F49 decision 15: the project's folders that [`project_key`] is taken
/// from, in one place — the sandboxed Claude Code CLI (第 1 段), an agent
/// started in this machine's sandbox (第 2a 段) and the folders sent to a
/// remote host all name a project the same way, so that the same project on
/// the same machine keeps one configuration folder and one sign-in.
///
/// Every visible worktree, a single file's by the folder holding it, spelled
/// as this platform spells them (on Windows the Windows spelling, not the
/// distribution's).
pub fn project_key_roots(worktree_store: &WorktreeStore, cx: &App) -> Vec<PathBuf> {
    Project::default_visible_worktree_paths(worktree_store, cx)
}

/// [`project_key_roots`] resolved through links, which is what the key is
/// taken from: the same folders opened directly and through a link are one
/// project. A folder that cannot be resolved (it went away, or a permission)
/// is kept as it was spelled.
pub async fn canonical_project_key_roots(fs: &Arc<dyn Fs>, roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut canonical_roots = Vec::with_capacity(roots.len());
    for root in roots {
        let canonical = fs.canonicalize(&root).await.log_err();
        canonical_roots.push(canonical.unwrap_or(root));
    }
    canonical_roots
}

/// Which profile an external agent runs under in the sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SandboxedAgentProfile {
    /// Claude Agent (`claude-acp` in the ACP registry).
    Claude,
    /// Codex (`codex-acp`).
    Codex,
    /// Gemini CLI (`gemini`).
    Gemini,
    /// Any other agent: one configured as a command, or another registry
    /// entry.
    Other { id: String },
}

impl SandboxedAgentProfile {
    /// Only the registry's own entries get a vendor's profile: a command the
    /// user configured under one of their names could be anything.
    pub fn for_agent(id: &str, from_registry: bool) -> Self {
        match id {
            CLAUDE_REGISTRY_ID if from_registry => Self::Claude,
            CODEX_REGISTRY_ID if from_registry => Self::Codex,
            GEMINI_REGISTRY_ID if from_registry => Self::Gemini,
            _ => Self::Other { id: id.to_string() },
        }
    }

    /// The agent's folder in the project's directory (ADR-F49 決定 15, revised
    /// by ADR-F53 and again by ADR-F55).
    ///
    /// Claude's **is** the sandboxed Claude Code CLI's ([`CLI_SESSION_FOLDER`]).
    /// Both are the unmodified `claude` signing itself in through Anthropic's
    /// own flow, in the same project's sandbox, so sharing the folder means the
    /// user signs in once and both find it. Neither the sign-in nor anything
    /// else in the folder is read by this IDE.
    pub fn config_folder_name(&self) -> String {
        match self {
            Self::Claude => CLI_SESSION_FOLDER.to_string(),
            Self::Codex => "codex".to_string(),
            Self::Gemini => "gemini".to_string(),
            Self::Other { id } => format!("agent-{}", folder_safe_name(id)),
        }
    }

    /// The hosts the agent talks to, from each vendor's published code:
    /// Claude Agent 0.76 (the model API, and — ADR-F55 — the OAuth token
    /// exchange `platform.claude.com` the CLI's own `/login` ends at, which is
    /// the same pair the CLI session is granted), codex-acp 1.11
    /// on `@openai/codex` 0.153 (the API-key and ChatGPT backends, and the
    /// device-code sign-in), Gemini CLI 0.59 (Code Assist, Google's OAuth
    /// token and user-info endpoints, and the API-key endpoint). `None`:
    /// whatever the IDE-wide allowlist permits.
    pub fn hosts(&self) -> Option<&'static [&'static str]> {
        match self {
            Self::Claude => Some(&["api.anthropic.com", "platform.claude.com"]),
            Self::Codex => Some(&["api.openai.com", "chatgpt.com", "auth.openai.com"]),
            Self::Gemini => Some(&[
                "cloudcode-pa.googleapis.com",
                "oauth2.googleapis.com",
                "www.googleapis.com",
                "generativelanguage.googleapis.com",
            ]),
            Self::Other { .. } => None,
        }
    }

    /// The environment that keeps the agent's state in `config_dir` and its
    /// sign-in on a flow that works from inside the sandbox.
    ///
    /// `HOME` is the folder's own home for every agent, so that neither the
    /// agent nor what it runs writes to, or looks for credentials in, the
    /// account's real home. `NO_BROWSER` has the vendor's agent offer the
    /// sign-in that ends with a code the user pastes (Gemini's user-code
    /// flow) or types on a page (Codex's device code) rather than one that
    /// waits for the browser on a localhost port, which the sandbox's network
    /// namespace does not share. Claude's is left out: the agent's `/login`
    /// prints a URL and takes a pasted code on its own, and the sandbox-wide
    /// `NO_BROWSER=1` (ADR-F49 決定 25) already covers WSL — the CLI session
    /// next door is started the same way.
    pub fn environment(&self, config_dir: &Path) -> Vec<(String, String)> {
        self.environment_of(
            &config_dir.to_string_lossy(),
            &config_dir.join(AGENT_HOME_FOLDER_NAME).to_string_lossy(),
            &codex_home(config_dir).to_string_lossy(),
        )
    }

    /// [`Self::environment`] for a folder on another host, whose paths this
    /// machine must not join with its own separator (a Windows client
    /// resolving a Linux host's agent).
    pub fn posix_environment(&self, config_dir: &str) -> Vec<(String, String)> {
        let home = format!("{config_dir}/{AGENT_HOME_FOLDER_NAME}");
        let codex_home = format!("{home}/{CODEX_HOME_FOLDER_NAME}");
        self.environment_of(config_dir, &home, &codex_home)
    }

    fn environment_of(
        &self,
        config_dir: &str,
        home: &str,
        codex_home: &str,
    ) -> Vec<(String, String)> {
        let mut environment = vec![("HOME", home.to_string())];
        match self {
            Self::Claude => {
                environment.push(("CLAUDE_CONFIG_DIR", config_dir.to_string()));
                // As for the sandboxed Claude Code CLI: nothing beyond its
                // one host is reachable anyway.
                for name in [
                    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                    "DISABLE_AUTOUPDATER",
                    "DISABLE_UPDATES",
                    "DISABLE_INSTALLATION_CHECKS",
                    "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL",
                ] {
                    environment.push((name, "1".to_string()));
                }
                environment.push(("ENABLE_CLAUDEAI_MCP_SERVERS", "false".to_string()));
            }
            Self::Codex => {
                environment.push(("CODEX_HOME", codex_home.to_string()));
                environment.push(("NO_BROWSER", "1".to_string()));
            }
            Self::Gemini => {
                environment.push(("GEMINI_CLI_HOME", home.to_string()));
                environment.push(("NO_BROWSER", "1".to_string()));
            }
            Self::Other { .. } => {}
        }
        environment
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    }

    /// The directories, below `config_dir`, that have to exist before the
    /// agent starts: its home, and Codex's `CODEX_HOME`, which it refuses to
    /// use unless it is already there.
    // Only the Unix side of `ensure_agent_config_dir` creates them.
    #[cfg_attr(not(unix), expect(dead_code))]
    fn directories_below(&self, config_dir: &Path) -> Vec<PathBuf> {
        let mut directories = vec![config_dir.join(AGENT_HOME_FOLDER_NAME)];
        if *self == Self::Codex {
            directories.push(codex_home(config_dir));
        }
        directories
    }

    /// [`Self::directories_below`] as paths **relative to the configuration
    /// folder**, POSIX-spelled. ADR-F49 第 2b 段: a Windows client asks the
    /// WSL side to create the folder, and only that side knows where the
    /// distro account's home — and hence the folder — is, so it is given the
    /// names below the folder rather than whole paths this machine would have
    /// to guess.
    pub fn directories_below_relative(&self) -> Vec<String> {
        let mut directories = vec![AGENT_HOME_FOLDER_NAME.to_string()];
        if *self == Self::Codex {
            directories.push(format!("{AGENT_HOME_FOLDER_NAME}/{CODEX_HOME_FOLDER_NAME}"));
        }
        directories
    }
}

const CODEX_HOME_FOLDER_NAME: &str = ".codex";

fn codex_home(config_dir: &Path) -> PathBuf {
    config_dir
        .join(AGENT_HOME_FOLDER_NAME)
        .join(CODEX_HOME_FOLDER_NAME)
}

/// `id` as one path component: kept as it is when it is made of letters,
/// digits, `-`, `_` and `.` only; otherwise those kept, the rest replaced, and
/// the whole told apart by its hash, so that two ids never share a folder.
fn folder_safe_name(id: &str) -> String {
    const MAX_KEPT_CHARACTERS: usize = 64;
    let is_safe =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.');
    if !id.is_empty() && id.len() <= MAX_KEPT_CHARACTERS && id.chars().all(is_safe) {
        return id.to_string();
    }
    let kept = id
        .chars()
        .take(MAX_KEPT_CHARACTERS)
        .map(|character| if is_safe(character) { character } else { '_' })
        .collect::<String>();
    let digest = Sha256::digest(id.as_bytes());
    let suffix = digest
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{kept}-{suffix}")
}

/// Where the agent's configuration folder for the project `project_key` lies
/// below the account's `home`.
pub fn agent_config_dir(
    home: &Path,
    project_key: &str,
    profile: &SandboxedAgentProfile,
) -> PathBuf {
    let mut path = home.to_path_buf();
    path.extend(sandbox::SANDBOXED_AGENT_PROJECTS_HOME_RELATIVE.split('/'));
    path.push(project_key);
    path.push(profile.config_folder_name());
    path
}

/// ADR-F92: whether anything may run outside the sandbox at all
/// (`agent.sandbox_permissions.allow_outside_sandbox`, off by default). While
/// it is off, every new way out is refused without asking, and the "always
/// outside" settings below read as off.
///
/// Read from the user's own settings file only, as those settings are — and
/// only while the merged settings agree: `AgentSettings` compiles
/// `allow_unsandboxed` from those, where an active profile or the global
/// settings file can say otherwise, and every gate has to read the same
/// answer (or refuse).
pub fn outside_sandbox_allowed(cx: &App) -> bool {
    fn read(content: &settings::SettingsContent) -> Option<bool> {
        content
            .agent
            .as_ref()?
            .sandbox_permissions
            .as_ref()?
            .allow_outside_sandbox
    }
    crate::worktree_code_execution::from_user_settings(cx, read).unwrap_or(false)
        && cx
            .try_global::<settings::SettingsStore>()
            .and_then(|store| read(store.merged_settings()))
            .unwrap_or(false)
}

/// ADR-F96 stage 2: whether a thread of the built-in agent may lift its
/// network restriction at all
/// (`agent.sandbox_permissions.allow_unrestricted_network`, off by default).
/// Read like [`outside_sandbox_allowed`]: from the user's own settings file,
/// and only while the merged settings agree, so that neither a project nor a
/// settings profile can turn it on behind the user's file.
pub fn unrestricted_network_allowed(cx: &App) -> bool {
    fn read(content: &settings::SettingsContent) -> Option<bool> {
        content
            .agent
            .as_ref()?
            .sandbox_permissions
            .as_ref()?
            .allow_unrestricted_network
    }
    crate::worktree_code_execution::from_user_settings(cx, read).unwrap_or(false)
        && cx
            .try_global::<settings::SettingsStore>()
            .and_then(|store| read(store.merged_settings()))
            .unwrap_or(false)
}

/// ADR-F107: which sandbox the user chose for the agent's terminal commands on
/// Windows (`agent.sandbox_permissions.windows_sandbox`). Read like
/// [`outside_sandbox_allowed`]: from the user's own settings file, and only
/// while the merged settings agree, so that neither a project nor a settings
/// profile can switch the sandbox. Anything else reads as WSL, the default.
pub fn windows_sandbox_choice(cx: &App) -> settings::WindowsSandboxContent {
    fn read(content: &settings::SettingsContent) -> Option<settings::WindowsSandboxContent> {
        content
            .agent
            .as_ref()?
            .sandbox_permissions
            .as_ref()?
            .windows_sandbox
    }
    let Some(choice) = crate::worktree_code_execution::from_user_settings(cx, read) else {
        return settings::WindowsSandboxContent::Wsl;
    };
    let merged = cx
        .try_global::<settings::SettingsStore>()
        .and_then(|store| read(store.merged_settings()));
    if merged == Some(choice) {
        choice
    } else {
        settings::WindowsSandboxContent::Wsl
    }
}

/// ADR-F96: the keys `project`'s folders are kept under in
/// `agent.project_thread_defaults`: a local folder's absolute path, or for a
/// project on a remote host the host's connection, `#`, then the path there
/// (the shape of ADR-F93's `git.project_accounts`). Empty for a
/// collaborator's project, which no default applies to.
pub fn project_thread_defaults_keys(project: &Project, cx: &App) -> Vec<String> {
    if project.is_via_collab() {
        return Vec::new();
    }
    let connection = project
        .remote_client()
        .map(|client| client.read(cx).connection_options().host_key());
    project
        .visible_worktrees(cx)
        .map(|worktree| {
            let path = worktree.read(cx).abs_path();
            match &connection {
                Some(connection) => format!("{connection}#{}", path.to_string_lossy()),
                None => path.to_string_lossy().into_owned(),
            }
        })
        .collect()
}

/// ADR-F96: whether a new thread in `project` runs its agent's terminal
/// commands in the sandbox, as the user's own settings file has it for the
/// project's folders (`agent.project_thread_defaults.<folder>.sandbox`), or
/// `None` where it says nothing. A project of several folders runs outside
/// the sandbox only when every one of them says so: a folder that asks for
/// the sandbox, or says nothing, keeps it.
///
/// This is what the user chose, not what runs: running outside the sandbox
/// also needs [`outside_sandbox_allowed`].
pub fn project_default_sandbox(project: &Project, cx: &App) -> Option<bool> {
    project_default(project, cx, |defaults| defaults.sandbox)
}

/// ADR-F96 stage 2: whether a new thread of the built-in agent in `project`
/// keeps its network restriction, as the user's own settings file has it for
/// the project's folders (`agent.project_thread_defaults.<folder>.network`),
/// with the same rule for several folders as [`project_default_sandbox`].
/// `None` where the thread's choice does not count
/// ([`thread_network_choice_applies`]).
///
/// This is what the user chose, not what runs: lifting the restriction also
/// needs [`unrestricted_network_allowed`].
pub fn project_default_network(project: &Project, cx: &App) -> Option<bool> {
    if !thread_network_choice_applies(project, cx) {
        return None;
    }
    project_default(project, cx, |defaults| defaults.network)
}

/// ADR-F96 stage 4: whether a thread's own choice about its network
/// restriction counts in `project`, rather than the settings alone. A local
/// project's commands are confined by this machine's sandbox. A remote host's
/// are confined by its own sandbox helper (ADR-F18), which nests "any host"
/// inside the editor-wide allowlist the client sends with every command
/// (ADR-F17); a helper too old to know that allowlist refuses the command
/// rather than running it without one, and a server of another wire revision
/// is replaced before the connection is used. A remote host without a helper,
/// or a collaborator's project, leaves it to the settings.
pub fn thread_network_choice_applies(project: &Project, cx: &App) -> bool {
    project.is_local() || project.remote_supports_agent_sandbox(cx)
}

fn project_default(
    project: &Project,
    cx: &App,
    read: impl Fn(&settings::ProjectThreadDefaultsContent) -> Option<bool>,
) -> Option<bool> {
    let choices = project_thread_defaults_keys(project, cx)
        .into_iter()
        .map(|key| {
            crate::worktree_code_execution::from_user_settings(cx, |content| {
                read(
                    content
                        .agent
                        .as_ref()?
                        .project_thread_defaults
                        .as_ref()?
                        .get(&key)?,
                )
            })
        })
        .collect::<Vec<_>>();
    if choices.contains(&Some(true)) {
        Some(true)
    } else if !choices.is_empty() && choices.iter().all(|choice| *choice == Some(false)) {
        Some(false)
    } else {
        None
    }
}

/// ADR-F49 decision 19: whether the user has chosen, in their own settings
/// file, to start `agent_id` outside its sandbox every time
/// (`agent_servers.<id>.run_outside_sandbox`), and running outside the
/// sandbox is allowed at all (ADR-F92).
///
/// Only the user's file counts — the rule ADR-F50 set for its own switch
/// ([`crate::worktree_code_execution`]): a project's `.zed/settings.json` can
/// be written by the very agent this lets out, and the IDE never merges a
/// remote host's settings. Agents named by their old extension id are found
/// under the registry id they are started by, as the merged settings do.
pub fn runs_outside_sandbox_by_user_choice(agent_id: &str, cx: &App) -> bool {
    outside_sandbox_allowed(cx)
        && user_choice_to_run_outside_sandbox(agent_id, cx)
            .is_some_and(|choice| choice.run_outside_sandbox)
}

/// The value `agent_servers.<id>.run_outside_sandbox` takes for `agent_id` in
/// the user's own settings file, and the entry under the agent's old extension
/// id it overrode, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutsideSandboxChoice {
    pub run_outside_sandbox: bool,
    pub ignored_legacy_entry: Option<IgnoredLegacyChoice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoredLegacyChoice {
    pub legacy_id: String,
    pub run_outside_sandbox: bool,
}

/// [`runs_outside_sandbox_by_user_choice`] with where the answer came from.
///
/// When both the registry id and an old extension id carry a value, the
/// registry id's wins: it is the entry the settings migration keeps when it
/// finds both (`migrate_agent_server_from_extensions`), and the settings map
/// has no order that could otherwise decide between them.
pub fn user_choice_to_run_outside_sandbox(
    agent_id: &str,
    cx: &App,
) -> Option<OutsideSandboxChoice> {
    crate::worktree_code_execution::from_user_settings(cx, |content| {
        outside_sandbox_choice_in(content.agent_servers.as_ref()?, agent_id)
    })
}

fn outside_sandbox_choice_in(
    agent_servers: &settings::AllAgentServersSettings,
    agent_id: &str,
) -> Option<OutsideSandboxChoice> {
    let choice_of = |settings: &settings::CustomAgentServerSettings| match settings {
        settings::CustomAgentServerSettings::Custom {
            run_outside_sandbox,
            ..
        }
        | settings::CustomAgentServerSettings::Registry {
            run_outside_sandbox,
            ..
        } => *run_outside_sandbox,
    };
    let legacy_choice = agent_servers
        .0
        .iter()
        .filter(|(id, _)| {
            id.as_str() != agent_id && crate::agent_server_store::registry_id_for(id) == agent_id
        })
        .filter_map(|(id, settings)| Some((id, choice_of(settings)?)))
        .min_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(legacy_id, run_outside_sandbox)| IgnoredLegacyChoice {
            legacy_id: legacy_id.clone(),
            run_outside_sandbox,
        });
    match agent_servers.0.get(agent_id).and_then(choice_of) {
        Some(run_outside_sandbox) => Some(OutsideSandboxChoice {
            run_outside_sandbox,
            ignored_legacy_entry: legacy_choice,
        }),
        None => legacy_choice.map(|legacy| OutsideSandboxChoice {
            run_outside_sandbox: legacy.run_outside_sandbox,
            ignored_legacy_entry: None,
        }),
    }
}

/// ADR-F49 decision 19: whether the user has chosen, in their own settings
/// file, to start the Claude Code CLI outside its sandbox every time
/// (`agent.claude_code_run_outside_sandbox`). Read the way
/// [`runs_outside_sandbox_by_user_choice`] is, for the same reason, and off
/// while running outside the sandbox is not allowed (ADR-F92).
pub fn claude_code_runs_outside_sandbox_by_user_choice(cx: &App) -> bool {
    outside_sandbox_allowed(cx) && claude_code_outside_sandbox_choice(cx)
}

/// `agent.claude_code_run_outside_sandbox` as the user's own settings file
/// has it, whether or not running outside the sandbox is allowed: what the
/// settings page shows (ADR-F92).
pub fn claude_code_outside_sandbox_choice(cx: &App) -> bool {
    crate::worktree_code_execution::from_user_settings(cx, |content| {
        content.agent.as_ref()?.claude_code_run_outside_sandbox
    })
    .unwrap_or(false)
}

/// ADR-F92: what a settings switch for an "always outside the sandbox"
/// setting adds to its description while running outside is not allowed.
pub const IGNORED_WHILE_OUTSIDE_NOT_ALLOWED: &str = i18n::msg!(
    "Ignored while \"Allow Running Outside the Sandbox\" is off (Settings > AI > Sandbox)."
);

/// The account's home, below which the sandboxed agents' per-project folders
/// live. A test can put a directory of its own in its place, so that placing
/// an agent never touches the account's real home.
pub fn sandboxed_agents_home() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(home) = test_home::get() {
        return home;
    }
    paths::home_dir().clone()
}

/// The home [`sandboxed_agents_home`] answers with while a test has one.
/// A process-wide value, since the folder is made on a background thread.
#[cfg(any(test, feature = "test-support"))]
pub fn set_sandboxed_agents_home_for_test(home: Option<PathBuf>) {
    test_home::set(home);
}

#[cfg(any(test, feature = "test-support"))]
mod test_home {
    use std::path::PathBuf;
    use std::sync::RwLock;

    static HOME: RwLock<Option<PathBuf>> = RwLock::new(None);

    pub(super) fn get() -> Option<PathBuf> {
        HOME.read().ok()?.clone()
    }

    pub(super) fn set(home: Option<PathBuf>) {
        if let Ok(mut slot) = HOME.write() {
            *slot = home;
        }
    }
}

/// ADR-F49 決定 15: the folder a host it connects to says it placed the agent
/// in, accepted only where it is the folder this client's own policy for the
/// agent names: `<home>/<the projects directory>/<a project key>/<the
/// profile's folder>`. The policy is the client's, so a host cannot put an
/// agent's credentials and hooks where it likes, nor hand one agent another
/// agent's folder (and with it its sign-in).
///
/// The host is a Unix one, so the path is read as one — this client may be
/// Windows.
pub fn accept_remote_config_dir(
    config_dir: &str,
    profile: &SandboxedAgentProfile,
) -> Result<PathBuf> {
    ensure!(
        config_dir.starts_with('/'),
        "the host's folder {config_dir:?} is not an absolute path"
    );
    let segments = config_dir
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    ensure!(
        segments
            .iter()
            .all(|segment| *segment != "." && *segment != ".."),
        "the host's folder {config_dir:?} walks through a relative component"
    );
    let projects = sandbox::SANDBOXED_AGENT_PROJECTS_HOME_RELATIVE
        .split('/')
        .collect::<Vec<_>>();
    // The account's home, the projects directory, the project's key, the
    // agent's folder.
    let expected_length = 1 + projects.len() + 2;
    let folder_name = profile.config_folder_name();
    let (key, folder) = match segments.as_slice() {
        [.., key, folder] if segments.len() >= expected_length => (*key, *folder),
        _ => anyhow::bail!("the host's folder {config_dir:?} is not an agent's folder"),
    };
    ensure!(
        folder == folder_name,
        "the host placed the agent in {folder:?}, not in its own {folder_name:?}"
    );
    ensure!(
        is_project_key(key),
        "the host placed the agent in {key:?}, which is not a project's directory"
    );
    let below_home = &segments[segments.len() - expected_length + 1..segments.len() - 2];
    ensure!(
        below_home == projects,
        "the host placed the agent outside the sandboxed agents' projects directory: {config_dir:?}"
    );
    Ok(PathBuf::from(config_dir))
}

/// ADR-F49 決定 13: the hosts a host it connects to asked for, kept within
/// this client's policy for the agent — the vendor's own hosts for a
/// registry entry, and for an agent without a profile whatever it asked for,
/// which the IDE-wide allowlist caps anyway.
pub fn accept_remote_hosts(
    profile: &SandboxedAgentProfile,
    requested: AgentSandboxHosts,
) -> AgentSandboxHosts {
    let Some(policy) = profile.hosts() else {
        return requested;
    };
    let hosts = match requested {
        AgentSandboxHosts::Listed(hosts) => hosts
            .into_iter()
            .filter(|host| policy.contains(&host.as_str()))
            .collect(),
        // Not a subset of anything: the agent's policy is its own hosts, not
        // every host the IDE allows.
        AgentSandboxHosts::EditorAllowlist => policy.iter().map(|host| host.to_string()).collect(),
    };
    AgentSandboxHosts::Listed(hosts)
}

/// Creates the agent's configuration folder for the project `project_key`
/// below `home`, and what it needs inside, and returns the folder.
///
/// Each level below `home` is opened without following a link and created
/// owner-only where it is missing; one that is a link, not a directory, not
/// this account's, or writable by every account fails the whole call, because
/// the folder holds the agent's credentials and the hooks it runs. The names
/// every sandbox protects in a root it may write are created in the folder as
/// well: where they exist the remote helper binds them read-only instead of
/// keeping the whole folder from taking new entries, which is where Claude
/// keeps its files.
// Nothing below `home` is created where the folder cannot be made safely, so
// the arguments that say where it would go go unused there.
#[cfg_attr(not(unix), expect(unused_variables))]
pub fn ensure_agent_config_dir(
    home: &Path,
    project_key: &str,
    profile: &SandboxedAgentProfile,
) -> Result<PathBuf> {
    ensure!(
        is_project_key(project_key),
        i18n::t!(
            "The project identifier {project_key} is invalid.",
            project_key = format!("{project_key:?}")
        )
    );
    #[cfg(unix)]
    {
        let config_dir = agent_config_dir(home, project_key, profile);
        let relative = config_dir.strip_prefix(home).map_err(|_| {
            anyhow::anyhow!(i18n::t!(
                "{path} is not below {base}.",
                path = config_dir.display(),
                base = home.display()
            ))
        })?;
        let folder = no_follow::open_directory_below(home, relative)?;
        for directory in profile.directories_below(&config_dir) {
            let below = directory.strip_prefix(&config_dir).map_err(|_| {
                anyhow::anyhow!(i18n::t!(
                    "{path} is not below the settings folder.",
                    path = directory.display()
                ))
            })?;
            no_follow::open_directory_below_fd(&folder, &config_dir, below)?;
        }
        for name in sandbox::WORKTREE_PROTECTED_RELATIVE {
            if name.ends_with(".json") {
                no_follow::create_file_if_missing(&folder, name, &config_dir.join(name))?;
            } else {
                no_follow::open_directory_below_fd(&folder, &config_dir, Path::new(name))?;
            }
        }
        Ok(config_dir)
    }
    #[cfg(not(unix))]
    {
        anyhow::bail!(i18n::t!(
            "On this OS, the agent's settings folder cannot be created for the sandbox."
        ));
    }
}

#[cfg(unix)]
mod no_follow {
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Component, Path, PathBuf};

    use anyhow::{Context as _, Result, bail, ensure};

    /// Opens the directory `relative` below the trusted `base` (the account's
    /// home), one component at a time; see [`open_directory_below_fd`].
    pub(super) fn open_directory_below(base: &Path, relative: &Path) -> Result<OwnedFd> {
        let base_path = CString::new(base.as_os_str().as_bytes())
            .with_context(|| i18n::t!("{path} contains a NUL byte.", path = base.display()))?;
        // The base is where the walk starts from and is trusted, so it is
        // opened following links: a home reached through one is still the
        // account's home.
        // SAFETY: `base_path` is NUL-terminated; a non-creating open takes no
        // mode.
        let raw = unsafe {
            libc::open(
                base_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| i18n::t!("Could not open {path}.", path = base.display()));
        }
        // SAFETY: freshly opened by us and owned by nothing else.
        let base_directory = unsafe { OwnedFd::from_raw_fd(raw) };
        open_directory_below_fd(&base_directory, base, relative)
    }

    /// Opens the directory `relative` below the open directory `parent`
    /// (spelled `display`), one component at a time, never following a link
    /// and creating a missing component owner-only. Opening the whole path at
    /// once with `O_NOFOLLOW` would refuse a link only as its last component.
    pub(super) fn open_directory_below_fd(
        parent: &OwnedFd,
        display: &Path,
        relative: &Path,
    ) -> Result<OwnedFd> {
        let mut walked = display.to_path_buf();
        let mut directory: Option<OwnedFd> = None;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                bail!(i18n::t!(
                    "{path} has an unexpected path component.",
                    path = relative.display()
                ));
            };
            walked.push(name);
            let name = CString::new(name.as_bytes()).with_context(|| {
                i18n::t!("{path} contains a NUL byte.", path = walked.display())
            })?;
            let current = directory.as_ref().unwrap_or(parent);
            directory = Some(open_or_create_subdirectory(current, &name, &walked)?);
        }
        directory.context(i18n::t!("There is no folder to open."))
    }

    fn open_or_create_subdirectory(
        parent: &OwnedFd,
        name: &CString,
        display: &PathBuf,
    ) -> Result<OwnedFd> {
        let mut created = false;
        let directory = loop {
            // SAFETY: `parent` is open and `name` is NUL-terminated; a
            // non-creating open takes no mode.
            let raw = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw >= 0 {
                // SAFETY: freshly opened by us and owned by nothing else.
                break unsafe { OwnedFd::from_raw_fd(raw) };
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound && !created {
                // SAFETY: `parent` is open and `name` is NUL-terminated.
                if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                    let create_error = io::Error::last_os_error();
                    if create_error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(create_error).with_context(|| {
                            i18n::t!("Could not create {path}.", path = display.display())
                        });
                    }
                }
                created = true;
                continue;
            }
            return Err(error).with_context(|| {
                i18n::t!(
                    "Could not open {path} (it has to be a real folder, not a link).",
                    path = display.display()
                )
            });
        };
        ensure_owned_directory(&directory, display)?;
        Ok(directory)
    }

    /// Creates the empty file `name` in `parent` unless an entry of that name
    /// is there already, without following a link. An entry that is there is
    /// examined without following it either: the agent's folder is read-only
    /// in its sandbox only where the entry is a real file of this account's,
    /// so a link or a directory left there under one of these names is
    /// refused rather than used.
    pub(super) fn create_file_if_missing(
        parent: &OwnedFd,
        name: &str,
        display: &Path,
    ) -> Result<()> {
        let name = CString::new(name)
            .with_context(|| i18n::t!("{path} contains a NUL byte.", path = display.display()))?;
        // SAFETY: `parent` is open, `name` is NUL-terminated, and a creating
        // open is given its mode.
        let raw = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw >= 0 {
            // SAFETY: freshly opened by us and owned by nothing else; dropping
            // it closes it.
            drop(unsafe { OwnedFd::from_raw_fd(raw) });
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::AlreadyExists {
            return ensure_owned_file(parent, &name, display);
        }
        Err(error).with_context(|| i18n::t!("Could not create {path}.", path = display.display()))
    }

    /// The entry `name` already in `parent`, examined without following it:
    /// it has to be a real file of this account's that no other account can
    /// write.
    fn ensure_owned_file(parent: &OwnedFd, name: &CString, display: &Path) -> Result<()> {
        // SAFETY: an all-zero `stat` is a valid value for `fstatat` to
        // overwrite.
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `parent` is open, `name` is NUL-terminated and `status` is
        // writable; `AT_SYMLINK_NOFOLLOW` examines the entry itself.
        if unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                &mut status,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error())
                .with_context(|| i18n::t!("Could not check {path}.", path = display.display()));
        }
        ensure!(
            status.st_mode & libc::S_IFMT == libc::S_IFREG,
            i18n::t!(
                "{path} is not a regular file (it must not be a link).",
                path = display.display()
            )
        );
        ensure_owned_by_this_account(&status, display)
    }

    fn ensure_owned_directory(directory: &OwnedFd, display: &Path) -> Result<()> {
        // SAFETY: an all-zero `stat` is a valid value for `fstat` to overwrite.
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `directory` is open and `status` is writable.
        if unsafe { libc::fstat(directory.as_raw_fd(), &mut status) } != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| i18n::t!("Could not check {path}.", path = display.display()));
        }
        ensure!(
            status.st_mode & libc::S_IFMT == libc::S_IFDIR,
            i18n::t!("{path} is not a folder.", path = display.display())
        );
        ensure_owned_by_this_account(&status, display)
    }

    /// The folder holds the agent's credentials and the hooks it runs, so
    /// nothing on the way to it may belong to another account or be writable
    /// by one — its group included, which a shared group would otherwise let
    /// through.
    fn ensure_owned_by_this_account(status: &libc::stat, display: &Path) -> Result<()> {
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let own_uid = unsafe { libc::geteuid() };
        ensure!(
            status.st_uid == own_uid,
            i18n::t!(
                "{path} belongs to another account.",
                path = display.display()
            )
        );
        ensure!(
            status.st_mode & 0o022 == 0,
            i18n::t!(
                "{path} can be modified by other accounts.",
                path = display.display()
            )
        );
        Ok(())
    }
}

/// Which hosts a sandboxed agent may reach, on top of the IDE-wide allowlist
/// that caps every sandboxed command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSandboxHosts {
    /// Only these (and only as far as the IDE-wide allowlist allows them).
    Listed(Vec<String>),
    /// Whatever the IDE-wide allowlist allows: an agent with no profile.
    EditorAllowlist,
}

/// Where an agent's sandbox part stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSandboxState {
    /// Still to be placed in a project, under this profile.
    Unresolved { profile: SandboxedAgentProfile },
    /// Placed: its folder exists and its environment points into it.
    Resolved {
        config_dir: PathBuf,
        hosts: AgentSandboxHosts,
    },
    /// The host it runs on tried to place it and could not, for this reason.
    Unavailable { reason: String },
}

/// ADR-F49 第 2a 段: an agent command's part in the sandbox, next to the
/// command itself.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentSandboxCommand {
    /// The agent's own environment: its settings', its distribution's and
    /// Zed's additions — nothing of the host's shell or direnv environment.
    pub env: HashMap<String, String>,
    /// What the agent runs from inside Zed's data directory (its
    /// installation, Zed's node), which the sandbox shows back read-only.
    pub readable_paths: Vec<PathBuf>,
    pub state: AgentSandboxState,
    /// ADR-F49 第 2b 段: `Some` when the command — its program, arguments,
    /// environment, `readable_paths` and, once placed, `config_dir` — is a
    /// Linux command inside this WSL distro, which a Windows client starts
    /// through the distro's sandbox helper.
    pub wsl: Option<WslAgentRuntime>,
}

/// ADR-F49 第 2b 段: the WSL distro an agent's Linux runtime lives in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WslAgentRuntime {
    /// `None`: the default distro.
    pub distro: Option<String>,
}

/// ADR-F49 第 2b 段 (decision 23): the WSL distro a Windows project's agent
/// runs in — the one a `\\wsl.localhost\<distro>\` root names, else the
/// default one (`None`) — and an error for folders spread over several
/// distros. Elsewhere than Windows: `None`.
#[cfg_attr(not(target_os = "windows"), expect(unused_variables))]
pub fn wsl_distro_for_roots(roots: &[PathBuf]) -> Result<Option<String>> {
    #[cfg(target_os = "windows")]
    {
        let mut distro: Option<String> = None;
        for root in roots {
            let Some(root_distro) = sandbox::wsl_distro_for_path(root) else {
                continue;
            };
            match &distro {
                Some(existing) if !existing.eq_ignore_ascii_case(&root_distro) => {
                    anyhow::bail!(i18n::t!(
                        "Cannot start in folders that span several WSL distributions ({existing}, {root_distro})."
                    ))
                }
                _ => distro = Some(root_distro),
            }
        }
        Ok(distro)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(None)
    }
}

/// ADR-F50: what a session in a WSL distro's sandbox may write, spelled as
/// worktrees are — the project's folders, and its configuration folder through
/// the distro's share, since that folder lives on the distro's own filesystem
/// and a worktree can hold it (the WSL home opened as a project). `distro` is
/// the distro's registered name; without one (the default distro, whose name
/// Zed does not know) the folder has no Windows spelling and is left out, so a
/// worktree holding it is not paused for this session.
///
/// Shared by the sandboxed Claude Code CLI (第 1 段) and an external agent
/// started in the WSL sandbox (第 2b 段), so both pause the same worktrees.
pub fn wsl_session_write_scope(
    roots: &[PathBuf],
    config_dir: &str,
    distro: Option<&str>,
) -> Vec<PathBuf> {
    let mapper = util::path_mapping::WslPathMapper {
        distro: distro.unwrap_or_default().to_string(),
    };
    let mut scope = roots.to_vec();
    match util::path_mapping::PathMapper::to_host(&mapper, config_dir) {
        Some(host_path) => scope.push(host_path),
        None => log::warn!(
            "[agent-sandbox] {config_dir} has no Windows path (distro {distro:?}), so a \
             worktree holding it is not paused for this session"
        ),
    }
    scope
}

impl std::fmt::Debug for AgentSandboxCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env = self
            .env
            .iter()
            .map(|(name, value)| {
                let value = if util::redact::should_redact(name) {
                    "[REDACTED]"
                } else {
                    value.as_str()
                };
                (name, value)
            })
            .collect::<Vec<_>>();
        formatter
            .debug_struct("AgentSandboxCommand")
            .field("env", &env)
            .field("readable_paths", &self.readable_paths)
            .field("state", &self.state)
            .field("wsl", &self.wsl)
            .finish()
    }
}

impl AgentSandboxCommand {
    pub fn new(
        profile: SandboxedAgentProfile,
        env: HashMap<String, String>,
        readable_paths: Vec<PathBuf>,
    ) -> Self {
        Self {
            env,
            readable_paths,
            state: AgentSandboxState::Unresolved { profile },
            wsl: None,
        }
    }

    /// Places the agent in the project whose folders are `canonical_roots`:
    /// creates its configuration folder below `home` (blocking; call it off
    /// the main thread) and lays its profile's environment over its own,
    /// since that environment is what confines it. Already placed, it is
    /// returned as it is.
    pub fn resolve_for_project(self, home: &Path, canonical_roots: &[PathBuf]) -> Result<Self> {
        let AgentSandboxState::Unresolved { profile } = &self.state else {
            return Ok(self);
        };
        ensure!(
            !canonical_roots.is_empty(),
            i18n::t!("Agents can't be started in a sandbox in a project that has no folder open.")
        );
        let key = project_key(canonical_roots);
        let config_dir = ensure_agent_config_dir(home, &key, profile)?;
        let hosts = match profile.hosts() {
            Some(hosts) => {
                AgentSandboxHosts::Listed(hosts.iter().map(|host| host.to_string()).collect())
            }
            None => AgentSandboxHosts::EditorAllowlist,
        };
        let mut env = self.env;
        env.extend(profile.environment(&config_dir));
        Ok(Self {
            env,
            readable_paths: self.readable_paths,
            state: AgentSandboxState::Resolved { config_dir, hosts },
            wsl: self.wsl,
        })
    }

    pub fn config_dir(&self) -> Option<&Path> {
        match &self.state {
            AgentSandboxState::Resolved { config_dir, .. } => Some(config_dir),
            AgentSandboxState::Unresolved { .. } | AgentSandboxState::Unavailable { .. } => None,
        }
    }
}

/// The read-only locations for an agent run from `paths` inside Zed's data
/// directory, `data_dir`: those of them there, each once. Anything outside it
/// is readable in the sandbox anyway, and the sandbox refuses to show back
/// anything else of it.
pub fn readable_paths_in_data_dir(data_dir: &Path, paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut readable = Vec::new();
    for path in paths {
        if path.starts_with(data_dir) && !readable.contains(path) {
            readable.push(path.clone());
        }
    }
    readable
}
