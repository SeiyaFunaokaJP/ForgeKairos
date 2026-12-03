//! ADR-F107: the Windows-native sandbox's own half of a policy — which folders
//! the launcher grants, protects and hides, worked out from what the editor
//! asked for — and the file that carries a command's environment to the
//! launcher, so that nothing of the editor's own environment reaches it.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use sha2::{Digest as _, Sha256};

use crate::{
    HostFilesystemLocation, SANDBOXED_AGENT_PROJECTS_HOME_RELATIVE, SandboxError, protected_paths,
    windows_psec,
};

/// What the launcher's policy is built from: canonical paths, compared without
/// regard to case as NTFS compares them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PsecFsInput {
    pub(crate) allow_fs_write: bool,
    /// The folders the command may write (ignored with `allow_fs_write`).
    pub(crate) writable: Vec<PathBuf>,
    /// Existing entries that stay read-only wherever they lie.
    pub(crate) protected: Vec<PathBuf>,
    /// Entries the command may neither read nor write.
    pub(crate) denied: Vec<PathBuf>,
    /// Entries inside `denied` that stay usable.
    pub(crate) allowing: Vec<PathBuf>,
    /// Protected entries that don't exist yet, which the command must not be
    /// able to create (see [`carve_read_write`]).
    pub(crate) carve_targets: Vec<PathBuf>,
}

/// Whether `path` is `ancestor` or lies inside it, comparing names without
/// regard to case.
pub(crate) fn path_is_within(path: &Path, ancestor: &Path) -> bool {
    let mut components = path.components();
    ancestor.components().all(|ancestor_component| {
        components
            .next()
            .is_some_and(|component| component_key(component) == component_key(ancestor_component))
    })
}

pub(crate) fn paths_equal(left: &Path, right: &Path) -> bool {
    left.components().count() == right.components().count() && path_is_within(left, right)
}

fn component_key(component: Component<'_>) -> String {
    match component {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                format!("{}:", char::from(letter.to_ascii_lowercase()))
            }
            _ => prefix.as_os_str().to_string_lossy().to_lowercase(),
        },
        other => other.as_os_str().to_string_lossy().to_lowercase(),
    }
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| paths_equal(existing, &path)) {
        paths.push(path);
    }
}

fn drive_letter(path: &Path) -> Option<u8> {
    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

/// Whether `path` is an absolute path on a drive letter (`C:\…`), as opposed
/// to a WSL path (`/…`), a UNC path or a drive-relative one (`C:foo`).
pub(crate) fn is_local_drive_path(path: &Path) -> bool {
    drive_letter(path).is_some() && path.has_root()
}

/// Whether `path` is an absolute path on a fixed drive: one the Windows
/// sandbox lets a command read at all (see `windows_psec::policy_paths`).
pub(crate) fn is_on_fixed_drive(path: &Path) -> bool {
    is_local_drive_path(path) && drive_letter(path).is_some_and(windows_psec::is_fixed_drive)
}

/// The drive path `/mnt/<drive>/<rest>` names in WSL, which is how a grant
/// approved for the WSL sandbox is stored.
pub(crate) fn drive_path_from_wsl_mount(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    let rest = text.strip_prefix("/mnt/")?;
    let (drive, rest) = rest.split_once('/').unwrap_or((rest, ""));
    let [letter] = drive.as_bytes() else {
        return None;
    };
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let mut drive_path = PathBuf::from(format!("{}:\\", char::from(letter.to_ascii_uppercase())));
    for component in rest.split('/').filter(|component| !component.is_empty()) {
        // A Linux name may hold `\` or `:`, which a Windows path would read
        // as more components or as a stream name.
        if component == "." || component == ".." || component.contains(['\\', ':']) {
            return None;
        }
        drive_path.push(component);
    }
    Some(drive_path)
}

/// Whether `canonical` (where a grant leads now) is the folder that was
/// approved as `approved`. The drive letter is compared without regard to case
/// and every name below it exactly: an approved canonical is what a resolver
/// read back from the filesystem, so a name that now differs in case is not
/// the folder that was approved.
fn is_the_approved_folder(canonical: &Path, approved: &Path) -> bool {
    let mut canonical_components = canonical.components();
    let mut approved_components = approved.components();
    match (canonical_components.next(), approved_components.next()) {
        (Some(left), Some(right)) if component_key(left) == component_key(right) => {}
        _ => return false,
    }
    canonical_components.eq(approved_components)
}

fn not_on_a_local_drive(path: &Path) -> SandboxError {
    let path = path.display();
    SandboxError::InvalidRequest(i18n::t!(
        "The Windows sandbox can only allow writes to folders on a local drive, such as `C:\\…`. \
         `{path}` is in WSL or on a network location. To use it, set “Sandbox on Windows” to WSL."
    ))
}

fn redirected(path: &Path, actual: &Path) -> SandboxError {
    let path = path.display();
    let actual = actual.display();
    SandboxError::InvalidRequest(i18n::t!(
        "The folder allowed for writing, `{path}`, now points to `{actual}`, not the folder you \
         approved. Approve it again."
    ))
}

/// See [`crate::resolve_native_grant`].
pub(crate) fn resolve_native_grant(path: &Path) -> Result<PathBuf, SandboxError> {
    if !is_local_drive_path(path) {
        return Err(not_on_a_local_drive(path));
    }
    let canonical = dunce::canonicalize(path).map_err(|error| {
        let path = path.display();
        SandboxError::Io(i18n::t!("The folder `{path}` can't be opened ({error})."))
    })?;
    // A mapped network drive resolves to a UNC path, which `dunce` keeps.
    match drive_letter(&canonical) {
        Some(letter) if canonical.has_root() && windows_psec::is_fixed_drive(letter) => {
            Ok(canonical)
        }
        _ => Err(not_on_a_local_drive(path)),
    }
}

/// A write grant as the Windows-native sandbox grants it: where the requested
/// path leads now, which must be the folder that was approved. A grant approved
/// for the WSL sandbox was stored as `/mnt/<drive>/…`, one approved for this
/// sandbox as the drive path itself, and a worktree root as the path it was
/// captured with.
pub(crate) fn native_writable_location(
    location: &HostFilesystemLocation,
) -> Result<HostFilesystemLocation, SandboxError> {
    let requested = location.windows_requested_path();
    let canonical = resolve_native_grant(requested)?;
    let stored = location.windows_canonical_path();
    let approved = if let Some(drive_path) = drive_path_from_wsl_mount(stored) {
        drive_path
    } else if is_local_drive_path(stored) {
        dunce::simplified(stored).to_path_buf()
    } else {
        return Err(not_on_a_local_drive(stored));
    };
    if !is_the_approved_folder(&canonical, &approved) {
        return Err(redirected(requested, &canonical));
    }
    HostFilesystemLocation::reopen(requested, &canonical)
        .map_err(|error| SandboxError::InvalidRequest(error.to_string()))
}

/// ADR-F49 decision 15: the sandboxed agents' own configuration folders are
/// granted only by the WSL sandbox, which covers the rest of them.
pub(crate) fn refuse_roots_in_agent_projects(
    writable: &[PathBuf],
    home: &Path,
) -> Result<(), SandboxError> {
    let mut projects = home.to_path_buf();
    projects.extend(SANDBOXED_AGENT_PROJECTS_HOME_RELATIVE.split('/'));
    let projects = dunce::canonicalize(&projects).unwrap_or(projects);
    for root in writable {
        if path_is_within(root, &projects) {
            return Err(SandboxError::UnsupportedPolicy(format!(
                "`{}` lies in the sandboxed agents' projects folder, which only the WSL sandbox \
                 can grant",
                root.display()
            )));
        }
    }
    Ok(())
}

/// The launcher's input for a command that may write `writable` (canonical
/// already, see [`native_writable_location`]), keeping `protected` read-only
/// and the entries [`protected_paths::builtin_read_hidden_paths`] names under
/// `home` hidden. `missing` are the built-in protected entries that are not
/// there.
pub(crate) fn native_fs_input(
    allow_fs_write: bool,
    writable: &[HostFilesystemLocation],
    protected: &[HostFilesystemLocation],
    missing: &[PathBuf],
    home: &Path,
) -> Result<PsecFsInput, SandboxError> {
    let writable: Vec<PathBuf> = writable
        .iter()
        .map(|location| location.windows_canonical_path().to_path_buf())
        .collect();

    let mut protected_paths = Vec::new();
    let mut carve_targets = Vec::new();
    for location in protected {
        let written = dunce::simplified(location.windows_canonical_path()).to_path_buf();
        if !is_local_drive_path(&written) {
            return Err(SandboxError::UnsupportedPolicy(format!(
                "the protected path `{}` is not on a local drive, which the Windows sandbox \
                 cannot protect",
                location.untrusted_path_display()
            )));
        }
        match dunce::canonicalize(&written) {
            Ok(canonical) => {
                // The entry as written too: when it is a junction, it is the
                // name a program looks the entry up by.
                push_unique(&mut protected_paths, written);
                push_unique(&mut protected_paths, canonical);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::fs::symlink_metadata(&written)
                        .err()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                // One below a file, such as `<file>\.git` for a worktree that is
                // a single file, can never be created.
                let below_a_file = written
                    .ancestors()
                    .skip(1)
                    .find_map(|ancestor| std::fs::metadata(ancestor).ok())
                    .is_some_and(|metadata| !metadata.is_dir());
                if !below_a_file && let Some(location) = crate::missing_entry_location(&written) {
                    push_unique(
                        &mut carve_targets,
                        dunce::simplified(&location).to_path_buf(),
                    );
                }
            }
            // A dangling link counts as existing: a write through it would
            // create its target.
            Err(error) => {
                let path = written.display();
                return Err(SandboxError::Other(i18n::t!(
                    "Could not check the always-protected path `{path}` ({error}). \
                     Commands never run without that protection, so stopping."
                )));
            }
        }
    }
    for path in missing {
        push_unique(&mut carve_targets, dunce::simplified(path).to_path_buf());
    }

    for writable_path in &writable {
        for protected_path in &protected_paths {
            if path_is_within(writable_path, protected_path) {
                let writable = writable_path.display();
                let protected = protected_path.display();
                return Err(SandboxError::InvalidRequest(i18n::t!(
                    "The writable path `{writable}` overlaps the always-protected path `{protected}` \
                     (writing to credentials, shell startup files and settings folders cannot be allowed)."
                )));
            }
        }
    }

    let home = dunce::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    refuse_roots_in_agent_projects(&writable, &home)?;
    let launch_folder = prepare_launch_folder()?;
    refuse_editor_folders(&writable, &launch_folder, &temporary_folder())?;
    let roots: &[PathBuf] = if allow_fs_write { &[] } else { &writable };
    let mut denied = vec![launch_folder];
    for entry in protected_paths::builtin_read_hidden_paths(&home, roots) {
        if std::fs::symlink_metadata(&entry).is_err() {
            continue;
        }
        if let Ok(canonical) = dunce::canonicalize(&entry) {
            push_unique(&mut denied, canonical);
        }
        push_unique(&mut denied, entry);
    }

    Ok(PsecFsInput {
        allow_fs_write,
        writable,
        protected: protected_paths,
        denied,
        allowing: Vec::new(),
        carve_targets,
    })
}

/// ADR-F49 decision 8 for PSEC: the read-write entries for `granted`, each
/// granted whole unless a carve target (a protected entry that is not there
/// yet) lies inside it. Such a grant is replaced by its entries, descending
/// toward the targets, so that the grant's own folder stays read-only and
/// nothing new can be created directly in it, while everything already in it
/// stays writable. The same trade-off as Bubblewrap's carve.
///
/// A junction or symbolic link is skipped: granting it would grant whatever it
/// leads to. An entry in `kept` (protected or hidden) keeps the access the rest
/// of the policy gives it. A folder that can't be listed is granted nothing.
pub(crate) fn carve_read_write(
    granted: &[PathBuf],
    carve_targets: &[PathBuf],
    kept: &[PathBuf],
) -> Vec<PathBuf> {
    let mut read_write = Vec::new();
    for root in granted {
        let carve = carve_targets
            .iter()
            .any(|target| path_is_within(target, root) && !paths_equal(target, root));
        if carve {
            carve_directory(root, carve_targets, kept, &mut read_write);
        } else {
            push_unique(&mut read_write, root.clone());
        }
    }
    read_write
}

fn carve_directory(
    directory: &Path,
    carve_targets: &[PathBuf],
    kept: &[PathBuf],
    read_write: &mut Vec<PathBuf>,
) {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!(
                "[sandbox] granting no write under {} (cannot list it: {error})",
                directory.display()
            );
            return;
        }
    };
    for entry in entries.filter_map(std::result::Result::ok) {
        let child = entry.path();
        // Any reparse point, not only a link or a junction: granting one could
        // grant whatever it leads to. One that can't be looked at is left out.
        let is_plain = entry.metadata().is_ok_and(|metadata| {
            use std::os::windows::fs::MetadataExt as _;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        });
        if !is_plain {
            continue;
        }
        if kept.iter().any(|kept| paths_equal(&child, kept))
            || carve_targets
                .iter()
                .any(|target| paths_equal(&child, target))
        {
            continue;
        }
        if carve_targets
            .iter()
            .any(|target| path_is_within(target, &child))
        {
            carve_directory(&child, carve_targets, kept, read_write);
            continue;
        }
        // The launcher would refuse to start with it (L1), and PSEC refuses a
        // policy naming a file held without sharing; no command could write
        // it anyway.
        if !windows_psec::can_be_pinned(&child) {
            log::info!(
                "[sandbox] granting no write on {} (it can't be opened here)",
                child.display()
            );
            continue;
        }
        push_unique(read_write, child);
    }
}

/// See [`crate::Sandbox::can_create_native`].
pub(crate) fn check_available() -> Result<(), SandboxError> {
    let unavailable = |message: fn() -> String| {
        SandboxError::NativeUnavailable(i18n::Bilingual::new(move || {
            if crate::wsl_distro_registered() {
                message()
            } else {
                i18n::t!(
                    "No sandbox is available on this computer. Install WSL (`wsl --install`), or \
                     install the latest Windows 11 updates to use the Windows sandbox."
                )
                .to_string()
            }
        }))
    };
    if let Err(error) = windows_psec::check_version_supported() {
        log::info!("[sandbox] the Windows sandbox is unavailable: {error:#}");
        return Err(unavailable(|| {
            i18n::t!(
                "This version of Windows can't run the Windows sandbox. Update to Windows 11 24H2 or \
                 later with the latest updates, or set “Sandbox on Windows” to WSL in the sandbox \
                 settings."
            )
            .to_string()
        }));
    }
    if !windows_psec::supports_fs_deny() {
        return Err(unavailable(|| {
            i18n::t!(
                "This version of Windows can't hide credential files from sandboxed commands. \
                 Install the latest Windows 11 updates, or set “Sandbox on Windows” to WSL in the \
                 sandbox settings."
            )
            .to_string()
        }));
    }
    if let Err(error) = windows_psec::launcher_path() {
        log::info!("[sandbox] the Windows sandbox launcher is missing: {error:#}");
        return Err(SandboxError::NativeUnavailable(i18n::Bilingual::new(
            || {
                let product = branding::CURRENT.product_name;
                let missing = i18n::t!(
                    "The {product} command-line tool, which starts sandboxed commands, is missing. \
                 Reinstall {product}."
                );
                if cfg!(debug_assertions) {
                    format!(
                        "{missing} {}",
                        i18n::t!("In a development build, run `cargo build -p cli`.")
                    )
                } else {
                    missing
                }
            },
        )));
    }
    Ok(())
}

/// The start of an environment file's name; the rest is 128 random bits in hex.
const ENVIRONMENT_FILE_PREFIX: &str = "sandbox-environment-";

/// The folder, inside this application's own folder in `AppData\Local`, that
/// the environment files are handed over in.
const LAUNCH_FOLDER_NAME: &str = "sandbox-launch";

/// Environment files older than this are left over from an editor that went
/// away before its launcher read them; no launch waits that long.
const STALE_ENVIRONMENT_FILE_AGE: Duration = Duration::from_secs(10 * 60);

/// H1: where the editor hands each command's environment and policy to the
/// launcher. Both find it the same way, from the account's local application
/// data folder as Windows names it, never from the environment, so a command
/// cannot point the launcher at a file of its own. Every Windows-native policy
/// hides this folder, and no write grant may reach it.
pub(crate) fn launch_folder() -> anyhow::Result<PathBuf> {
    let local_app_data = protected_paths::local_app_data_folder()
        .context("the local application data folder is unknown")?;
    Ok(dunce::simplified(&local_app_data)
        .join(crate::APP_DIRECTORY_NAME)
        .join(LAUNCH_FOLDER_NAME))
}

/// [`launch_folder`], created if it isn't there yet, as the path it really
/// lies at.
fn prepare_launch_folder() -> Result<PathBuf, SandboxError> {
    let folder = launch_folder().map_err(|error| SandboxError::Other(format!("{error:#}")))?;
    std::fs::create_dir_all(&folder).map_err(|error| {
        SandboxError::Io(format!(
            "failed to create the sandbox launch folder `{}`: {error}",
            folder.display()
        ))
    })?;
    dunce::canonicalize(&folder).map_err(|error| {
        SandboxError::Io(format!(
            "failed to resolve the sandbox launch folder `{}`: {error}",
            folder.display()
        ))
    })
}

/// The editor's temporary folder, as the path it really lies at.
fn temporary_folder() -> PathBuf {
    let temporary = std::env::temp_dir();
    dunce::canonicalize(&temporary).unwrap_or(temporary)
}

/// H1: no write grant may reach the launch folder (equal to it, holding it or
/// inside it), nor hold the editor's temporary folder, where other files of
/// the editor's are.
fn refuse_editor_folders(
    writable: &[PathBuf],
    launch_folder: &Path,
    temporary_folder: &Path,
) -> Result<(), SandboxError> {
    for root in writable {
        if path_is_within(root, launch_folder)
            || path_is_within(launch_folder, root)
            || path_is_within(temporary_folder, root)
        {
            let path = root.display();
            return Err(SandboxError::InvalidRequest(i18n::t!(
                "The Windows sandbox can't allow writes to `{path}`, because it holds files the \
                 editor uses to start sandboxed commands."
            )));
        }
    }
    Ok(())
}

/// H1: refuse to launch unless the launch folder is hidden by `denied` and no
/// entry of `read_write` reaches it. In PSEC the most specific entry wins, so a
/// read-write entry holding the folder is harmless only below a denied entry
/// that is more specific than it.
pub(crate) fn ensure_launch_folder_is_hidden(
    read_write: &[PathBuf],
    denied: &[PathBuf],
) -> Result<(), SandboxError> {
    let folder = prepare_launch_folder()?;
    let depth_of_covering = |entries: &[PathBuf]| {
        entries
            .iter()
            .filter(|entry| path_is_within(&folder, entry))
            .map(|entry| entry.components().count())
            .max()
    };
    let hidden = depth_of_covering(denied);
    let writable = depth_of_covering(read_write);
    let writable_inside = read_write
        .iter()
        .any(|entry| path_is_within(entry, &folder));
    match hidden {
        Some(hidden) if !writable_inside && writable.is_none_or(|writable| writable < hidden) => {
            Ok(())
        }
        _ => Err(SandboxError::Other(format!(
            "the sandbox launch folder `{}` would not be hidden from the command",
            folder.display()
        ))),
    }
}

/// L5: delete the environment files a launcher never read, once per editor
/// process, when its first Windows-native sandbox is made. Only files old
/// enough that no launch can still be waiting for them.
pub(crate) fn sweep_stale_environment_files() {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| {
        let Ok(folder) = launch_folder() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return;
        };
        for entry in entries.filter_map(std::result::Result::ok) {
            let name = entry.file_name();
            if !name.to_str().is_some_and(is_environment_file_name) {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > STALE_ENVIRONMENT_FILE_AGE);
            if stale && let Err(error) = std::fs::remove_file(entry.path()) {
                log::warn!(
                    "[sandbox] failed to delete the stale environment file {}: {error}",
                    entry.path().display()
                );
            }
        }
    });
}

/// R5: a command's whole environment, and the policy it runs under, written
/// for the launcher to read once. The launcher builds the command's environment
/// from it alone and deletes it; whatever the launcher never read is deleted
/// when this is dropped.
///
/// The contents are the policy's length (4 bytes, little-endian), the policy,
/// and `NAME=VALUE\0` for each variable. The launcher is given the file's
/// name and the SHA-256 of its contents ([`Self::token`]), and finds the
/// folder itself ([`launch_folder`]).
#[derive(Debug)]
pub(crate) struct EnvironmentFile {
    path: PathBuf,
    token: String,
}

impl EnvironmentFile {
    pub(crate) fn write(
        policy: &[u8],
        variables: &HashMap<String, String>,
    ) -> Result<Self, SandboxError> {
        let policy_length = u32::try_from(policy.len())
            .map_err(|_| SandboxError::Other("the sandbox policy is too large".to_string()))?;
        let mut contents = policy_length.to_le_bytes().to_vec();
        contents.extend_from_slice(policy);
        contents.extend(encode_environment(variables));
        let name = format!("{ENVIRONMENT_FILE_PREFIX}{:032x}", rand::random::<u128>());
        let path = prepare_launch_folder()?.join(&name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                SandboxError::Io(format!(
                    "failed to create the sandbox environment file `{}`: {error}",
                    path.display()
                ))
            })?;
        let environment_file = Self {
            path,
            token: format!("{name}.{}", sha256_hex(&contents)),
        };
        file.write_all(&contents).map_err(|error| {
            SandboxError::Io(format!(
                "failed to write the sandbox environment file `{}`: {error}",
                environment_file.path.display()
            ))
        })?;
        Ok(environment_file)
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The launcher argument that names this file: `<name>.<SHA-256 of the
    /// contents>`.
    pub(crate) fn token(&self) -> String {
        self.token.clone()
    }
}

impl Drop for EnvironmentFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => log::warn!(
                "[sandbox] failed to delete the sandbox environment file {}: {error}",
                self.path.display()
            ),
        }
    }
}

fn sha256_hex(contents: &[u8]) -> String {
    Sha256::digest(contents)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_environment_file_name(name: &str) -> bool {
    name.strip_prefix(ENVIRONMENT_FILE_PREFIX)
        .is_some_and(|random| {
            random.len() == 32 && random.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// `NAME=VALUE\0` for each variable a process can be given: a name that is
/// not empty and holds no `=`, and no NUL anywhere.
fn encode_environment(variables: &HashMap<String, String>) -> Vec<u8> {
    let mut variables: Vec<(&String, &String)> = variables.iter().collect();
    variables.sort();
    let mut contents = Vec::new();
    for (name, value) in variables {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            log::warn!("[sandbox] leaving the variable {name:?} out of the sandboxed command");
            continue;
        }
        contents.extend_from_slice(name.as_bytes());
        contents.push(b'=');
        contents.extend_from_slice(value.as_bytes());
        contents.push(0);
    }
    contents
}

fn parse_contents(contents: &[u8]) -> anyhow::Result<(Vec<u8>, Vec<(String, String)>)> {
    let (length, rest) = contents
        .split_first_chunk::<4>()
        .context("the environment file is truncated")?;
    let length = usize::try_from(u32::from_le_bytes(*length))?;
    ensure!(rest.len() >= length, "the environment file is truncated");
    let (policy, environment) = rest.split_at(length);
    Ok((policy.to_vec(), parse_environment(environment)?))
}

fn parse_environment(contents: &[u8]) -> anyhow::Result<Vec<(String, String)>> {
    let contents = std::str::from_utf8(contents).context("the environment is not UTF-8")?;
    let mut variables = Vec::new();
    for entry in contents.split('\0').filter(|entry| !entry.is_empty()) {
        let (name, value) = entry
            .split_once('=')
            .with_context(|| format!("malformed environment entry {entry:?}"))?;
        ensure!(!name.is_empty(), "malformed environment entry {entry:?}");
        variables.push((name.to_string(), value.to_string()));
    }
    Ok(variables)
}

/// The launcher's half of [`EnvironmentFile`]: read the file `token` names in
/// the launch folder and delete it, whether or not it could be read, and check
/// that it is exactly what the editor wrote. Returns the policy (empty when
/// the file carries none) and the variables.
pub(crate) fn take_environment_file(
    token: &str,
) -> anyhow::Result<(Vec<u8>, Vec<(String, String)>)> {
    let (name, digest) = token
        .split_once('.')
        .context("malformed environment token")?;
    ensure!(
        is_environment_file_name(name)
            && digest.len() == 64
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "malformed environment token"
    );
    let path = launch_folder()?.join(name);
    let contents = windows_psec::read_and_delete_launch_file(&path)?;
    ensure!(
        sha256_hex(&contents).eq_ignore_ascii_case(digest),
        "the environment file `{}` is not the one the editor wrote",
        path.display()
    );
    parse_contents(&contents)
}

/// M2: the decision of the proxy for an "any host" grant under the
/// editor-wide ceiling. The proxy runs on this computer, so `127.0.0.1` there
/// is this computer's own loopback, with whatever listens on it; as in the WSL
/// sandbox, such a grant reaches public addresses only. Loopback, link-local
/// and private ranges are refused by the proxy's rebinding filter, whether
/// named directly or through a name that resolves to them; the addresses this
/// computer holds are refused too, whatever their range, by
/// [`ThisComputerRefused`] around every proxy of this sandbox.
pub(crate) struct PublicAddressesOnly;

impl http_proxy::DestinationPolicy for PublicAddressesOnly {
    fn evaluate(&self, _host: &str, _port: u16) -> http_proxy::PolicyDecision {
        http_proxy::PolicyDecision::Allow {
            permit_local_addresses: false,
        }
    }
}

/// The ceiling around every proxy of the Windows-native sandbox: the
/// editor-wide one when it is published, and in any case this computer's own
/// addresses and names. The proxy runs on this computer, so a host approved by
/// name that resolves to one of its addresses would reach whatever listens
/// there, as `127.0.0.1` would. Under a corporate proxy the names are refused
/// as well, because that proxy resolves them.
pub(crate) struct ThisComputerRefused {
    pub(crate) ceiling: Option<std::sync::Arc<dyn http_proxy::DestinationPolicy>>,
}

impl http_proxy::DestinationPolicy for ThisComputerRefused {
    fn evaluate(&self, host: &str, port: u16) -> http_proxy::PolicyDecision {
        match &self.ceiling {
            Some(ceiling) => ceiling.evaluate(host, port),
            // Ceilings are ANDed with the command's own decision, so this
            // waives nothing.
            None => http_proxy::PolicyDecision::Allow {
                permit_local_addresses: true,
            },
        }
    }

    fn forbids_address(&self, address: std::net::IpAddr) -> bool {
        is_an_address_of_this_computer(address)
            || self
                .ceiling
                .as_ref()
                .is_some_and(|ceiling| ceiling.forbids_address(address))
    }

    fn forbids_host_name(&self, host: &str) -> bool {
        is_a_name_of_this_computer(host)
            || self
                .ceiling
                .as_ref()
                .is_some_and(|ceiling| ceiling.forbids_host_name(host))
    }
}

/// Whether `host` (lower case) is one of the names Windows gives this
/// computer: its NetBIOS name, its DNS host name, and its fully qualified DNS
/// name, as set and as they take effect at the next restart. One that can't be
/// read is left out.
fn is_a_name_of_this_computer(host: &str) -> bool {
    use windows::Win32::System::SystemInformation::{
        COMPUTER_NAME_FORMAT, ComputerNameDnsFullyQualified, ComputerNameDnsHostname,
        ComputerNameNetBIOS, ComputerNamePhysicalDnsFullyQualified,
        ComputerNamePhysicalDnsHostname, ComputerNamePhysicalNetBIOS, GetComputerNameExW,
    };

    let name_of = |format: COMPUTER_NAME_FORMAT| -> Option<String> {
        let mut length = 0u32;
        // The first call only reports the length the name needs.
        if unsafe { GetComputerNameExW(format, None, &mut length) }.is_ok() || length == 0 {
            return None;
        }
        let mut buffer = vec![0u16; length as usize];
        unsafe {
            GetComputerNameExW(
                format,
                Some(windows::core::PWSTR(buffer.as_mut_ptr())),
                &mut length,
            )
        }
        .ok()?;
        let name = String::from_utf16(buffer.get(..length as usize)?).ok()?;
        (!name.is_empty()).then(|| name.to_ascii_lowercase())
    };
    [
        ComputerNameNetBIOS,
        ComputerNameDnsHostname,
        ComputerNameDnsFullyQualified,
        ComputerNamePhysicalNetBIOS,
        ComputerNamePhysicalDnsHostname,
        ComputerNamePhysicalDnsFullyQualified,
    ]
    .into_iter()
    .filter_map(name_of)
    .any(|name| name == host)
}

/// Whether this computer holds `address`: binding a socket to it succeeds only
/// then. An IPv6 address standing for an IPv4 one is checked as IPv4. Any
/// other failure refuses the address: not knowing is not a reason to connect.
fn is_an_address_of_this_computer(address: std::net::IpAddr) -> bool {
    let address = match address {
        std::net::IpAddr::V6(v6) => {
            http_proxy::embedded_ipv4(v6).map_or(address, std::net::IpAddr::V4)
        }
        std::net::IpAddr::V4(_) => address,
    };
    match std::net::UdpSocket::bind((address, 0)) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => false,
        Err(error) => {
            log::warn!("[sandbox] refusing {address}: cannot tell whether it is local ({error})");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(path: &Path) -> HostFilesystemLocation {
        HostFilesystemLocation::capture(path).expect("a drive path is a grant shape")
    }

    #[test]
    fn a_wsl_mount_path_names_its_drive_path() {
        assert_eq!(
            drive_path_from_wsl_mount(Path::new("/mnt/c/Users/me/project")),
            Some(PathBuf::from(r"C:\Users\me\project"))
        );
        assert_eq!(
            drive_path_from_wsl_mount(Path::new("/mnt/d")),
            Some(PathBuf::from(r"D:\"))
        );
        for not_a_drive in [
            "/home/me",
            "/mnt/cd/x",
            "/mnt/1/x",
            "/mnt/c/../etc",
            r"C:\x",
        ] {
            assert_eq!(
                drive_path_from_wsl_mount(Path::new(not_a_drive)),
                None,
                "{not_a_drive}"
            );
        }
    }

    #[test]
    fn paths_compare_without_regard_to_case() {
        assert!(path_is_within(
            Path::new(r"c:\users\ME\Project\.git"),
            Path::new(r"C:\Users\me\project")
        ));
        assert!(path_is_within(
            Path::new(r"\\?\C:\Users\me"),
            Path::new(r"c:\users")
        ));
        assert!(!path_is_within(
            Path::new(r"C:\Users\me2"),
            Path::new(r"C:\Users\me")
        ));
        assert!(paths_equal(Path::new(r"C:\A\b"), Path::new(r"c:\a\B")));
        assert!(!paths_equal(Path::new(r"C:\A\b\c"), Path::new(r"c:\a\B")));
    }

    #[test]
    fn grants_must_be_on_a_local_drive() {
        for path in [
            "/home/me/project",
            r"\\wsl.localhost\Ubuntu\home\me",
            r"\\wsl$\Ubuntu\home\me",
            r"\\server\share\project",
            r"C:relative",
        ] {
            assert!(
                matches!(
                    resolve_native_grant(Path::new(path)),
                    Err(SandboxError::InvalidRequest(_))
                ),
                "{path} must be refused"
            );
        }
        let missing = std::env::temp_dir().join("no-such-folder-for-the-sandbox-test");
        assert!(matches!(
            resolve_native_grant(&missing),
            Err(SandboxError::Io(_))
        ));
    }

    #[test]
    fn a_grant_approved_for_wsl_is_accepted_where_it_still_leads() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = dunce::canonicalize(directory.path()).unwrap();
        let text = canonical.to_str().unwrap();
        let (drive, rest) = text.split_once(":\\").unwrap();
        // WSL names the drive in lower case; the names below it must match
        // exactly (L2).
        let wsl_canonical = format!(
            "/mnt/{}/{}",
            drive.to_ascii_lowercase(),
            rest.replace('\\', "/")
        );
        let location = HostFilesystemLocation::reopen(text, &wsl_canonical).unwrap();
        let native = native_writable_location(&location).expect("still the approved folder");
        assert_eq!(native.windows_canonical_path(), canonical);
        let other_case =
            HostFilesystemLocation::reopen(text, wsl_canonical.to_uppercase()).unwrap();
        assert!(matches!(
            native_writable_location(&other_case),
            Err(SandboxError::InvalidRequest(_))
        ));

        let elsewhere = HostFilesystemLocation::reopen(text, "/mnt/c/Windows").unwrap();
        assert!(matches!(
            native_writable_location(&elsewhere),
            Err(SandboxError::InvalidRequest(_))
        ));
        let linux = HostFilesystemLocation::reopen("/home/me", "/home/me").unwrap();
        assert!(matches!(
            native_writable_location(&linux),
            Err(SandboxError::InvalidRequest(_))
        ));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking on `mklink` is fine in a test"
    )]
    fn a_grant_that_became_a_junction_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(directory.path()).unwrap();
        let grant = root.join("grant");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&grant)
            .arg(&elsewhere)
            .status()
            .unwrap();
        assert!(status.success());
        let approved = HostFilesystemLocation::reopen(&grant, &grant).unwrap();
        assert!(matches!(
            native_writable_location(&approved),
            Err(SandboxError::InvalidRequest(_))
        ));
    }

    #[test]
    fn a_writable_root_inside_a_protected_path_is_refused_whatever_its_case() {
        let directory = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(directory.path()).unwrap();
        let hooks = root.join(r".git\hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let writable = capture(&hooks);
        let shouted = PathBuf::from(root.join(".git").to_string_lossy().to_uppercase());
        let protected = capture(&shouted);
        let home = root.join("home");
        let result = native_fs_input(false, &[writable], &[protected], &[], &home);
        assert!(
            matches!(result, Err(SandboxError::InvalidRequest(_))),
            "{result:?}"
        );
    }

    #[test]
    fn missing_protected_entries_become_carve_targets() {
        let directory = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(directory.path()).unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::write(project.join("single.json"), "{}").unwrap();
        let input = native_fs_input(
            false,
            &[capture(&project)],
            &[
                capture(&project.join(".git")),
                capture(&project.join(".claude")),
                capture(&project.join("single.json").join(".git")),
            ],
            &[],
            &root.join("home"),
        )
        .unwrap();
        assert_eq!(input.protected, [project.join(".git")]);
        assert_eq!(input.carve_targets, [project.join(".claude")]);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking on `mklink` is fine in a test"
    )]
    fn the_carve_grants_what_is_there_and_skips_junctions_and_kept_entries() {
        let directory = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(directory.path()).unwrap();
        let project = root.join("project");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(project.join(r"nested\deeper")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(project.join("top.txt"), "top").unwrap();
        std::fs::write(project.join(r"nested\file.txt"), "file").unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(project.join("link"))
            .arg(&elsewhere)
            .status()
            .unwrap();
        assert!(status.success());

        let targets = [project.join(".claude"), project.join(r"nested\.codex")];
        let mut read_write = carve_read_write(
            std::slice::from_ref(&project),
            &targets,
            &[project.join(".git")],
        );
        read_write.sort();
        let mut expected = vec![
            project.join("src"),
            project.join("top.txt"),
            project.join(r"nested\deeper"),
            project.join(r"nested\file.txt"),
        ];
        expected.sort();
        assert_eq!(read_write, expected);

        let uncarved = carve_read_write(std::slice::from_ref(&elsewhere), &targets, &[]);
        assert_eq!(uncarved, [elsewhere]);
    }

    /// PSEC refuses a policy naming a file another program holds open without
    /// read sharing (the registry hive in a carved home), so the carve leaves
    /// such a file out.
    #[test]
    fn the_carve_leaves_out_a_file_held_without_read_sharing() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(directory.path()).unwrap();
        std::fs::write(root.join("held.dat"), "x").unwrap();
        std::fs::write(root.join("shared.txt"), "x").unwrap();
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(root.join("held.dat"))
            .unwrap();
        let _shared = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(root.join("shared.txt"))
            .unwrap();
        let read_write =
            carve_read_write(std::slice::from_ref(&root), &[root.join(".claude")], &[]);
        assert_eq!(read_write, [root.join("shared.txt")]);
    }

    #[test]
    fn the_environment_round_trips_through_its_file() {
        let variables = HashMap::from([
            ("PATH".to_string(), r"C:\Windows;C:\a=b".to_string()),
            ("EMPTY".to_string(), String::new()),
            ("A=B".to_string(), "refused".to_string()),
            ("NUL".to_string(), "a\0b".to_string()),
        ]);
        let file = EnvironmentFile::write(b"policy", &variables).unwrap();
        let path = file.path().to_path_buf();
        assert!(is_environment_file_name(
            path.file_name().unwrap().to_str().unwrap()
        ));
        let (policy, variables) = take_environment_file(&file.token()).unwrap();
        assert_eq!(policy, b"policy");
        assert_eq!(
            variables,
            [
                ("EMPTY".to_string(), String::new()),
                ("PATH".to_string(), r"C:\Windows;C:\a=b".to_string()),
            ]
        );
        assert!(!path.exists());
        drop(file);

        let file = EnvironmentFile::write(&[], &HashMap::new()).unwrap();
        let path = file.path().to_path_buf();
        drop(file);
        assert!(!path.exists(), "an unread file is deleted on drop");
    }

    /// H1: the launcher takes only a file of the launch folder, named as the
    /// editor names them, and only with the contents the editor wrote.
    #[test]
    fn only_an_untouched_environment_file_in_the_launch_folder_is_taken() {
        let other = tempfile::NamedTempFile::new().unwrap();
        let other_name = other.path().file_name().unwrap().to_str().unwrap();
        assert!(take_environment_file(&format!("{other_name}.{}", "0".repeat(64))).is_err());
        assert!(other.path().exists(), "another file is left alone");
        assert!(!is_environment_file_name("sandbox-environment-xyz"));
        assert!(take_environment_file("..\\sandbox-environment-0.0").is_err());

        let file = EnvironmentFile::write(b"policy", &HashMap::new()).unwrap();
        assert!(file.path().starts_with(launch_folder().unwrap()));
        std::fs::write(file.path(), b"\x06\0\0\0wider!PATH=C:\\x\0").unwrap();
        let error = take_environment_file(&file.token()).unwrap_err();
        assert!(
            format!("{error:#}").contains("not the one the editor wrote"),
            "{error:#}"
        );
        assert!(
            !file.path().exists(),
            "a changed file is deleted all the same"
        );
    }

    /// H1: a write grant may not reach the launch folder or hold the editor's
    /// temporary folder.
    #[test]
    fn grants_over_the_launch_folder_or_the_temporary_folder_are_refused() {
        let launch = prepare_launch_folder().unwrap();
        let temporary = temporary_folder();
        let refused = |root: &Path| {
            matches!(
                refuse_editor_folders(&[root.to_path_buf()], &launch, &temporary),
                Err(SandboxError::InvalidRequest(_))
            )
        };
        assert!(refused(&launch));
        assert!(refused(launch.parent().unwrap()));
        assert!(refused(&launch.join("inside")));
        assert!(refused(&temporary));
        assert!(refused(temporary.parent().unwrap()));
        let project = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(project.path()).unwrap();
        assert!(
            !refused(&project),
            "a project inside the temporary folder is fine"
        );

        let shouted = PathBuf::from(launch.to_string_lossy().to_uppercase());
        assert!(refused(&shouted));
        let result = native_fs_input(
            false,
            &[capture(launch.parent().unwrap())],
            &[],
            &[],
            &project.join("home"),
        );
        assert!(
            matches!(result, Err(SandboxError::InvalidRequest(_))),
            "{result:?}"
        );
    }

    /// H1: a policy whose read-write entries reach the launch folder, or that
    /// does not hide it, is not launched.
    #[test]
    fn the_launch_folder_must_be_hidden_by_the_policy() {
        let launch = prepare_launch_folder().unwrap();
        let app = launch.parent().unwrap().to_path_buf();
        let local = app.parent().unwrap().to_path_buf();
        assert!(ensure_launch_folder_is_hidden(&[], std::slice::from_ref(&launch)).is_ok());
        assert!(
            ensure_launch_folder_is_hidden(
                std::slice::from_ref(&local),
                std::slice::from_ref(&app)
            )
            .is_ok()
        );
        assert!(ensure_launch_folder_is_hidden(&[], &[]).is_err());
        assert!(
            ensure_launch_folder_is_hidden(
                std::slice::from_ref(&launch),
                std::slice::from_ref(&launch)
            )
            .is_err()
        );
        assert!(
            ensure_launch_folder_is_hidden(&[launch.join("x")], std::slice::from_ref(&app))
                .is_err()
        );
        assert!(
            ensure_launch_folder_is_hidden(
                std::slice::from_ref(&launch),
                std::slice::from_ref(&app)
            )
            .is_err()
        );
    }

    /// L2: a WSL path whose names would read differently on Windows is not
    /// mapped, and names below the drive letter must match exactly.
    #[test]
    fn wsl_approved_grants_match_exactly_below_the_drive_letter() {
        assert_eq!(drive_path_from_wsl_mount(Path::new("/mnt/c/a\\b")), None);
        assert_eq!(drive_path_from_wsl_mount(Path::new("/mnt/c/a:b")), None);
        assert!(is_the_approved_folder(
            Path::new(r"C:\Users\me"),
            Path::new(r"c:\Users\me")
        ));
        assert!(!is_the_approved_folder(
            Path::new(r"C:\Users\me"),
            Path::new(r"C:\users\me")
        ));
        assert!(!is_the_approved_folder(
            Path::new(r"C:\Users\me\x"),
            Path::new(r"C:\Users\me")
        ));
    }

    /// M2: the addresses this computer holds are refused, others are not.
    #[test]
    fn the_addresses_of_this_computer_are_refused() {
        assert!(is_an_address_of_this_computer("127.0.0.1".parse().unwrap()));
        assert!(is_an_address_of_this_computer(
            "::ffff:127.0.0.1".parse().unwrap()
        ));
        assert!(!is_an_address_of_this_computer(
            "192.0.2.1".parse().unwrap()
        ));
        let decision =
            http_proxy::DestinationPolicy::evaluate(&PublicAddressesOnly, "127.0.0.1", 80);
        assert!(matches!(
            decision,
            http_proxy::PolicyDecision::Allow {
                permit_local_addresses: false
            }
        ));
    }

    /// N2: the ceiling around every proxy of this sandbox refuses this
    /// computer's own addresses and names, with or without an editor-wide
    /// ceiling, and otherwise decides as that ceiling does.
    #[test]
    fn every_proxy_refuses_the_addresses_and_names_of_this_computer() {
        use http_proxy::{DestinationPolicy as _, PolicyDecision};
        use std::sync::Arc;

        struct OnlyExampleCom;
        impl http_proxy::DestinationPolicy for OnlyExampleCom {
            fn evaluate(&self, host: &str, _port: u16) -> PolicyDecision {
                if host == "example.com" {
                    PolicyDecision::Allow {
                        permit_local_addresses: true,
                    }
                } else {
                    PolicyDecision::Deny(http_proxy::DenyReason::HostNotInAllowlist {
                        host: host.to_string(),
                    })
                }
            }

            fn forbids_address(&self, address: std::net::IpAddr) -> bool {
                address == std::net::IpAddr::from([192, 0, 2, 9])
            }
        }

        // The address this computer would send from, read without sending
        // anything.
        let outbound = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|socket| {
                socket.connect("192.0.2.1:9")?;
                socket.local_addr()
            })
            .map(|address| address.ip())
            .ok()
            .filter(|address| !address.is_unspecified());
        let computer_name = std::env::var("COMPUTERNAME")
            .expect("Windows names the computer")
            .to_ascii_lowercase();

        for ceiling in [
            None,
            Some(Arc::new(OnlyExampleCom) as Arc<dyn http_proxy::DestinationPolicy>),
        ] {
            let with_ceiling = ceiling.is_some();
            let policy = ThisComputerRefused { ceiling };
            assert!(policy.forbids_address("127.0.0.1".parse().unwrap()));
            if let Some(outbound) = outbound {
                assert!(
                    policy.forbids_address(outbound),
                    "{outbound} is this computer's"
                );
            }
            assert!(!policy.forbids_address("192.0.2.1".parse().unwrap()));
            assert_eq!(
                policy.forbids_address("192.0.2.9".parse().unwrap()),
                with_ceiling
            );
            assert!(policy.forbids_host_name(&computer_name));
            assert!(!policy.forbids_host_name("example.com"));
            assert!(matches!(
                policy.evaluate("example.com", 443),
                PolicyDecision::Allow {
                    permit_local_addresses: true
                }
            ));
            assert_eq!(
                matches!(policy.evaluate("example.org", 443), PolicyDecision::Deny(_)),
                with_ceiling
            );
        }
    }
}
