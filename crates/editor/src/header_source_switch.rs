//! ADR-F109: "switch header/source" by file name, for when clangd is not running, has no answer
//! or takes too long. Only the project's list of files is read, so it works the same in a
//! remote project.

use std::{cmp::Reverse, collections::BTreeMap, sync::Arc};

use gpui::{AppContext as _, Context, Entity, TaskExt as _, Window, point};
use language::Buffer;
use project::{Entry, ProjectPath, WorktreeId};
use ui::ContextMenu;
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    Toast, Workspace,
    notifications::{NotificationId, NotifyTaskExt as _},
};

use crate::{
    Editor,
    mouse_context_menu::{MenuPosition, MouseContextMenu},
    scroll::Autoscroll,
};

const SOURCE_EXTENSIONS: &[&str] = &["c", "cc", "cpp", "cxx", "c++", "m", "mm"];
const HEADER_EXTENSIONS: &[&str] = &["h", "hh", "hpp", "hxx", "h++"];
/// Folders that hold a library's headers, and those that hold their sources beside them.
const HEADER_FOLDERS: &[&str] = &["include", "includes", "inc", "headers", "public"];
const SOURCE_FOLDERS: &[&str] = &["src", "source", "sources", "lib", "private"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Source,
    Header,
}

impl FileKind {
    fn of_extension(extension: &str) -> Option<Self> {
        let is_one_of = |extensions: &[&str]| {
            extensions
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        };
        if is_one_of(SOURCE_EXTENSIONS) {
            Some(Self::Source)
        } else if is_one_of(HEADER_EXTENSIONS) {
            Some(Self::Header)
        } else {
            None
        }
    }
}

struct NamedFile<'a> {
    folder: &'a RelPath,
    stem: &'a str,
    extension: &'a str,
    kind: FileKind,
}

impl<'a> NamedFile<'a> {
    fn new(path: &'a RelPath) -> Option<Self> {
        let extension = path.extension()?;
        Some(Self {
            folder: path.parent()?,
            stem: path.file_stem()?,
            extension,
            kind: FileKind::of_extension(extension)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    SameFolder,
    /// As in `src/net/file.c` and `include/net/file.h`.
    PairedFolders,
    Elsewhere,
}

/// How far a candidate is from the file switched from; the least is the nearest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Distance {
    in_other_worktree: bool,
    place: Place,
    only_candidate_is_ignored: bool,
    shared_leading_folders: Reverse<usize>,
    shared_trailing_folders: Reverse<usize>,
    other_folders: usize,
    /// A `.c` file goes with a `.h` rather than with a `.hpp`.
    is_other_language: bool,
}

fn distance(
    from: &NamedFile,
    to: &NamedFile,
    in_other_worktree: bool,
    only_candidate_is_ignored: bool,
) -> Distance {
    let from_folder = from.folder.components().collect::<Vec<_>>();
    let to_folder = to.folder.components().collect::<Vec<_>>();
    let leading = from_folder
        .iter()
        .zip(&to_folder)
        .take_while(|(left, right)| left == right)
        .count();
    let from_rest = from_folder.get(leading..).unwrap_or_default();
    let to_rest = to_folder.get(leading..).unwrap_or_default();
    let trailing = from_rest
        .iter()
        .rev()
        .zip(to_rest.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let from_rest = from_rest
        .get(..from_rest.len() - trailing)
        .unwrap_or_default();
    let to_rest = to_rest.get(..to_rest.len() - trailing).unwrap_or_default();

    let (source_rest, header_rest, source, header) = match from.kind {
        FileKind::Source => (from_rest, to_rest, from, to),
        FileKind::Header => (to_rest, from_rest, to, from),
    };
    let place = if from_rest.is_empty() && to_rest.is_empty() && !in_other_worktree {
        Place::SameFolder
    } else if are_paired(source_rest, header_rest) {
        Place::PairedFolders
    } else {
        Place::Elsewhere
    };
    let is_plain_c = ["c", "m"]
        .iter()
        .any(|extension| source.extension.eq_ignore_ascii_case(extension));
    Distance {
        in_other_worktree,
        place,
        only_candidate_is_ignored,
        shared_leading_folders: Reverse(leading),
        shared_trailing_folders: Reverse(trailing),
        other_folders: from_rest.len() + to_rest.len(),
        is_other_language: is_plain_c && !header.extension.eq_ignore_ascii_case("h"),
    }
}

/// Whether the folders that only one of the two paths has are a source folder and a header
/// folder. The header folder may hold one more level, as in `include/project/file.h`.
fn are_paired(source_rest: &[&str], header_rest: &[&str]) -> bool {
    let is_one_of = |folder: &str, folders: &[&str]| {
        folders
            .iter()
            .any(|known| folder.eq_ignore_ascii_case(known))
    };
    match (source_rest, header_rest) {
        ([], [header_folder, ..]) => is_one_of(header_folder, HEADER_FOLDERS),
        ([source_folder], []) => is_one_of(source_folder, SOURCE_FOLDERS),
        ([source_folder], [header_folder, ..]) => {
            is_one_of(source_folder, SOURCE_FOLDERS) && is_one_of(header_folder, HEADER_FOLDERS)
        }
        _ => false,
    }
}

/// The nearest of `files` that goes with `current`; several when they are equally near.
fn nearest_counterparts<'a>(
    current: &ProjectPath,
    current_is_ignored: bool,
    files: impl Iterator<Item = (WorktreeId, &'a Entry)>,
) -> Vec<ProjectPath> {
    let Some(from) = NamedFile::new(&current.path) else {
        return Vec::new();
    };
    let mut by_distance: BTreeMap<Distance, Vec<ProjectPath>> = BTreeMap::new();
    for (worktree_id, entry) in files {
        let Some(to) = NamedFile::new(&entry.path) else {
            continue;
        };
        if to.kind == from.kind || to.stem != from.stem {
            continue;
        }
        let distance = distance(
            &from,
            &to,
            worktree_id != current.worktree_id,
            entry.is_ignored && !current_is_ignored,
        );
        by_distance.entry(distance).or_default().push(ProjectPath {
            worktree_id,
            path: Arc::clone(&entry.path),
        });
    }
    by_distance.into_values().next().unwrap_or_default()
}

struct NoCounterpart;

/// Switches from `buffer`'s file to the header or source file that goes with it by name. Asks
/// when several are equally near.
pub(crate) fn switch_by_name(
    editor: &mut Editor,
    buffer: Option<Entity<Buffer>>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let (Some(project), Some(workspace)) = (editor.project.clone(), editor.workspace()) else {
        return;
    };
    let current = buffer.and_then(|buffer| {
        let file = buffer.read(cx).file()?;
        Some(ProjectPath {
            worktree_id: file.worktree_id(cx),
            path: Arc::clone(file.path()),
        })
    });
    let project = project.read(cx);
    let current_is_ignored = current
        .as_ref()
        .and_then(|current| project.entry_for_path(current, cx))
        .is_some_and(|entry| entry.is_ignored);
    let worktrees = project
        .worktrees(cx)
        .map(|worktree| worktree.read(cx).snapshot())
        .collect::<Vec<_>>();
    let search = cx.background_spawn(async move {
        let Some(current) = current else {
            return Vec::new();
        };
        let files = worktrees
            .iter()
            .flat_map(|worktree| worktree.files(true, 0).map(|entry| (worktree.id(), entry)));
        nearest_counterparts(&current, current_is_ignored, files)
    });
    cx.spawn_in(window, async move |editor, cx| {
        let mut found = search.await;
        if found.len() > 1 {
            return editor.update_in(cx, |editor, window, cx| {
                ask_which(editor, workspace, found, window, cx)
            });
        }
        workspace.update_in(cx, |workspace, window, cx| match found.pop() {
            Some(path) => open(workspace, path, window, cx),
            None => workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<NoCounterpart>(),
                    i18n::t!("No matching header or source file found"),
                )
                .autohide(),
                cx,
            ),
        })
    })
    .detach_and_log_err(cx);
}

fn open(
    workspace: &mut Workspace,
    path: ProjectPath,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let this = cx.weak_entity();
    workspace
        .open_path(path, None, true, window, cx)
        .detach_and_notify_err(this, window, cx);
}

/// Lists the files at the cursor, like the editor's own context menu.
fn ask_which(
    editor: &mut Editor,
    workspace: Entity<Workspace>,
    paths: Vec<ProjectPath>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let project = workspace.read(cx).project().read(cx);
    let path_style = project.path_style(cx);
    let shows_root = project.visible_worktrees(cx).count() > 1;
    // The menu is the editor's, which is the workspace's.
    let workspace = workspace.downgrade();
    let entries = paths
        .into_iter()
        .map(|path| {
            let shown = project
                .worktree_for_id(path.worktree_id, cx)
                .filter(|_| shows_root)
                .map(|worktree| worktree.read(cx).root_name().join(&path.path))
                .unwrap_or_else(|| path.path.to_rel_path_buf());
            (shown.display(path_style).into_owned(), path)
        })
        .collect::<Vec<_>>();
    let context_menu = ContextMenu::build(window, cx, |mut menu, window, cx| {
        menu = menu.header(i18n::t!("Switch Header/Source"));
        for (label, path) in entries {
            let workspace = workspace.clone();
            menu = menu.entry(label, None, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        open(workspace, path.clone(), window, cx)
                    })
                    .log_err();
            });
        }
        menu.select_first(&menu::SelectFirst, window, cx);
        menu
    });

    editor.request_autoscroll(Autoscroll::newest(), cx);
    let character_size = editor.character_dimensions(window, cx);
    let position = MenuPosition::PinnedToEditor {
        source: editor.selections.newest_anchor().head(),
        offset: point(character_size.em_width, character_size.line_height),
    };
    editor.mouse_context_menu = Some(MouseContextMenu::new(
        editor,
        position,
        context_menu,
        window,
        cx,
    ));
    cx.notify();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt as _;
    use gpui::{TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use lsp::FakeLanguageServer;
    use project::{
        FakeFs, Project,
        lsp_store::{
            clangd_ext::CLANGD_SERVER_NAME,
            lsp_ext_command::{LspSwitchSourceHeader, SwitchSourceHeaderResult},
        },
    };
    use serde_json::json;
    use util::{path, rel_path::rel_path};
    use workspace::MultiWorkspace;

    use super::*;
    use crate::{SwitchSourceHeader, editor_tests::init_test};

    struct Harness {
        workspace: Entity<Workspace>,
        clangd: Option<FakeLanguageServer>,
    }

    /// Opens `open` in a project with `files`, with a clangd if `with_clangd`.
    async fn setup<'a>(
        files: serde_json::Value,
        open: &str,
        with_clangd: bool,
        cx: &'a mut TestAppContext,
    ) -> (Harness, &'a mut VisualTestContext) {
        init_test(cx, |_| {});
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), files).await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: "C++".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["c".into(), "cpp".into(), "h".into(), "hpp".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            None,
        )));
        let mut servers = with_clangd.then(|| {
            languages.register_fake_lsp(
                "C++",
                FakeLspAdapter {
                    name: CLANGD_SERVER_NAME.0.as_ref().to_string().leak(),
                    ..FakeLspAdapter::default()
                },
            )
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let worktree_id = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("a worktree")
                .read(cx)
                .id()
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path(open)), None, true, window, cx)
            })
            .await
            .expect("the file opens");
        let clangd = match &mut servers {
            Some(servers) => Some(servers.next().await.expect("clangd starts")),
            None => None,
        };
        cx.run_until_parked();
        (Harness { workspace, clangd }, cx)
    }

    impl Harness {
        fn switch(&self, cx: &mut VisualTestContext) {
            cx.dispatch_action(SwitchSourceHeader);
            cx.run_until_parked();
        }

        fn active_path(&self, cx: &mut VisualTestContext) -> String {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .expect("a path")
                    .path
                    .as_unix_str()
                    .to_string()
            })
        }

        fn says_nothing_was_found(&self, cx: &mut VisualTestContext) -> bool {
            self.workspace.read_with(cx, |workspace, _| {
                workspace.has_notification(&NotificationId::unique::<NoCounterpart>())
            })
        }

        fn is_asking(&self, cx: &mut VisualTestContext) -> bool {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item_as::<Editor>(cx)
                    .is_some_and(|editor| editor.read(cx).mouse_context_menu.is_some())
            })
        }

        fn answer_clangd(&self, answer: Option<&'static str>) {
            self.clangd
                .as_ref()
                .expect("clangd runs")
                .set_request_handler::<LspSwitchSourceHeader, _, _>(move |_, _| async move {
                    Ok(answer.map(|path| {
                        SwitchSourceHeaderResult(
                            lsp::Uri::from_file_path(path)
                                .expect("an absolute path")
                                .to_string(),
                        )
                    }))
                });
        }
    }

    #[gpui::test]
    async fn test_switches_back_and_forth_without_clangd(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "file.h": "", "other.h": "" });
        let (harness, cx) = setup(files, "file.c", false, cx).await;
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.h");
        harness
            .workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(workspace.active_pane().downgrade(), window, cx)
            })
            .await
            .expect("going back");
        assert_eq!(harness.active_path(cx), "file.c");
        harness.switch(cx);
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.c");
        assert!(!harness.says_nothing_was_found(cx));
    }

    #[gpui::test]
    async fn test_finds_the_pair_in_another_folder(cx: &mut TestAppContext) {
        let files = json!({
            "include": { "net": { "file.h": "" } },
            "src": { "net": { "file.c": "" }, "disk": { "file.h": "" } },
        });
        let (harness, cx) = setup(files, "src/net/file.c", false, cx).await;
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "include/net/file.h");
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "src/net/file.c");
    }

    #[gpui::test]
    async fn test_says_when_there_is_no_pair(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "other.h": "", "file.cpp": "", "file.txt": "" });
        let (harness, cx) = setup(files, "file.c", false, cx).await;
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.c");
        assert!(harness.says_nothing_was_found(cx));
    }

    #[gpui::test]
    async fn test_asks_between_equally_near_files(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "file.cpp": "", "file.h": "" });
        let (harness, cx) = setup(files, "file.h", false, cx).await;
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.h");
        assert!(harness.is_asking(cx));

        // The menu takes the focus two frames after it is shown.
        for _ in 0..2 {
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(harness.active_path(cx), "file.cpp");
    }

    #[gpui::test]
    async fn test_clangd_answer_is_preferred(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "file.h": "", "other.h": "" });
        let (harness, cx) = setup(files, "file.c", true, cx).await;
        harness.answer_clangd(Some(path!("/root/other.h")));
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "other.h");
    }

    #[gpui::test]
    async fn test_an_empty_clangd_answer_falls_back_on_names(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "file.h": "" });
        let (harness, cx) = setup(files, "file.c", true, cx).await;
        harness.answer_clangd(None);
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.h");
    }

    #[gpui::test]
    async fn test_a_failing_clangd_falls_back_on_names(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "file.h": "" });
        let (harness, cx) = setup(files, "file.c", true, cx).await;
        harness
            .clangd
            .as_ref()
            .expect("clangd runs")
            .set_request_handler::<LspSwitchSourceHeader, _, _>(|_, _| async move {
                Err(anyhow::anyhow!("clangd is confused"))
            });
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.h");
    }

    #[gpui::test]
    async fn test_a_silent_clangd_falls_back_on_names_in_time(cx: &mut TestAppContext) {
        let files = json!({ "file.c": "", "file.h": "" });
        let (harness, cx) = setup(files, "file.c", true, cx).await;
        harness
            .clangd
            .as_ref()
            .expect("clangd runs")
            .set_request_handler::<LspSwitchSourceHeader, _, _>(|_, _| async move {
                futures::future::pending().await
            });
        harness.switch(cx);
        assert_eq!(harness.active_path(cx), "file.c", "still waiting");
        cx.executor().advance_clock(Duration::from_millis(1600));
        cx.run_until_parked();
        assert_eq!(harness.active_path(cx), "file.h");
    }

    /// The candidates from nearest to farthest; those equally near are together.
    #[track_caller]
    fn assert_order(from: &str, expected: &[&[&str]]) {
        let from_file = NamedFile::new(rel_path(from)).expect("a C file");
        let distances = expected
            .iter()
            .map(|paths| {
                let distances = paths
                    .iter()
                    .map(|path| {
                        let to_file = NamedFile::new(rel_path(path)).expect("a C file");
                        distance(&from_file, &to_file, false, false)
                    })
                    .collect::<Vec<_>>();
                assert!(
                    distances.iter().all(|distance| *distance == distances[0]),
                    "{paths:?} from {from}: {distances:?}"
                );
                distances[0]
            })
            .collect::<Vec<_>>();
        assert!(
            distances.is_sorted_by(|left, right| left < right),
            "{expected:?} from {from}: {distances:?}"
        );
    }

    #[test]
    fn test_nearer_files_come_first() {
        assert_order(
            "lib/net/src/file.c",
            &[
                &["lib/net/src/file.h"],
                &["lib/net/src/file.hpp"],
                &["lib/net/include/file.h", "lib/net/Inc/file.h"],
                &["lib/net/include/net/file.h"],
                &["lib/net/tests/file.h"],
                &["lib/disk/src/file.h"],
                &["lib/disk/file.h", "lib/tape/file.h"],
                &["other/file.h"],
            ],
        );
        assert_order(
            "include/project/Support/file.h",
            &[
                &["lib/Support/file.cpp", "src/Support/file.cpp"],
                &["include/project/file.cpp"],
                &["lib/Other/file.cpp"],
            ],
        );
        assert_order(
            "drivers/net/file.c",
            &[&["include/net/file.h"], &["include/linux/file.h"]],
        );
        assert_order(
            "file.cpp",
            &[
                &["file.h", "file.hpp"],
                &["include/file.h"],
                &["other/file.h"],
            ],
        );
    }
}
