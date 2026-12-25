use std::fmt::Write;
use std::sync::Arc;

use super::symbol_locator::{
    LocationDisplay, SymbolLocator, has_language_server, mark_card_missing_language_server,
    no_language_server_message,
};
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::{
    Project,
    symbol_index_definitions::{CompletedDefinitions, DefinitionsSource},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Jumps to the definition of a symbol using the language server and, in C and C++, an index of names.
///
/// Returns the file path and line number of the symbol's definition, along with a snippet of the source code at that location.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number of a usage you want to navigate from.
///
/// In C and C++, a function's body is preferred to its prototype in a header, and the result says when it was found by name alone and may be another symbol of the same name.
///
/// In other languages this tool needs a running language server for the file's language, so it cannot work in a language that has none. When it reports that, relay that fact to the user instead of guessing at editor configuration, and use `grep` for the search.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoToDefinitionToolInput {
    /// The symbol to find the definition of.
    pub symbol: SymbolLocator,
}

pub struct GoToDefinitionTool {
    project: Entity<Project>,
}

impl GoToDefinitionTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for GoToDefinitionTool {
    type Input = GoToDefinitionToolInput;
    type Output = String;

    const NAME: &'static str = "go_to_definition";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            go_to_definition_title(&input.symbol.symbol_name).into()
        } else {
            i18n::t!("Go to definition").into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive tool input: {e}"))?;

            let resolved = input.symbol.resolve(&project, cx).await?;

            let CompletedDefinitions {
                links: definitions,
                declarations,
                source,
            } = cx
                .update(|cx| {
                    ide_query::definitions_for_agent(
                        &project,
                        &resolved.buffer,
                        resolved.position,
                        cx,
                    )
                })
                .await
                .map_err(|e| format!("Go to definition failed: {e}"))?;

            if definitions.is_empty() {
                if !has_language_server(&project, &resolved.buffer, cx) {
                    mark_card_missing_language_server(
                        &event_stream,
                        &go_to_definition_title(&input.symbol.symbol_name),
                    );
                    return Ok(no_language_server_message(
                        "find the definition",
                        &input.symbol.file_path,
                    ));
                }
                return Ok(format!(
                    "No definition found for '{}'.",
                    input.symbol.symbol_name
                ));
            }

            let mut output = String::new();

            if definitions.len() == 1 {
                write!(output, "Definition of `{}`:\n", input.symbol.symbol_name).ok();
            } else {
                write!(
                    output,
                    "Found {} definitions of `{}`:\n",
                    definitions.len(),
                    input.symbol.symbol_name
                )
                .ok();
            }

            if source == DefinitionsSource::NameMatch {
                output.push_str(
                    "The language server had no answer. These were found by name alone and may be \
                     other symbols of the same name.\n",
                );
            }

            for link in &definitions {
                let display = link.target.buffer.read_with(cx, |_, cx| {
                    LocationDisplay::from_location(&link.target, &project, cx)
                });
                write!(output, "\n## {display}\n").ok();
            }

            if !declarations.is_empty() {
                output.push_str("\nDeclared in:\n");
                for link in &declarations {
                    let display = link.target.buffer.read_with(cx, |_, cx| {
                        LocationDisplay::from_location(&link.target, &project, cx)
                    });
                    write!(output, "\n## {display}\n").ok();
                }
            }

            Ok(output)
        })
    }
}

fn go_to_definition_title(symbol_name: &str) -> String {
    i18n::t!("Go to definition of `{symbol_name}`")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use language::{Language, LanguageConfig, LanguageMatcher};
    use project::{FakeFs, symbol_index_store::build_index_for_tests};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    #[gpui::test]
    async fn test_a_c_function_is_found_by_name_without_a_language_server(cx: &mut TestAppContext) {
        const MAIN_C: &str = "int main(void) { return helper(); }\n";
        const HELPER_C: &str = "\nint helper(void) { return 1; }\n";
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({ "main.c": MAIN_C, "helper.c": HELPER_C }),
        )
        .await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        project.read_with(cx, |project, _| {
            project.languages().add(Arc::new(Language::new(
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
            )))
        });
        cx.executor().run_until_parked();
        let index_directory = tempfile::tempdir().expect("a temporary directory");
        let index = build_index_for_tests(
            index_directory.path(),
            &[("main.c", MAIN_C), ("helper.c", HELPER_C)],
        )
        .expect("building the index");
        project.update(cx, |project, cx| {
            let worktree_id = project
                .visible_worktrees(cx)
                .next()
                .expect("the project has a worktree")
                .read(cx)
                .id();
            project.symbol_index_store().update(cx, |store, cx| {
                store.insert_index_for_tests(worktree_id, index, cx)
            })
        });
        cx.executor().run_until_parked();

        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(GoToDefinitionTool::new(project));
        let output = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(GoToDefinitionToolInput {
                        symbol: SymbolLocator {
                            file_path: "root/main.c".into(),
                            line: 1,
                            symbol_name: "helper".into(),
                        },
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .expect("the index answers");
        assert!(output.contains("found by name alone"), "{output}");
        assert!(output.contains("helper.c#L2"), "{output}");
        assert!(
            output.contains("int helper(void) { return 1; }"),
            "{output}"
        );
    }
}
