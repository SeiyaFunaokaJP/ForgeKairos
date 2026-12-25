//! Tells the user that clangd went over `clangd.memory_limit_mb`, or that it
//! holds a large part of the machine's memory when no limit is set, and offers
//! the one change that saves the most: light mode.

use std::{cell::Cell, rc::Rc, sync::Arc};

use db::kvp::KeyValueStore;
use gpui::{App, AppContext as _, DismissEvent, EntityId};
use project::{
    Fs,
    lsp_store::clangd_memory::{ClangdMemoryEvent, ClangdMemoryEvents},
    project_settings::ProjectSettings,
};
use settings::{ClangdIndexMode, Settings as _, SettingsStore};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{
    Workspace,
    notifications::{NotificationId, simple_message_notification::MessageNotification},
};

struct ClangdMemoryNotification;

/// Apart from [`ClangdMemoryNotification`], so that hiding one for good does
/// not hide the other.
struct ClangdHighMemoryNotification;

/// The folders of the projects whose user turned down
/// [`ClangdHighMemoryNotification`], one row each.
const DECLINED_HIGH_MEMORY_NAMESPACE: &str = "declined-clangd-high-memory-notification";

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
    let is_high_memory = matches!(event, ClangdMemoryEvent::HighMemory { .. });
    if is_high_memory && high_memory_was_declined(workspace, cx) {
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
            "Light mode uses the least memory because clangd doesn't index the whole project. References, renames and the call hierarchy then cover only open files."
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
        let offer_taken = Rc::new(Cell::new(false));
        let notification = cx.new(|cx| {
            let mut notification = MessageNotification::new(message, cx);
            if is_high_memory {
                // Closing it dismisses it, which is what declines it.
                notification = notification
                    .show_suppress_button(false)
                    .secondary_message(i18n::t!("Don't Show Again"));
            }
            let offer_taken = offer_taken.clone();
            if project_chooses_full {
                notification
                    .primary_message(i18n::t!("Open Project Settings"))
                    .primary_on_click(move |window, cx| {
                        offer_taken.set(true);
                        window.dispatch_action(Box::new(zed_actions::OpenProjectSettings), cx);
                    })
            } else if offer_light_mode {
                let fs = fs.clone();
                notification
                    .primary_message(i18n::t!("Switch to Light Mode"))
                    .primary_on_click(move |_, cx| {
                        offer_taken.set(true);
                        switch_to_light_mode(fs.clone(), cx)
                    })
            } else {
                notification
            }
        });
        if is_high_memory {
            cx.subscribe(&notification, {
                let offer_taken = offer_taken.clone();
                move |workspace, _, _: &DismissEvent, cx| {
                    if !offer_taken.get() {
                        decline_high_memory(workspace, cx);
                    }
                }
            })
            .detach();
        }
        notification
    });
}

/// Whether the user turned the notification down in this project, now or in an
/// earlier session: full mode is their choice then.
fn high_memory_was_declined(workspace: &Workspace, cx: &App) -> bool {
    let store = KeyValueStore::global(cx);
    let declined = store.scoped(DECLINED_HIGH_MEMORY_NAMESPACE);
    project_folder_keys(workspace, cx)
        .iter()
        .any(|key| declined.read(key).log_err().flatten().is_some())
}

fn decline_high_memory(workspace: &Workspace, cx: &App) {
    let keys = project_folder_keys(workspace, cx);
    let store = KeyValueStore::global(cx);
    db::write_and_log(cx, move || async move {
        let declined = store.scoped(DECLINED_HIGH_MEMORY_NAMESPACE);
        for key in keys {
            declined.write(key, "1".to_string()).await?;
        }
        Ok(())
    });
}

/// What stands for each folder of the project in the database: the same path on
/// two hosts is two projects.
fn project_folder_keys(workspace: &Workspace, cx: &App) -> Vec<String> {
    let project = workspace.project().read(cx);
    let host = project
        .remote_connection_identity(cx)
        .map_or_else(|| "local".to_string(), |identity| format!("{identity:?}"));
    project
        .visible_worktrees(cx)
        .map(|worktree| format!("{host}\n{}", worktree.read(cx).abs_path().display()))
        .collect()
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
    use gpui::Entity;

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

    async fn open_project<'a>(
        paths: &[&str],
        cx: &'a mut gpui::TestAppContext,
    ) -> (Entity<Workspace>, &'a mut gpui::VisualTestContext) {
        let fs = project::FakeFs::new(cx.executor());
        for path in paths {
            fs.insert_tree(path, serde_json::json!({ "main.c": "" }))
                .await;
        }
        let project = project::Project::test(fs, paths.iter().map(std::path::Path::new), cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        (workspace, cx)
    }

    /// Reports a clangd of `workspace` and returns the notification of it, if
    /// it is shown.
    fn report(
        workspace: &Entity<Workspace>,
        high_memory: bool,
        cx: &mut gpui::VisualTestContext,
    ) -> Option<Entity<MessageNotification>> {
        let lsp_store = workspace.read_with(cx, |workspace, cx| {
            workspace.project().read(cx).lsp_store().entity_id()
        });
        let server_id = lsp::LanguageServerId(1);
        let event = if high_memory {
            ClangdMemoryEvent::HighMemory {
                lsp_store,
                server_id,
                resident_bytes: 9,
                machine_bytes: 32,
            }
        } else {
            ClangdMemoryEvent::LimitExceeded {
                lsp_store,
                server_id,
                resident_bytes: 9,
                limit_bytes: 8,
                restarted: true,
            }
        };
        cx.update(|_, cx| {
            ClangdMemoryEvents::global(cx).update(cx, |_, cx| cx.emit(event));
        });
        cx.run_until_parked();
        let expected_id = if high_memory {
            NotificationId::unique::<ClangdHighMemoryNotification>()
        } else {
            NotificationId::unique::<ClangdMemoryNotification>()
        };
        workspace.read_with(cx, |workspace, _| {
            workspace
                .notification_ids()
                .into_iter()
                .zip(workspace.notification_views())
                .find(|(id, _)| *id == expected_id)
                .and_then(|(_, view)| view.downcast().ok())
        })
    }

    fn close(notification: &Entity<MessageNotification>, cx: &mut gpui::VisualTestContext) {
        notification.update(cx, |notification, cx| notification.dismiss(cx));
        cx.run_until_parked();
    }

    fn init_test(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            workspace::AppState::test(cx);
            init(cx);
        });
    }

    #[gpui::test]
    async fn high_memory_stays_away_from_a_project_once_declined(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let declined = util::path!("/declined");
        let other = util::path!("/other");

        let (workspace, visual) = open_project(&[declined], cx).await;
        let first = report(&workspace, true, visual).expect("shown the first time");
        assert!(
            report(&workspace, true, visual).is_some(),
            "being replaced by a newer one does not decline it"
        );
        drop(first);
        let shown = report(&workspace, true, visual).expect("not declined yet");
        close(&shown, visual);
        assert!(report(&workspace, true, visual).is_none());
        let limit = report(&workspace, false, visual)
            .expect("the limit the user set is another notification");
        close(&limit, visual);

        // The project opened again, as in a later session, and with a folder
        // more.
        let (workspace, visual) = open_project(&[declined], cx).await;
        assert!(report(&workspace, true, visual).is_none());
        let (workspace, visual) = open_project(&[other, declined], cx).await;
        assert!(report(&workspace, true, visual).is_none());

        let (workspace, visual) = open_project(&[other], cx).await;
        assert!(
            report(&workspace, true, visual).is_some(),
            "another project has not declined it"
        );
    }

    #[gpui::test]
    async fn closing_the_limit_notification_declines_nothing(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let (workspace, cx) = open_project(&[util::path!("/project")], cx).await;
        let limit = report(&workspace, false, cx).expect("shown");
        close(&limit, cx);
        assert!(report(&workspace, false, cx).is_some());
        assert!(report(&workspace, true, cx).is_some());
    }

    #[gpui::test]
    async fn the_buttons_of_the_high_memory_notification(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        // The buttons have nothing to find them by, so the row below the close
        // button is clicked from one end until one of them answers.
        let click_from =
            |leftmost: bool, workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext| {
                cx.run_until_parked();
                let close = cx
                    .debug_bounds("ICON-Close")
                    .expect("the close button")
                    .center();
                for row in (2..40).rev() {
                    for column in 0..45 {
                        let column = if leftmost { 45 - column } else { column };
                        let position = gpui::point(
                            close.x - gpui::px(10. * column as f32),
                            close.y + gpui::px(8. * row as f32),
                        );
                        cx.simulate_click(position, gpui::Modifiers::none());
                        cx.run_until_parked();
                        if workspace
                            .read_with(cx, |workspace, _| workspace.notification_views().is_empty())
                        {
                            return;
                        }
                    }
                }
                panic!("no button found");
            };

        let (workspace, visual) = open_project(&[util::path!("/taken")], cx).await;
        report(&workspace, true, visual).expect("shown");
        click_from(true, &workspace, visual);
        let settings_fs =
            workspace.read_with(visual, |workspace, _| workspace.app_state().fs.clone());
        let written = settings_fs
            .load(paths::settings_file())
            .await
            .expect("the user's settings are written");
        assert!(written.contains("\"light\""), "{written}");
        assert!(
            report(&workspace, true, visual).is_some(),
            "taking the offer does not decline it, should full mode come back"
        );

        let (workspace, visual) = open_project(&[util::path!("/declined")], cx).await;
        report(&workspace, true, visual).expect("shown");
        let settings_fs =
            workspace.read_with(visual, |workspace, _| workspace.app_state().fs.clone());
        let before = settings_fs.load(paths::settings_file()).await.ok();
        click_from(false, &workspace, visual);
        assert_eq!(
            settings_fs.load(paths::settings_file()).await.ok(),
            before,
            "this is not the button that switches"
        );
        assert!(report(&workspace, true, visual).is_none());
    }
}
