use anyhow::Result;
use gpui::SharedString;
use handlebars::Handlebars;
use serde::Serialize;
use std::sync::Arc;

// Dev builds read the checkout's templates at runtime instead of embedding
// them; see the `assets` crate for the rationale.
util::fs_embed! {
    struct Assets,
    crate_relative = "src/templates",
    root_relative = "crates/agent/src/templates",
    include = ["*.hbs"],
}

pub struct Templates(Handlebars<'static>);

impl Templates {
    pub fn new() -> Arc<Self> {
        let mut handlebars = Handlebars::new();
        handlebars.set_strict_mode(true);
        handlebars.register_helper("contains", Box::new(contains));
        handlebars.register_helper("product_name", Box::new(product_name));
        handlebars.register_embed_templates::<Assets>().unwrap();
        Arc::new(Self(handlebars))
    }
}

pub trait Template: Sized {
    const TEMPLATE_NAME: &'static str;

    fn render(&self, templates: &Templates) -> Result<String>
    where
        Self: Serialize + Sized,
    {
        Ok(templates.0.render(Self::TEMPLATE_NAME, self)?)
    }
}

#[derive(Serialize)]
pub struct SystemPromptTemplate<'a> {
    #[serde(flatten)]
    pub project: &'a prompt_store::ProjectContext,
    pub available_tools: Vec<SharedString>,
    pub model_name: Option<String>,
    pub date: String,
    /// Contents of the user-global `~/.config/zed/AGENTS.md` file (or the
    /// platform equivalent), if present and non-empty.
    pub user_agents_md: Option<SharedString>,
    /// Whether agent-run terminal commands are wrapped in an OS-level
    /// sandbox for this thread. When `true` — and the `terminal` tool is
    /// in `available_tools` — the rendered prompt describes the sandbox's
    /// read/write/network rules and the per-command flags the model can
    /// request to relax them. Otherwise the prompt omits the sandbox
    /// section entirely.
    pub sandboxing: bool,
    /// Whether the host is Linux. The writable-temp story differs by
    /// platform (Linux exposes an ephemeral `tmpfs` over `/tmp`; other
    /// platforms provide a persistent per-thread `$TMPDIR`), so the sandbox
    /// section describes the right one rather than advertising a `$TMPDIR`
    /// that doesn't behave as stated.
    pub is_linux: bool,
    /// Whether sandboxed terminal commands run through WSL on Windows.
    pub is_windows: bool,
    /// Whether this project's terminal commands run in the Windows-native
    /// sandbox instead of WSL (ADR-F107). Only ever set together with
    /// `is_windows`; the prompt has to describe the sandbox the commands
    /// really run in.
    pub windows_native_sandbox: bool,
    /// Whether the workspace has worktrees the user has not trusted yet. In
    /// that state Zed strips the file/terminal tools (and downgrades the
    /// built-in `write`/`ask` profiles to `minimal`), so without this flag the
    /// model has no way to tell "no tools were configured" apart from "tools
    /// are temporarily withheld" and invents an explanation — observed with a
    /// remote SSH project where the model told the user it "cannot access
    /// files on your system".
    pub restricted_workspace: bool,
    /// A repository map (the same one the `repo_map` tool builds) to prepend
    /// right after the list of project root directories, when the user asked
    /// for one with `agent.system_prompt_repo_map_bytes`. `None` — the default
    /// — leaves the prompt exactly as upstream renders it.
    pub repo_map: Option<SharedString>,
    /// Whether an editor is registered to show highlights, annotations and
    /// tours. Headless hosts register the display tools too, but every call
    /// fails there, so the prompt must not invite the model to use them.
    pub code_display: bool,
    /// The thread's Git switch (ADR-F90). Off, the prompt says the user
    /// turned Git operations off rather than leaving the model to wonder why
    /// the `git` tool is missing.
    pub git_operations_enabled: bool,
    /// Whether this thread's network restriction is lifted (ADR-F96 stage 2).
    /// Without saying so, the prompt tells the model the network is blocked
    /// and it spends a round trip on `allow_hosts` for hosts it can already
    /// reach; it also has to know that the editor's network allowlist still
    /// caps where commands can go.
    pub network_unrestricted: bool,
    /// The shell terminal commands run in.
    pub shell: String,
}

impl Template for SystemPromptTemplate<'_> {
    const TEMPLATE_NAME: &'static str = "system_prompt.hbs";
}

/// The name the agent is told it runs in, which is this fork's, not upstream's.
fn product_name(
    _: &handlebars::Helper,
    _: &handlebars::Handlebars,
    _: &handlebars::Context,
    _: &mut handlebars::RenderContext,
    out: &mut dyn handlebars::Output,
) -> handlebars::HelperResult {
    out.write(branding::CURRENT.product_name)?;
    Ok(())
}

/// Handlebars helper for checking if an item is in a list
fn contains(
    h: &handlebars::Helper,
    _: &handlebars::Handlebars,
    _: &handlebars::Context,
    _: &mut handlebars::RenderContext,
    out: &mut dyn handlebars::Output,
) -> handlebars::HelperResult {
    let list = h
        .param(0)
        .and_then(|v| v.value().as_array())
        .ok_or_else(|| {
            handlebars::RenderError::new("contains: missing or invalid list parameter")
        })?;
    let query = h.param(1).map(|v| v.value()).ok_or_else(|| {
        handlebars::RenderError::new("contains: missing or invalid query parameter")
    })?;

    if list.contains(query) {
        out.write("true")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden_project() -> prompt_store::ProjectContext {
        use prompt_store::{ProjectContext, WorktreeContext};
        let mut project = ProjectContext::new(vec![
            WorktreeContext {
                root_name: "alpha".to_string(),
                abs_path: std::path::Path::new("C:\\Users\\me\\alpha").into(),
                rules_file: None,
            },
            WorktreeContext {
                root_name: "beta".to_string(),
                abs_path: std::path::Path::new("D:\\work\\beta").into(),
                rules_file: None,
            },
        ]);
        // The golden files were captured on Windows.
        project.os = "windows".to_string();
        project
    }

    fn golden_template(
        project: &prompt_store::ProjectContext,
        is_linux: bool,
        is_windows: bool,
        windows_native_sandbox: bool,
        network_unrestricted: bool,
    ) -> SystemPromptTemplate<'_> {
        SystemPromptTemplate {
            project,
            available_tools: vec!["terminal".into(), "git".into(), "grep".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux,
            is_windows,
            windows_native_sandbox,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted,
            shell: if windows_native_sandbox {
                "powershell".to_string()
            } else {
                "bash".to_string()
            },
        }
    }

    /// ADR-F107: with the WSL sandbox (the default), the prompt is exactly the
    /// one rendered before the Windows-native sandbox was added. The golden
    /// files were captured from the template as it was then.
    #[test]
    fn test_system_prompt_is_unchanged_without_the_windows_native_sandbox() {
        let project = golden_project();
        for (golden, is_linux, is_windows, network_unrestricted) in [
            (
                include_str!("tests/golden/system_prompt_windows_wsl.txt"),
                false,
                true,
                false,
            ),
            (
                include_str!("tests/golden/system_prompt_windows_wsl_network_unrestricted.txt"),
                false,
                true,
                true,
            ),
            (
                include_str!("tests/golden/system_prompt_linux.txt"),
                true,
                false,
                false,
            ),
        ] {
            let rendered =
                golden_template(&project, is_linux, is_windows, false, network_unrestricted)
                    .render(&Templates::new())
                    .expect("the template renders");
            pretty_assertions::assert_eq!(
                rendered,
                golden,
                "linux: {is_linux}, windows: {is_windows}, unrestricted: {network_unrestricted}"
            );
        }
    }

    /// ADR-F107: under the Windows-native sandbox the prompt describes that
    /// sandbox, and nothing of WSL's is left in it.
    #[test]
    fn test_system_prompt_describes_the_windows_native_sandbox() {
        let project = golden_project();
        for network_unrestricted in [false, true] {
            let rendered = golden_template(&project, false, true, true, network_unrestricted)
                .render(&Templates::new())
                .expect("the template renders");
            let context = format!("unrestricted: {network_unrestricted}");
            assert!(rendered.contains("## Terminal sandbox"), "{context}");
            for native in [
                "commands run in ForgeKairos's Windows sandbox, in powershell.",
                "Programs from MSYS2 or Cygwin (including Git Bash and its Unix tools)",
                "a per-command temporary folder in `%TEMP%` and `%TMP%` is writable",
                "  - `C:\\Users\\me\\alpha`",
                "New files and folders can't be created directly in a project's top-level folder",
                "set in the standard proxy environment variables and as the command's WinHTTP proxy",
                "Each path must be an existing folder on a local drive (`C:\\...`)",
                "Commands cannot be run outside the sandbox",
            ] {
                assert!(rendered.contains(native), "{context}: {native}");
            }
            for wsl in ["WSL", "/mnt/", "$TMPDIR", "/tmp", "`.exe`"] {
                assert!(!rendered.contains(wsl), "{context}: {wsl}");
            }
            assert_eq!(
                rendered.contains("- `allow_hosts: [\"github.com\""),
                !network_unrestricted,
                "{context}"
            );
            assert_eq!(
                rendered
                    .contains("- `allow_all_hosts: true` — allow outbound HTTP/HTTPS to any host"),
                !network_unrestricted,
                "{context}"
            );
        }
    }

    #[test]
    fn test_system_prompt_template() {
        let project = prompt_store::ProjectContext::default();
        let mut template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(rendered.contains(
            "You are the ForgeKairos coding agent running inside the ForgeKairos editor (a fork of the Zed editor)."
        ));
        assert!(!rendered.contains("{{"), "every helper is registered");
        assert!(rendered.contains("Today's Date: 2026-01-01"));
        assert!(rendered.contains("## Fixing Diagnostics"));
        assert!(rendered.contains("test-model"));
        assert!(!rendered.contains("## Restricted Project"));
        assert!(!rendered.contains("<repo_map>"));

        for (available_tools, expect_grep, expect_find_path) in [
            (vec![], false, false),
            (vec!["echo".into()], false, false),
            (vec!["grep".into()], true, false),
            (vec!["find_path".into()], false, true),
            (vec!["grep".into(), "find_path".into()], true, true),
        ] {
            template.available_tools = available_tools;
            let rendered = template.render(&templates).unwrap();
            assert_eq!(rendered.contains("`grep`"), expect_grep);
            assert_eq!(rendered.contains("`find_path`"), expect_find_path);
        }
    }

    #[test]
    fn test_system_prompt_mentions_the_ide_tools_only_when_available() {
        let project = prompt_store::ProjectContext::default();
        let render = |available_tools: Vec<SharedString>, code_display: bool| {
            SystemPromptTemplate {
                project: &project,
                available_tools,
                model_name: None,
                date: "2026-01-01".to_string(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                windows_native_sandbox: false,
                restricted_workspace: false,
                repo_map: None,
                code_display,
                git_operations_enabled: true,
                network_unrestricted: false,
                shell: "bash".to_string(),
            }
            .render(&Templates::new())
            .unwrap()
        };
        let ide_tools = || -> Vec<SharedString> {
            vec![
                "grep".into(),
                "search_symbols".into(),
                "call_hierarchy".into(),
                "code_tour".into(),
            ]
        };

        let with_tools = render(ide_tools(), true);
        assert!(with_tools.contains("`search_symbols` is usually more direct than `grep`"));
        assert!(with_tools.contains("use `call_hierarchy` before `grep`"));
        assert!(with_tools.contains("answers from a name index when no language server runs"));
        assert!(
            with_tools.contains("You run inside the ForgeKairos editor the user is looking at")
        );

        let without_tools = render(vec!["grep".into()], true);
        assert!(!without_tools.contains("search_symbols"));
        assert!(!without_tools.contains("call_hierarchy"));
        assert!(!without_tools.contains("code_tour"));

        let headless = render(ide_tools(), false);
        assert!(headless.contains("`search_symbols` is usually more direct than `grep`"));
        assert!(!headless.contains("You run inside the ForgeKairos editor the user is looking at"));
        assert!(!headless.contains("code_tour"));
    }

    #[test]
    fn test_system_prompt_mentions_type_layout_only_when_available() {
        let project = prompt_store::ProjectContext::default();
        let render = |available_tools: Vec<SharedString>| {
            SystemPromptTemplate {
                project: &project,
                available_tools,
                model_name: None,
                date: "2026-01-01".to_string(),
                user_agents_md: None,
                sandboxing: false,
                is_linux: false,
                is_windows: false,
                windows_native_sandbox: false,
                restricted_workspace: false,
                repo_map: None,
                code_display: false,
                git_operations_enabled: true,
                network_unrestricted: false,
                shell: "bash".to_string(),
            }
            .render(&Templates::new())
            .expect("the template renders")
        };

        let with_tool = render(vec!["grep".into(), "type_layout".into()]);
        assert!(
            with_tool.contains("use `type_layout` before searching for and reading its header")
        );
        let without_tool = render(vec!["grep".into()]);
        assert!(!without_tool.contains("type_layout"));
    }

    #[test]
    fn test_system_prompt_renders_repo_map_after_the_root_directories() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: Some("# Repository map\nsrc/main.rs\n  fn main [L1-3]".into()),
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("<repo_map>"));
        assert!(rendered.contains("fn main [L1-3]"));
        let roots_idx = rendered
            .find("The current project contains the following root directories:")
            .unwrap();
        let repo_map_idx = rendered.find("<repo_map>").unwrap();
        assert!(roots_idx < repo_map_idx);
    }

    // A restricted (untrusted) workspace strips every tool, and without an
    // explanation the model tells the user it "cannot access files on your
    // system" instead of pointing at the trust setting.
    #[test]
    fn test_system_prompt_explains_restricted_workspace() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: Vec::new(),
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: true,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(rendered.contains("## Restricted Project"));
        assert!(rendered.contains("not trusted"));
        // The tool-use section is still skipped when no tools are available.
        assert!(!rendered.contains("## Tool Use"));
    }

    #[test]
    fn test_system_prompt_renders_user_agents_md_before_project_rules() {
        use prompt_store::{ProjectContext, RulesFileContext, WorktreeContext};
        use util::rel_path::RelPath;

        let worktrees = vec![WorktreeContext {
            root_name: "my-project".to_string(),
            abs_path: std::path::Path::new("/tmp/my-project").into(),
            rules_file: Some(RulesFileContext {
                path_in_worktree: RelPath::from_unix_str("AGENTS.md").unwrap().into(),
                text: "project-specific guidance".to_string(),
                project_entry_id: 1,
            }),
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: Some("always be concise".into()),
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("### Personal `AGENTS.md`"));
        assert!(rendered.contains("always be concise"));
        assert!(rendered.contains("### Project Rules"));
        assert!(rendered.contains("project-specific guidance"));

        let personal_idx = rendered.find("### Personal `AGENTS.md`").unwrap();
        let project_idx = rendered.find("### Project Rules").unwrap();
        assert!(
            personal_idx < project_idx,
            "personal AGENTS.md should render before project rules so project rules can override it"
        );
    }

    #[test]
    fn test_system_prompt_omits_sandbox_section_when_sandboxing_disabled() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(!rendered.contains("## Terminal sandbox"));
        assert!(!rendered.contains("allow_hosts"));
    }

    #[test]
    fn test_system_prompt_renders_sandbox_section_with_worktrees_when_enabled() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![
            WorktreeContext {
                root_name: "alpha".to_string(),
                abs_path: std::path::Path::new("/tmp/alpha").into(),
                rules_file: None,
            },
            WorktreeContext {
                root_name: "beta".to_string(),
                abs_path: std::path::Path::new("/tmp/beta").into(),
                rules_file: None,
            },
        ];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(rendered.contains("`/tmp/alpha`"));
        assert!(rendered.contains("`/tmp/beta`"));
        assert!(rendered.contains("allow_hosts"));
        assert!(rendered.contains("allow_all_hosts: true"));
        assert!(rendered.contains("fs_write_paths"));
        assert!(rendered.contains("allow_fs_write_all: true"));
        // ADR-F41: running outside the sandbox is not something the model can
        // request, so the prompt must not offer it.
        assert!(!rendered.contains("unsandboxed"));
        assert!(rendered.contains("`.git` directories remain protected"));
        assert!(rendered.contains("Git metadata writes are never grantable inside the sandbox"));
        assert!(rendered.contains("tell the user the exact command and ask them to run it"));
        assert!(rendered.contains("git --no-optional-locks status"));
        assert!(rendered.contains("for the rest of the thread"));
        // macOS tolerates granting a not-yet-existing path, so the
        // existing-directory requirement must not be stated there; the
        // `create_directory` flow is the preferred guidance instead.
        assert!(!rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("first create it with the `create_directory` tool"));
    }

    /// ADR-F96 stage 2: with the thread's network restriction lifted, the sandbox section says
    /// hosts need no asking (and that the editor's allowlist still applies) instead of offering
    /// network requests; with it kept, the section is as before, on every platform.
    #[test]
    fn test_system_prompt_sandbox_section_follows_the_thread_network_restriction() {
        let project = prompt_store::ProjectContext::default();
        for (is_linux, is_windows) in [(false, false), (true, false), (false, true)] {
            for network_unrestricted in [false, true] {
                let template = SystemPromptTemplate {
                    project: &project,
                    available_tools: vec!["terminal".into()],
                    model_name: Some("test-model".to_string()),
                    date: "2026-01-01".to_string(),
                    user_agents_md: None,
                    sandboxing: true,
                    is_linux,
                    is_windows,
                    windows_native_sandbox: false,
                    restricted_workspace: false,
                    repo_map: None,
                    code_display: false,
                    git_operations_enabled: true,
                    network_unrestricted,
                    shell: "bash".to_string(),
                };
                let rendered = template.render(&Templates::new()).unwrap();
                let context = format!(
                    "linux: {is_linux}, windows: {is_windows}, unrestricted: {network_unrestricted}"
                );
                assert!(rendered.contains("## Terminal sandbox"), "{context}");
                assert!(rendered.contains("fs_write_paths"), "{context}");
                assert_eq!(
                    rendered.contains("the network restriction is lifted for this thread"),
                    network_unrestricted,
                    "{context}"
                );
                assert_eq!(
                    rendered.contains("ForgeKairos's own network allowlist still applies"),
                    network_unrestricted,
                    "{context}"
                );
                assert_eq!(
                    rendered.contains("outbound network access is blocked"),
                    !network_unrestricted,
                    "{context}"
                );
                assert_eq!(
                    rendered.contains("- `allow_hosts: ["),
                    !network_unrestricted,
                    "{context}"
                );
                assert_eq!(
                    rendered.contains("- `allow_all_hosts: true`"),
                    !network_unrestricted,
                    "{context}"
                );
                assert_eq!(
                    rendered.contains("may not reach the network"),
                    network_unrestricted && !is_windows,
                    "{context}"
                );
                assert_eq!(
                    rendered.contains("When access is scoped to specific hosts"),
                    !network_unrestricted && !is_windows,
                    "{context}"
                );
            }
        }
    }

    #[test]
    fn test_system_prompt_linux_sandbox_section_omits_tmpdir() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![WorktreeContext {
            root_name: "alpha".to_string(),
            abs_path: std::path::Path::new("/tmp/alpha").into(),
            rules_file: None,
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: true,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        // On Linux we must not advertise the special persistent `$TMPDIR`.
        assert!(!rendered.contains("$TMPDIR"));
        assert!(rendered.contains("`/tmp` is writable"));
        assert!(rendered.contains("`/tmp/alpha`"));
        // Linux write grants must already exist (bwrap binds existing paths).
        assert!(rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("first create it with the `create_directory` tool"));
    }

    /// ADR-F46 B: on Windows commands run inside WSL under Zed's own sandbox
    /// helper, whose per-command proxy enforces host-specific network grants,
    /// so the prompt offers `allow_hosts` there too and never points at running
    /// outside the sandbox.
    #[test]
    fn test_system_prompt_windows_sandbox_section_offers_host_specific_network() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![WorktreeContext {
            root_name: "alpha".to_string(),
            abs_path: std::path::Path::new("C:/Users/me/project").into(),
            rules_file: None,
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: true,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(
            rendered.contains("commands run inside WSL, isolated by ForgeKairos's sandbox helper")
        );
        assert!(rendered.contains("Protected Git metadata remains read-only"));
        // Host-specific grants are enforced by the helper's proxy, so they are
        // offered rather than rejected.
        assert!(rendered.contains("HTTP/HTTPS proxy inside WSL"));
        assert!(rendered.contains("`allow_hosts: [\"github.com\""));
        assert!(!rendered.contains("do not use this on Windows"));
        assert!(!rendered.contains("such requests are rejected"));
        assert!(rendered.contains("allow_all_hosts: true"));
        // ADR-F41 / ADR-F46: nothing offers or advises running outside the
        // sandbox.
        assert!(!rendered.contains("unsandboxed"));
        assert!(rendered.contains("Commands cannot be run outside the sandbox"));
        assert!(rendered.contains("git --no-optional-locks status"));
        // Out-of-project `create_directory` grants aren't supported on Windows,
        // so the prompt must not recommend that flow; it suggests granting the
        // nearest existing parent instead.
        assert!(rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("nearest existing parent directory"));
        assert!(!rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_sandbox_section_handles_zero_worktrees() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(rendered.contains("No project directories are currently writable"));
    }

    #[test]
    fn test_system_prompt_omits_sandbox_section_when_terminal_tool_unavailable() {
        // A profile can disable the terminal tool entirely; the prompt must not
        // describe a sandboxed `terminal` tool the model doesn't have.
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(!rendered.contains("## Terminal sandbox"));
        assert!(!rendered.contains("allow_hosts"));
    }

    #[test]
    fn test_system_prompt_omits_user_agents_md_section_when_absent() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(!rendered.contains("### Personal `AGENTS.md`"));
    }

    #[test]
    fn test_system_prompt_does_not_render_legacy_zed_rules_section() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
            windows_native_sandbox: false,
            restricted_workspace: false,
            repo_map: None,
            code_display: false,
            git_operations_enabled: true,
            network_unrestricted: false,
            shell: "bash".to_string(),
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(!rendered.contains("The user has specified the following rules"));
        assert!(!rendered.contains("Rules title:"));
    }
}
