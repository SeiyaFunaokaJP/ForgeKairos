use anyhow::Context as _;
use gpui::{App, Context, Entity, FutureExt as _, Window};
use language::Language;
use project::{
    lsp_store::lsp_ext_command::SwitchSourceHeaderResult, project_settings::ProjectSettings,
};
use rpc::proto;
use settings::{Settings as _, SettingsLocation};
use url::Url;
use util::{
    ResultExt as _,
    paths::{PathStyle, UrlExt as _},
};
use workspace::{OpenOptions, OpenVisible, notifications::NotifyTaskExt as _};

use crate::lsp_ext::find_specific_language_server_in_selection;

use crate::{
    Editor, SwitchSourceHeader, element::register_action, header_source_switch::switch_by_name,
};

use project::lsp_store::clangd_ext::CLANGD_SERVER_NAME;

fn is_c_language(language: &Language) -> bool {
    matches!(
        language.name().as_ref(),
        "C++" | "C" | "Objective-C" | "Objective-C++"
    )
}

pub fn switch_source_header(
    editor: &mut Editor,
    _: &SwitchSourceHeader,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let Some(project) = &editor.project else {
        return;
    };
    let Some(workspace) = editor.workspace() else {
        return;
    };

    let Some((_, _, server_to_query, buffer)) =
        find_specific_language_server_in_selection(editor, cx, is_c_language, CLANGD_SERVER_NAME)
    else {
        let head = editor.selections.newest_anchor().head();
        let buffer = editor.buffer.read(cx).text_anchor_for_position(head, cx);
        switch_by_name(editor, buffer.map(|(buffer, _)| buffer), window, cx);
        return;
    };
    let project = project.clone();
    let location = buffer.read(cx).file().map(|file| SettingsLocation {
        worktree_id: file.worktree_id(cx),
        path: file.path(),
    });
    let timeout = ProjectSettings::get(location, cx)
        .symbol_index
        .language_server_timeout;
    let current_buffer = buffer.clone();
    let notified_workspace = workspace.downgrade();
    let upstream_client = project.read(cx).lsp_store().read(cx).upstream_client();
    cx.spawn_in(window, async move |editor, cx| {
        let source_file = buffer.read_with(cx, |buffer, _| {
            buffer
                .file()
                .map(|file| file.path())
                .map(|path| path.display(PathStyle::local()).to_string())
                .unwrap_or_else(|| "Unknown".to_string())
        });

        let executor = cx.background_executor().clone();
        let request = async {
            let answer = if let Some((client, project_id)) = upstream_client {
                let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
                let request = proto::LspExtSwitchSourceHeader {
                    project_id,
                    buffer_id: buffer_id.to_proto(),
                    server_id: server_to_query.to_proto(),
                };
                let response = client
                    .request(request)
                    .await
                    .context("lsp ext switch source header proto request")?;
                SwitchSourceHeaderResult(response.target_file)
            } else {
                project
                    .update(cx, |project, cx| {
                        project.request_lsp(
                            buffer,
                            project::LanguageServerToQuery::Other(server_to_query),
                            project::lsp_store::lsp_ext_command::SwitchSourceHeader {
                                server_id: server_to_query,
                            },
                            cx,
                        )
                    })
                    .await
                    .with_context(|| {
                        format!(
                            "Switch source/header LSP request for path \"{source_file}\" failed"
                        )
                    })?
            };
            anyhow::Ok(answer)
        };
        let answer = request
            .with_timeout(timeout, &executor)
            .await
            .context("clangd did not answer in time")
            .flatten();
        let switch_source_header = match answer {
            Ok(answer) if !answer.0.is_empty() => answer,
            answer => {
                answer.log_err();
                // The editor may have been closed while waiting.
                editor
                    .update_in(cx, |editor, window, cx| {
                        switch_by_name(editor, Some(current_buffer), window, cx)
                    })
                    .ok();
                return Ok(());
            }
        };
        let path_style = workspace.update(cx, |ws, cx| ws.path_style(cx));
        let path = Url::parse(&switch_source_header.0).with_context(|| {
            format!(
                "Parsing URL \"{}\" returned from switch source/header failed",
                switch_source_header.0
            )
        })?;
        let path = path.to_file_path_ext(path_style).map_err(|()| {
            anyhow::anyhow!(
                "URL conversion to file path failed for \"{}\"",
                switch_source_header.0
            )
        })?;

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(
                    path,
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    },
                    window,
                    cx,
                )
            })
            .with_context(|| {
                format!(
                    "Switch source/header could not open \"{}\" in workspace",
                    switch_source_header.0
                )
            })?
            .await
            .map(|_| ())
    })
    .detach_and_notify_err(notified_workspace, window, cx);
}

pub(crate) fn has_c_family_buffer(editor: &Editor, cx: &App) -> bool {
    editor
        .buffer()
        .read(cx)
        .all_buffers()
        .into_iter()
        .filter_map(|buffer| buffer.read(cx).language())
        .any(|language| is_c_language(language))
}

pub fn apply_related_actions(editor: &Entity<Editor>, window: &mut Window, cx: &mut App) {
    if has_c_family_buffer(editor.read(cx), cx) {
        register_action(editor, window, switch_source_header);
    }
}
