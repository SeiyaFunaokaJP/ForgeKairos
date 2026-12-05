use gpui::{App, PromptLevel, Window};
use std::future::Future;

/// How much of a commit message's first line the command line shows.
const MESSAGE_PREVIEW_CHARS: usize = 60;
/// How many paths after `--` a command line lists before it only marks that there are more.
const LISTED_PATHS: usize = 10;
/// How many arguments a command line lists before it only marks that there are more (a
/// cherry-pick of a long selection names every commit).
const LISTED_ARGUMENTS: usize = 20;

/// Stands for the commit an earlier step creates, which has no SHA before it runs.
pub(crate) const NEW_COMMIT_PLACEHOLDER: &str = "<new-commit>";

/// The git commands an operation is about to run, one line each, in the order they run.
///
/// Built from the same argument builders the execution uses, without the global options the
/// backend adds to every command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GitCommands {
    lines: Vec<String>,
}

impl GitCommands {
    pub(crate) fn new(steps: impl IntoIterator<Item = Vec<String>>) -> Self {
        Self {
            lines: steps.into_iter().map(|args| command_line(&args)).collect(),
        }
    }

    pub(crate) fn one(args: Vec<String>) -> Self {
        Self::new([args])
    }

    pub(crate) fn then(mut self, args: Vec<String>) -> Self {
        self.lines.push(command_line(&args));
        self
    }

    pub(crate) fn lines(&self) -> &[String] {
        &self.lines
    }

    pub(crate) fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// The commands as a prompt's detail, which shows each of them on its own line, exactly as
    /// written, whichever renderer draws the prompt.
    pub(crate) fn detail(&self, cx: &App) -> String {
        self.detail_for(ui_prompt::prompt_detail_is_markdown(cx))
    }

    /// `detail` of a prompt the operation already had, with the commands after a blank line.
    pub(crate) fn appended_to(&self, detail: &str, cx: &App) -> String {
        self.appended_to_for(detail, ui_prompt::prompt_detail_is_markdown(cx))
    }

    fn appended_to_for(&self, detail: &str, markdown: bool) -> String {
        if detail.is_empty() {
            return self.detail_for(markdown);
        }
        format!("{detail}\n\n{}", self.detail_for(markdown))
    }

    /// A Markdown renderer joins single lines into one paragraph and reads `<new-commit>` as
    /// HTML, so there the commands go into a fenced code block, whose fence is longer than any
    /// run of backticks in them.
    fn detail_for(&self, markdown: bool) -> String {
        let text = self.text();
        if !markdown {
            return text;
        }
        let longest_backtick_run = text
            .split(|character| character != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence = "`".repeat(longest_backtick_run.max(2) + 1);
        format!("{fence}\n{text}\n{fence}")
    }
}

/// Several command lists of one prompt, each under the label that says when it runs (such as the
/// button that runs it).
pub(crate) fn labeled_commands_detail(groups: &[(String, &GitCommands)], cx: &App) -> String {
    labeled_commands_detail_for(groups, ui_prompt::prompt_detail_is_markdown(cx))
}

fn labeled_commands_detail_for(groups: &[(String, &GitCommands)], markdown: bool) -> String {
    groups
        .iter()
        .map(|(label, commands)| {
            let separator = if markdown { "\n\n" } else { "\n" };
            format!("{label}{separator}{}", commands.detail_for(markdown))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `args` as one line a shell would take, starting with `git`.
pub(crate) fn command_line(args: &[String]) -> String {
    let mut words = vec!["git".to_string()];
    let mut previous: Option<&str> = None;
    let mut paths_listed = None;
    for (index, argument) in args.iter().enumerate() {
        if index == LISTED_ARGUMENTS || paths_listed == Some(LISTED_PATHS) {
            words.push("…".to_string());
            break;
        }
        let shown = if matches!(previous, Some("-m" | "--message")) {
            quote(&shorten_message(argument))
        } else {
            quote(argument)
        };
        words.push(shown);
        if let Some(listed) = paths_listed.as_mut() {
            *listed += 1;
        } else if argument == "--" {
            paths_listed = Some(0);
        }
        previous = Some(argument);
    }
    words.join(" ")
}

/// The first line of a commit message, cut short when it is long; `…` marks what was left out.
fn shorten_message(message: &str) -> String {
    let message = message.trim();
    let mut lines = message.lines();
    let first_line = lines.next().unwrap_or_default().trim_end();
    let more_lines = lines.next().is_some();
    if first_line.chars().count() > MESSAGE_PREVIEW_CHARS {
        let mut shortened: String = first_line.chars().take(MESSAGE_PREVIEW_CHARS - 1).collect();
        shortened.push('…');
        return shortened;
    }
    if more_lines {
        return format!("{first_line} …");
    }
    first_line.to_string()
}

/// `argument` as a POSIX shell reads it back: bare when it only holds characters no shell treats
/// specially, single-quoted otherwise. A control character or a bidirectional formatting
/// character would split or reorder the shown line, so an argument with one is written in bash's
/// `$'…'` form with the character escaped.
fn quote(argument: &str) -> String {
    if argument == NEW_COMMIT_PLACEHOLDER {
        return argument.to_string();
    }
    if argument.chars().any(must_be_escaped) {
        let mut quoted = String::from("$'");
        for character in argument.chars() {
            match character {
                '\\' => quoted.push_str(r"\\"),
                '\'' => quoted.push_str(r"\'"),
                '\n' => quoted.push_str(r"\n"),
                '\r' => quoted.push_str(r"\r"),
                '\t' => quoted.push_str(r"\t"),
                character if must_be_escaped(character) => {
                    quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
                }
                character => quoted.push(character),
            }
        }
        quoted.push('\'');
        return quoted;
    }
    let is_plain = !argument.is_empty()
        && argument
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_./:=,+%@".contains(character));
    if is_plain {
        return argument.to_string();
    }
    format!("'{}'", argument.replace('\'', r"'\''"))
}

fn must_be_escaped(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// What rewording `sha` runs: an amend when it is HEAD, otherwise the commit rebuilt with the new
/// message and the rest of `branch` replayed onto it.
pub(crate) fn reword_commands(
    sha: &str,
    message: &str,
    is_head: bool,
    branch: Option<&str>,
) -> GitCommands {
    if is_head {
        return GitCommands::one(git::repository::amend_message_args(message));
    }
    GitCommands::one(git::repository::commit_tree_args(
        &format!("{sha}^{{tree}}"),
        Some(&format!("{sha}^")),
        message,
    ))
    .then(git::repository::rebase_onto_args(
        NEW_COMMIT_PLACEHOLDER,
        sha,
        branch,
    ))
}

/// What squashing `oldest..=newest` into one commit with `message` runs. A range that starts at
/// the repository's first commit makes a commit without a parent.
pub(crate) fn squash_commands(
    oldest_sha: &str,
    oldest_is_root: bool,
    newest_sha: &str,
    message: &str,
    branch: Option<&str>,
) -> GitCommands {
    let parent = (!oldest_is_root).then(|| format!("{oldest_sha}^"));
    GitCommands::one(git::repository::commit_tree_args(
        &format!("{newest_sha}^{{tree}}"),
        parent.as_deref(),
        message,
    ))
    .then(git::repository::rebase_onto_args(
        NEW_COMMIT_PLACEHOLDER,
        newest_sha,
        branch,
    ))
}

/// What dropping `sha` from `branch` runs.
pub(crate) fn drop_commands(sha: &str, branch: Option<&str>) -> GitCommands {
    GitCommands::one(git::repository::rebase_onto_args(
        &format!("{sha}^"),
        sha,
        branch,
    ))
}

/// What folding `changes` into `target` runs: the `fixup!` commit, then the rebase that squashes
/// it.
pub(crate) fn fixup_commands(
    target: &git::repository::FixupTarget,
    changes: &git::repository::FixupChanges,
    untracked: &[git::repository::RepoPath],
) -> anyhow::Result<GitCommands> {
    Ok(GitCommands::new(git::repository::fixup_commit_commands(
        &target.sha,
        changes,
        untracked,
    )?)
    .then(git::repository::fixup_rebase_args(target.parent.as_deref())))
}

/// What building the merge-request branch runs, with the base as the user named it (the build
/// resolves it to a commit first).
pub(crate) fn merge_request_build_commands(
    build: &project::git_store::MergeRequestBuild,
) -> anyhow::Result<GitCommands> {
    let picks = git::repository::merge_request_pick_commands(
        &build.base,
        &build.shas_oldest_first,
        &build.scratch_branch,
    )?;
    let finish = git::repository::merge_request_finish_commands(
        &build.base,
        &build.message,
        &build.merge_request_branch,
        build.recreate,
        &build.origin_branch,
        &build.scratch_branch,
    )?;
    Ok(GitCommands::new(
        picks
            .into_iter()
            .chain(finish.fold_and_point)
            .chain(finish.return_to_origin),
    ))
}

/// Runs `run` once the user chose to run `commands`. Cancelling does nothing at all.
pub(crate) fn confirm_then(
    commands: &GitCommands,
    window: &mut Window,
    cx: &mut App,
    run: impl FnOnce(&mut App) + 'static,
) {
    let confirmed = confirm_git_commands(commands, window, cx);
    cx.spawn(async move |cx| {
        if confirmed.await {
            cx.update(run);
        }
    })
    .detach();
}

/// Shows `commands` and resolves to whether the user chose to run them.
pub(crate) fn confirm_git_commands(
    commands: &GitCommands,
    window: &mut Window,
    cx: &mut App,
) -> impl Future<Output = bool> + use<> {
    let title = i18n::tn!(
        commands.lines().len(),
        "Run this Git command?",
        "Run these Git commands?"
    );
    let answer = window.prompt(
        PromptLevel::Info,
        &title,
        Some(&commands.detail(cx)),
        &[i18n::t!("Run"), i18n::t!("Cancel")],
        cx,
    );
    async move { answer.await.ok() == Some(0) }
}

/// Answers the pending confirmation with Run, after checking it is one, and returns the
/// commands it showed.
#[cfg(test)]
pub(crate) fn accept_git_commands(cx: &gpui::TestAppContext) -> String {
    answer_git_commands(cx, "Run")
}

/// Answers the pending confirmation with Cancel, after checking it is one, and returns the
/// commands it showed.
#[cfg(test)]
pub(crate) fn reject_git_commands(cx: &gpui::TestAppContext) -> String {
    answer_git_commands(cx, "Cancel")
}

#[cfg(test)]
fn answer_git_commands(cx: &gpui::TestAppContext, answer: &str) -> String {
    let Some((title, detail)) = cx.pending_prompt() else {
        panic!("expected the Git command confirmation to be open");
    };
    assert!(
        title == "Run this Git command?" || title == "Run these Git commands?",
        "expected the Git command confirmation, found {title:?}"
    );
    cx.simulate_prompt_answer(answer);
    detail
}

#[cfg(test)]
mod tests {
    use super::*;
    use git::repository::{
        CommitOptions, FetchOptions, FixupChanges, PushOptions, Remote, RepoPath, ResetMode,
    };

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn test_quote() {
        assert_eq!(quote("main"), "main");
        assert_eq!(quote("--force-with-lease"), "--force-with-lease");
        assert_eq!(quote("main:origin/main"), "main:origin/main");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("two words"), "'two words'");
        assert_eq!(quote("HEAD^"), "'HEAD^'");
        assert_eq!(quote("stash@{1}"), "'stash@{1}'");
        assert_eq!(quote("$HOME"), "'$HOME'");
        assert_eq!(quote("don't"), r"'don'\''t'");
        assert_eq!(quote("修正"), "'修正'");
        assert_eq!(quote(NEW_COMMIT_PLACEHOLDER), "<new-commit>");
    }

    /// A ref or file name with a line break, a tab, another control character or a bidirectional
    /// formatting character can neither split the shown line nor reorder it.
    #[test]
    fn test_quote_escapes_control_and_bidi_characters() {
        assert_eq!(quote("two\nlines"), r"$'two\nlines'");
        assert_eq!(quote("tab\there\r"), r"$'tab\there\r'");
        assert_eq!(quote("bell\u{7}"), r"$'bell\u0007'");
        assert_eq!(quote("c1\u{85}"), r"$'c1\u0085'");
        assert_eq!(quote("evil\u{202e}txt.exe"), r"$'evil\u202etxt.exe'");
        assert_eq!(
            quote("\u{2066}\u{2069}\u{200e}\u{200f}\u{061c}\u{202a}"),
            r"$'\u2066\u2069\u200e\u200f\u061c\u202a'"
        );
        assert_eq!(quote("it's\n\\"), r"$'it\'s\n\\'");
        assert_eq!(quote("修正\u{202e}"), r"$'修正\u202e'");

        let line = command_line(&args(&["branch", "-D", "a\u{202e}b\nc"]));
        assert_eq!(line, r"git branch -D $'a\u202eb\nc'");
        assert!(!line.chars().any(must_be_escaped), "{line:?}");

        let commit = git::repository::commit_args("Fix\tit\u{202e}", None, Default::default());
        assert_eq!(
            command_line(&commit),
            r"git commit --quiet -m $'Fix\tit\u202e' --cleanup=strip"
        );
    }

    /// A rewrite that reaches the repository's first commit shows the parentless form that runs.
    #[test]
    fn test_root_commit_rewrites_show_what_runs() {
        let oldest = "1".repeat(40);
        let newest = "2".repeat(40);
        assert_eq!(
            squash_commands(&oldest, true, &newest, "Squashed", Some("main")).lines()[0],
            format!("git commit-tree '{newest}^{{tree}}' -m Squashed")
        );
        assert_eq!(
            squash_commands(&oldest, false, &newest, "Squashed", Some("main")).lines()[0],
            format!("git commit-tree '{newest}^{{tree}}' -p '{oldest}^' -m Squashed")
        );

        let target = |parent: Option<String>| git::repository::FixupTarget {
            sha: oldest.clone(),
            parent,
            subject: "First".to_string(),
            pushed: false,
            has_upstream: false,
            branch: "refs/heads/main".to_string(),
        };
        let rebase = |parent: Option<String>| {
            fixup_commands(&target(parent), &FixupChanges::Staged, &[])
                .unwrap()
                .lines()
                .last()
                .cloned()
                .unwrap()
        };
        assert_eq!(
            rebase(None),
            "git rebase -i --autosquash --autostash --keep-empty --root"
        );
        assert_eq!(
            rebase(Some(newest.clone())),
            format!("git rebase -i --autosquash --autostash --keep-empty {newest}")
        );
    }

    /// The question of "Create branch here" names each button's commands under its label, in
    /// either renderer.
    #[test]
    fn test_labeled_commands_detail() {
        let first = GitCommands::one(args(&["branch", "x", "abc"]));
        let second = GitCommands::one(args(&["switch", "-c", "x"]));
        let groups = [
            ("A runs:".to_string(), &first),
            ("B runs:".to_string(), &second),
        ];
        assert_eq!(
            labeled_commands_detail_for(&groups, false),
            "A runs:\ngit branch x abc\n\nB runs:\ngit switch -c x"
        );
        assert_eq!(
            labeled_commands_detail_for(&groups, true),
            "A runs:\n\n```\ngit branch x abc\n```\n\nB runs:\n\n```\ngit switch -c x\n```"
        );
    }

    /// The built-in prompt reads its detail as Markdown: the commands must still come out one per
    /// line and exactly as written, `<new-commit>` and backticks included.
    #[test]
    fn test_markdown_detail_keeps_every_command_literal_and_on_its_own_line() {
        use markdown::parser::{MarkdownEvent, MarkdownTag, parse_markdown_events};

        let sha = "a".repeat(40);
        let commands = GitCommands::one(git::repository::commit_tree_args(
            &format!("{sha}^{{tree}}"),
            Some(&format!("{sha}^")),
            "Use ``` and `code` *here*",
        ))
        .then(git::repository::rebase_onto_args(
            NEW_COMMIT_PLACEHOLDER,
            &sha,
            Some("main"),
        ));
        assert_eq!(commands.detail_for(false), commands.text());

        let detail = commands.appended_to_for("Rewrite **this**?", true);
        let events = parse_markdown_events(&detail);
        assert!(
            !events.iter().any(|(_, event)| matches!(
                event,
                MarkdownEvent::SoftBreak | MarkdownEvent::InlineHtml | MarkdownEvent::Html
            )),
            "{events:?}"
        );
        let code_blocks = events
            .iter()
            .filter(|(_, event)| {
                matches!(event, MarkdownEvent::Start(MarkdownTag::CodeBlock { .. }))
            })
            .count();
        assert_eq!(code_blocks, 1, "{detail}");
        let mut in_code_block = false;
        let mut code = String::new();
        for (range, event) in &events {
            match event {
                MarkdownEvent::Start(MarkdownTag::CodeBlock { .. }) => in_code_block = true,
                MarkdownEvent::End(markdown::parser::MarkdownTagEnd::CodeBlock) => {
                    in_code_block = false
                }
                MarkdownEvent::Text if in_code_block => code.push_str(&detail[range.clone()]),
                _ => {}
            }
        }
        assert_eq!(code.trim_end_matches('\n'), commands.text());
        assert_eq!(code.lines().count(), 2);
        assert!(code.contains("--onto <new-commit> "), "{code}");
        assert!(code.contains("'Use ``` and `code` *here*'"), "{code}");
    }

    #[test]
    fn test_shorten_message() {
        assert_eq!(shorten_message("Fix the crash"), "Fix the crash");
        assert_eq!(
            shorten_message("Fix the crash\n\nIt happened on startup."),
            "Fix the crash …"
        );
        assert_eq!(shorten_message("  Padded  \n"), "Padded");
        let long = "a".repeat(MESSAGE_PREVIEW_CHARS + 5);
        let shortened = shorten_message(&long);
        assert_eq!(shortened.chars().count(), MESSAGE_PREVIEW_CHARS);
        assert!(shortened.ends_with('…'));
        let exact = "b".repeat(MESSAGE_PREVIEW_CHARS);
        assert_eq!(shorten_message(&exact), exact);
    }

    #[test]
    fn test_command_line_shortens_messages_and_lists() {
        let commit = git::repository::commit_args(
            "Add the parser\n\nWith tests.",
            None,
            CommitOptions {
                amend: true,
                ..Default::default()
            },
        );
        assert_eq!(
            command_line(&commit),
            "git commit --quiet -m 'Add the parser …' --cleanup=strip --amend"
        );

        let stash = git::repository::stash_push_args(false, Some("work in progress"));
        assert_eq!(
            command_line(&stash),
            "git stash push --quiet --include-untracked --message 'work in progress' --"
        );

        let mut many_paths = args(&["update-index", "--add", "--remove", "--"]);
        many_paths.extend((0..15).map(|index| format!("file{index}.rs")));
        let line = command_line(&many_paths);
        assert!(line.ends_with("file9.rs …"), "{line}");
        assert!(!line.contains("file10.rs"), "{line}");

        let mut many_shas = args(&["cherry-pick"]);
        many_shas.extend((0..30).map(|index| format!("{index:040}")));
        let line = command_line(&many_shas);
        assert_eq!(line.split(' ').count(), 1 + LISTED_ARGUMENTS + 1, "{line}");
        assert!(line.ends_with(" …"));
    }

    #[test]
    fn test_remote_command_lines() {
        assert_eq!(
            command_line(&git::repository::push_args(
                "main",
                "main",
                "origin",
                Some(PushOptions::Force)
            )),
            "git push --force-with-lease origin main:main"
        );
        assert_eq!(
            command_line(&git::repository::push_args(
                "feature", "feature", "origin", None
            )),
            "git push origin feature:feature"
        );
        assert_eq!(
            command_line(&git::repository::pull_args(Some("main"), "origin", true)),
            "git pull --rebase origin main"
        );
        assert_eq!(
            command_line(&git::repository::fetch_args(&FetchOptions::All)),
            "git fetch --all"
        );
        assert_eq!(
            command_line(&git::repository::fetch_args(&FetchOptions::Remote(
                Remote {
                    name: "upstream".into()
                }
            ))),
            "git fetch upstream"
        );
    }

    #[test]
    fn test_multi_step_command_lines() {
        let sha = "a".repeat(40);
        let fixup = GitCommands::new(
            git::repository::fixup_commit_commands(
                &sha,
                &FixupChanges::Paths(vec![RepoPath::new("src/new file.rs").unwrap()]),
                &[RepoPath::new("src/new file.rs").unwrap()],
            )
            .unwrap(),
        )
        .then(git::repository::fixup_rebase_args(Some(&format!("{sha}^"))));
        assert_eq!(
            fixup.lines(),
            [
                "git add -- ':(literal)src/new file.rs'".to_string(),
                format!("git commit --fixup={sha} --only -- ':(literal)src/new file.rs'"),
                format!("git rebase -i --autosquash --autostash --keep-empty '{sha}^'"),
            ]
        );

        let reword = GitCommands::one(git::repository::commit_tree_args(
            &format!("{sha}^{{tree}}"),
            Some(&format!("{sha}^")),
            "New message",
        ))
        .then(git::repository::rebase_onto_args(
            NEW_COMMIT_PLACEHOLDER,
            &sha,
            Some("main"),
        ));
        assert_eq!(
            reword.lines(),
            [
                format!("git commit-tree '{sha}^{{tree}}' -p '{sha}^' -m 'New message'"),
                format!("git rebase --autostash --onto <new-commit> {sha} main"),
            ]
        );

        let undo = GitCommands::one(git::repository::reset_args("abc1234", ResetMode::Soft));
        assert_eq!(undo.text(), "git reset --soft abc1234");

        let switch = GitCommands::new(git::repository::switch_branch_commands(
            "origin/feature",
            true,
            false,
        ));
        assert_eq!(
            switch.lines(),
            [
                "git branch --track feature origin/feature".to_string(),
                "git checkout feature".to_string(),
            ]
        );
        assert_eq!(
            switch.appended_to_for("Switch?", false),
            "Switch?\n\ngit branch --track feature origin/feature\ngit checkout feature"
        );
    }
}
