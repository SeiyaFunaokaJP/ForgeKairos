//! ADR-F107: the Windows-native sandbox's own half of a policy — which folders
//! the launcher grants, protects and hides, worked out from what the editor
//! asked for — and the file that carries a command's environment to the
//! launcher, so that nothing of the editor's own environment reaches it.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context as _, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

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
        if component == "." || component == ".." {
            return None;
        }
        drive_path.push(component);
    }
    Some(drive_path)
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
    if !paths_equal(&canonical, &approved) {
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
    let roots: &[PathBuf] = if allow_fs_write { &[] } else { &writable };
    let mut denied = Vec::new();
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
        if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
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
        // Naming it would make PSEC refuse the whole policy; no command could
        // write it anyway.
        if windows_psec::is_held_without_read_sharing(&child) {
            log::info!(
                "[sandbox] granting no write on {} (another program holds it open)",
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

/// R5: a command's whole environment, and the policy it runs under, written
/// for the launcher to read once. The launcher builds the command's environment
/// from it alone and deletes it; whatever the launcher never read is deleted
/// when this is dropped.
///
/// The contents are the policy's length (4 bytes, little-endian), the policy,
/// and `NAME=VALUE\0` for each variable.
///
/// It lies in this account's temporary folder, inside `AppData`, which no
/// command in the Windows-native sandbox can read.
#[derive(Debug)]
pub(crate) struct EnvironmentFile {
    path: PathBuf,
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
        let path = std::env::temp_dir().join(name);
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
        let environment_file = Self { path };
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

    /// The launcher argument that names this file.
    pub(crate) fn token(&self) -> Result<String, SandboxError> {
        let path = self.path.to_str().ok_or_else(|| {
            SandboxError::Io(format!(
                "the temporary folder `{}` is not valid Unicode",
                self.path.display()
            ))
        })?;
        Ok(URL_SAFE_NO_PAD.encode(path))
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

/// The launcher's half of [`EnvironmentFile`]: read the file `token` names and
/// delete it, whether or not it could be read. Returns the policy (empty when
/// the file carries none) and the variables.
pub(crate) fn take_environment_file(
    token: &str,
) -> anyhow::Result<(Vec<u8>, Vec<(String, String)>)> {
    let path = URL_SAFE_NO_PAD
        .decode(token)
        .context("malformed environment token")?;
    let path = PathBuf::from(String::from_utf8(path).context("malformed environment token")?);
    ensure!(
        path.is_absolute()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_environment_file_name),
        "`{}` is not a sandbox environment file",
        path.display()
    );
    let contents = std::fs::read(&path);
    let removed = std::fs::remove_file(&path);
    let contents = contents.with_context(|| format!("failed to read `{}`", path.display()))?;
    removed.with_context(|| format!("failed to delete `{}`", path.display()))?;
    parse_contents(&contents)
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
        // WSL keeps the case it was given, and names the drive in lower case.
        let wsl_canonical = format!(
            "/mnt/{}/{}",
            drive.to_ascii_lowercase(),
            rest.replace('\\', "/").to_lowercase()
        );
        let location = HostFilesystemLocation::reopen(text, &wsl_canonical).unwrap();
        let native = native_writable_location(&location).expect("still the approved folder");
        assert_eq!(native.windows_canonical_path(), canonical);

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
        let (policy, variables) = take_environment_file(&file.token().unwrap()).unwrap();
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

    #[test]
    fn only_an_environment_file_is_taken() {
        let other = tempfile::NamedTempFile::new().unwrap();
        let token = URL_SAFE_NO_PAD.encode(other.path().to_str().unwrap());
        assert!(take_environment_file(&token).is_err());
        assert!(other.path().exists(), "another file is left alone");
        assert!(!is_environment_file_name("sandbox-environment-xyz"));
    }
}
