use std::{
    path::PathBuf,
    sync::{Arc, atomic},
};

use futures::channel::oneshot;
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{
    AppContext, BorrowAppContext, Entity, KeyBinding, PathPromptOptions, TestAppContext,
    VisualTestContext,
};
use picker::{Picker, PickerDelegate};
use project::{DirectoryLister, DisableAiSettings, Project};
use serde_json::json;
use settings::{Settings, SettingsStore};
use util::{path, paths::PathStyle};
use workspace::{
    AppState, MultiWorkspace, OpenOptions, OpenPathPromptMode, Workspace, item::test::TestItem,
    prompt_for_open_path_and_open,
};

use crate::{CandidateInfo, DirectoryState, OpenPathDelegate, OpenPathPrompt};

#[gpui::test]
async fn test_open_path_prompt(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                ".a1": ".A1",
                ".b1": ".B1",
                "a1": "A1",
                "a2": "A2",
                "a3": "A3",
                "dir1": {},
                "dir2": {
                    "c": "C",
                    "d1": "D1",
                    "d2": "D2",
                    "d3": "D3",
                    "dir3": {},
                    "dir4": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, cx) = build_open_path_prompt(project, false, false, cx);

    insert_query(path!("sadjaoislkdjasldj"), &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), Vec::<String>::new());

    let query = path!("/root");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["root"]);

    #[cfg(not(windows))]
    let (expected_separator, expected_parent) = ("./", "../");
    #[cfg(windows)]
    let (expected_separator, expected_parent) = (".\\", "..\\");

    // If the query ends with a slash, the picker should show the contents of the directory and not show any of the hidden entries.
    // The `..` row is offered by the prompt itself: a directory listing never
    // contains one, so without it there is no way out of the directory the
    // prompt opened in short of retyping the whole path.
    let query = path!("/root/");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![
            expected_separator,
            expected_parent,
            "dir1",
            "dir2",
            "a1",
            "a2",
            "a3"
        ]
    );

    // Show candidates for the query "a".
    let query = path!("/root/a");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec!["a1", "a2", "a3"]
    );

    // Show candidates for the query "d".
    let query = path!("/root/d");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir1", "dir2"]);

    let query = path!("/root/dir2");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir2"]);

    let query = path!("/root/dir2/");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![
            expected_separator,
            expected_parent,
            "dir3",
            "dir4",
            "c",
            "d1",
            "d2",
            "d3"
        ]
    );

    // Show candidates for the query "d".
    let query = path!("/root/dir2/d");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec!["dir3", "dir4", "d1", "d2", "d3"]
    );

    let query = path!("/root/dir2/di");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir3", "dir4"]);

    // With hidden entries off, the only thing "." matches is the way up.
    let query = path!("/root/.");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec![expected_parent]);

    // Typing `..` reaches the parent row, which is how the prompt is walked up
    // from the keyboard.
    let query = path!("/root/..");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec![expected_parent]);

    // Don't show any candidates for the query ".a".
    let query = path!("/root/.a");
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), Vec::<String>::new());

    // Show candidates for the query "./".
    // Should show current directory and contents.
    let query = path!("/root/./");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![
            expected_separator,
            expected_parent,
            "dir1",
            "dir2",
            "a1",
            "a2",
            "a3"
        ]
    );

    // Show candidates for the query "../". Show parent contents.
    let query = path!("/root/dir1/../");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![
            expected_separator,
            expected_parent,
            "dir1",
            "dir2",
            "a1",
            "a2",
            "a3"
        ]
    );

    // The root has nothing above it to offer.
    let query = path!("/");
    insert_query(query, &picker, cx).await;
    assert!(
        !collect_match_candidates(&picker, cx).contains(&expected_parent.to_string()),
        "the root must not offer a parent row"
    );
}

#[gpui::test]
async fn test_open_path_prompt_completion(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": "A",
                "dir1": {},
                "dir2": {
                    "c": "C",
                    "d": "D",
                    "dir3": {},
                    "dir4": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, cx) = build_open_path_prompt(project, false, false, cx);

    // Confirm completion for the query "/root", since it's a directory, it should add a trailing slash.
    let query = path!("/root");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 0, &picker, cx).unwrap(),
        path!("/root/")
    );

    // Confirm completion for the query "/root/", selecting the first candidate "dir1", since it's a directory, it should add a trailing slash.
    let query = path!("/root/");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 0, &picker, cx),
        None,
        "First entry is `./` and when we confirm completion, it is tabbed below"
    );
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        path!("/"),
        "Second entry is `..`, which completes to the parent directory"
    );
    assert_eq!(
        confirm_completion(query, 2, &picker, cx).unwrap(),
        path!("/root/dir1/"),
        "Third entry is the first directory"
    );

    // Confirm completion for the query "/root/", selecting the candidate "a", since it's a file, it should not add a trailing slash.
    let query = path!("/root/");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 4, &picker, cx).unwrap(),
        path!("/root/a")
    );

    let query = path!("/root/a");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 0, &picker, cx).unwrap(),
        path!("/root/a")
    );

    let query = path!("/root/d");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        path!("/root/dir2/")
    );

    let query = path!("/root/dir2");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 0, &picker, cx).unwrap(),
        path!("/root/dir2/")
    );

    let query = path!("/root/dir2/");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        path!("/root/"),
        "`..` completes to the parent, not to a child of the current directory"
    );
    assert_eq!(
        confirm_completion(query, 2, &picker, cx).unwrap(),
        path!("/root/dir2/dir3/")
    );

    let query = path!("/root/dir2/");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 4, &picker, cx).unwrap(),
        path!("/root/dir2/c")
    );

    let query = path!("/root/dir2/d");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 0, &picker, cx).unwrap(),
        path!("/root/dir2/dir3/")
    );

    let query = path!("/root/dir2/d");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        path!("/root/dir2/dir4/")
    );

    let query = path!("/root/dir2/di");
    insert_query(query, &picker, cx).await;
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        path!("/root/dir2/dir4/")
    );
}

#[gpui::test]
#[cfg_attr(not(target_os = "windows"), ignore)]
async fn test_open_path_prompt_on_windows(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": "A",
                "dir1": {},
                "dir2": {}
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, cx) = build_open_path_prompt(project, false, false, cx);

    // Support both forward and backward slashes.
    let query = "C:/root/";
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![".\\", "..\\", "dir1", "dir2", "a"]
    );
    assert_eq!(
        confirm_completion(query, 0, &picker, cx),
        None,
        "First entry is `.\\` and when we confirm completion, it is tabbed below"
    );
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        "C:\\",
        "Second entry is `..`, which completes to the parent directory"
    );
    assert_eq!(
        confirm_completion(query, 2, &picker, cx).unwrap(),
        "C:/root/dir1\\",
        "Third entry is the first directory"
    );

    let query = "C:\\root/";
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![".\\", "..\\", "dir1", "dir2", "a"]
    );
    assert_eq!(
        confirm_completion(query, 2, &picker, cx).unwrap(),
        "C:\\root/dir1\\"
    );

    let query = "C:\\root\\";
    insert_query(query, &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![".\\", "..\\", "dir1", "dir2", "a"]
    );
    assert_eq!(
        confirm_completion(query, 2, &picker, cx).unwrap(),
        "C:\\root\\dir1\\"
    );

    // Confirm completion for the query "C:/root/d", selecting the second candidate "dir2", since it's a directory, it should add a trailing slash.
    let query = "C:/root/d";
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir1", "dir2"]);
    assert_eq!(
        confirm_completion(query, 1, &picker, cx).unwrap(),
        "C:/root/dir2\\"
    );

    let query = "C:\\root/d";
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir1", "dir2"]);
    assert_eq!(
        confirm_completion(query, 0, &picker, cx).unwrap(),
        "C:\\root/dir1\\"
    );

    let query = "C:\\root\\d";
    insert_query(query, &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir1", "dir2"]);
    assert_eq!(
        confirm_completion(query, 0, &picker, cx).unwrap(),
        "C:\\root\\dir1\\"
    );
}

#[gpui::test]
async fn test_new_path_prompt(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a1": "A1",
                "a2": "A2",
                "a3": "A3",
                "dir1": {},
                "dir2": {
                    "c": "C",
                    "d1": "D1",
                    "d2": "D2",
                    "d3": "D3",
                    "dir3": {},
                    "dir4": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, cx) = build_open_path_prompt(project, true, false, cx);

    insert_query(path!("/root"), &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["root"]);

    insert_query(path!("/root/d"), &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec!["d", "dir1", "dir2"]
    );

    insert_query(path!("/root/dir1"), &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir1"]);

    insert_query(path!("/root/dir12"), &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir12"]);

    insert_query(path!("/root/dir1"), &picker, cx).await;
    assert_eq!(collect_match_candidates(&picker, cx), vec!["dir1"]);
}

#[gpui::test]
async fn test_create_confirmation_keeps_the_checked_destination(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({}))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, cx) = build_open_path_prompt(project, true, false, cx);
    picker.update_in(cx, |picker, _, _| {
        picker.delegate.path_style = util::paths::PathStyle::Windows;
    });

    for query in [
        r"\\?\C:\root\victim.txt\.",
        r"\\?\C:\root\dir\..",
        r"\\?\C:\root\test/file",
        r"\\?\C:\root\test/\file",
        r"C:\base\C:victim.txt",
    ] {
        insert_query(query, &picker, cx).await;

        let (tx, receiver) = futures::channel::oneshot::channel();
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.on_confirm = Some(Box::new(move |result| {
                tx.send(result.map(|result| result.paths)).ok();
            }));
            picker.delegate.confirm(false, window, cx);
        });

        assert_eq!(
            receiver.await.unwrap(),
            Some(vec![std::path::PathBuf::from(query)]),
            "{query}"
        );
    }
}

#[gpui::test]
async fn test_create_confirmation_of_relative_query_against_verbatim_base(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({}))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, cx) = build_open_path_prompt(project, true, false, cx);
    picker.update_in(cx, |picker, _, _| {
        picker.delegate.path_style = util::paths::PathStyle::Windows;
        picker.delegate.relative_to = PathBuf::from(r"\\?\C:\root");
    });

    insert_query(r".\nested\new.txt", &picker, cx).await;

    let (tx, receiver) = futures::channel::oneshot::channel();
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.on_confirm = Some(Box::new(move |result| {
            tx.send(result.map(|result| result.paths)).ok();
        }));
        picker.delegate.confirm(false, window, cx);
    });

    assert_eq!(
        receiver.await.unwrap(),
        Some(vec![PathBuf::from(r"\\?\C:\root\nested\new.txt")]),
    );
}

#[gpui::test]
async fn test_open_path_prompt_panics_with_stale_highlight_positions(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({}))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, cx) = build_open_path_prompt(project, false, false, cx);

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.prompt_root = "/".to_string();
        picker.delegate.directory_state = DirectoryState::List {
            parent_path: picker.delegate.prompt_root.clone(),
            entries: vec![CandidateInfo {
                path: Arc::new(StringMatchCandidate::new(0, "éclair")),
                is_dir: false,
            }],
            error: None,
        };
        picker.delegate.string_matches = vec![StringMatch {
            candidate_id: 0,
            score: 0.0,
            positions: vec![1],
            string: "ab".to_string(),
        }];

        picker.delegate.render_match(0, false, window, cx);
    });
}

#[gpui::test]
async fn test_open_path_prompt_with_show_hidden(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "directory_1": {},
                "directory_2": {},
                ".hidden": {}
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;

    let (picker, cx) = build_open_path_prompt(project, false, true, cx);

    #[cfg(not(windows))]
    let (expected_separator, expected_parent) = ("./", "../");
    #[cfg(windows)]
    let (expected_separator, expected_parent) = (".\\", "..\\");

    insert_query(path!("/root/"), &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![
            expected_separator,
            expected_parent,
            ".hidden",
            "directory_1",
            "directory_2"
        ]
    );

    insert_query(path!("/root/."), &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![".hidden", expected_parent]
    );
}

/// Confirming the `..` row has to browse upwards. Sending `<dir>/..` back as the
/// chosen path instead would open a worktree at an un-normalized path, and would
/// close the prompt when the user meant to keep looking.
#[gpui::test]
async fn test_confirming_the_parent_row_navigates_up(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "dir1": {
                    "dir2": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, cx) = build_open_path_prompt(project, false, false, cx);

    insert_query(path!("/root/dir1/"), &picker, cx).await;
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.set_selected_index(1, window, cx);
        picker.delegate.confirm(false, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        picker.read_with(cx, |picker, cx| picker.query(cx)),
        path!("/root/"),
        "confirming `..` moves the prompt to the parent directory"
    );
    assert!(
        collect_match_candidates(&picker, cx).contains(&"dir1".to_string()),
        "the parent's contents are listed after navigating up"
    );
}

/// Confirming a folder has to browse into it. Handing it back as the chosen
/// path instead makes the prompt useless for reaching anything below the
/// directory it opened in: every folder on the way down would close the prompt.
#[gpui::test]
async fn test_confirming_a_directory_browses_into_it(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "dir1": {
                    "dir2": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, mut receiver, cx) =
        build_open_path_prompt_with_receiver(project, false, false, cx);

    insert_query(path!("/root/"), &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx)
            .get(2)
            .map(String::as_str),
        Some("dir1"),
        "the third row is the first real entry, after `./` and `../`"
    );
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.set_selected_index(2, window, cx);
        picker.delegate.confirm(false, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        picker.read_with(cx, |picker, cx| picker.query(cx)),
        path!("/root/dir1/"),
        "confirming a folder lists its contents instead of picking it"
    );
    assert!(
        collect_match_candidates(&picker, cx).contains(&"dir2".to_string()),
        "the folder's contents are listed after browsing into it"
    );
    assert_eq!(
        receiver.try_recv().ok().flatten(),
        None,
        "browsing must not answer the prompt"
    );
}

/// `menu::SecondaryConfirm` (`ctrl-enter`) is how the highlighted folder is
/// chosen, now that plain confirm browses into it.
#[gpui::test]
async fn test_secondary_confirm_picks_the_selected_directory(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "dir1": {
                    "dir2": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, receiver, cx) = build_open_path_prompt_with_receiver(project, false, false, cx);

    insert_query(path!("/root/"), &picker, cx).await;
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.set_selected_index(2, window, cx);
        picker.delegate.confirm(true, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        receiver.await.ok().flatten(),
        Some(vec![PathBuf::from(path!("/root/dir1"))]),
        "ctrl-enter picks the highlighted folder"
    );
}

/// The `./` row stands for the directory being listed, so it must hand back that
/// directory itself — not `<dir>/./`, which would become the worktree's path.
#[gpui::test]
async fn test_confirming_the_current_dir_row_picks_the_listed_directory(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "dir1": {
                    "dir2": {}
                }
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, receiver, cx) = build_open_path_prompt_with_receiver(project, false, false, cx);

    insert_query(path!("/root/dir1/"), &picker, cx).await;
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.set_selected_index(0, window, cx);
        picker.delegate.confirm(false, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        receiver.await.ok().flatten(),
        Some(vec![PathBuf::from(path!("/root/dir1"))]),
        "confirming `./` picks the directory whose contents are listed"
    );
}

/// Files still open on confirm; only folders browse.
#[gpui::test]
async fn test_confirming_a_file_still_picks_it(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a1": "A1",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, receiver, cx) = build_open_path_prompt_with_receiver(project, false, false, cx);

    insert_query(path!("/root/a1"), &picker, cx).await;
    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.set_selected_index(0, window, cx);
        picker.delegate.confirm(false, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        receiver.await.ok().flatten(),
        Some(vec![PathBuf::from(path!("/root/a1"))]),
    );
}

#[gpui::test]
async fn test_dismiss_cancels_in_flight_match(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a1": "A1",
                "a2": "A2",
                "a3": "A3",
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (picker, cx) = build_open_path_prompt(project, false, false, cx);

    insert_query(path!("/root/a"), &picker, cx).await;

    let cancel_flag = picker.read_with(cx, |picker, _| picker.delegate.cancel_flag.clone());
    assert!(
        !cancel_flag.load(atomic::Ordering::Acquire),
        "cancel flag should be clear while the prompt is active"
    );

    picker.update_in(cx, |picker, window, cx| {
        picker.delegate.dismissed(window, cx);
    });

    assert!(
        cancel_flag.load(atomic::Ordering::Acquire),
        "dismissing the prompt must cancel the in-flight fuzzy match"
    );
}

/// The in-app new-path prompt opens where its caller asks, e.g. in the folder a
/// patch file is created from, rather than always in the first worktree.
#[gpui::test]
async fn test_new_path_prompt_opens_in_the_requested_directory(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.use_system_path_prompts = Some(false);
            });
        });
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({ "dir1": { "a": "A" } }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        OpenPathPrompt::register_new_path(workspace, Some(window), cx);
    });

    let cases = [
        (
            Some(PathBuf::from(path!("/root/dir1"))),
            path!("/root/dir1/new.patch"),
        ),
        // A directory that already ends in a separator does not get a second one.
        (
            Some(PathBuf::from(path!("/root/dir1/"))),
            path!("/root/dir1/new.patch"),
        ),
        // Without a directory the prompt still opens in the first worktree.
        (None, path!("/root/new.patch")),
    ];
    for (start_directory, expected_query) in cases {
        let _receiver = workspace.update_in(cx, |workspace, window, cx| {
            workspace.prompt_for_new_path_in_directory(
                project::DirectoryLister::Project(project.clone()),
                start_directory.clone(),
                Some("new.patch".to_string()),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        let query = workspace.update_in(cx, |workspace, window, cx| {
            let query = workspace
                .active_modal::<Picker<OpenPathDelegate>>(cx)
                .expect("the in-app prompt should be open")
                .read(cx)
                .query(cx);
            workspace.hide_modal(window, cx);
            query
        });
        assert_eq!(query, expected_query, "start directory {start_directory:?}");
    }
}

#[gpui::test]
async fn test_open_path_prompt_initial_query_for_file_and_directory_roots(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/"),
            json!({ "root": { "first.txt": "" }, "root-file.txt": "" }),
        )
        .await;

    for (root, expected_query) in [
        (path!("/root/first.txt"), path!("/root/")),
        (path!("/root"), path!("/root/")),
        (path!("/root-file.txt"), path!("/")),
        (path!("/"), path!("/")),
    ] {
        let project = Project::test(app_state.fs.clone(), [root.as_ref()], cx).await;
        assert_eq!(
            cx.update(|cx| DirectoryLister::Project(project).default_query(cx)),
            expected_query
        );
    }
}

#[gpui::test]
async fn test_open_file_selections_preserve_workspace_and_dirty_items(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/"),
            json!({
                "root": {
                    "first.txt": "first",
                    "second.txt": "second",
                    "third.txt": "third",
                },
                "outside.txt": "outside",
            }),
        )
        .await;
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.workspace.use_system_path_prompts = Some(true);
        });
    });

    for (root, disable_ai) in [
        (path!("/root/first.txt"), false),
        (path!("/root/first.txt"), true),
        (path!("/root"), false),
        (path!("/root"), true),
    ] {
        cx.update(|cx| DisableAiSettings::override_global(DisableAiSettings { disable_ai }, cx));
        let project = Project::test(app_state.fs.clone(), [root.as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |multi_workspace, cx| {
            assert_eq!(multi_workspace.multi_workspace_enabled(cx), !disable_ai);
            multi_workspace.workspace().clone()
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(
                    PathBuf::from(path!("/root/first.txt")),
                    OpenOptions::default(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        let dirty_item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(dirty_item.clone()), None, true, window, cx);
        });
        let window_count = cx.update(|_, cx| cx.windows().len());
        let mut expected_paths = vec![PathBuf::from(path!("/root/first.txt"))];

        for selected_paths in [
            vec![PathBuf::from(path!("/root/second.txt"))],
            vec![
                PathBuf::from(path!("/root/third.txt")),
                PathBuf::from(path!("/outside.txt")),
            ],
        ] {
            expected_paths.extend(selected_paths.iter().cloned());
            expected_paths.sort();
            prompt_and_select_paths(&workspace, selected_paths, false, cx);

            assert!(!cx.has_pending_prompt());
            assert_eq!(cx.update(|_, cx| cx.windows().len()), window_count);
            multi_workspace.read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &workspace);
                assert_eq!(multi_workspace.workspaces().count(), 1);
            });
            workspace.read_with(cx, |workspace, cx| {
                let mut paths = workspace.open_item_abs_paths(cx);
                paths.sort();
                assert_eq!(paths, expected_paths);
                assert_eq!(
                    workspace.root_paths(cx),
                    vec![Arc::<std::path::Path>::from(PathBuf::from(root))]
                );

                assert_eq!(
                    workspace.items_of_type::<TestItem>(cx).collect::<Vec<_>>(),
                    vec![dirty_item.clone()]
                );
                assert!(dirty_item.read(cx).is_dirty);
            });
        }
    }
}

#[gpui::test]
async fn test_open_project_stays_in_window(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/"),
            json!({ "root": { "file.txt": "" }, "other": {} }),
        )
        .await;
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.workspace.use_system_path_prompts = Some(true);
        });
    });

    for (mut paths, disable_ai) in [
        (vec![PathBuf::from(path!("/other"))], false),
        (
            vec![
                PathBuf::from(path!("/other")),
                PathBuf::from(path!("/root/file.txt")),
            ],
            false,
        ),
        (vec![PathBuf::from(path!("/other"))], true),
    ] {
        cx.update(|cx| DisableAiSettings::override_global(DisableAiSettings { disable_ai }, cx));
        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let window_count = cx.update(|_, cx| cx.windows().len());
        prompt_and_select_paths(&workspace, paths.clone(), false, cx);
        assert_eq!(cx.update(|_, cx| cx.windows().len()), window_count);
        let opened_workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        assert_ne!(opened_workspace, workspace);
        paths.sort();
        opened_workspace.read_with(cx, |workspace, cx| {
            let mut roots = workspace
                .root_paths(cx)
                .iter()
                .map(|path| path.to_path_buf())
                .collect::<Vec<_>>();
            roots.sort();
            assert_eq!(roots, paths);
        });
        prompt_and_select_paths(&opened_workspace, paths, false, cx);
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &opened_workspace);
        });
        if disable_ai {
            prompt_and_select_paths(
                &opened_workspace,
                vec![
                    PathBuf::from(path!("/other")),
                    PathBuf::from(path!("/root/file.txt")),
                ],
                false,
                cx,
            );
            multi_workspace.read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &opened_workspace);
            });
        }
    }
}

#[gpui::test]
async fn test_open_path_prompt_window_choices(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.bind_keys([
            KeyBinding::new("enter", menu::Confirm, None),
            KeyBinding::new("ctrl-enter", menu::SecondaryConfirm, None),
            KeyBinding::new("escape", menu::Cancel, None),
        ])
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({ "file.txt": "" }))
        .await;
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        OpenPathPrompt::register(workspace, Some(window), cx)
    });
    let mut expected_paths = Vec::new();

    for (system_prompt, default_new_window, key, new_window) in [
        // Secondary confirm picks the highlighted folder in this prompt, so it
        // does not also flip the window the way it does upstream.
        (false, false, "ctrl-enter", false),
        (false, false, "enter", false),
        (false, true, "enter", true),
        (false, true, "ctrl-enter", true),
        (false, false, "escape", false),
        (true, false, "enter", false),
        (true, true, "enter", true),
        (true, false, "escape", false),
    ] {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.use_system_path_prompts = Some(system_prompt)
            });
        });
        let window_count = cx.update(|_, cx| cx.windows().len());
        open_path_prompt(&workspace, default_new_window, cx);
        if system_prompt {
            cx.simulate_path_prompt_response(|options| {
                assert_eq!(
                    options.prompt.as_deref(),
                    Some(if default_new_window {
                        "Open in New Window"
                    } else {
                        "Open in This Window"
                    })
                );
                (key != "escape").then(|| vec![PathBuf::from(path!("/root/file.txt"))])
            });
        } else {
            let picker = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<Picker<OpenPathDelegate>>(cx)
                    .unwrap()
            });
            picker.update_in(cx, |picker, window, cx| {
                picker.set_query(path!("/root/file.txt"), window, cx);
            });
            cx.simulate_keystrokes(key);
        }
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, cx| cx.windows().len()),
            window_count + usize::from(new_window)
        );
        multi_workspace.read_with(cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &workspace)
        });
        if key != "escape" && !new_window {
            expected_paths = vec![PathBuf::from(path!("/root/file.txt"))];
        }
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.open_item_abs_paths(cx), expected_paths);
            assert!(
                workspace
                    .active_modal::<Picker<OpenPathDelegate>>(cx)
                    .is_none()
            );
        });
    }
}

fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
    cx.update(|cx| {
        let state = AppState::test(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);

        editor::init(cx);
        state
    })
}

fn build_open_path_prompt(
    project: Entity<Project>,
    creating_path: bool,
    show_hidden: bool,
    cx: &mut TestAppContext,
) -> (Entity<Picker<OpenPathDelegate>>, &mut VisualTestContext) {
    let (picker, _receiver, cx) =
        build_open_path_prompt_with_receiver(project, creating_path, show_hidden, cx);
    (picker, cx)
}

fn build_open_path_prompt_with_receiver(
    project: Entity<Project>,
    creating_path: bool,
    show_hidden: bool,
    cx: &mut TestAppContext,
) -> (
    Entity<Picker<OpenPathDelegate>>,
    oneshot::Receiver<Option<Vec<PathBuf>>>,
    &mut VisualTestContext,
) {
    let (tx, receiver) = futures::channel::oneshot::channel();
    let lister = project::DirectoryLister::Project(project.clone());

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    (
        workspace.update_in(cx, |workspace, window, cx| {
            let relative_to = OpenPathPrompt::relative_to(workspace, &lister, creating_path, cx);
            let delegate =
                OpenPathDelegate::new(tx, lister.clone(), creating_path, relative_to.directory, cx);
            let delegate = if show_hidden {
                delegate.show_hidden()
            } else {
                delegate
            };
            cx.new(|cx| {
                let picker = Picker::uniform_list(delegate, window, cx).embedded();
                let query = lister.default_query(cx);
                picker.set_query(&query, window, cx);
                picker
            })
        }),
        receiver,
        cx,
    )
}

async fn insert_query(
    query: &str,
    picker: &Entity<Picker<OpenPathDelegate>>,
    cx: &mut VisualTestContext,
) {
    picker
        .update_in(cx, |f, window, cx| {
            f.delegate.update_matches(query.to_string(), window, cx)
        })
        .await;
}

fn confirm_completion(
    query: &str,
    select: usize,
    picker: &Entity<Picker<OpenPathDelegate>>,
    cx: &mut VisualTestContext,
) -> Option<String> {
    picker.update_in(cx, |f, window, cx| {
        if f.delegate.selected_index() != select {
            f.delegate.set_selected_index(select, window, cx);
        }
        f.delegate.confirm_completion(query.to_string(), window, cx)
    })
}

fn collect_match_candidates(
    picker: &Entity<Picker<OpenPathDelegate>>,
    cx: &mut VisualTestContext,
) -> Vec<String> {
    picker.update(cx, |f, _| f.delegate.collect_match_candidates())
}

fn prompt_and_select_paths(
    workspace: &Entity<Workspace>,
    paths: Vec<PathBuf>,
    create_new_window: bool,
    cx: &mut VisualTestContext,
) {
    open_path_prompt(workspace, create_new_window, cx);
    cx.simulate_path_prompt_response(|_| Some(paths));
    cx.run_until_parked();
}

fn open_path_prompt(
    workspace: &Entity<Workspace>,
    create_new_window: bool,
    cx: &mut VisualTestContext,
) {
    workspace.update_in(cx, |workspace, window, cx| {
        let app_state = workspace.app_state().clone();
        prompt_for_open_path_and_open(
            workspace,
            app_state,
            PathPromptOptions {
                files: true,
                directories: true,
                multiple: true,
                prompt: None,
                starting_directory: None,
            },
            if create_new_window {
                OpenPathPromptMode::NewWindow
            } else {
                OpenPathPromptMode::CurrentWindow
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn test_open_path_prompt_relative_to(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "file_in_root": "Content",
                "subdir": {
                    "file_in_subdir": "Content",
                }
            }),
        )
        .await;
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.workspace.use_system_path_prompts = Some(false);
        });
    });

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        OpenPathPrompt::register(workspace, Some(window), cx)
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/root/subdir/file_in_subdir")),
                OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .unwrap();

    open_path_prompt(&workspace, false, cx);
    let picker = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_modal::<Picker<OpenPathDelegate>>(cx)
            .unwrap()
    });

    #[cfg(not(windows))]
    let expected_separator = "./";
    #[cfg(windows)]
    let expected_separator = ".\\";
    // The fork's row for the folder above the listed one (open_path_prompt.rs,
    // `has_parent_entry`).
    #[cfg(not(windows))]
    let expected_parent = "../";
    #[cfg(windows)]
    let expected_parent = "..\\";

    insert_query("./", &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![expected_separator, expected_parent, "file_in_subdir"]
    );

    insert_query("../", &picker, cx).await;
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![
            expected_separator,
            expected_parent,
            "subdir",
            "file_in_root"
        ]
    );
}

#[gpui::test]
async fn test_open_path_prompt_relative_to_file_root(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/repro"),
            json!({
                "a.txt": "Content",
                "b.txt": "Content",
            }),
        )
        .await;

    // `missing.txt` is a file-backed root that has not been saved yet, so its
    // worktree has no root entry.
    for root in [path!("/repro/a.txt"), path!("/repro/missing.txt")] {
        let project = Project::test(app_state.fs.clone(), [root.as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        for creating_path in [false, true] {
            let relative_to = workspace.read_with(cx, |workspace, cx| {
                let lister = project::DirectoryLister::Project(workspace.project().clone());
                OpenPathPrompt::relative_to(workspace, &lister, creating_path, cx)
            });
            assert!(relative_to.unresolved_root.is_none());
            assert_eq!(
                relative_to.directory,
                std::path::PathBuf::from(path!("/repro")),
                "root: {root}, creating_path: {creating_path}"
            );
        }
    }
}

#[gpui::test]
async fn test_relative_base_for_remote_root_before_and_after_initialization(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let worktree = cx.update(|cx| {
        project::Worktree::remote(
            1,
            clock::ReplicaId::new(1),
            rpc::proto::WorktreeMetadata {
                id: 1,
                root_name: "project".to_string(),
                visible: true,
                abs_path: "/srv/project".to_string(),
                root_repo_common_dir: None,
                root_repo_is_linked_worktree: false,
            },
            rpc::AnyProtoClient::new(rpc::NoopProtoClient::new()),
            PathStyle::Unix,
            cx,
        )
    });

    // Until the first update arrives, the root has no entries, so whether it is a single file
    // is not known yet.
    worktree.read_with(cx, |worktree, _| {
        assert_eq!(
            OpenPathPrompt::root_directory(worktree, PathStyle::Unix),
            None
        );
    });

    // A root still missing once the worktree is initialized is a file not saved yet.
    worktree.update(cx, |worktree, _| {
        worktree
            .as_remote()
            .unwrap()
            .update_from_remote(rpc::proto::UpdateWorktree {
                project_id: 1,
                worktree_id: 1,
                abs_path: "/srv/project".to_string(),
                root_name: "project".to_string(),
                updated_entries: Vec::new(),
                removed_entries: Vec::new(),
                scan_id: 1,
                is_last_update: true,
                updated_repositories: Vec::new(),
                removed_repositories: Vec::new(),
                root_repo_common_dir: None,
                root_repo_is_linked_worktree: false,
            });
    });
    cx.run_until_parked();
    worktree.read_with(cx, |worktree, _| {
        assert_eq!(
            OpenPathPrompt::root_directory(worktree, PathStyle::Unix),
            Some(PathBuf::from("/srv"))
        );
    });
}

#[gpui::test]
async fn test_relative_base_follows_remote_file_root_once_initialized(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/srv/repro"),
            json!({
                "a.txt": "Content",
                "b.txt": "Content",
            }),
        )
        .await;
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let root = cx.update(|cx| {
        project::Worktree::remote(
            1,
            clock::ReplicaId::new(1),
            rpc::proto::WorktreeMetadata {
                id: 1,
                root_name: "a.txt".to_string(),
                visible: true,
                abs_path: path!("/srv/repro/a.txt").to_string(),
                root_repo_common_dir: None,
                root_repo_is_linked_worktree: false,
            },
            rpc::AnyProtoClient::new(rpc::NoopProtoClient::new()),
            PathStyle::local(),
            cx,
        )
    });

    // Before its first update, the root is assumed to be a directory, as most roots are.
    let relative_to = root.read_with(cx, |root, _| {
        assert_eq!(
            OpenPathPrompt::root_directory(root, PathStyle::local()),
            None
        );
        root.abs_path().to_path_buf()
    });

    let (tx, _) = futures::channel::oneshot::channel();
    let lister = DirectoryLister::Local(project, app_state.fs.clone());
    let delegate = cx.update(|cx| OpenPathDelegate::new(tx, lister, false, relative_to, cx));
    let window = cx.add_window(|window, cx| {
        let mut picker = Picker::uniform_list(delegate, window, cx).embedded();
        OpenPathDelegate::track_unresolved_root(&mut picker, root.clone(), window, cx);
        picker.set_query("./", window, cx);
        picker
    });
    let picker = window.root(cx).unwrap();
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    assert_eq!(
        collect_match_candidates(&picker, cx),
        Vec::<String>::new(),
        "a file cannot be listed as a directory"
    );

    // Once the root turns out to be a file, `./` resolves against its directory without
    // needing to edit the query.
    root.update(cx, |root, _| {
        root.as_remote()
            .unwrap()
            .update_from_remote(rpc::proto::UpdateWorktree {
                project_id: 1,
                worktree_id: 1,
                abs_path: path!("/srv/repro/a.txt").to_string(),
                root_name: "a.txt".to_string(),
                updated_entries: vec![rpc::proto::Entry {
                    id: 1,
                    is_dir: false,
                    path: String::new(),
                    ..Default::default()
                }],
                removed_entries: Vec::new(),
                scan_id: 1,
                is_last_update: true,
                updated_repositories: Vec::new(),
                removed_repositories: Vec::new(),
                root_repo_common_dir: None,
                root_repo_is_linked_worktree: false,
            });
    });
    cx.run_until_parked();

    #[cfg(not(windows))]
    let expected_separator = "./";
    #[cfg(windows)]
    let expected_separator = ".\\";
    // The fork's row for the folder above the listed one (open_path_prompt.rs,
    // `has_parent_entry`).
    #[cfg(not(windows))]
    let expected_parent = "../";
    #[cfg(windows)]
    let expected_parent = "..\\";
    assert_eq!(
        collect_match_candidates(&picker, cx),
        vec![expected_separator, expected_parent, "a.txt", "b.txt"]
    );
}
