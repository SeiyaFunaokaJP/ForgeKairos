//! Tells the user that clangd went over `clangd.memory_limit_mb`, or that it
//! holds a large part of the machine's memory when no limit is set, and offers
//! the one change that saves the most: light mode.

use std::sync::Arc;

use gpui::{App, AppContext as _, EntityId};
use project::{
    Fs,
    lsp_store::clangd_memory::{ClangdMemoryEvent, ClangdMemoryEvents},
    project_settings::ProjectSettings,
};
use settings::{ClangdIndexMode, Settings as _, SettingsStore};
use ui::prelude::*;
use workspace::{
    Workspace,
    notifications::{NotificationId, simple_message_notification::MessageNotification},
};

struct ClangdMemoryNotification;

/// Apart from [`ClangdMemoryNotification`], so that hiding one for good does
/// not hide the other.
struct ClangdHighMemoryNotification;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        let lsp_store = workspace.project().read(cx).lsp_store().entity_id();
        let events = ClangdMemoryEvents::global(cx);
        cx.subscribe(
            &events,
            move |workspace, _, event: &ClangdMemoryEvent, cx| {
                show_notification(workspace, lsp_store, event, cx);
            },
        )
        .detach();
    })
    .detach();
}

/// Bytes as the language server menu shows them: "812.0 MB", "1.2 GB".
pub(crate) fn format_memory(bytes: u64) -> String {
    const MEGABYTE: f64 = 1024.0 * 1024.0;
    const GIGABYTE: f64 = 1024.0 * MEGABYTE;
    let bytes = bytes as f64;
    if bytes >= GIGABYTE {
        format!("{:.1} GB", bytes / GIGABYTE)
    } else {
        format!("{:.1} MB", bytes / MEGABYTE)
    }
}

fn what_happened(event: &ClangdMemoryEvent) -> String {
    match event {
        ClangdMemoryEvent::LimitExceeded {
            resident_bytes,
            limit_bytes,
            restarted,
            ..
        } => {
            let used = format_memory(*resident_bytes);
            let limit = format_memory(*limit_bytes);
            if *restarted {
                i18n::t!(
                    "clangd was using {used} of memory, over its limit of {limit}, and was restarted."
                )
            } else {
                i18n::t!(
                    "clangd is using {used} of memory, over its limit of {limit}. It was restarted less than 10 minutes ago, so it is left running."
                )
            }
        }
        ClangdMemoryEvent::HighMemory {
            resident_bytes,
            machine_bytes,
            ..
        } => {
            let used = format_memory(*resident_bytes);
            let total = format_memory(*machine_bytes);
            i18n::t!("clangd is using {used} of the machine's {total} of memory.")
        }
    }
}

fn show_notification(
    workspace: &mut Workspace,
    workspace_lsp_store: EntityId,
    event: &ClangdMemoryEvent,
    cx: &mut Context<Workspace>,
) {
    let (lsp_store, notification_id) = match event {
        ClangdMemoryEvent::LimitExceeded { lsp_store, .. } => (
            lsp_store,
            NotificationId::unique::<ClangdMemoryNotification>(),
        ),
        ClangdMemoryEvent::HighMemory { lsp_store, .. } => (
            lsp_store,
            NotificationId::unique::<ClangdHighMemoryNotification>(),
        ),
    };
    if *lsp_store != workspace_lsp_store {
        return;
    }
    let mut message = what_happened(event);
    // Light mode in the user's settings does nothing for a project whose own
    // settings choose full mode, so the button would do nothing either.
    let project_chooses_full = project_chooses_full_index(workspace, cx);
    let offer_light_mode = !project_chooses_full
        && ProjectSettings::get_global(cx).clangd.index_mode != ClangdIndexMode::Light;
    if offer_light_mode {
        message.push(' ');
        message.push_str(&i18n::t!(
            "Light mode saves the most memory by not indexing the whole project; references, renames and the call hierarchy then only cover the open files."
        ));
    }
    if project_chooses_full {
        message.push(' ');
        message.push_str(&i18n::t!(
            "This project's settings choose clangd's full mode, which your own settings do not change. To save memory with light mode, change `clangd.index_mode` in the project's settings."
        ));
    }
    let fs = workspace.app_state().fs.clone();
    workspace.show_notification(notification_id, cx, move |cx| {
        cx.new(|cx| {
            let notification = MessageNotification::new(message, cx);
            if project_chooses_full {
                notification
                    .primary_message(i18n::t!("Open Project Settings"))
                    .primary_on_click(|window, cx| {
                        window.dispatch_action(Box::new(zed_actions::OpenProjectSettings), cx);
                    })
            } else if offer_light_mode {
                let fs = fs.clone();
                notification
                    .primary_message(i18n::t!("Switch to Light Mode"))
                    .primary_on_click(move |_, cx| switch_to_light_mode(fs.clone(), cx))
            } else {
                notification
            }
        })
    });
}

/// The change of settings restarts clangd, here or on the remote host the
/// settings are sent to.
fn switch_to_light_mode(fs: Arc<dyn Fs>, cx: &App) {
    settings::update_settings_file(fs, cx, |settings, _| {
        settings.project.clangd.get_or_insert_default().index_mode = Some(ClangdIndexMode::Light);
    });
}

/// Whether a `.zed/settings.json` of the project sets `clangd.index_mode` to
/// full.
fn project_chooses_full_index(workspace: &Workspace, cx: &App) -> bool {
    let settings = cx.global::<SettingsStore>();
    workspace.project().read(cx).worktrees(cx).any(|worktree| {
        settings
            .local_settings(worktree.read(cx).id())
            .any(|(_, content)| {
                content.clangd.as_ref().and_then(|clangd| clangd.index_mode)
                    == Some(ClangdIndexMode::Full)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_shown_in_megabytes_below_a_gigabyte() {
        assert_eq!(format_memory(812 * 1024 * 1024), "812.0 MB");
        assert_eq!(format_memory(1024 * 1024 * 1024 - 1), "1024.0 MB");
        assert_eq!(format_memory(1024 * 1024 * 1024), "1.0 GB");
        assert_eq!(format_memory(0), "0.0 MB");
        assert_eq!(format_memory(1288 * 1024 * 1024), "1.3 GB");
    }

    #[gpui::test]
    async fn high_memory_offers_light_mode(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
            init(cx);
        });
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(util::path!("/project"), serde_json::json!({ "main.c": "" }))
            .await;
        let project =
            project::Project::test(fs, [std::path::Path::new(util::path!("/project"))], cx).await;
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store().entity_id());
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let emit = |lsp_store: EntityId, cx: &mut gpui::VisualTestContext| {
            let event = ClangdMemoryEvent::HighMemory {
                lsp_store,
                server_id: lsp::LanguageServerId(1),
                resident_bytes: 9 * 1024 * 1024 * 1024,
                machine_bytes: 32 * 1024 * 1024 * 1024,
            };
            assert_eq!(
                what_happened(&event),
                "clangd is using 9.0 GB of the machine's 32.0 GB of memory."
            );
            cx.update(|_, cx| {
                ClangdMemoryEvents::global(cx).update(cx, |_, cx| cx.emit(event));
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, _| workspace.notification_ids())
        };
        let other_store = cx.update(|_, cx| cx.new(|_| ()).entity_id());
        assert_eq!(emit(other_store, cx), []);
        assert_eq!(
            emit(lsp_store, cx),
            [NotificationId::unique::<ClangdHighMemoryNotification>()]
        );

        let settings_fs = workspace.read_with(cx, |workspace, _| workspace.app_state().fs.clone());
        cx.update(|_, cx| switch_to_light_mode(settings_fs.clone(), cx));
        cx.run_until_parked();
        let written = settings_fs
            .load(paths::settings_file())
            .await
            .expect("the user's settings are written");
        let written = settings::parse_json_with_comments::<serde_json::Value>(&written)
            .expect("valid settings");
        assert_eq!(written["clangd"]["index_mode"], "light");
    }
}
