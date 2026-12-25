//! ADR-F68: "go to definition" in C and C++ falls back on the project's
//! name-based symbol index when the language server has no answer (none
//! running, an empty answer, or no answer in time), which is common in large
//! C projects without a complete `compile_commands.json`.
//!
//! ADR-F109: such a language server often does answer, but only with the
//! prototype in the header. The index then supplies the definition.

use std::{borrow::Cow, ops::Range, time::Duration};

use anyhow::Result;
use futures::FutureExt as _;
use gpui::{App, AsyncApp, Context, Entity, EntityId, Global, Task, WeakEntity};
use language::{Buffer, OffsetRangeExt as _, Point};
use project::{
    Location, LocationLink, Project,
    lsp_store::result_buffers::LocationsAnswer,
    symbol_index_definitions::{
        IndexQuery, IndexTarget, MAX_CANDIDATES, SharedDefinitions, TargetsFromIndex,
        declaration_targets, definitions_of_declarations, implementation_targets, index_query,
        open_index_targets, references_by_name, targets_from_index,
    },
};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

use crate::hover_links::HoverLink;

/// How long the language server has before the index may answer instead, when the index's answer
/// is all but certain. A busy clangd (still indexing a large project) would otherwise hold up
/// every jump until `symbol_index.language_server_timeout_ms`.
const LANGUAGE_SERVER_HEAD_START: Duration = Duration::from_millis(400);

/// Why the index was asked instead of using the language server's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NameMatchReason {
    #[default]
    NoAnswer,
    /// It may still answer.
    NoAnswerYet,
    OnlyDeclarations,
    /// The function around the name declares it, so its place is not a guess by name.
    Local,
}

impl NameMatchReason {
    fn of(targets: &TargetsFromIndex, otherwise: Self) -> Self {
        if targets.is_local {
            NameMatchReason::Local
        } else {
            otherwise
        }
    }
}

/// What the caller does with the definitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefinitionsUse {
    Jump,
    /// Only whether there are any matters, until [`remaining_name_matches`] is asked for.
    Underline,
}

/// The targets of the most recent answer that came from the index, so that
/// the list they are shown in can say they are name matches.
#[derive(Default)]
struct NameMatchTargets {
    /// The closest to the cursor first.
    targets: Vec<(EntityId, Range<Point>)>,
    reason: NameMatchReason,
    /// The targets after those, when only the first was opened.
    unopened: Option<UnopenedTargets>,
}

struct UnopenedTargets {
    /// Weak, as this stays until the next answer.
    origin: (WeakEntity<Buffer>, Range<text::Anchor>),
    targets: Vec<IndexTarget>,
}

/// Places that are all from the index's most recent answer.
pub(crate) struct NameMatch {
    pub(crate) reason: NameMatchReason,
    /// The one of them closest to the cursor.
    pub(crate) nearest: (EntityId, Range<Point>),
}

impl Global for NameMatchTargets {}

/// `Project::definitions`, completed from the symbol index in C and C++ when
/// the language server gives nothing, or only declarations of something whose
/// definition the index knows. Any other language server's answer is used as it is.
pub(crate) fn definitions_with_index_fallback(
    project: &mut Project,
    buffer: &Entity<Buffer>,
    position: text::Anchor,
    definitions_use: DefinitionsUse,
    cx: &mut Context<Project>,
) -> Task<Result<Option<Vec<LocationLink>>>> {
    let from_language_server = project.definitions(buffer, position, cx);
    let Some(query) = index_query(buffer, position, cx) else {
        return from_language_server;
    };
    let timeout = query.language_server_timeout(cx);
    // Asked for at once, so that a wait for the language server is not followed by another for
    // an index on a remote host.
    let definitions = query.request_definitions(project, timeout, cx);
    cx.spawn(async move |project, cx| {
        let mut deadline = cx.background_executor().timer(timeout).fuse();
        let head_start = LANGUAGE_SERVER_HEAD_START.min(timeout);
        let head_start = cx.background_executor().timer(head_start);
        let mut from_language_server = from_language_server.fuse();
        let mut answered = futures::select_biased! {
            answer = from_language_server => Some(answer),
            _ = head_start.fuse() => None,
        };
        let mut found = None;
        if answered.is_none() {
            let mut lookup_cx = cx.clone();
            let lookup = targets_from_index(
                &project,
                &query,
                definitions.clone(),
                timeout,
                &mut lookup_cx,
            )
            .fuse();
            futures::pin_mut!(lookup);
            loop {
                futures::select_biased! {
                    answer = from_language_server => {
                        answered = Some(answer);
                        break;
                    }
                    targets = lookup => {
                        if targets.are_certain {
                            let links = open_targets(
                                &project,
                                &query.origin,
                                targets.targets.clone(),
                                NameMatchReason::of(&targets, NameMatchReason::NoAnswerYet),
                                definitions_use,
                                cx,
                            )
                            .await;
                            if !links.is_empty() {
                                return Ok(Some(links));
                            }
                        }
                        found = Some(targets);
                    }
                    _ = deadline => {
                        if found.is_none() {
                            found = Some((&mut lookup).await);
                        }
                        break;
                    }
                }
            }
        }
        match answered {
            Some(Ok(Some(links))) if !links.is_empty() => {
                let points_back = cx.update(|cx| {
                    query.is_implicit_declaration(links.iter().map(|link| &link.target), cx)
                });
                if !points_back {
                    let targets = definitions_of_declarations(
                        &project,
                        &query,
                        &links,
                        definitions.clone(),
                        timeout,
                        cx,
                    )
                    .await;
                    let from_index = open_targets(
                        &project,
                        &query.origin,
                        targets,
                        NameMatchReason::OnlyDeclarations,
                        definitions_use,
                        cx,
                    )
                    .await;
                    if !from_index.is_empty() {
                        return Ok(Some(from_index));
                    }
                    forget_name_matches(cx);
                    return Ok(Some(links));
                }
                let from_index = links_from_index(
                    &project,
                    &query,
                    found,
                    definitions,
                    timeout,
                    definitions_use,
                    NameMatchReason::NoAnswer,
                    cx,
                )
                .await;
                if from_index.is_empty() {
                    forget_name_matches(cx);
                    Ok(Some(links))
                } else {
                    Ok(Some(from_index))
                }
            }
            Some(answer) => {
                let from_index = links_from_index(
                    &project,
                    &query,
                    found,
                    definitions,
                    timeout,
                    definitions_use,
                    NameMatchReason::NoAnswer,
                    cx,
                )
                .await;
                if from_index.is_empty() {
                    answer
                } else {
                    Ok(Some(from_index))
                }
            }
            None => {
                let from_index = links_from_index(
                    &project,
                    &query,
                    found,
                    definitions,
                    timeout,
                    definitions_use,
                    NameMatchReason::NoAnswerYet,
                    cx,
                )
                .await;
                if from_index.is_empty() {
                    let answer = from_language_server.await;
                    if matches!(&answer, Ok(Some(links)) if !links.is_empty()) {
                        forget_name_matches(cx);
                    }
                    answer
                } else {
                    Ok(Some(from_index))
                }
            }
        }
    })
}

/// Which of the index's answers completes the language server's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexedKind {
    Declaration,
    Implementation,
}

/// `Project::declarations` or `Project::implementations`, answered by the symbol index in C and
/// C++ when the language server gives nothing in time.
pub(crate) fn locations_with_index_fallback(
    project: &mut Project,
    buffer: &Entity<Buffer>,
    position: text::Anchor,
    kind: IndexedKind,
    cx: &mut Context<Project>,
) -> Task<Result<Option<Vec<LocationLink>>>> {
    let from_language_server = match kind {
        IndexedKind::Declaration => project.declarations(buffer, position, cx),
        IndexedKind::Implementation => project.implementations(buffer, position, cx),
    };
    let Some(query) = index_query(buffer, position, cx) else {
        return from_language_server;
    };
    let timeout = query.language_server_timeout(cx);
    cx.spawn(async move |project, cx| {
        let timer = cx.background_executor().timer(timeout);
        let mut from_language_server = from_language_server.fuse();
        let answered = futures::select_biased! {
            answer = from_language_server => Some(answer),
            _ = timer.fuse() => None,
        };
        if let Some(Ok(Some(links))) = &answered
            && !links.is_empty()
            && !cx.update(|cx| {
                query.is_implicit_declaration(links.iter().map(|link| &link.target), cx)
            })
        {
            forget_name_matches(cx);
            return Ok(answered.and_then(|answer| answer.ok().flatten()));
        }
        let found = match kind {
            IndexedKind::Declaration => declaration_targets(&project, &query, timeout, cx).await,
            IndexedKind::Implementation => {
                implementation_targets(&project, &query, timeout, cx).await
            }
        };
        let reason = NameMatchReason::of(
            &found,
            if answered.is_some() {
                NameMatchReason::NoAnswer
            } else {
                NameMatchReason::NoAnswerYet
            },
        );
        let links = open_targets(
            &project,
            &query.origin,
            found.targets,
            reason,
            DefinitionsUse::Jump,
            cx,
        )
        .await;
        if !links.is_empty() {
            return Ok(Some(links));
        }
        let answer = match answered {
            Some(answer) => answer,
            None => from_language_server.await,
        };
        forget_name_matches(cx);
        answer
    })
}

pub(crate) struct FoundReferences {
    pub(crate) answer: LocationsAnswer,
    /// From the symbol index.
    pub(crate) is_name_match: bool,
}

/// `Project::references`, answered by the symbol index for functions in C and C++ when the
/// language server finds nothing. What it does find is left as it is, since the index would add
/// the uses of unrelated namesakes.
pub(crate) fn references_with_index_fallback(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    position: text::Anchor,
    cx: &mut App,
) -> Task<Result<Option<FoundReferences>>> {
    let from_language_server = project.update(cx, |project, cx| {
        project.references_reporting_omissions(buffer, position, cx)
    });
    let Some(query) = index_query(buffer, position, cx) else {
        return cx.spawn(async move |_| {
            Ok(from_language_server.await?.map(|answer| FoundReferences {
                answer,
                is_name_match: false,
            }))
        });
    };
    let project = project.downgrade();
    cx.spawn(async move |cx| {
        let answer = from_language_server.await;
        let has_references = match &answer {
            Ok(Some(answer)) => {
                answer.omitted > 0
                    || (!answer.locations.is_empty()
                        && !cx.update(|cx| query.is_implicit_declaration(&answer.locations, cx)))
            }
            Ok(None) | Err(_) => false,
        };
        if !has_references
            && let Some(by_name) = references_by_name(&project, &query, cx).await
            && !by_name.locations.is_empty()
        {
            answer.log_err();
            return Ok(Some(FoundReferences {
                answer: by_name,
                is_name_match: true,
            }));
        }
        Ok(answer?.map(|answer| FoundReferences {
            answer,
            is_name_match: false,
        }))
    })
}

fn forget_name_matches(cx: &mut AsyncApp) {
    cx.update(|cx| cx.set_global(NameMatchTargets::default()));
}

async fn links_from_index(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    found: Option<TargetsFromIndex>,
    definitions: SharedDefinitions,
    timeout: Duration,
    definitions_use: DefinitionsUse,
    reason: NameMatchReason,
    cx: &mut AsyncApp,
) -> Vec<LocationLink> {
    let found = match found {
        Some(found) => found,
        None => targets_from_index(project, query, definitions, timeout, cx).await,
    };
    let reason = NameMatchReason::of(&found, reason);
    open_targets(
        project,
        &query.origin,
        found.targets,
        reason,
        definitions_use,
        cx,
    )
    .await
}

async fn open_targets(
    project: &WeakEntity<Project>,
    origin: &Location,
    mut index_targets: Vec<IndexTarget>,
    reason: NameMatchReason,
    definitions_use: DefinitionsUse,
    cx: &mut AsyncApp,
) -> Vec<LocationLink> {
    index_targets.truncate(MAX_CANDIDATES);
    let mut index_targets = index_targets.into_iter();
    let mut links = Vec::new();
    let mut targets = Vec::new();
    loop {
        let batch = match definitions_use {
            DefinitionsUse::Jump => index_targets.by_ref().collect::<Vec<_>>(),
            DefinitionsUse::Underline => index_targets.by_ref().take(1).collect(),
        };
        if batch.is_empty() {
            break;
        }
        open_links(project, origin, batch, &mut links, &mut targets, cx).await;
        if !links.is_empty() {
            break;
        }
    }
    let unopened = index_targets.collect::<Vec<_>>();
    // A single target left behind cannot label a later list, which has more
    // than one location; a language server's answer forgets it.
    cx.update(|cx| {
        cx.set_global(NameMatchTargets {
            targets,
            reason,
            unopened: (!unopened.is_empty()).then(|| UnopenedTargets {
                origin: (origin.buffer.downgrade(), origin.range.clone()),
                targets: unopened,
            }),
        })
    });
    links
}

/// Adds what could be opened of `index_targets` to `links` and `targets`, in the same order.
async fn open_links(
    project: &WeakEntity<Project>,
    origin: &Location,
    index_targets: Vec<IndexTarget>,
    links: &mut Vec<LocationLink>,
    targets: &mut Vec<(EntityId, Range<Point>)>,
    cx: &mut AsyncApp,
) {
    for (target, point_range) in open_index_targets(project, index_targets, cx).await {
        targets.push((target.buffer.entity_id(), point_range));
        links.push(LocationLink {
            origin: Some(origin.clone()),
            target,
        });
    }
}

/// The rest of the index's most recent answer, when `links` has the only one of its targets
/// opened for [`DefinitionsUse::Underline`].
pub(crate) fn remaining_name_matches(
    project: &Entity<Project>,
    links: &[HoverLink],
    cx: &mut App,
) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
    let (opened, opened_range) = cx.try_global::<NameMatchTargets>()?.targets.first()?;
    links.iter().find(|link| match link {
        HoverLink::Text(link) => {
            let buffer = &link.target.buffer;
            buffer.entity_id() == *opened
                && link.target.range.to_point(buffer.read(cx)) == *opened_range
        }
        _ => false,
    })?;
    let unopened = cx.global_mut::<NameMatchTargets>().unopened.take()?;
    let (origin_buffer, origin_range) = unopened.origin;
    let origin = Location {
        buffer: origin_buffer.upgrade()?,
        range: origin_range,
    };
    let project = project.downgrade();
    Some(cx.spawn(async move |cx| {
        let mut links = Vec::new();
        let mut targets = Vec::new();
        open_links(
            &project,
            &origin,
            unopened.targets,
            &mut links,
            &mut targets,
            cx,
        )
        .await;
        cx.update(|cx| {
            if cx.has_global::<NameMatchTargets>() {
                cx.global_mut::<NameMatchTargets>().targets.extend(targets);
            }
        });
        Ok(Some(links))
    }))
}

struct NameMatchJump;

/// Says that a jump went to the index's only name match: unlike a list, a jump
/// has no title to tell a guess from a language server's answer.
///
/// Not when the language server found the declaration: the index then only had to find its
/// definition, and in a project without compile flags every jump would say so.
pub(crate) fn note_name_match_jump(
    workspace: &Entity<Workspace>,
    reason: NameMatchReason,
    cx: &mut App,
) {
    let Some(message) = name_match_notice(reason) else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        workspace.show_toast(
            Toast::new(NotificationId::unique::<NameMatchJump>(), message).autohide(),
            cx,
        );
    });
}

fn name_match_notice(reason: NameMatchReason) -> Option<Cow<'static, str>> {
    match reason {
        NameMatchReason::NoAnswer => {
            Some(i18n::t!("Jumped to a name match (no result from the language server)").into())
        }
        NameMatchReason::NoAnswerYet => Some(
            i18n::t!("Jumped to a name match (the language server hasn't responded yet)").into(),
        ),
        NameMatchReason::OnlyDeclarations | NameMatchReason::Local => None,
    }
}

/// When every one of `locations` is a target of the index's most recent
/// answer: why the index was asked, so that their list (or jump) is labelled as
/// name matches, and which of them is the closest. The answer is used up by what it labels.
pub(crate) fn take_name_match<'a>(
    locations: impl IntoIterator<Item = (&'a Entity<Buffer>, &'a Range<Point>)>,
    cx: &mut App,
) -> Option<NameMatch> {
    let matches = cx.try_global::<NameMatchTargets>()?;
    let nearest = locations
        .into_iter()
        .map(|(buffer, range)| {
            matches
                .targets
                .iter()
                .position(|(entity_id, target)| *entity_id == buffer.entity_id() && target == range)
        })
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min()?;
    let name_match = NameMatch {
        reason: matches.reason,
        nearest: matches.targets.get(nearest)?.clone(),
    };
    cx.set_global(NameMatchTargets::default());
    Some(name_match)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt as _;
    use gpui::{Modifiers, TestAppContext};
    use language::{Language, LanguageConfig, LanguageMatcher};
    use project::symbol_index_store::{SymbolIndexStatus, build_index_for_tests};
    use workspace::notifications::NotificationId;

    use super::NameMatchReason;
    use crate::{
        Editor, FindAllReferences, GoToDeclaration, GoToDefinition, GoToImplementation,
        GotoDefinitionKind, Navigated, editor_tests::init_test,
        test::editor_lsp_test_context::EditorLspTestContext,
    };

    fn c_language() -> Language {
        Language::new(
            LanguageConfig {
                name: "C".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["c".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            None,
        )
    }

    async fn c_context(cx: &mut TestAppContext) -> EditorLspTestContext {
        c_context_for(c_language(), cx).await
    }

    async fn c_context_for(language: Language, cx: &mut TestAppContext) -> EditorLspTestContext {
        init_test(cx, |_| {});
        EditorLspTestContext::new(
            language,
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await
    }

    /// Writes `others` next to the edited file and gives the project an index
    /// of them and of `edited`, the edited file's text.
    async fn install_index(
        cx: &mut EditorLspTestContext,
        edited: (&str, &str),
        others: &[(&str, &str)],
    ) -> tempfile::TempDir {
        let project = cx.update_workspace(|workspace, _, _| workspace.project().clone());
        let fs = cx.update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().clone());
        for (path, text) in others {
            fs.as_fake()
                .insert_file(
                    EditorLspTestContext::root_path().join(path),
                    text.as_bytes().to_vec(),
                )
                .await;
        }
        cx.executor().run_until_parked();
        let directory = tempfile::tempdir().expect("a temporary directory");
        let mut files = vec![edited];
        files.extend_from_slice(others);
        let index = build_index_for_tests(directory.path(), &files).expect("building the index");
        cx.update_workspace(|_, _, cx| {
            let worktree_id = project
                .read(cx)
                .worktrees(cx)
                .next()
                .expect("a worktree")
                .read(cx)
                .id();
            project.update(cx, |project, cx| {
                project.symbol_index_store().update(cx, |store, cx| {
                    store.insert_index_for_tests(worktree_id, index, cx)
                })
            });
        });
        directory
    }

    fn active_editor(cx: &mut EditorLspTestContext) -> gpui::Entity<Editor> {
        cx.update_workspace(|workspace, _, cx| {
            workspace
                .active_item_as::<Editor>(cx)
                .expect("an active editor")
        })
    }

    fn active_path(cx: &mut EditorLspTestContext) -> String {
        let editor = active_editor(cx);
        cx.update_workspace(|_, _, cx| {
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("a singleton buffer");
            let path = buffer
                .read(cx)
                .file()
                .expect("a file")
                .path()
                .as_unix_str()
                .to_string();
            path
        })
    }

    fn active_selection_text(cx: &mut EditorLspTestContext) -> String {
        let editor = active_editor(cx);
        cx.update_workspace(|_, _, cx| {
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let selection = editor
                    .selections
                    .newest::<language::Point>(&snapshot)
                    .range();
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text_for_range(selection)
                    .collect::<String>()
            })
        })
    }

    async fn go_to_definition(cx: &mut EditorLspTestContext) -> Navigated {
        cx.update_editor(|editor, window, cx| {
            editor.go_to_definition(&GoToDefinition::default(), window, cx)
        })
        .await
        .expect("go to definition")
    }

    #[gpui::test]
    async fn test_empty_language_server_answer_falls_back_on_the_index(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        let mut requests = cx
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        requests
            .next()
            .await
            .expect("the language server is asked first");
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert_eq!(active_selection_text(&mut cx), "foo");
        assert!(
            has_name_match_notice(&mut cx),
            "a jump by name match says so"
        );
    }

    fn has_name_match_notice(cx: &mut EditorLspTestContext) -> bool {
        cx.update_workspace(|workspace, _, _| {
            workspace.has_notification(&NotificationId::unique::<super::NameMatchJump>())
        })
    }

    fn c_language_with_grammar() -> Language {
        Language::new(
            LanguageConfig {
                name: "C".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["c".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_c::LANGUAGE.into()),
        )
        .with_injection_query(
            r#"
            (preproc_function_def
              value: (preproc_arg) @injection.content
              (#set! injection.language "c"))
            "#,
        )
        .expect("a valid query")
    }

    #[gpui::test]
    async fn test_words_in_comments_and_strings_are_not_looked_up_by_name(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new(
            c_language_with_grammar(),
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        let text = "#include \"foo.h\"\n#define CALL foo()\n/* see foo */\nconst char *s = \"foo\";\nchar c = 'f';\nint main(void) { return foo(); } // foo\n";
        cx.set_state(&format!("ˇ{text}"));
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[
                ("dir/other.c", "int foo(void) { return 1; }\n"),
                ("dir/defs.c", "int f(void) { return 2; }\n"),
            ],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );
        cx.executor().run_until_parked();

        let original = active_editor(&mut cx);
        // The cursor goes on the last character of `needle`.
        let place_cursor = |cx: &mut EditorLspTestContext, needle: &str| {
            let offset = text.find(needle).expect("the needle is in the text") + needle.len() - 1;
            cx.update_workspace(|workspace, window, cx| {
                workspace.activate_item(&original, true, true, window, cx);
            });
            cx.set_state(&format!("{}ˇ{}", &text[..offset], &text[offset..]));
            cx.executor().run_until_parked();
        };

        for (needle, why) in [
            ("see foo", "in a block comment"),
            ("s = \"foo", "in a string"),
            ("// foo", "in a line comment"),
            ("'f", "in a character literal"),
        ] {
            place_cursor(&mut cx, needle);
            assert_eq!(go_to_definition(&mut cx).await, Navigated::No, "{why}");
            assert_eq!(active_path(&mut cx), "dir/file.c", "{why}");
        }
        assert!(!has_name_match_notice(&mut cx));

        for (needle, why) in [
            ("CALL foo", "in a macro's body"),
            ("#include \"foo", "in an #include's path, as before"),
            ("return foo", "in code"),
        ] {
            place_cursor(&mut cx, needle);
            assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes, "{why}");
            assert_eq!(active_path(&mut cx), "dir/other.c", "{why}");
        }
    }

    #[gpui::test]
    async fn test_the_definition_is_gone_to_rather_than_its_prototypes(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[
                ("dir/other.c", "int foo(void) { return 1; }\n"),
                ("dir/foo.h", "int foo(void);\n"),
                ("dir/again.h", "extern int foo(void);\n"),
            ],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        assert_eq!(active_path(&mut cx), "dir/other.c", "no list of prototypes");
        assert_eq!(active_selection_text(&mut cx), "foo");
    }

    #[gpui::test]
    async fn test_language_server_answer_is_used_as_it_is(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\nint foo(void) { return 0; }\n");
        let _index = install_index(
            &mut cx,
            (
                "dir/file.c",
                "int main(void) { return foo(); }\nint foo(void) { return 0; }\n",
            ),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(1, 4), lsp::Position::new(1, 7)),
                })))
            });

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        cx.assert_editor_state(
            "int main(void) { return foo(); }\nint «fooˇ»(void) { return 0; }\n",
        );
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(editors, 1, "the index's candidate in other.c is not opened");
        assert!(!has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_language_server_pointing_back_at_the_name_falls_back_on_the_index(
        cx: &mut TestAppContext,
    ) {
        let mut cx = c_context_for(c_language_with_grammar(), cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        // What clangd answers for a call it takes for an implicit declaration.
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(0, 24), lsp::Position::new(0, 27)),
                })))
            });

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert_eq!(active_selection_text(&mut cx), "foo");
        assert!(has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_language_server_pointing_back_at_a_definition_is_kept(cx: &mut TestAppContext) {
        let mut cx = c_context_for(c_language_with_grammar(), cx).await;
        let text = "int foo(void) { return 0; }\n";
        cx.set_state("int ˇfoo(void) { return 0; }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 7)),
                })))
            });

        go_to_definition(&mut cx).await;
        assert_eq!(active_path(&mut cx), "dir/file.c");
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(editors, 1, "the namesake in other.c is not opened");
        assert!(!has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_language_server_pointing_back_at_a_local_declaration_is_kept(
        cx: &mut TestAppContext,
    ) {
        let mut cx = c_context_for(c_language_with_grammar(), cx).await;
        let text = "int main(void) { int foo = 0; return foo; }
";
        cx.set_state(
            "int main(void) { int ˇfoo = 0; return foo; }
",
        );
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[(
                "dir/other.c",
                "int foo(void) { return 1; }
",
            )],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(0, 21), lsp::Position::new(0, 24)),
                })))
            });

        go_to_definition(&mut cx).await;
        assert_eq!(active_path(&mut cx), "dir/file.c");
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(
            editors, 1,
            "a local variable is not taken for the function of the same name"
        );
        assert!(!has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_static_definition_in_the_same_file_wins(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        let text = "static int helper(void) { return 0; }\nint main(void) { return helper(); }\n";
        cx.set_state(
            "static int helper(void) { return 0; }\nint main(void) { return ˇhelper(); }\n",
        );
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[("dir/other.c", "static int helper(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        cx.assert_editor_state(
            "static int «helperˇ»(void) { return 0; }\nint main(void) { return helper(); }\n",
        );
    }

    #[gpui::test]
    async fn test_no_language_server_answer_in_time_falls_back_on_the_index(
        cx: &mut TestAppContext,
    ) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        let (answer_now, answer_later) = futures::channel::oneshot::channel::<()>();
        let answer_later = futures::FutureExt::shared(answer_later);
        let _requests = cx
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(move |params, _| {
                let answer_later = answer_later.clone();
                async move {
                    answer_later.await.ok();
                    Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                        uri: params.text_document_position_params.text_document.uri,
                        range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 8)),
                    })))
                }
            });
        // Shorter than the default, so that the index is seen to answer
        // before the test's language server request ends in any other way.
        cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .symbol_index
                        .get_or_insert_default()
                        .language_server_timeout_ms = Some(500);
                });
            });
        });

        let navigation = cx.update_editor(|editor, window, cx| {
            editor.go_to_definition(&GoToDefinition::default(), window, cx)
        });
        // Awaiting in a test lets the clock jump to the next timer, which could
        // be the request's own timeout, so the steps below only run what is
        // due and look at the result without awaiting.
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.executor().run_until_parked();
        assert_eq!(
            active_path(&mut cx),
            "dir/file.c",
            "the language server still has time to answer"
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.executor().run_until_parked();
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert!(matches!(
            futures::FutureExt::now_or_never(navigation),
            Some(Ok(Navigated::Yes))
        ));

        // The language server's late answer does not move the cursor again.
        answer_now.send(()).ok();
        cx.executor().run_until_parked();
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert_eq!(active_selection_text(&mut cx), "foo");
    }

    #[gpui::test]
    async fn test_several_name_matches_are_listed_as_such(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[
                ("dir/one.c", "int foo(void) { return 1; }\n"),
                ("dir/two.c", "int foo(void) { return 2; }\n"),
            ],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        for (catalog, expected) in [
            (None, "Definitions (name match) for foo"),
            (
                Some(i18n_catalog::test_support::bundled_catalog("ja")),
                "foo の定義 (名前一致)",
            ),
        ] {
            let _locale = i18n::test_support::LocaleOverride::new(
                catalog.map(|catalog| catalog as &'static dyn i18n::Catalog),
            );
            let original = active_editor(&mut cx);
            assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
            let list = active_editor(&mut cx);
            assert_ne!(list, original, "the candidates open in a list");
            let title = cx
                .update_workspace(|_, _, cx| list.read(cx).buffer().read(cx).title(cx).to_string());
            assert_eq!(title, expected);
            cx.update_workspace(|workspace, window, cx| {
                workspace.activate_item(&original, true, true, window, cx);
            });
            cx.executor().run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_other_languages_do_not_use_the_index(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        cx.set_state("fn main() { ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.rs", "fn main() { foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::No);
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(editors, 1);
    }

    /// The language server answers both "go to definition" and "go to declaration" with
    /// `answers`: the path, some text in that file, and the name inside that text.
    struct DeclarationTest {
        cx: EditorLspTestContext,
        _index: tempfile::TempDir,
    }

    impl DeclarationTest {
        /// `state` is the text of `dir/file.c` with the cursor.
        async fn new(
            state: &str,
            others: &[(&str, &str)],
            answers: &[(&str, &str, &str)],
            cx: &mut TestAppContext,
        ) -> Self {
            init_test(cx, |_| {});
            let cx = EditorLspTestContext::new(
                c_language_with_grammar(),
                lsp::ServerCapabilities {
                    definition_provider: Some(lsp::OneOf::Left(true)),
                    declaration_provider: Some(lsp::DeclarationCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                cx,
            )
            .await;
            Self::with_context(cx, "dir/file.c", state, others, answers).await
        }

        async fn with_context(
            mut cx: EditorLspTestContext,
            edited: &str,
            state: &str,
            others: &[(&str, &str)],
            answers: &[(&str, &str, &str)],
        ) -> Self {
            cx.set_state(state);
            let text = state.replace('ˇ', "");
            let fs =
                cx.update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().clone());
            for (path, _) in others {
                let path = EditorLspTestContext::root_path().join(path);
                fs.create_dir(path.parent().expect("a parent folder"))
                    .await
                    .expect("creating the folder");
            }
            let index = install_index(&mut cx, (edited, &text), others).await;
            cx.executor().run_until_parked();
            let locations = answers
                .iter()
                .map(|(path, needle, name)| {
                    let content = others
                        .iter()
                        .find(|(other, _)| other == path)
                        .map_or(text.as_str(), |(_, content)| content);
                    let start = content.find(needle).expect("the needle is in the file")
                        + needle.find(name).expect("the name is in the needle");
                    let row = content[..start].matches('\n').count();
                    let column = start - content[..start].rfind('\n').map_or(0, |index| index + 1);
                    lsp::Location {
                        uri: lsp::Uri::from_file_path(EditorLspTestContext::root_path().join(path))
                            .expect("an absolute path"),
                        range: lsp::Range::new(
                            lsp::Position::new(row as u32, column as u32),
                            lsp::Position::new(row as u32, (column + name.len()) as u32),
                        ),
                    }
                })
                .collect::<Vec<_>>();
            cx.lsp
                .set_request_handler::<lsp::request::GotoDefinition, _, _>({
                    let locations = locations.clone();
                    move |_, _| {
                        let locations = locations.clone();
                        async move { Ok(Some(lsp::GotoDefinitionResponse::Array(locations))) }
                    }
                });
            cx.lsp
                .set_request_handler::<lsp::request::GotoDeclaration, _, _>(move |_, _| {
                    let locations = locations.clone();
                    async move { Ok(Some(lsp::GotoDefinitionResponse::Array(locations))) }
                });
            Self { cx, _index: index }
        }

        /// The path gone to and the row in it.
        async fn go(&mut self) -> (String, u32) {
            go_to_definition(&mut self.cx).await;
            self.cx.executor().run_until_parked();
            self.place()
        }

        fn place(&mut self) -> (String, u32) {
            let editor = active_editor(&mut self.cx);
            let row = self.cx.update_workspace(|_, _, cx| {
                editor.update(cx, |editor, cx| {
                    let snapshot = editor.display_snapshot(cx);
                    editor
                        .selections
                        .newest::<language::Point>(&snapshot)
                        .start
                        .row
                })
            });
            (active_path(&mut self.cx), row)
        }

        fn list_title_and_text(&mut self) -> (String, String) {
            let editor = active_editor(&mut self.cx);
            self.cx.update_workspace(|_, _, cx| {
                let buffer = editor.read(cx).buffer().read(cx);
                (buffer.title(cx).to_string(), buffer.snapshot(cx).text())
            })
        }
    }

    const CALL: &str = "#include \"foo.h\"\nint main(void) { return ˇfoo(); }\n";
    const HEADER: &str = "#pragma once\nint foo(void);\n";
    const HEADER_ANSWER: &[(&str, &str, &str)] = &[("dir/foo.h", "foo(void);", "foo")];

    #[gpui::test]
    async fn test_a_prototype_from_the_language_server_leads_to_the_body(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/impl.c", "\n\nint foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;

        assert_eq!(test.go().await, ("dir/impl.c".to_string(), 2));
        assert_eq!(active_selection_text(&mut test.cx), "foo");
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_ctrl_click_goes_to_the_body_too(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/impl.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        let modifiers = test.cx.update(|_, cx| Modifiers::secondary_key(cx));
        let point = test
            .cx
            .pixel_position("#include \"foo.h\"\nint main(void) { return fˇoo(); }\n");
        test.cx.simulate_mouse_move(point, None, modifiers);
        test.cx.executor().run_until_parked();
        test.cx.assert_editor_text_highlights(
            crate::display_map::HighlightKey::HoveredLinkState,
            "#include \"foo.h\"\nint main(void) { return «fooˇ»(); }\n",
        );
        test.cx.simulate_click(point, modifiers);
        test.cx.executor().run_until_parked();

        assert_eq!(test.place(), ("dir/impl.c".to_string(), 0));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_go_to_declaration_stays_in_the_header(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        test.cx
            .update_editor(|editor, window, cx| {
                editor.go_to_declaration(&GoToDeclaration::default(), window, cx)
            })
            .await
            .expect("go to declaration");
        test.cx.executor().run_until_parked();

        assert_eq!(test.place(), ("dir/foo.h".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_definition_from_the_language_server_is_kept(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/right.c", "\nint foo(void) { return 2; }\n"),
            ],
            &[("dir/right.c", "foo(void)", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/right.c".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_definition_that_reads_like_a_prototype_is_kept(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/old.c", "\n\nint foo(a) int a; { return 3; }\n"),
            ],
            &[("dir/old.c", "foo(a)", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/old.c".to_string(), 2));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_declaration_and_a_definition_together_are_kept(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/right.c", "int foo(void) { return 2; }\n"),
            ],
            &[
                ("dir/foo.h", "foo(void);", "foo"),
                ("dir/right.c", "foo(void)", "foo"),
            ],
            cx,
        )
        .await;
        go_to_definition(&mut test.cx).await;
        let (title, text) = test.list_title_and_text();
        assert_eq!(title, "Definitions for foo");
        assert!(text.contains("return 2") && !text.contains("return 1"));
    }

    #[gpui::test]
    async fn test_several_definitions_of_a_declaration_are_listed(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("one/board.c", "int foo(void) { return 1; }\n"),
                ("two/board.c", "int foo(void) { return 2; }\n"),
                ("two/local.c", "static int foo(void) { return 3; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        go_to_definition(&mut test.cx).await;
        let (title, text) = test.list_title_and_text();
        assert_eq!(title, "Definitions (name match) for foo");
        assert!(text.contains("return 1") && text.contains("return 2"));
        assert!(!text.contains("return 3"), "another file's static function");
        assert!(!text.contains("pragma"), "the header is not listed");
    }

    #[gpui::test]
    async fn test_the_source_file_of_the_header_is_preferred(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/mock.c", "int foo(void) { return 2; }\n"),
                ("tests/foo.c", "int foo(void) { return 3; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.c".to_string(), 0));
    }

    #[gpui::test]
    async fn test_a_header_in_another_folder_finds_its_source_file(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("include/foo.h", HEADER),
                ("src/foo.c", "int foo(void) { return 1; }\n"),
                ("tests/mock.c", "int foo(void) { return 2; }\n"),
            ],
            &[("include/foo.h", "foo(void);", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("src/foo.c".to_string(), 0));
    }

    #[gpui::test]
    async fn test_folder_and_file_name_disagreeing_are_listed(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("include/foo.h", HEADER),
                ("src/foo.c", "int foo(void) { return 1; }\n"),
                ("include/other.c", "int foo(void) { return 2; }\n"),
            ],
            &[("include/foo.h", "foo(void);", "foo")],
            cx,
        )
        .await;
        go_to_definition(&mut test.cx).await;
        let (_, text) = test.list_title_and_text();
        assert!(text.contains("return 1") && text.contains("return 2"));
    }

    #[gpui::test]
    async fn test_only_a_static_namesake_keeps_the_declaration(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\n#ifdef OTHER\nstatic int foo(void) { return 1; }\n#endif\nint main(void) { return ˇfoo(); }\n",
            &[("dir/foo.h", HEADER)],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_from_a_definition_to_its_declaration(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint ˇfoo(void) { return 0; }\n",
            &[
                ("dir/foo.h", HEADER),
                ("dir/other.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
    }

    #[gpui::test]
    async fn test_from_a_definition_only_the_index_recognizes(cx: &mut TestAppContext) {
        // Without a syntax tree, as when a macro keeps the grammar from seeing the definition.
        let context = c_context(cx).await;
        let mut test = DeclarationTest::with_context(
            context,
            "dir/file.c",
            "#include \"foo.h\"\nint ˇfoo(void) { return 0; }\n",
            &[
                ("dir/foo.h", HEADER),
                ("dir/other.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
    }

    #[gpui::test]
    async fn test_from_an_unsaved_definition_to_its_declaration(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint ˇfoo(void) { return 0; }\n",
            &[("dir/foo.h", HEADER)],
            HEADER_ANSWER,
            cx,
        )
        .await;
        // The index still has the definition two rows further up.
        test.cx
            .set_state("#include \"foo.h\"\n\n\nint ˇfoo(void) { return 0; }\n");
        test.cx.executor().run_until_parked();
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
    }

    #[gpui::test]
    async fn test_from_a_prototype_to_the_definition(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "int ˇfoo(void);\nint main(void) { return foo(); }\n",
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
            &[("dir/file.c", "foo(void);", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/other.c".to_string(), 0));
    }

    #[gpui::test]
    async fn test_an_extern_variable_leads_to_its_definition(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint main(void) { return ˇcounter; }\n",
            &[
                ("dir/foo.h", "extern int counter;\n"),
                ("dir/impl.c", "\nint counter = 3;\n"),
                ("dir/bar.c", "int counter(void) { return 1; }\n"),
            ],
            &[("dir/foo.h", "counter;", "counter")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/impl.c".to_string(), 1));
    }

    #[gpui::test]
    async fn test_a_forward_declared_struct_leads_to_its_members(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint use(struct ˇnode *node);\n",
            &[
                ("dir/foo.h", "struct node;\n"),
                ("dir/impl.c", "\nstruct node { int value; };\n"),
                ("dir/bar.c", "int node(void) { return 1; }\n"),
            ],
            &[("dir/foo.h", "node;", "node")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/impl.c".to_string(), 1));
    }

    #[gpui::test]
    async fn test_local_names_are_not_taken_for_declarations(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "int foo(void);\nint main(int bar) { int foo; return ˇfoo; }\n",
            &[(
                "dir/other.c",
                "int foo(void) { return 1; }\nint bar(void) { return 1; }\n",
            )],
            &[("dir/file.c", "foo; return", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/file.c".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_local_object_is_not_taken_for_a_prototype(cx: &mut TestAppContext) {
        let context = c_context_for(cpp_language(), cx).await;
        let mut test = DeclarationTest::with_context(
            context,
            "dir/file.cpp",
            "int use() {\n  Box foo(1);\n  return ˇfoo.size;\n}\n",
            &[("dir/other.cpp", "int foo(int value) { return value; }\n")],
            &[("dir/file.cpp", "Box foo(1);", "foo")],
        )
        .await;
        assert_eq!(test.go().await, ("dir/file.cpp".to_string(), 1));
    }

    #[gpui::test]
    async fn test_a_prototype_moved_by_unsaved_edits_is_recognized(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "ˇint foo(void);\nint main(void) { return foo(); }\n",
            &[("dir/foo.c", "int foo(void) { return 1; }\n")],
            &[],
            cx,
        )
        .await;
        test.cx
            .set_state("\n\n\nint foo(void);\nint main(void) { return ˇfoo(); }\n");
        test.cx
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(3, 4), lsp::Position::new(3, 7)),
                })))
            });
        test.cx.executor().run_until_parked();
        assert_eq!(test.go().await, ("dir/foo.c".to_string(), 0));
    }

    fn cpp_language() -> Language {
        Language::new(
            LanguageConfig {
                name: "C++".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["cpp".into(), "h".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_cpp::LANGUAGE.into()),
        )
    }

    #[gpui::test]
    async fn test_a_member_function_leads_to_its_own_class(cx: &mut TestAppContext) {
        // Without a namespace or a template, the index reads the header as C.
        const BOX: &str = "class Box {\npublic:\n  void set(int value);\n};\n";
        const NAMESPACED_BOX: &str =
            "namespace n { class Box {\npublic:\n  void set(int value);\n}; }\n";
        const FREE: &str = "\n\nvoid set(int value);\n";
        for (others, expected) in [
            (
                [
                    ("dir/box.h", BOX),
                    ("src/a.cpp", "\nvoid Box::set(int value) {}\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("src/a.cpp".to_string(), 1),
            ),
            (
                [
                    ("dir/box.h", NAMESPACED_BOX),
                    ("src/a.cpp", "\nvoid n::Box::set(int value) {}\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("src/a.cpp".to_string(), 1),
            ),
            (
                [
                    ("dir/box.h", FREE),
                    ("src/a.cpp", "\nvoid set(int value) {}\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("src/a.cpp".to_string(), 1),
            ),
            (
                [
                    ("dir/box.h", BOX),
                    ("src/a.cpp", "int unrelated;\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("dir/box.h".to_string(), 2),
            ),
        ] {
            let context = c_context_for(cpp_language(), cx).await;
            let mut test = DeclarationTest::with_context(
                context,
                "dir/file.cpp",
                "#include \"box.h\"\nvoid use(Box &box) { box.ˇset(1); }\n",
                &others,
                &[("dir/box.h", "set(int value);", "set")],
            )
            .await;
            assert_eq!(test.go().await, expected);
        }
    }

    /// The language server has no answer. `text` has a `|` in front of each name to go from.
    async fn check_jumps_without_a_language_server_answer(
        language: Language,
        edited: &str,
        text: &str,
        others: &[(&str, &str)],
        expected: &[Option<(&str, u32)>],
        cx: &mut TestAppContext,
    ) {
        let context = c_context_for(language, cx).await;
        let plain = text.replace('|', "");
        let mut test =
            DeclarationTest::with_context(context, edited, &format!("ˇ{plain}"), others, &[]).await;
        let original = active_editor(&mut test.cx);
        let mut segments = text.split('|');
        let mut offset = segments.next().map_or(0, str::len);
        let mut places = Vec::new();
        for segment in segments {
            test.cx.update_workspace(|workspace, window, cx| {
                workspace.activate_item(&original, true, true, window, cx);
            });
            test.cx
                .set_state(&format!("{}ˇ{}", &plain[..offset], &plain[offset..]));
            test.cx.executor().run_until_parked();
            let navigated = go_to_definition(&mut test.cx).await;
            test.cx.executor().run_until_parked();
            places.push((navigated == Navigated::Yes).then(|| test.place()));
            offset += segment.len();
        }
        let expected = expected
            .iter()
            .map(|place| place.map(|(path, row)| (path.to_string(), row)))
            .collect::<Vec<_>>();
        assert_eq!(places, expected);
    }

    #[gpui::test]
    async fn test_a_member_is_not_taken_for_a_function_or_a_global(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            c_language_with_grammar(),
            "dir/file.c",
            concat!(
                "#include \"foo.h\"\n",
                "#define OPEN(f) (f)->ops->|open(f)\n",
                "int use(struct file *file, struct lost *lost) {\n",
                "  file->ops->|open(file);\n",
                "  file->|flags = 1;\n",
                "  lost->|open(file);\n",
                "  lost->|alias = 1;\n",
                "  |open(file);\n",
                "  return |flags;\n",
                "}\n",
                "struct ops ops = { .|open = use };\n",
            ),
            &[
                (
                    "dir/foo.h",
                    "struct ops {\n  int size;\n  int (*open)(struct file *);\n};\nstruct file {\n  struct ops *ops;\n  int flags;\n};\n#define alias real.alias\n",
                ),
                ("dir/other.c", "int flags;\nint open(struct file *file) { return 1; }\n"),
            ],
            &[
                None,
                Some(("dir/foo.h", 2)),
                Some(("dir/foo.h", 6)),
                None,
                Some(("dir/foo.h", 8)),
                Some(("dir/other.c", 1)),
                Some(("dir/other.c", 0)),
                Some(("dir/foo.h", 2)),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_a_type_and_a_function_of_one_name_are_told_apart(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            c_language_with_grammar(),
            "dir/file.c",
            concat!(
                "int use(struct |stat *s, |pair *p) {\n",
                "  return |stat(s);\n",
                "}\n",
                "union |stat *u;\n",
            ),
            &[
                ("dir/a.h", "\nstruct stat { int size; };\n"),
                (
                    "dir/b.c",
                    "int stat(struct stat *s) { return 1; }\nint pair(void) { return 1; }\n",
                ),
                (
                    "dir/c.h",
                    "\n\ntypedef struct pair {\n  int x;\n\n\n\n\n\n\n\n} pair;\n",
                ),
            ],
            &[
                Some(("dir/a.h", 1)),
                Some(("dir/c.h", 2)),
                Some(("dir/b.c", 0)),
                None,
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_a_member_moved_by_unsaved_edits_is_found(cx: &mut TestAppContext) {
        // The index has the text of `edited` as it was before `set_state`.
        let mut test = DeclarationTest::new(
            "ˇstruct file { int flags; };\n",
            &[("dir/other.c", "int added;\n")],
            &[],
            cx,
        )
        .await;
        test.cx.set_state(
            "struct file {\n  int flags;\n  int added;\n};\nint use(struct file *file) { return file->ˇadded; }\n",
        );
        test.cx.executor().run_until_parked();
        assert_eq!(test.go().await, ("dir/file.c".to_string(), 2));
    }

    #[gpui::test]
    async fn test_a_called_member_function_leads_to_its_own_class(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            cpp_language(),
            "dir/file.cpp",
            concat!(
                "class Box {\npublic:\n  void set(int value);\n  void only_declared();\n};\n",
                "void use(Box &box, Unknown &unknown) {\n",
                "  box.|set(1);\n",
                "  box.|only_declared();\n",
                "  unknown.|clear();\n",
                "  |Point(1, 2);\n",
                "}\n",
            ),
            &[
                (
                    "dir/a.cpp",
                    "void set(int value) {}\nvoid Lid::set(int value) {}\n",
                ),
                ("dir/b.cpp", "\n\nvoid Box::set(int value) {}\n"),
                ("dir/c.cpp", "\nvoid Tray::clear() {}\nvoid clear() {}\n"),
                ("dir/d.cpp", "\nstruct Point { int x; int y; };\n"),
            ],
            &[
                Some(("dir/b.cpp", 2)),
                Some(("dir/file.cpp", 3)),
                Some(("dir/c.cpp", 1)),
                Some(("dir/d.cpp", 1)),
            ],
            cx,
        )
        .await;
    }

    /// The path of the file the cursor is in, in a list.
    fn path_of_cursor(cx: &mut EditorLspTestContext) -> String {
        let editor = active_editor(cx);
        cx.update_workspace(|_, _, cx| {
            let editor = editor.read(cx);
            let head = editor.selections.newest_anchor().head();
            let (buffer, _) = editor
                .buffer()
                .read(cx)
                .text_anchor_for_position(head, cx)
                .expect("a buffer under the cursor");
            let file = buffer.read(cx).file().expect("a file").clone();
            file.path().as_unix_str().to_string()
        })
    }

    #[gpui::test]
    async fn test_a_list_starts_at_the_closest_definition(cx: &mut TestAppContext) {
        for (include, expected) in [
            ("", "dir/sub/foo.h"),
            ("#include <far/foo.h>\n", "zone/far/foo.h"),
        ] {
            let mut test = DeclarationTest::new(
                &format!("{include}int main(void) {{ return ˇfoo(); }}\n"),
                &[
                    ("arch/foo.h", "static int foo(void) { return 1; }\n"),
                    ("dir/sub/deep/foo.h", "static int foo(void) { return 2; }\n"),
                    ("dir/sub/foo.h", "static int foo(void) { return 3; }\n"),
                    ("zone/far/foo.h", "static int foo(void) { return 4; }\n"),
                ],
                &[],
                cx,
            )
            .await;
            go_to_definition(&mut test.cx).await;
            test.cx.executor().run_until_parked();
            let (title, text) = test.list_title_and_text();
            assert_eq!(title, "Definitions (name match) for foo");
            let order = ["return 1", "return 2", "return 3", "return 4"]
                .map(|needle| text.find(needle).expect("every definition is listed"));
            assert!(order.is_sorted(), "the list itself stays in path order");
            assert_eq!(path_of_cursor(&mut test.cx), expected);
            assert_eq!(active_selection_text(&mut test.cx), "foo");
        }
    }

    #[gpui::test]
    async fn test_what_is_left_out_of_many_definitions_is_far_away(cx: &mut TestAppContext) {
        let far = (0..super::MAX_CANDIDATES + 5)
            .map(|index| format!("arch/a{index:03}.c"))
            .collect::<Vec<_>>();
        let mut others = far
            .iter()
            .map(|path| (path.as_str(), "int foo(void) { return 1; }\n"))
            .collect::<Vec<_>>();
        others.push(("dir/sub/near.c", "int foo(void) { return 2; }\n"));
        let mut test = DeclarationTest::new(CALL, &others, &[], cx).await;
        go_to_definition(&mut test.cx).await;
        let (_, text) = test.list_title_and_text();
        assert!(text.contains("return 2"));
        assert_eq!(
            text.matches("return").count(),
            super::MAX_CANDIDATES,
            "the closest ones are listed"
        );
    }

    #[gpui::test]
    async fn test_hovering_opens_one_definition_and_clicking_the_rest(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("arch/one.c", "int foo(void) { return 1; }\n"),
                ("dir/two.c", "int foo(void) { return 2; }\n"),
                ("zone/three.c", "int foo(void) { return 3; }\n"),
            ],
            &[],
            cx,
        )
        .await;
        let opened_buffers = |cx: &mut EditorLspTestContext| {
            cx.update_workspace(|workspace, _, cx| {
                workspace.project().read(cx).opened_buffers(cx).len()
            })
        };
        assert_eq!(opened_buffers(&mut test.cx), 1);

        let modifiers = test.cx.update(|_, cx| Modifiers::secondary_key(cx));
        let point = test
            .cx
            .pixel_position("#include \"foo.h\"\nint main(void) { return fˇoo(); }\n");
        test.cx.simulate_mouse_move(point, None, modifiers);
        test.cx.executor().run_until_parked();
        test.cx.assert_editor_text_highlights(
            crate::display_map::HighlightKey::HoveredLinkState,
            "#include \"foo.h\"\nint main(void) { return «fooˇ»(); }\n",
        );
        assert_eq!(opened_buffers(&mut test.cx), 2, "only the closest one");

        test.cx.simulate_click(point, modifiers);
        test.cx.executor().run_until_parked();
        let (title, text) = test.list_title_and_text();
        assert_eq!(title, "Definitions (name match) for foo");
        for needle in ["return 1", "return 2", "return 3"] {
            assert!(text.contains(needle), "{needle} is listed");
        }
        assert_eq!(path_of_cursor(&mut test.cx), "dir/two.c");
    }

    #[gpui::test]
    async fn test_clicking_a_definition_lists_its_namesakes(cx: &mut TestAppContext) {
        // The closest match, the one opened for the hover, is the clicked name itself.
        let mut test = DeclarationTest::new(
            "ˇint foo(void) { return 0; }\n",
            &[
                ("arch/one.c", "int foo(void) { return 1; }\n"),
                ("zone/three.c", "int foo(void) { return 3; }\n"),
            ],
            &[],
            cx,
        )
        .await;
        let modifiers = test.cx.update(|_, cx| Modifiers::secondary_key(cx));
        let point = test.cx.pixel_position("int fˇoo(void) { return 0; }\n");
        test.cx.simulate_mouse_move(point, None, modifiers);
        test.cx.executor().run_until_parked();
        test.cx.simulate_click(point, modifiers);
        test.cx.executor().run_until_parked();
        let (_, text) = test.list_title_and_text();
        assert!(text.contains("return 1") && text.contains("return 3"));
        assert!(!text.contains("return 0"));
    }

    impl DeclarationTest {
        /// Makes the language server answer `delay` after it is asked, with nothing or with the
        /// start of `dir/file.c`.
        fn answer_after(&mut self, delay: Duration, has_answer: bool) {
            let executor = self.cx.executor();
            self.cx
                .lsp
                .set_request_handler::<lsp::request::GotoDefinition, _, _>(move |params, _| {
                    let timer = executor.timer(delay);
                    async move {
                        timer.await;
                        Ok(has_answer.then(|| {
                            lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                                uri: params.text_document_position_params.text_document.uri,
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 1),
                                ),
                            })
                        }))
                    }
                });
        }

        /// How many milliseconds after "go to definition" the cursor moves, in steps of 50.
        fn milliseconds_to_jump(&mut self) -> Option<u64> {
            let before = self.place();
            let navigation = self.cx.update_editor(|editor, window, cx| {
                editor.go_to_definition(&GoToDefinition::default(), window, cx)
            });
            for step in 0..60 {
                self.cx.executor().run_until_parked();
                let editor = active_editor(&mut self.cx);
                let is_list = self
                    .cx
                    .update_workspace(|_, _, cx| !editor.read(cx).buffer().read(cx).is_singleton());
                if is_list || self.place() != before {
                    drop(navigation);
                    return Some(step * 50);
                }
                self.cx.executor().advance_clock(Duration::from_millis(50));
            }
            None
        }
    }

    const SLOW: Duration = Duration::from_secs(60);

    #[gpui::test]
    async fn test_a_certain_match_does_not_wait_for_a_slow_language_server(
        cx: &mut TestAppContext,
    ) {
        const FOO: (&str, &str) = ("dir/foo.c", "int foo(void) { return 1; }\n");
        const TYPES: (&str, &str) = (
            "dir/types.h",
            "struct ops { int (*open)(void); };\nstruct file { struct ops *ops; };\n",
        );
        const OTHER_OPS: (&str, &str) = ("arch/types.h", "struct ops { int open; };\n");
        let call = "\nint main(void) { return ˇfoo(); }\n";
        let member = "\nint use(struct file *file) { return file->ops->ˇopen(); }\n";
        let mut unexpected = Vec::new();
        for (name, state, others, expected) in [
            ("a call", call, vec![FOO], 400),
            (
                "a call of a function declared in a header too",
                call,
                vec![FOO, ("dir/foo.h", "int foo(void);\n")],
                400,
            ),
            (
                "a call of either of two functions",
                call,
                vec![FOO, ("dir/bar.c", "int foo(void) { return 2; }\n")],
                1500,
            ),
            (
                "a call of a function only declared",
                call,
                vec![("dir/foo.h", "int foo(void);\n")],
                1500,
            ),
            (
                "a call of a static function",
                call,
                vec![("dir/foo.h", "static int foo(void) { return 1; }\n")],
                1500,
            ),
            (
                "a call of a parameter",
                "\nint main(int (*foo)(void)) {\n  return ˇfoo();\n}\n",
                vec![FOO],
                400,
            ),
            (
                "a call of a local variable",
                "\nint main(void) { int (*foo)(void) = 0;\n  if (1) { return ˇfoo(); }\n}\n",
                vec![FOO],
                400,
            ),
            (
                "a call next to a prototype",
                "\nint main(void) { int *foo(void); return *ˇfoo(); }\n",
                vec![FOO],
                400,
            ),
            (
                "a name that may be a local variable's",
                "\nint main(void) { return ˇfoo; }\n",
                vec![FOO],
                1500,
            ),
            ("a member", member, vec![TYPES], 400),
            (
                "a member of either of two types",
                member,
                vec![TYPES, OTHER_OPS],
                1500,
            ),
            (
                "a member of a global",
                "\nint use(void) { return files->ops->ˇopen(); }\n",
                vec![TYPES, ("dir/files.c", "struct file *files;\n")],
                1500,
            ),
            (
                "a type",
                "\nint use(struct ˇfile *file);\n",
                vec![TYPES],
                400,
            ),
            (
                "a call of another file's macro",
                call,
                vec![("dir/foo.c", "#define foo() 1\n")],
                1500,
            ),
            (
                "a call of a header's macro",
                call,
                vec![("dir/foo.h", "#define foo() 1\n")],
                400,
            ),
            (
                "a call of a parameter in the old style",
                "\nint main(foo)\n  int (*foo)();\n{ return ˇfoo(); }\n",
                vec![FOO],
                400,
            ),
            (
                "a type of a function's name",
                "\nint use(struct ˇfoo *foo);\n",
                vec![FOO, ("dir/foo.h", "\n\nstruct foo { int x; };\n")],
                400,
            ),
        ] {
            let mut test = DeclarationTest::new(state, &others, &[], cx).await;
            test.answer_after(SLOW, false);
            let milliseconds = test.milliseconds_to_jump();
            if milliseconds != Some(expected) {
                unexpected.push((name, milliseconds));
            }
        }
        assert_eq!(unexpected, []);
    }

    #[gpui::test]
    async fn test_what_a_cpp_name_can_mean_unknown_to_the_index_waits(cx: &mut TestAppContext) {
        const SET: (&str, &str) = ("dir/set.cpp", "\nvoid set(int value) {}\n");
        const ITEM: (&str, &str) = ("dir/item.cpp", "\nstruct Item { int size; };\n");
        let mut unexpected = Vec::new();
        for (name, state, other, expected) in [
            (
                "a call in a free function",
                "\nvoid use() { ˇset(1); }\n",
                SET,
                400,
            ),
            (
                "a call in a member function",
                "\nvoid Box::use() { ˇset(1); }\n",
                SET,
                1500,
            ),
            (
                "a call in a member function that returns a reference",
                "\nint &Box::use() { ˇset(1); return size; }\n",
                SET,
                1500,
            ),
            (
                "a call in a class",
                "\nclass Box : Base { void use() { ˇset(1); } };\n",
                SET,
                1500,
            ),
            (
                "a type in a member function",
                "\nvoid Box::use() { ˇItem item; }\n",
                ITEM,
                400,
            ),
            (
                "a type in a template",
                "\ntemplate <typename T> void use(T value) { ˇItem item; }\n",
                ITEM,
                400,
            ),
            (
                "a template's parameter",
                "\ntemplate <typename Item> void use() { ˇItem item; }\n",
                ITEM,
                1500,
            ),
            (
                "a template's parameter with a default",
                "\ntemplate <class Item = int> struct Box { ˇItem item; };\n",
                ITEM,
                1500,
            ),
        ] {
            let context = c_context_for(cpp_language(), cx).await;
            let mut test =
                DeclarationTest::with_context(context, "dir/file.cpp", state, &[other], &[]).await;
            test.answer_after(SLOW, false);
            let milliseconds = test.milliseconds_to_jump();
            if milliseconds != Some(expected) {
                unexpected.push((name, milliseconds));
            }
        }
        assert_eq!(unexpected, []);
    }

    /// What is common around functions in the Linux kernel and the like.
    #[gpui::test]
    async fn test_prototypes_in_macros_and_conditions(cx: &mut TestAppContext) {
        const STUBBED: &str = "#ifdef CONFIG_FOO\nint foo(void);\n#else\nstatic inline int foo(void) { return 0; }\n#endif\n";
        const BODY: (&str, &str) = ("dir/bar.c", "\nint foo(void) { return 1; }\n");
        let exported = "\n\nint before;\nEXPORT_SYMBOL(ˇfoo);\n";
        let mut unexpected = Vec::new();
        for (name, state, header, answer, expected) in [
            (
                "the prototype beside a stub",
                CALL,
                STUBBED,
                "int foo(void);",
                ("dir/bar.c", 1),
            ),
            (
                "the stub beside a prototype",
                CALL,
                STUBBED,
                "int foo(void) {",
                ("dir/foo.h", 3),
            ),
            (
                "a name in a macro's arguments",
                exported,
                HEADER,
                "int foo(void);",
                ("dir/bar.c", 1),
            ),
            (
                "a declaration by a macro",
                CALL,
                "\nDECLARE_HANDLER(foo);\n",
                "DECLARE_HANDLER(foo);",
                ("dir/foo.h", 1),
            ),
            (
                "an exported prototype",
                CALL,
                "\nAPI_EXPORT int foo(void);\n",
                "int foo(void)",
                ("dir/bar.c", 1),
            ),
            (
                "an annotated prototype",
                CALL,
                "\nint foo(void) API_DEPRECATED(\"x\");\n",
                "int foo(void)",
                ("dir/bar.c", 1),
            ),
            (
                "an exported and annotated prototype",
                CALL,
                "\nAPI_EXPORT int foo(void) API_DEPRECATED(\"x\");\n",
                "int foo(void)",
                ("dir/bar.c", 1),
            ),
            (
                "a prototype with a calling convention",
                CALL,
                "\nextern API_EXPORT int API_CALL foo(void);\n",
                "API_CALL foo(void)",
                ("dir/bar.c", 1),
            ),
            (
                "a prototype with checked arguments",
                CALL,
                "\nextern __printf(1, 2) __cold int foo(void);\n",
                "int foo(void)",
                ("dir/bar.c", 1),
            ),
            (
                "an annotated static prototype",
                CALL,
                "\nstatic API_EXPORT int foo(void) API_DEPRECATED(\"x\");\n",
                "int foo(void)",
                ("dir/foo.h", 1),
            ),
        ] {
            let mut test = DeclarationTest::new(
                state,
                &[("dir/foo.h", header), BODY],
                &[("dir/foo.h", answer, "foo")],
                cx,
            )
            .await;
            let place = test.go().await;
            if place != (expected.0.to_string(), expected.1) {
                unexpected.push((name, place));
            }
        }
        assert_eq!(unexpected, []);
    }

    #[gpui::test]
    async fn test_a_match_in_an_unfinished_index_waits(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[("dir/foo.c", "int foo(void) { return 1; }\n")],
            &[],
            cx,
        )
        .await;
        test.answer_after(SLOW, false);
        test.cx.update_workspace(|workspace, _, cx| {
            let project = workspace.project().read(cx);
            let worktree_id = project
                .worktrees(cx)
                .next()
                .expect("a worktree")
                .read(cx)
                .id();
            project
                .symbol_index_store()
                .clone()
                .update(cx, |store, cx| {
                    store.set_status_for_tests(
                        worktree_id,
                        SymbolIndexStatus::Indexing { done: 1, total: 2 },
                        cx,
                    )
                });
        });
        assert_eq!(test.milliseconds_to_jump(), Some(1500));
    }

    #[gpui::test]
    async fn test_the_language_server_is_waited_for_when_the_index_is_not_certain(
        cx: &mut TestAppContext,
    ) {
        const ONE: (&str, &str) = ("dir/one.c", "int foo(void) { return 1; }\n");
        const TWO: (&str, &str) = ("dir/two.c", "int foo(void) { return 2; }\n");
        for (delay, others, expected) in [
            (300, vec![ONE], (300, "dir/file.c")),
            (1000, vec![ONE], (400, "dir/one.c")),
            (1000, vec![ONE, TWO], (1000, "dir/file.c")),
        ] {
            let mut test = DeclarationTest::new(CALL, &others, &[], cx).await;
            test.answer_after(Duration::from_millis(delay), true);
            let milliseconds = test.milliseconds_to_jump();
            assert_eq!(
                (milliseconds, test.place().0.as_str()),
                (Some(expected.0), expected.1)
            );
        }
    }

    #[gpui::test]
    async fn test_a_shorter_language_server_timeout_is_kept_to(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[("dir/foo.c", "int foo(void) { return 1; }\n")],
            &[],
            cx,
        )
        .await;
        test.answer_after(SLOW, false);
        test.cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .symbol_index
                        .get_or_insert_default()
                        .language_server_timeout_ms = Some(150);
                });
            });
        });
        assert_eq!(test.milliseconds_to_jump(), Some(150));
    }

    #[gpui::test]
    async fn test_local_names_lead_to_their_declaration(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            c_language_with_grammar(),
            "dir/file.c",
            concat!(
                "int use(int count,\n",
                "        int (*run)(int a, int b)) {\n",
                "  int size = |count;\n",
                "  for (int i = 0; i < 1; i++) {\n",
                "    int size = 2;\n",
                "    |run(|i, |size);\n",
                "  }\n",
                "  extern int limit;\n",
                "  if (|limit) { int inner = 1; }\n",
                "#ifdef DEBUG\n",
                "  int *trace[2];\n",
                "#endif\n",
                "  |trace[0] = &|size;\n",
                "  |inner = |later;\n",
                "  int later = 1, last = |later;\n",
                "  return |a;\n",
                "}\n",
                "int other(void) { return |count; }\n",
            ),
            &[(
                "dir/other.c",
                "int size, count, i, later, a;\n\nint limit, trace, inner;\nint run(void) { return 1; }\n",
            )],
            &[
                Some(("dir/file.c", 0)),
                Some(("dir/file.c", 1)),
                Some(("dir/file.c", 3)),
                Some(("dir/file.c", 4)),
                Some(("dir/other.c", 2)),
                Some(("dir/file.c", 10)),
                Some(("dir/file.c", 2)),
                Some(("dir/other.c", 2)),
                Some(("dir/other.c", 0)),
                Some(("dir/file.c", 14)),
                Some(("dir/other.c", 0)),
                Some(("dir/other.c", 0)),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_local_names_in_cpp_lead_to_their_declaration(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            cpp_language(),
            "dir/file.cpp",
            concat!(
                "int use(const std::vector<int> &values) {\n",
                "  auto add = [&](int value) {\n",
                "    return |value + |values.size();\n",
                "  };\n",
                "  for (auto &value : |values) {\n",
                "    add(|value);\n",
                "  }\n",
                "  auto [first,\n",
                "        second] = pair;\n",
                "  if (int found = 1;\n",
                "      found) { return |found + |second; }\n",
                "  return n::|value;\n",
                "}\n",
                "void shadow(int item) {\n",
                "  for (auto item : |item) {}\n",
                "  auto add = [item = |item + 1](int value) {\n",
                "    return |item;\n",
                "  };\n",
                "  try {} catch (const Error &item) { |item.show(); }\n",
                "}\n",
            ),
            &[("dir/other.cpp", "\nint value, values, second, found;\n")],
            &[
                Some(("dir/file.cpp", 1)),
                Some(("dir/file.cpp", 0)),
                Some(("dir/file.cpp", 0)),
                Some(("dir/file.cpp", 4)),
                Some(("dir/file.cpp", 9)),
                Some(("dir/file.cpp", 8)),
                Some(("dir/other.cpp", 1)),
                Some(("dir/file.cpp", 13)),
                Some(("dir/file.cpp", 13)),
                Some(("dir/file.cpp", 15)),
                Some(("dir/file.cpp", 18)),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_a_local_declaration_is_not_called_a_name_match(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "int use(int count) {\n  return ˇcount;\n}\n",
            &[("dir/other.c", "int count;\n")],
            &[],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/file.c".to_string(), 0));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_the_notice_tells_no_answer_from_a_late_one(cx: &mut TestAppContext) {
        const ONE: (&str, &str) = ("dir/one.c", "int foo(void) { return 1; }\n");
        const TWO: (&str, &str) = ("dir/two.c", "int foo(void) { return 2; }\n");
        for (delay, others, expected) in [
            (Duration::ZERO, vec![ONE], NameMatchReason::NoAnswer),
            (SLOW, vec![ONE], NameMatchReason::NoAnswerYet),
            (SLOW, vec![ONE, TWO], NameMatchReason::NoAnswerYet),
            (
                Duration::from_secs(1),
                vec![ONE, TWO],
                NameMatchReason::NoAnswer,
            ),
        ] {
            let mut test = DeclarationTest::new(CALL, &others, &[], cx).await;
            test.answer_after(delay, false);
            // Its jump would use the answer up.
            let answer = test.cx.update_editor(|editor, _, cx| {
                editor.definition_locations_of_kind(GotoDefinitionKind::Symbol, cx)
            });
            for _ in 0..40 {
                test.cx.executor().run_until_parked();
                test.cx.executor().advance_clock(Duration::from_millis(50));
            }
            drop(answer);
            let reason = test
                .cx
                .update(|_, cx| cx.global::<super::NameMatchTargets>().reason);
            assert_eq!(reason, expected, "{delay:?}, {others:?}");
        }
        assert_eq!(
            super::name_match_notice(NameMatchReason::NoAnswerYet).as_deref(),
            Some("Jumped to a name match (the language server hasn't responded yet)")
        );
        assert_eq!(
            super::name_match_notice(NameMatchReason::NoAnswer).as_deref(),
            Some("Jumped to a name match (no result from the language server)")
        );
        assert_eq!(super::name_match_notice(NameMatchReason::Local), None);
    }

    impl DeclarationTest {
        /// The path gone to and the row in it, or the title of a list and its files with the
        /// selected rows' text.
        async fn go_to(&mut self, kind: GotoDefinitionKind) -> Place {
            let before = active_editor(&mut self.cx);
            let navigated = self
                .cx
                .update_editor(|editor, window, cx| match kind {
                    GotoDefinitionKind::Declaration => {
                        editor.go_to_declaration(&GoToDeclaration::default(), window, cx)
                    }
                    GotoDefinitionKind::Implementation => {
                        editor.go_to_implementation(&GoToImplementation::default(), window, cx)
                    }
                    _ => editor.go_to_definition(&GoToDefinition::default(), window, cx),
                })
                .await
                .expect("the request is answered");
            self.cx.executor().run_until_parked();
            if navigated == Navigated::No {
                assert_eq!(active_editor(&mut self.cx), before);
                return Place::Nowhere;
            }
            self.list_or_place()
        }

        fn list_or_place(&mut self) -> Place {
            let editor = active_editor(&mut self.cx);
            let is_list = self
                .cx
                .update_workspace(|_, _, cx| !editor.read(cx).buffer().read(cx).is_singleton());
            if !is_list {
                let (path, row) = self.place();
                return Place::At(path, row);
            }
            let (title, _) = self.list_title_and_text();
            let files = self.cx.update_workspace(|_, _, cx| {
                let mut files = editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .all_buffers()
                    .into_iter()
                    .filter_map(|buffer| {
                        Some(buffer.read(cx).file()?.path().as_unix_str().to_string())
                    })
                    .collect::<Vec<_>>();
                files.sort();
                files
            });
            Place::List(title, files)
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Place {
        Nowhere,
        At(String, u32),
        List(String, Vec<String>),
    }

    fn at(path: &str, row: u32) -> Place {
        Place::At(path.to_string(), row)
    }

    fn list(title: &str, files: &[&str]) -> Place {
        Place::List(
            title.to_string(),
            files.iter().map(|file| file.to_string()).collect(),
        )
    }

    #[gpui::test]
    async fn test_go_to_declaration_without_a_language_server_answer(cx: &mut TestAppContext) {
        const HEADER: (&str, &str) = (
            "dir/foo.h",
            "\nint foo(void);\nstruct ops {\n  int (*open)(void);\n};\n",
        );
        const SOURCE: (&str, &str) = (
            "dir/foo.c",
            "int foo(void) { return 1; }\nint bar(void) { return 1; }\n",
        );
        for (state, expected) in [
            (CALL, at("dir/foo.h", 1)),
            ("int ˇfoo(void) { return 2; }\n", at("dir/foo.h", 1)),
            // Only defined.
            ("int main(void) { return ˇbar(); }\n", at("dir/foo.c", 1)),
            ("int ˇlone(void) { return 2; }\n", Place::Nowhere),
            (
                "int main(struct ops *ops) { return ops->ˇopen(); }\n",
                at("dir/foo.h", 3),
            ),
            (
                "\nint main(int foo) {\n  return ˇfoo;\n}\n",
                at("dir/file.c", 1),
            ),
            (
                "static int foo(void);\n\nstatic int ˇfoo(void) { return 1; }\n",
                at("dir/file.c", 0),
            ),
        ] {
            let mut test = DeclarationTest::new(state, &[HEADER, SOURCE], &[], cx).await;
            assert_eq!(
                test.go_to(GotoDefinitionKind::Declaration).await,
                expected,
                "{state}"
            );
        }
    }

    #[gpui::test]
    async fn test_go_to_implementation_without_a_language_server_answer(cx: &mut TestAppContext) {
        const TYPES: (&str, &str) = (
            "dir/types.h",
            concat!(
                "typedef struct ops { int (*open)(void); int (*close)(void); int size; } ops_t;\n",
                "struct door { int (*open)(void); };\n",
                "int prototype(void);\n",
            ),
        );
        const ONE: (&str, &str) = (
            "dir/one.c",
            concat!(
                "static int open_it(void) { return 1; }\n",
                "static int close_it(void) { return 1; }\n",
                "struct ops one = { .open = open_it, .close = close_it, .size = size };\n",
            ),
        );
        const TWO: (&str, &str) = (
            "dir/two.c",
            "static int open_it(void) { return 2; }\nops_t two = { .open = open_it };\n",
        );
        const DOOR: (&str, &str) = (
            "dir/door.c",
            "static int open_door(void) { return 3; }\nstruct door door = { .open = open_door };\n",
        );
        const LATE: (&str, &str) = (
            "dir/late.c",
            "int open_late(void) { return 4; }\nvoid f(struct ops *o) { o->open = open_late; }\n",
        );
        const UNRELATED: (&str, &str) = (
            "dir/unrelated.c",
            "static int open_it(void) { return 5; }\nint size;\n",
        );
        let others = [TYPES, ONE, TWO, DOOR, LATE, UNRELATED];
        for (state, expected) in [
            (
                "int main(struct ops *ops) { return ops->ˇopen(); }\n",
                list(
                    "Implementations (name match) for open_it, open_late",
                    &["dir/late.c", "dir/one.c", "dir/two.c"],
                ),
            ),
            (
                "int main(void) { return unknown->ˇopen(); }\n",
                list(
                    "Implementations (name match) for open_door, open_it, open_late",
                    &["dir/door.c", "dir/late.c", "dir/one.c", "dir/two.c"],
                ),
            ),
            (
                "int main(struct ops *ops) { return ops->ˇclose(); }\n",
                at("dir/one.c", 1),
            ),
            (
                "int main(struct ops *ops) { return ops->ˇsize; }\n",
                Place::Nowhere,
            ),
            // The place that declares the member.
            (
                "struct shelf { int (*ˇopen)(void); };\n",
                at("dir/late.c", 0),
            ),
            (
                "int main(void) { return ˇopen_late(); }\n",
                at("dir/late.c", 0),
            ),
            ("int main(void) { return ˇprototype(); }\n", Place::Nowhere),
            (
                "int main(int (*open_late)(void)) { return ˇopen_late(); }\n",
                Place::Nowhere,
            ),
        ] {
            let mut test = DeclarationTest::new(state, &others, &[], cx).await;
            let place = test.go_to(GotoDefinitionKind::Implementation).await;
            assert_eq!(sorted_title(place), expected, "{state}");
        }
    }

    /// The names in a list's title are in the order of a hash map.
    fn sorted_title(place: Place) -> Place {
        match place {
            Place::List(title, files) => {
                let (kind, names) = title.split_once(" for ").expect("the names");
                let mut names = names.split(", ").collect::<Vec<_>>();
                names.sort();
                Place::List(format!("{kind} for {}", names.join(", ")), files)
            }
            place => place,
        }
    }

    #[gpui::test]
    async fn test_a_language_server_answer_is_not_added_to(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/other.h", "\n\nint foo(void);\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(
            test.go_to(GotoDefinitionKind::Declaration).await,
            at("dir/foo.h", 1)
        );
        assert!(!has_name_match_notice(&mut test.cx));
    }

    impl DeclarationTest {
        /// The language server answers "find all references" with these rows' first
        /// characters in `dir/file.c`.
        async fn find_references(&mut self, rows: &[u32]) -> Place {
            let rows = rows.to_vec();
            self.cx
                .lsp
                .set_request_handler::<lsp::request::References, _, _>(move |params, _| {
                    let locations = rows
                        .iter()
                        .map(|row| lsp::Location {
                            uri: params.text_document_position.text_document.uri.clone(),
                            range: lsp::Range::new(
                                lsp::Position::new(*row, 0),
                                lsp::Position::new(*row, 1),
                            ),
                        })
                        .collect::<Vec<_>>();
                    async move { Ok((!locations.is_empty()).then_some(locations)) }
                });
            let navigated = self
                .cx
                .update_editor(|editor, window, cx| {
                    editor.find_all_references(&FindAllReferences::default(), window, cx)
                })
                .expect("a request")
                .await
                .expect("the request is answered");
            self.cx.executor().run_until_parked();
            if navigated == Navigated::No {
                return Place::Nowhere;
            }
            self.list_or_place()
        }
    }

    async fn references_context(cx: &mut TestAppContext) -> EditorLspTestContext {
        init_test(cx, |_| {});
        EditorLspTestContext::new(
            c_language_with_grammar(),
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                references_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await
    }

    #[gpui::test]
    async fn test_references_to_a_function_without_a_language_server_answer(
        cx: &mut TestAppContext,
    ) {
        const OTHERS: &[(&str, &str)] = &[
            ("dir/call.c", "int one(void) { return foo(); }\n"),
            ("dir/foo.h", "int foo(void);\nextern int limit;\n"),
            (
                "dir/own.c",
                "static int foo(void) { return 2; }\nint two(void) { return foo(); }\n",
            ),
            (
                "dir/member.c",
                "int three(struct ops *ops) { return ops->foo(); }\n",
            ),
            ("dir/store.c", "struct ops ops = { .run = foo };\n"),
            (
                "dir/variable.c",
                "int limit;\nint four(void) { return limit; }\n",
            ),
        ];
        let by_name = |files: &[&str]| list("References to foo (name match)", files);
        for (state, rows, expected) in [
            (
                "int ˇfoo(void) { return 1; }\n",
                &[][..],
                by_name(&["dir/call.c", "dir/file.c", "dir/foo.h", "dir/store.c"]),
            ),
            (
                "int main(void) { return ˇfoo(); }\n",
                &[],
                by_name(&["dir/call.c", "dir/file.c", "dir/foo.h", "dir/store.c"]),
            ),
            // Only this file can use it.
            (
                "static int ˇfoo(void) { return 1; }\nint main(void) { return foo(); }\n",
                &[],
                by_name(&["dir/file.c"]),
            ),
            (
                "int main(void) { return ˇfoo(); }\n",
                &[0],
                list("References to i", &["dir/file.c"]),
            ),
            ("int main(void) { return ˇlimit; }\n", &[], Place::Nowhere),
            ("int main(int foo) { return ˇfoo; }\n", &[], Place::Nowhere),
            ("int main(struct ˇfoo *foo);\n", &[], Place::Nowhere),
        ] {
            let context = references_context(cx).await;
            let mut test =
                DeclarationTest::with_context(context, "dir/file.c", state, OTHERS, &[]).await;
            assert_eq!(test.find_references(rows).await, expected, "{state}");
        }
    }

    #[gpui::test]
    async fn test_a_jump_to_the_only_reference_by_name_says_so(cx: &mut TestAppContext) {
        let context = references_context(cx).await;
        let mut test = DeclarationTest::with_context(
            context,
            "dir/file.c",
            "int main(void) { return ˇlibrary(); }\n",
            &[("dir/call.c", "\nint one(void) { return library(); }\n")],
            &[],
        )
        .await;
        test.cx
            .lsp
            .set_request_handler::<lsp::request::References, _, _>(|_, _| async move { Ok(None) });
        test.cx
            .update_editor(|editor, window, cx| {
                let action = FindAllReferences {
                    always_open_multibuffer: false,
                    ..FindAllReferences::default()
                };
                editor.find_all_references(&action, window, cx)
            })
            .expect("a request")
            .await
            .expect("the request is answered");
        test.cx.executor().run_until_parked();
        assert_eq!(test.place(), ("dir/call.c".to_string(), 1));
        assert!(has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_go_to_definition_on_a_definition_lists_its_uses(cx: &mut TestAppContext) {
        let context = references_context(cx).await;
        let mut test = DeclarationTest::with_context(
            context,
            "dir/file.c",
            "int ˇfoo(void) { return 1; }\n",
            &[("dir/call.c", "int one(void) { return foo(); }\n")],
            &[],
        )
        .await;
        assert_eq!(
            test.go_to(GotoDefinitionKind::Symbol).await,
            list(
                "References to foo (name match)",
                &["dir/call.c", "dir/file.c"]
            )
        );
    }
}
