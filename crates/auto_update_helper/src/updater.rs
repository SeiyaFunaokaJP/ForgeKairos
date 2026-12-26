use std::{
    ffi::OsString,
    fs, io,
    mem::DropGuard,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use windows::{
    Win32::{
        Foundation::ERROR_MORE_DATA,
        System::RestartManager::{
            CCH_RM_SESSION_KEY, RmEndSession, RmGetList, RmRegisterResources, RmShutdown,
            RmStartSession,
        },
    },
    core::{PCWSTR, PWSTR},
};

#[derive(Debug)]
pub(crate) enum Job {
    CreateDir(&'static str),
    CreateDirIfStaged(&'static str),
    Move(&'static str, &'static str),
    MoveIfExists(&'static str, &'static str),
}

/// The executable the installer puts in the app directory, which is launched
/// once the update is in place.
pub(crate) const EXECUTABLE: &str =
    branding::concat_const!(branding::CURRENT.executable_stem, ".exe");

/// The files an update replaces, relative to the app directory: the
/// executable, the command-line launcher and its shell script. The names an
/// earlier build of this fork installed under follow, because the build being
/// updated may be one of those and its files have to be moved out of the way
/// just the same.
fn files_replaced_by_update() -> Vec<String> {
    replaced_files(std::iter::once(&branding::CURRENT).chain(branding::LEGACY))
}

fn replaced_files<'a>(name_sets: impl IntoIterator<Item = &'a branding::Names>) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for names in name_sets {
        for file in [
            format!("{}.exe", names.executable_stem),
            format!("bin\\{}.exe", names.cli_name),
            format!("bin\\{}", names.cli_name),
        ] {
            // Windows file names are case-insensitive, so a name that differs
            // only in case is the same file and must be moved only once.
            if !files.iter().any(|known| known.eq_ignore_ascii_case(&file)) {
                files.push(file);
            }
        }
    }
    files
}

/// What else the installer puts in `bin` (`"$innoDir\bin\..."` in
/// `script/bundle-windows.ps1`): the remote servers and slirp4netns uploaded to
/// remote hosts, and clang-format. An update stages them in `install\bin` like
/// the launchers; left there, they would be deleted with it, and the previous
/// release's remote server, whose version no longer matches the client's, would
/// keep being uploaded. The remote servers are named after `branding::CURRENT`;
/// the names of `branding::LEGACY` follow, so that the archives an earlier build
/// installed are moved out too (crates/remote would fall back to them).
fn bundled_bin_files() -> Vec<String> {
    let mut files = Vec::new();
    for names in std::iter::once(&branding::CURRENT).chain(branding::LEGACY) {
        let prefix = names.remote_server_binary_prefix;
        for file in [
            format!("bin\\{prefix}windows-x86_64.zip"),
            format!("bin\\{prefix}windows-aarch64.zip"),
            format!("bin\\{prefix}linux-x86_64.gz"),
        ] {
            if !files
                .iter()
                .any(|known: &String| known.eq_ignore_ascii_case(&file))
            {
                files.push(file);
            }
        }
    }
    files.push("bin\\slirp4netns-linux-x86_64".to_string());
    files.push("bin\\clang-format.exe".to_string());
    files
}

/// The helper runs once per update and exits, so the few paths built from
/// `branding` at runtime are leaked to get the `'static` lifetime [`Job`] takes.
fn leak(path: String) -> &'static str {
    Box::leak(path.into_boxed_str())
}

fn update_jobs() -> Vec<Job> {
    let cli = format!("bin\\{}.exe", branding::CURRENT.cli_name);
    let cli_script = format!("bin\\{}", branding::CURRENT.cli_name);
    let mut jobs = vec![Job::CreateDir("old"), Job::CreateDir(r"old\bin")];
    // A build from before the rename has its own names instead of the
    // current ones, so none of them is required to exist. A bundled file the new
    // release no longer ships goes too, as it would be absent from a fresh
    // install of it.
    jobs.extend(
        files_replaced_by_update()
            .into_iter()
            .chain(bundled_bin_files())
            .map(|file| {
                let moved_to = leak(format!("old\\{file}"));
                Job::MoveIfExists(leak(file), moved_to)
            }),
    );
    jobs.extend([
        // ConPTY prefers a legacy host next to conpty.dll over the architecture-specific one.
        Job::MoveIfExists("OpenConsole.exe", r"old\OpenConsole.exe"),
        Job::CreateDir(r"old\x64"),
        Job::CreateDir(r"old\arm64"),
        Job::MoveIfExists(r"x64\OpenConsole.exe", r"old\x64\OpenConsole.exe"),
        Job::MoveIfExists(r"arm64\OpenConsole.exe", r"old\arm64\OpenConsole.exe"),
        Job::Move("conpty.dll", r"old\conpty.dll"),
        Job::Move(leak(format!("install\\{EXECUTABLE}")), EXECUTABLE),
        Job::Move(leak(format!("install\\{cli}")), leak(cli)),
        Job::Move(leak(format!("install\\{cli_script}")), leak(cli_script)),
    ]);
    jobs.extend(bundled_bin_files().into_iter().map(|file| {
        let staged = leak(format!("install\\{file}"));
        Job::MoveIfExists(staged, leak(file))
    }));
    jobs.extend([
        Job::CreateDirIfStaged("x64"),
        Job::CreateDirIfStaged("arm64"),
        Job::MoveIfExists(r"install\x64\OpenConsole.exe", r"x64\OpenConsole.exe"),
        Job::MoveIfExists(r"install\arm64\OpenConsole.exe", r"arm64\OpenConsole.exe"),
        Job::Move(r"install\conpty.dll", "conpty.dll"),
    ]);
    jobs
}

pub(crate) static JOBS: LazyLock<Vec<Job>> = LazyLock::new(update_jobs);

impl Job {
    // Only roll back changes we made. Pre-existing directories must still be
    // there when the original console hosts are moved back into them.
    fn apply(&self, app_dir: &Path) -> io::Result<bool> {
        match self {
            Self::CreateDirIfStaged(name)
                if !app_dir.join("install").join(name).try_exists()? =>
            {
                return Ok(false);
            }
            Self::CreateDir(name) | Self::CreateDirIfStaged(name) => {
                let directory = app_dir.join(name);
                if directory.is_dir() {
                    return Ok(false);
                }
                fs::create_dir(directory)?;
            }
            Self::MoveIfExists(from, _) if !app_dir.join(from).try_exists()? => return Ok(false),
            Self::Move(from, to) | Self::MoveIfExists(from, to) => {
                fs::rename(app_dir.join(from), app_dir.join(to))?;
            }
        }
        Ok(true)
    }

    fn rollback(&self, app_dir: &Path) -> io::Result<()> {
        match self {
            Self::CreateDir(name) | Self::CreateDirIfStaged(name) => {
                fs::remove_dir(app_dir.join(name))
            }
            Self::Move(from, to) | Self::MoveIfExists(from, to) => {
                fs::rename(app_dir.join(to), app_dir.join(from))
            }
        }
    }

    fn apply_with_retry(&self, app_dir: &Path) -> io::Result<bool> {
        let start = Instant::now();
        loop {
            match self.apply(app_dir) {
                Err(error)
                    if error.kind() != io::ErrorKind::NotFound
                        && start.elapsed() < Duration::from_secs(3) =>
                {
                    log::warn!("{self:?} failed, retrying: {error}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }
}

fn replace_files(app_dir: &Path, mut on_progress: impl FnMut()) -> Result<()> {
    let mut applied = Vec::new();
    for job in JOBS.iter() {
        log::info!("Applying {job:?}");
        match job.apply_with_retry(app_dir) {
            Ok(true) => applied.push(job),
            Ok(false) => {}
            Err(error) => {
                let mut rollback_failed = false;
                for previous in applied.into_iter().rev() {
                    if let Err(rollback_error) = previous.rollback(app_dir) {
                        log::error!("Failed to roll back {previous:?}: {rollback_error}");
                        rollback_failed = true;
                    }
                }
                let status = if rollback_failed {
                    "rollback incomplete"
                } else {
                    "no changes retained"
                };
                return Err(error).with_context(|| format!("Update failed at {job:?}, {status}"));
            }
        }
        on_progress();
    }

    // Only delete the backups once every replacement succeeded.
    for name in ["updates", "install", "old"] {
        let directory = app_dir.join(name);
        if let Err(error) = fs::remove_dir_all(&directory)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!("Failed to remove {}: {error}", directory.display());
        }
    }
    Ok(())
}

/// Attempts to use Windows Restart Manager to release file handles held by other processes
/// (e.g., Explorer.exe) on the files we need to move during the update.
///
/// This is a best-effort operation - if it fails, we'll still try the update and rely on
/// the retry logic.
fn release_file_handles(app_dir: &Path) -> Result<()> {
    let files_to_release: Vec<PathBuf> = files_replaced_by_update()
        .into_iter()
        .chain(["conpty.dll".to_string()])
        .map(|file| app_dir.join(file))
        .collect();

    log::info!("Attempting to release file handles using Restart Manager...");

    let mut session: u32 = 0;
    let mut session_key = [0u16; CCH_RM_SESSION_KEY as usize + 1];

    let err = unsafe {
        RmStartSession(
            &mut session,
            Some(0),
            PWSTR::from_raw(session_key.as_mut_ptr()),
        )
    };
    if err.is_err() {
        anyhow::bail!("RmStartSession failed: {err:?}");
    }

    let _session_guard = DropGuard::new(session, |session| {
        let error = unsafe { RmEndSession(session) };
        if error.is_err() {
            log::warn!("RmEndSession failed: {error:?}");
        }
    });

    let wide_paths: Vec<Vec<u16>> = files_to_release
        .iter()
        .filter(|path| path.exists())
        .map(|path| {
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .collect();

    if wide_paths.is_empty() {
        return Ok(());
    }

    let pcwstr_paths: Vec<PCWSTR> = wide_paths
        .iter()
        .map(|path| PCWSTR::from_raw(path.as_ptr()))
        .collect();

    let err = unsafe { RmRegisterResources(session, Some(&pcwstr_paths), None, None) };
    if err.is_err() {
        anyhow::bail!("RmRegisterResources failed: {err:?}");
    }

    let mut needed: u32 = 0;
    let mut count: u32 = 0;
    let mut reboot_reasons: u32 = 0;
    let err = unsafe { RmGetList(session, &mut needed, &mut count, None, &mut reboot_reasons) };
    // We only need the count, so a nonempty list won't fit in the supplied buffer.
    if err.is_err() && err != ERROR_MORE_DATA {
        anyhow::bail!("RmGetList failed: {err:?}");
    }
    if needed == 0 {
        log::info!("No processes are holding handles to the files");
        return Ok(());
    }

    log::info!(
        "{} process(es) are holding handles to the files, requesting release...",
        needed
    );

    let err = unsafe { RmShutdown(session, 0, None) };
    if err.is_err() {
        anyhow::bail!("RmShutdown failed: {:?}", err);
    }

    log::info!("Successfully requested handle release");
    Ok(())
}

#[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
fn zed_launch_command(app_dir: &Path, launch_arguments: &[OsString]) -> std::process::Command {
    let mut command = std::process::Command::new(app_dir.join(EXECUTABLE));
    command.args(launch_arguments);
    command
}

pub(crate) fn perform_update(
    app_dir: &Path,
    launch: bool,
    launch_arguments: &[OsString],
    on_progress: impl FnMut(),
) -> Result<()> {
    if let Err(e) = release_file_handles(app_dir) {
        log::warn!("Restart Manager failed (will continue anyway): {}", e);
    }

    replace_files(app_dir, on_progress)?;

    if launch {
        #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
        let _child = zed_launch_command(app_dir, launch_arguments)
            .spawn()
            .with_context(|| {
                format!(
                    "Failed to launch {} after update",
                    branding::CURRENT.product_name
                )
            })?;
    }
    log::info!("Update completed successfully");
    Ok(())
}

#[cfg(test)]
mod test {
    use std::{ffi::OsString, fs, path::Path};

    use super::{
        EXECUTABLE, JOBS, files_replaced_by_update, replace_files, replaced_files,
        zed_launch_command,
    };

    #[test]
    fn test_zed_launch_command_preserves_arguments() {
        let arguments = vec![
            OsString::from("--user-data-dir"),
            OsString::from(r"C:\Zed Data"),
        ];
        let command = zed_launch_command(Path::new(r"C:\Program Files\Zed"), &arguments);

        assert_eq!(
            command.get_program(),
            Path::new(r"C:\Program Files\Zed")
                .join(EXECUTABLE)
                .as_os_str()
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            arguments
                .iter()
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
        );
    }

    const CLI: &str = branding::concat_const!("bin/", branding::CURRENT.cli_name, ".exe");
    const CLI_SCRIPT: &str = branding::concat_const!("bin/", branding::CURRENT.cli_name);
    const REQUIRED: [&str; 4] = [EXECUTABLE, CLI, CLI_SCRIPT, "conpty.dll"];

    fn write_installation(directory: &Path, version: &str, hosts: &[&str]) -> anyhow::Result<()> {
        fs::create_dir_all(directory.join("bin"))?;
        for file in REQUIRED {
            fs::write(directory.join(file), version)?;
        }
        for host in hosts {
            let folder = directory.join(host);
            fs::create_dir_all(&folder)?;
            fs::write(folder.join("OpenConsole.exe"), version)?;
        }
        Ok(())
    }

    #[test]
    fn applies_staged_files_and_cleans_up() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        write_installation(app, "old", &["arm64"])?;
        fs::write(app.join("OpenConsole.exe"), "legacy")?;
        write_installation(&app.join("install"), "new", &["x64", "arm64"])?;
        fs::create_dir(app.join("updates"))?;

        let mut progress = 0;
        replace_files(app, || progress += 1)?;
        assert_eq!(progress, JOBS.len());
        assert!(!app.join("OpenConsole.exe").try_exists()?);
        for file in REQUIRED
            .into_iter()
            .chain(["x64/OpenConsole.exe", "arm64/OpenConsole.exe"])
        {
            assert_eq!(fs::read_to_string(app.join(file))?, "new");
        }
        for folder in ["old", "install", "updates"] {
            assert!(!app.join(folder).exists());
        }
        Ok(())
    }

    #[test]
    fn missing_installation_leaves_existing_backups_alone() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        write_installation(&app.join("old"), "backup", &["arm64"])?;
        write_installation(&app.join("install"), "new", &["arm64"])?;

        assert!(replace_files(app, || {}).is_err());
        for file in REQUIRED {
            assert_eq!(fs::read_to_string(app.join("old").join(file))?, "backup");
            assert_eq!(fs::read_to_string(app.join("install").join(file))?, "new");
        }
        Ok(())
    }

    #[test]
    fn late_failure_restores_existing_directories_and_staged_files() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        let staged = app.join("install");
        write_installation(app, "old", &["x64", "arm64"])?;
        fs::write(app.join("OpenConsole.exe"), "legacy")?;
        write_installation(&staged, "new", &["arm64"])?;
        fs::write(app.join("x64/keep"), "untouched")?;
        fs::remove_file(staged.join("conpty.dll"))?;

        assert!(replace_files(app, || {}).is_err());
        assert_eq!(fs::read_to_string(app.join("OpenConsole.exe"))?, "legacy");
        for file in REQUIRED
            .into_iter()
            .chain(["x64/OpenConsole.exe", "arm64/OpenConsole.exe"])
        {
            assert_eq!(fs::read_to_string(app.join(file))?, "old");
        }
        assert_eq!(fs::read_to_string(app.join("x64/keep"))?, "untouched");
        for file in [EXECUTABLE, CLI, CLI_SCRIPT, "arm64/OpenConsole.exe"] {
            assert_eq!(fs::read_to_string(staged.join(file))?, "new");
        }
        assert!(!app.join("old").exists());
        Ok(())
    }

    fn write_file(app_dir: &Path, file: &str, contents: &str) {
        let path = app_dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// What the installer leaves in `install\` for the helper to move in.
    fn write_staged_update(app_dir: &Path) {
        let cli_name = branding::CURRENT.cli_name;
        write_file(app_dir, &format!("install\\{EXECUTABLE}"), "new");
        write_file(app_dir, &format!("install\\bin\\{cli_name}.exe"), "new");
        write_file(app_dir, &format!("install\\bin\\{cli_name}"), "new");
        write_file(app_dir, "install\\conpty.dll", "new");
        write_file(app_dir, "conpty.dll", "old");
    }

    fn apply_update_jobs(app_dir: &Path) {
        replace_files(app_dir, || {}).unwrap();
    }

    fn assert_updated(app_dir: &Path) {
        let cli_name = branding::CURRENT.cli_name;
        for file in [
            EXECUTABLE.to_string(),
            format!("bin\\{cli_name}.exe"),
            format!("bin\\{cli_name}"),
            "conpty.dll".to_string(),
        ] {
            assert_eq!(
                std::fs::read_to_string(app_dir.join(&file)).unwrap(),
                "new",
                "{file}"
            );
        }
        for directory in ["install", "old"] {
            assert!(
                !app_dir.join(directory).exists(),
                "{directory} is left behind"
            );
        }
    }

    #[test]
    fn an_update_replaces_the_current_files() {
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        let cli_name = branding::CURRENT.cli_name;
        write_file(app_dir, EXECUTABLE, "old");
        write_file(app_dir, &format!("bin\\{cli_name}.exe"), "old");
        write_file(app_dir, &format!("bin\\{cli_name}"), "old");
        write_staged_update(app_dir);

        apply_update_jobs(app_dir);

        assert_updated(app_dir);
    }

    #[test]
    fn an_update_from_a_build_before_the_rename_moves_its_files_out() {
        for legacy in branding::LEGACY {
            let app_dir = tempfile::tempdir().unwrap();
            let app_dir = app_dir.path();
            let legacy_files = [
                format!("{}.exe", legacy.executable_stem),
                format!("bin\\{}.exe", legacy.cli_name),
                format!("bin\\{}", legacy.cli_name),
            ];
            for file in &legacy_files {
                write_file(app_dir, file, "old");
            }
            write_staged_update(app_dir);

            apply_update_jobs(app_dir);

            assert_updated(app_dir);
            for file in &legacy_files {
                assert!(!app_dir.join(file).exists(), "{file} is left behind");
            }
        }
    }

    /// Every file `script/bundle-windows.ps1` puts in the installer's `bin`,
    /// for each architecture it builds.
    fn files_the_installer_puts_in_bin() -> Vec<String> {
        let script_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../script/bundle-windows.ps1");
        let script = std::fs::read_to_string(&script_path).unwrap();
        let mut files: Vec<String> = Vec::new();
        for rest in script.split("\"$innoDir\\bin\\").skip(1) {
            let (name, _) = rest.split_once('"').unwrap();
            for architecture in ["x86_64", "aarch64"] {
                let file = format!("bin\\{}", name.replace("$Architecture", architecture));
                if !files.contains(&file) {
                    files.push(file);
                }
            }
        }
        files
    }

    #[test]
    fn an_update_replaces_everything_the_installer_puts_in_bin() {
        let files = files_the_installer_puts_in_bin();
        assert!(
            files.len() > 3,
            "bundle-windows.ps1 puts more than the launchers in bin: {files:?}"
        );
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        write_staged_update(app_dir);
        for file in &files {
            write_file(app_dir, file, "old");
            write_file(app_dir, &format!("install\\{file}"), "new");
        }

        apply_update_jobs(app_dir);

        assert_updated(app_dir);
        for file in &files {
            assert_eq!(
                std::fs::read_to_string(app_dir.join(file)).unwrap(),
                "new",
                "{file} is installed to bin but not replaced by an update"
            );
        }
    }

    #[test]
    fn a_bundled_file_the_update_does_not_ship_is_removed() {
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        write_staged_update(app_dir);
        write_file(app_dir, "bin\\slirp4netns-linux-x86_64", "old");

        apply_update_jobs(app_dir);

        assert_updated(app_dir);
        assert!(!app_dir.join("bin\\slirp4netns-linux-x86_64").exists());
    }

    #[test]
    fn an_update_removes_the_remote_servers_installed_under_a_legacy_name() {
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        write_staged_update(app_dir);
        let mut legacy_files = Vec::new();
        for legacy in branding::LEGACY {
            let prefix = legacy.remote_server_binary_prefix;
            for file in [
                format!("bin\\{prefix}linux-x86_64.gz"),
                format!("bin\\{prefix}windows-x86_64.zip"),
            ] {
                write_file(app_dir, &file, "old");
                legacy_files.push(file);
            }
        }
        assert!(!legacy_files.is_empty());

        apply_update_jobs(app_dir);

        assert_updated(app_dir);
        for file in &legacy_files {
            assert!(!app_dir.join(file).exists(), "{file} is left behind");
        }
    }

    #[test]
    fn each_replaced_file_is_moved_once() {
        let current = branding::CURRENT;
        let differing_only_in_case = branding::Names {
            executable_stem: "FORGEKAIROS-CASE",
            cli_name: "forgekairos-case",
            ..current
        };
        let same_file_in_other_case = branding::Names {
            executable_stem: "forgekairos-case",
            cli_name: "FORGEKAIROS-CASE",
            ..current
        };
        let files = replaced_files([&differing_only_in_case, &same_file_in_other_case]);
        assert_eq!(files.len(), 3, "{files:?}");

        let files = files_replaced_by_update();
        for (index, file) in files.iter().enumerate() {
            assert!(
                !files[..index]
                    .iter()
                    .any(|earlier| earlier.eq_ignore_ascii_case(file)),
                "{file} is listed twice; the second move would fail"
            );
        }
        assert!(files.iter().any(|file| file == EXECUTABLE));
    }
}
