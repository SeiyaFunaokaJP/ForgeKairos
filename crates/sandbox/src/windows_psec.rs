//! Native Windows sandbox built on the Process Security Environment (PSEC) API.

use std::ffi::{CStr, OsStr, OsString, c_void};
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::WINDOWS_NATIVE_SANDBOX_FAILURE_MARKER;
use crate::windows_native::{self, PsecFsInput};

use anyhow::{Context as _, Result, anyhow, ensure};
#[cfg(test)]
use base64::Engine as _;
#[cfg(test)]
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flatbuffers::{FlatBufferBuilder, ForwardsUOffset, VOffsetT, Vector};
use windows::Win32::Foundation::{
    ERROR_INVALID_DRIVE, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, TRUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_NAME_NORMALIZED,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING,
};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::Win32::System::Console::{
    GetConsoleWindow, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleCtrlHandler,
};
use windows::Win32::System::Diagnostics::Debug::{
    GetErrorMode, SEM_NOGPFAULTERRORBOX, SetErrorMode, THREAD_ERROR_MODE,
};
use windows::Win32::System::Environment::GetCommandLineW;
use windows::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, QueryInformationJobObject,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::Win32::System::WindowsProgramming::{DRIVE_FIXED, PROC_THREAD_ATTRIBUTE_INPUT};
use windows_core::{BOOL, HRESULT, PCSTR, PCWSTR, PWSTR};

/// Argv flag that makes the CLI act as the PSEC launcher.
pub(crate) const LAUNCHER_FLAG: &str = "--windows-sandbox-launcher";

/// Vtable offset of the spec's `fs_read_write` field, which the launcher also
/// reads back to pin the granted folders.
const FS_READ_WRITE: VOffsetT = 12;

/// The network access a PSEC-sandboxed command gets.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NetworkAccess {
    /// All network access blocked.
    None,
    /// Only `127.0.0.1:<port>`, the in-process HTTP/HTTPS proxy.
    LocalhostPort(u16),
    /// All outbound network access allowed.
    All,
}

/// Turn the crate's filesystem/network intent into a PSEC 1.0 policy.
#[cfg(test)]
fn build_spec(fs: &PsecFsInput, network: NetworkAccess) -> Result<Vec<u8>> {
    let paths = policy_paths(fs);
    log::debug!("[sandbox] PSEC policy: {paths:?}, network {network:?}");
    encode_spec(&paths, network)
}

/// The paths a PSEC policy grants or denies.
#[derive(Debug, Default)]
pub(crate) struct PolicyPaths {
    pub(crate) read_write: Vec<PathBuf>,
    pub(crate) read_only: Vec<PathBuf>,
    pub(crate) denied: Vec<PathBuf>,
}

/// The paths that enforce `fs`. In PSEC the most specific path wins.
pub(crate) fn policy_paths(fs: &PsecFsInput) -> PolicyPaths {
    policy_paths_on(fs, &fixed_drive_roots())
}

fn policy_paths_on(fs: &PsecFsInput, roots: &[PathBuf]) -> PolicyPaths {
    // NTFS compares names case-insensitively, so these comparisons do too.
    let is_within = |path: &Path, ancestors: &[PathBuf]| {
        ancestors
            .iter()
            .any(|ancestor| windows_native::path_is_within(path, ancestor))
    };

    let granted: Vec<PathBuf> = if fs.allow_fs_write {
        // A read-write grant on a volume root doesn't apply to anything inside it.
        roots
            .iter()
            .flat_map(|root| top_level_directories(root))
            .collect()
    } else {
        fs.writable.clone()
    };
    // PSEC can only protect a path that exists when the environment is created,
    // so a grant that holds a protected entry that isn't there yet is replaced
    // by what it holds, leaving the grant's own folder read-only.
    let kept_as_they_are: Vec<PathBuf> = fs.protected.iter().chain(&fs.denied).cloned().collect();
    let mut read_write =
        windows_native::carve_read_write(&granted, &fs.carve_targets, &kept_as_they_are);
    // Reads are allowed everywhere.
    let mut read_only: Vec<PathBuf> = roots
        .iter()
        .cloned()
        .chain(
            fs.protected
                .iter()
                .filter(|path| !matches!(path.try_exists(), Ok(false)))
                .cloned(),
        )
        .collect();

    // A path allowing reads gets the access the rest of the policy gives it.
    for path in &fs.allowing {
        if (fs.allow_fs_write || is_within(path, &fs.writable)) && !is_within(path, &fs.protected) {
            read_write.push(path.clone());
        } else {
            read_only.push(path.clone());
        }
    }

    // A grant inside a denied path would override the deny, unless a path allowing
    // reads covers it.
    let is_hidden = |path: &PathBuf| is_within(path, &fs.denied) && !is_within(path, &fs.allowing);
    read_write.retain(|path| !is_hidden(path));
    read_only.retain(|path| !is_hidden(path));
    PolicyPaths {
        read_write,
        read_only,
        denied: fs.denied.clone(),
    }
}

/// Encode a PSEC 1.0 policy FlatBuffer.
///
/// The layout follows the PSEC FlatBuffers schema:
/// <https://github.com/microsoft/mxc/blob/main/external/windows-sdk/ProcessSecurityEnvironment.fbs>.
pub(crate) fn encode_spec(paths: &PolicyPaths, network: NetworkAccess) -> Result<Vec<u8>> {
    // Vtable offsets (`4 + 2 * field index`) and enum values from the schema.
    const VERSION: VOffsetT = 4;
    const CAPABILITIES: VOffsetT = 6;
    const UI_RESTRICTIONS: VOffsetT = 10;
    const FS_READ_ONLY: VOffsetT = 14;
    const FS_DENY: VOffsetT = 16;
    const NETWORK_POLICY: VOffsetT = 18;
    const NETWORK_POLICY_PROXY: VOffsetT = 4;
    const NETWORK_POLICY_EGRESS: VOffsetT = 6;
    const NETWORK_POLICY_ALLOWED_APPCONTAINER_PEER: VOffsetT = 8;
    const PROXY_INFO_URL: VOffsetT = 4;
    const ENDPOINT_POLICY_DEFAULT_ACTION: VOffsetT = 4;
    const FILTER_ACTION_DENY: i8 = 0;
    const FILTER_ACTION_ALLOW: i8 = 1;

    let mut builder = FlatBufferBuilder::with_capacity(1024);
    // Child objects must be finished before the table that refers to them is started.
    let mut path_vector = |paths: &[PathBuf]| {
        (!paths.is_empty()).then(|| {
            let paths: Vec<_> = paths
                .iter()
                .map(|path| builder.create_string(&path.to_string_lossy()))
                .collect();
            builder.create_vector(&paths)
        })
    };
    let read_write = path_vector(&paths.read_write);
    let read_only = path_vector(&paths.read_only);
    let deny = path_vector(&paths.denied);
    let capabilities = match network {
        NetworkAccess::None => None,
        // Reaching a loopback listener in another process needs both of these.
        NetworkAccess::LocalhostPort(_) => Some("privateNetworkClientServer,networkLoopback"),
        // Without `networkLoopback`, PSEC blocks every loopback connection,
        // whatever the egress policy says.
        NetworkAccess::All => Some("internetClient,privateNetworkClientServer,networkLoopback"),
    }
    .map(|capabilities| builder.create_string(capabilities));

    let network_policy = match network {
        NetworkAccess::LocalhostPort(port) => {
            // With a proxy set, PSEC only allows connections to the proxy's address and
            // port. A proxy without a package identity also needs a peer name, which can
            // be anything.
            let url = builder.create_string(&format!("http://127.0.0.1:{port}"));
            let peer = builder.create_string("Zed");
            let proxy = builder.start_table();
            builder.push_slot_always(PROXY_INFO_URL, url);
            let proxy = builder.end_table(proxy);

            let network_policy = builder.start_table();
            builder.push_slot_always(NETWORK_POLICY_PROXY, proxy);
            builder.push_slot_always(NETWORK_POLICY_ALLOWED_APPCONTAINER_PEER, peer);
            builder.end_table(network_policy)
        }
        NetworkAccess::None | NetworkAccess::All => {
            let egress = builder.start_table();
            let default_action = if matches!(network, NetworkAccess::All) {
                FILTER_ACTION_ALLOW
            } else {
                FILTER_ACTION_DENY
            };
            builder.push_slot(
                ENDPOINT_POLICY_DEFAULT_ACTION,
                default_action,
                FILTER_ACTION_DENY,
            );
            let egress = builder.end_table(egress);

            let network_policy = builder.start_table();
            builder.push_slot_always(NETWORK_POLICY_EGRESS, egress);
            builder.end_table(network_policy)
        }
    };

    let root = builder.start_table();
    // The inline `SchemaVersion { major: 1, minor: 0 }` struct: two
    // little-endian `uint16`s, written as one `u32`.
    builder.push_slot_always::<u32>(VERSION, 1);
    if let Some(capabilities) = capabilities {
        builder.push_slot_always(CAPABILITIES, capabilities);
    }
    // Block access to the clipboard, which can hold secrets.
    builder.push_slot::<u64>(
        UI_RESTRICTIONS,
        u64::from(JOB_OBJECT_UILIMIT_READCLIPBOARD.0 | JOB_OBJECT_UILIMIT_WRITECLIPBOARD.0),
        0,
    );
    if let Some(read_write) = read_write {
        builder.push_slot_always(FS_READ_WRITE, read_write);
    }
    if let Some(read_only) = read_only {
        builder.push_slot_always(FS_READ_ONLY, read_only);
    }
    if let Some(deny) = deny {
        builder.push_slot_always(FS_DENY, deny);
    }
    builder.push_slot_always(NETWORK_POLICY, network_policy);
    let root = builder.end_table(root);
    builder.required(root, VERSION, "version");
    builder.finish(root, Some("PSEC"));
    Ok(builder.finished_data().to_vec())
}

/// Wrap `program args` so it runs through the launcher under the policy and
/// with the environment in the file `environment_token` names. The policy
/// travels in the file because a carved grant can make it longer than a
/// command line may be.
pub(crate) fn wrap_invocation(
    environment_token: String,
    program: String,
    args: Vec<String>,
) -> Result<(String, Vec<String>)> {
    let launcher = launcher_path()?;
    let launcher = launcher
        .to_str()
        .ok_or_else(|| anyhow!("the CLI path is not valid UTF-8: {}", launcher.display()))?
        .to_string();
    let mut launcher_args = Vec::with_capacity(args.len() + 4);
    launcher_args.push(LAUNCHER_FLAG.to_string());
    launcher_args.push(POLICY_IN_FILE.to_string());
    launcher_args.push(environment_token);
    launcher_args.push(program);
    launcher_args.extend(args);
    Ok((launcher, launcher_args))
}

/// The launcher an embedding application named with [`set_launcher_path`].
static LAUNCHER_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Use `path` as the launcher instead of the CLI, for an application that
/// embeds this crate and ships its own console program. That program must call
/// [`run_launcher_if_invoked`] first thing in `main`. Only the first call has
/// any effect.
pub fn set_launcher_path(path: PathBuf) {
    LAUNCHER_PATH.get_or_init(|| path);
}

pub(crate) fn launcher_path() -> Result<PathBuf> {
    if let Some(launcher) = LAUNCHER_PATH.get() {
        return Ok(dunce::simplified(launcher).to_path_buf());
    }
    // The launcher has to itself be a console-subsystem program, so it's implemented
    // in the CLI executable.
    let launcher = util::get_zed_cli_path()
        .context("in a development build, run `cargo build -p cli`")
        .context("could not find the CLI, which starts sandboxed commands")?;
    Ok(dunce::simplified(&launcher).to_path_buf())
}

pub(crate) fn check_version_supported() -> Result<()> {
    ensure!(
        exports()?.supports_version(1, 0)?,
        "this Windows build does not support Process Security Environment 1.0"
    );
    Ok(())
}

/// Whether the drive with this letter is a fixed (local, non-removable) drive.
pub(crate) fn is_fixed_drive(letter: u8) -> bool {
    let root = wide(&format!("{}:\\", char::from(letter.to_ascii_uppercase())));
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED }
}

/// Whether the launcher will be able to pin `path` ([`pin_folder`] opens it
/// the same way). One it can't open, such as another account's folder or a
/// file another program holds open without sharing it (PSEC refuses a policy
/// naming the latter too), is not granted at all (L1).
pub(crate) fn can_be_pinned(path: &Path) -> bool {
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    match unsafe {
        CreateFileW(
            PCWSTR(wide_path.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    } {
        Ok(handle) => {
            drop(unsafe { OwnedHandle::from_raw_handle(handle.0) });
            true
        }
        Err(_) => false,
    }
}

/// H1: read the launch file at `path` and delete it. It is opened without
/// following a reparse point and without letting anyone else write or delete
/// it while it is read, and it is deleted when the handle closes, whatever
/// happens after this.
pub(crate) fn read_and_delete_launch_file(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read as _;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        GetFileInformationByHandle,
    };
    const MAXIMUM_SIZE: u64 = 64 * 1024 * 1024;

    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide_path.as_ptr()),
            FILE_GENERIC_READ.0 | DELETE.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_DELETE_ON_CLOSE,
            None,
        )
    }
    .with_context(|| format!("failed to open `{}`", path.display()))?;
    let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut information) }
        .with_context(|| format!("failed to inspect `{}`", path.display()))?;
    ensure!(
        information.dwFileAttributes
            & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0)
            == 0,
        "`{}` is not a plain file",
        path.display()
    );
    let size = (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow);
    ensure!(size <= MAXIMUM_SIZE, "`{}` is too large", path.display());
    let mut contents = Vec::new();
    std::fs::File::from(handle)
        .read_to_end(&mut contents)
        .with_context(|| format!("failed to read `{}`", path.display()))?;
    Ok(contents)
}

/// What a launcher failure is about, printed after
/// [`WINDOWS_NATIVE_SANDBOX_FAILURE_MARKER`] so that the editor can explain it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LauncherCode {
    UnsupportedWindows,
    LauncherArgs,
    EnvFile,
    GrantRedirected,
    CreateFailed,
    DevDriveFilter,
    StartFailed,
}

impl LauncherCode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedWindows => "unsupported-windows",
            Self::LauncherArgs => "launcher-args",
            Self::EnvFile => "env-file",
            Self::GrantRedirected => "grant-redirected",
            Self::CreateFailed => "create-failed",
            Self::DevDriveFilter => "dev-drive-filter",
            Self::StartFailed => "start-failed",
        }
    }
}

#[derive(Debug)]
struct LauncherFailure {
    code: LauncherCode,
    error: anyhow::Error,
}

impl LauncherFailure {
    /// The line the launcher prints: one line, so that the editor can find it
    /// in the command's output.
    fn line(&self) -> String {
        let detail = format!("{:#}", self.error).replace(['\r', '\n'], " ");
        format!(
            "{WINDOWS_NATIVE_SANDBOX_FAILURE_MARKER}{}: {}",
            self.code.as_str(),
            detail.trim()
        )
    }
}

trait LauncherResultExt<T> {
    fn or_fail(self, code: LauncherCode) -> Result<T, LauncherFailure>;
}

impl<T, E: Into<anyhow::Error>> LauncherResultExt<T> for Result<T, E> {
    fn or_fail(self, code: LauncherCode) -> Result<T, LauncherFailure> {
        self.map_err(|error| LauncherFailure {
            code,
            error: error.into(),
        })
    }
}

/// If this process was started as the launcher, run the sandboxed command and
/// exit with its exit code. Returns normally otherwise.
pub fn run_launcher_if_invoked() {
    if std::env::args_os().nth(1).as_deref() != Some(OsStr::new(LAUNCHER_FLAG)) {
        return;
    }
    let exit_code = match unsafe { GetCommandLineW().to_string() }
        .context("the command line is not valid UTF-16")
        .or_fail(LauncherCode::LauncherArgs)
        .and_then(|command_line| run_launcher(&command_line, None))
    {
        Ok(exit_code) => exit_code as i32,
        Err(failure) => {
            eprintln!("{}", failure.line());
            126
        }
    };
    std::process::exit(exit_code);
}

/// The spec argument that says the policy is in the environment file.
const POLICY_IN_FILE: &str = "-";

/// The parts of the launcher's command line: `<flag> <spec> <environment token>
/// <command>`, where the command is the rest of the line verbatim, so that the
/// quoting of whoever started the launcher is kept. The spec is the policy in
/// base64url, or [`POLICY_IN_FILE`].
struct LauncherArguments<'a> {
    spec: &'a str,
    environment_token: &'a str,
    command: &'a str,
}

impl<'a> LauncherArguments<'a> {
    fn parse(command_line: &'a str) -> Result<Self> {
        let (_, rest) = command_line
            .split_once(LAUNCHER_FLAG)
            .context("missing launcher flag")?;
        let (spec, rest) = rest
            .trim_start()
            .split_once(' ')
            .context("missing environment token")?;
        let (environment_token, command) = rest
            .trim_start()
            .split_once(' ')
            .context("missing sandboxed command")?;
        let command = command.trim_start();
        ensure!(!command.is_empty(), "missing sandboxed command");
        Ok(Self {
            spec,
            environment_token,
            command,
        })
    }
}

/// The token that makes the launcher pass on its own environment; only the
/// tests in this module use it.
#[cfg(test)]
const INHERIT_ENVIRONMENT_TOKEN: &str = "-";

/// L3: only the tests in this module give the policy on the command line;
/// the editor always hands it over in the environment file.
#[cfg(test)]
fn inline_policy(spec: &str) -> Result<Vec<u8>, LauncherFailure> {
    URL_SAFE_NO_PAD
        .decode(spec)
        .context("malformed sandbox policy")
        .or_fail(LauncherCode::LauncherArgs)
}

#[cfg(not(test))]
fn inline_policy(_spec: &str) -> Result<Vec<u8>, LauncherFailure> {
    Err(anyhow!(
        "the sandbox policy must come in the environment file"
    ))
    .or_fail(LauncherCode::LauncherArgs)
}

/// What the launcher reads from the environment file: the policy, when the
/// file carries one, and the command's environment block.
struct LaunchInput {
    policy: Option<Vec<u8>>,
    environment_block: Vec<u16>,
}

/// Read the file the token names, which is deleted whether or not it can be
/// read.
fn take_launch_input(environment_token: &str) -> Result<LaunchInput> {
    #[cfg(test)]
    if environment_token == INHERIT_ENVIRONMENT_TOKEN {
        return Ok(LaunchInput {
            policy: None,
            environment_block: inherited_environment_block()?,
        });
    }
    let (policy, mut variables) = windows_native::take_environment_file(environment_token)?;
    // PSEC refuses to start a command whose environment has no `LOCALAPPDATA`
    // (`ERROR_ENVVAR_NOT_FOUND`): it replaces the value with the sandbox's own
    // folder, as it does `TEMP` and `TMP`, so the value given here is never seen.
    if !variables
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(PSEC_REPLACED_VARIABLE))
        && let Some(value) = std::env::var_os(PSEC_REPLACED_VARIABLE)
    {
        variables.push((
            PSEC_REPLACED_VARIABLE.to_string(),
            value.to_string_lossy().into_owned(),
        ));
    }
    Ok(LaunchInput {
        policy: (!policy.is_empty()).then_some(policy),
        environment_block: environment_block(variables),
    })
}

const PSEC_REPLACED_VARIABLE: &str = "LOCALAPPDATA";

/// The variables as a `CREATE_UNICODE_ENVIRONMENT` block, sorted by name
/// without regard to case as Windows expects, one entry per name.
fn environment_block(mut variables: Vec<(String, String)>) -> Vec<u16> {
    variables.sort_by(|(left, _), (right, _)| {
        left.to_uppercase()
            .cmp(&right.to_uppercase())
            .then_with(|| left.cmp(right))
    });
    variables.dedup_by(|later, earlier| later.0.eq_ignore_ascii_case(&earlier.0));
    let mut block = Vec::new();
    for (name, value) in variables {
        block.extend(format!("{name}={value}").encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
fn inherited_environment_block() -> Result<Vec<u16>> {
    use windows::Win32::System::Environment::{FreeEnvironmentStringsW, GetEnvironmentStringsW};
    let block = unsafe { GetEnvironmentStringsW() };
    let mut copy = Vec::new();
    let mut index = 0usize;
    loop {
        let unit = unsafe { *block.0.add(index) };
        let next = unsafe { *block.0.add(index + 1) };
        copy.push(unit);
        if unit == 0 && next == 0 {
            copy.push(0);
            break;
        }
        index += 1;
    }
    unsafe { FreeEnvironmentStringsW(block) }.context("failed to free the environment block")?;
    Ok(copy)
}

/// Run the command after `<launcher> <flag> <spec> <environment token> ` under
/// the encoded spec, in `current_directory` or else the launcher's own.
fn run_launcher(
    command_line: &str,
    current_directory: Option<&Path>,
) -> Result<u32, LauncherFailure> {
    let arguments = LauncherArguments::parse(command_line).or_fail(LauncherCode::LauncherArgs)?;
    // Taken first, so that the file holding the environment is gone whatever
    // fails after this.
    let LaunchInput {
        policy,
        environment_block,
    } = take_launch_input(arguments.environment_token).or_fail(LauncherCode::EnvFile)?;
    let spec = if arguments.spec == POLICY_IN_FILE {
        policy
            .context("the environment file carries no sandbox policy")
            .or_fail(LauncherCode::EnvFile)?
    } else {
        inline_policy(arguments.spec)?
    };
    check_version_supported().or_fail(LauncherCode::UnsupportedWindows)?;

    // Ctrl+C reaches every process attached to the console.
    // The launcher shouldn't exit on Ctrl+C so that it can report its exit code.
    unsafe extern "system" fn ignore_console_control(_: u32) -> BOOL {
        TRUE
    }
    unsafe { SetConsoleCtrlHandler(Some(ignore_console_control), true) }
        .context("failed to install the console control handler")
        .or_fail(LauncherCode::StartFailed)?;

    // Disable Windows Error Reporting inside the sandbox, since it doesn't complete properly there.
    unsafe { SetErrorMode(THREAD_ERROR_MODE(GetErrorMode()) | SEM_NOGPFAULTERRORBOX) };

    // PSEC resolves each read-write path when the environment is created.
    // To make sure a path approved by the user hasn't since become a junction to somewhere else,
    // we open each folder (without sharing DELETE access, so it can't be renamed) and check it still
    // resolves to the same path. The handles stay open until the environment exists.
    let pinned_folders = pin_read_write_folders(&spec)?;
    let environment = SecurityEnvironment::create(&spec).map_err(|error| {
        let code = if error
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|error| error.code() == ERROR_INVALID_DRIVE.to_hresult())
        {
            LauncherCode::DevDriveFilter
        } else {
            LauncherCode::CreateFailed
        };
        LauncherFailure { code, error }
    })?;
    drop(pinned_folders);

    start_and_wait(
        &environment,
        arguments.command,
        &environment_block,
        current_directory,
    )
    .or_fail(LauncherCode::StartFailed)
}

fn start_and_wait(
    environment: &SecurityEnvironment,
    command: &str,
    environment_block: &[u16],
    current_directory: Option<&Path>,
) -> Result<u32> {
    // PSEC launch doesn't copy standard handles into the child by default, so pass them explicitly.
    let std_handles = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .map(|kind| unsafe { GetStdHandle(kind) }.unwrap_or_default());
    let mut inherited_handles = Vec::new();
    for handle in std_handles {
        if handle.is_invalid() || handle.0.is_null() || inherited_handles.contains(&handle) {
            continue;
        }
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
            .context("failed to make a std handle inheritable")?;
        inherited_handles.push(handle);
    }

    let attribute_count = 1 + u32::from(!inherited_handles.is_empty());
    let mut size = 0;
    // The sizing call always fails with `ERROR_INSUFFICIENT_BUFFER`; it only reports `size`.
    unsafe { InitializeProcThreadAttributeList(None, attribute_count, None, &mut size) }.ok();
    let mut attribute_storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let attribute_list = LPPROC_THREAD_ATTRIBUTE_LIST(attribute_storage.as_mut_ptr().cast());
    unsafe {
        InitializeProcThreadAttributeList(Some(attribute_list), attribute_count, None, &mut size)
    }
    .context("failed to initialize the process attribute list")?;
    let attached = unsafe {
        UpdateProcThreadAttribute(
            attribute_list,
            0,
            // `ProcThreadAttributeSecurityEnvironment` (35).
            35 | PROC_THREAD_ATTRIBUTE_INPUT as usize,
            Some((&raw const environment.0).cast()),
            std::mem::size_of::<HANDLE>(),
            None,
            None,
        )
    }
    .context("failed to attach the process security environment")
    .and_then(|()| {
        if inherited_handles.is_empty() {
            return Ok(());
        }
        unsafe {
            UpdateProcThreadAttribute(
                attribute_list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(inherited_handles.as_ptr().cast()),
                std::mem::size_of_val(inherited_handles.as_slice()),
                None,
                None,
            )
        }
        .context("failed to set the inherited handle list")
    });
    if let Err(error) = attached {
        unsafe { DeleteProcThreadAttributeList(attribute_list) };
        return Err(error);
    }

    let startup_info = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: std_handles[0],
            hStdOutput: std_handles[1],
            hStdError: std_handles[2],
            ..Default::default()
        },
        lpAttributeList: attribute_list,
    };

    let mut command_line = wide(command);
    let mut creation_flags = EXTENDED_STARTUPINFO_PRESENT;
    if unsafe { GetConsoleWindow() }.is_invalid() {
        creation_flags |= CREATE_NO_WINDOW;
    }

    // To launch a packaged (MSIX) app with PSEC, the child process needs to break away from any job that's present.
    // The job might not allow breakaway; we'll only try if it's allowed.
    // https://github.com/microsoft/mxc/issues/1754
    if current_job_limits().is_some_and(|flags| flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK.0 != 0) {
        creation_flags |= CREATE_BREAKAWAY_FROM_JOB;
    }

    let mut process_information = PROCESS_INFORMATION::default();
    // The command gets the environment it was given and nothing of the
    // launcher's own. PSEC still replaces `TEMP`, `TMP` and `LOCALAPPDATA` with
    // the sandbox's own.
    let current_directory = current_directory.map(|directory| {
        directory
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<u16>>()
    });
    let created = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            !inherited_handles.is_empty(),
            creation_flags | CREATE_UNICODE_ENVIRONMENT,
            Some(environment_block.as_ptr().cast()),
            current_directory
                .as_ref()
                .map_or(PCWSTR::null(), |directory| PCWSTR(directory.as_ptr())),
            &startup_info.StartupInfo,
            &mut process_information,
        )
    };
    unsafe { DeleteProcThreadAttributeList(attribute_list) };
    created.with_context(|| format!("failed to start `{command}` in the sandbox"))?;
    let process = unsafe { OwnedHandle::from_raw_handle(process_information.hProcess.0) };
    let _thread = unsafe { OwnedHandle::from_raw_handle(process_information.hThread.0) };

    unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), INFINITE) };
    let mut exit_code = 0u32;
    unsafe { GetExitCodeProcess(HANDLE(process.as_raw_handle()), &mut exit_code) }
        .context("failed to read the sandboxed command's exit code")?;
    Ok(exit_code)
}

type PathVector<'a> = ForwardsUOffset<Vector<'a, ForwardsUOffset<&'a str>>>;

/// The spec's root table, which [`flatbuffers::root`] verifies before reading.
struct SpecTable<'a>(flatbuffers::Table<'a>);

impl<'a> flatbuffers::Follow<'a> for SpecTable<'a> {
    type Inner = Self;

    unsafe fn follow(buffer: &'a [u8], location: usize) -> Self {
        Self(unsafe { flatbuffers::Table::new(buffer, location) })
    }
}

impl flatbuffers::Verifiable for SpecTable<'_> {
    fn run_verifier(
        verifier: &mut flatbuffers::Verifier,
        position: usize,
    ) -> std::result::Result<(), flatbuffers::InvalidFlatbuffer> {
        verifier
            .visit_table(position)?
            .visit_field::<PathVector>("fs_read_write", FS_READ_WRITE, false)?
            .finish();
        Ok(())
    }
}

fn pin_read_write_folders(spec: &[u8]) -> Result<Vec<OwnedHandle>, LauncherFailure> {
    let root = flatbuffers::root::<SpecTable>(spec)
        .context("malformed sandbox policy")
        .or_fail(LauncherCode::LauncherArgs)?;
    let paths = unsafe { root.0.get::<PathVector>(FS_READ_WRITE, None) };
    paths
        .into_iter()
        .flatten()
        .filter_map(|path| pin_folder(path).transpose())
        .collect::<Result<Vec<_>>>()
        .or_fail(LauncherCode::GrantRedirected)
}

/// Open `path` so that neither it nor any folder above it can be renamed or
/// deleted while the handle is open, then check that it still names itself.
fn pin_folder(path: &str) -> Result<Option<OwnedHandle>> {
    let wide_path: Vec<u16> = OsStr::new(path).encode_wide().chain([0]).collect();
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide_path.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    } {
        Ok(handle) => unsafe { OwnedHandle::from_raw_handle(handle.0) },
        // L1: a write grant that can't be pinned is not granted unchecked. The
        // carve already left out the files other programs hold open.
        Err(error) => {
            return Err(error).with_context(|| format!("failed to open the write grant `{path}`"));
        }
    };

    let mut buffer = vec![0u16; 32_768];
    let length = unsafe {
        GetFinalPathNameByHandleW(
            HANDLE(handle.as_raw_handle()),
            &mut buffer,
            FILE_NAME_NORMALIZED,
        )
    } as usize;
    ensure!(
        length != 0 && length < buffer.len(),
        "failed to resolve the write grant `{path}`"
    );
    let final_path = PathBuf::from(OsString::from_wide(&buffer[..length]));
    let final_path = dunce::simplified(&final_path);
    ensure!(
        final_path == Path::new(path),
        "the write grant `{path}` was redirected to `{}`",
        final_path.display()
    );
    Ok(Some(handle))
}

/// The limit flags of the job containing this process, or `None` outside a job.
fn current_job_limits() -> Option<u32> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    unsafe {
        QueryInformationJobObject(
            None,
            JobObjectExtendedLimitInformation,
            (&raw mut limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            None,
        )
    }
    .ok()?;
    Some(limits.BasicLimitInformation.LimitFlags.0)
}

fn fixed_drive_roots() -> Vec<PathBuf> {
    let drives = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|index| drives & (1 << index) != 0)
        .filter(|index| is_fixed_drive(b'A' + index))
        .map(|index| PathBuf::from(format!("{}:\\", char::from(b'A' + index))))
        .filter(|root| psec_can_use_drive(root))
        .collect()
}

/// PSEC attaches its `bfs` filter to every non-NTFS volume a policy names, and fails the whole
/// policy if it can't, for example on a Dev Drive whose filter policy refuses it. Such a drive is
/// left out of the default grants instead of breaking every sandboxed command. A policy that
/// names a path on it still fails.
fn psec_can_use_drive(root: &Path) -> bool {
    let root_name = wide(&root.to_string_lossy());
    let mut filesystem = [0u16; 32];
    let volume_information = unsafe {
        GetVolumeInformationW(
            PCWSTR(root_name.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut filesystem),
        )
    };
    if volume_information.is_err()
        || String::from_utf16_lossy(&filesystem).trim_end_matches('\0') == "NTFS"
    {
        return true;
    }
    let paths = PolicyPaths {
        read_only: vec![root.to_path_buf()],
        ..PolicyPaths::default()
    };
    match encode_spec(&paths, NetworkAccess::None)
        .and_then(|spec| SecurityEnvironment::create(&spec))
    {
        Ok(_environment) => true,
        // PSEC reports any failure to attach `bfs` as `ERROR_INVALID_DRIVE`.
        Err(error)
            if error
                .downcast_ref::<windows::core::Error>()
                .is_some_and(|error| error.code() == ERROR_INVALID_DRIVE.to_hresult()) =>
        {
            log::warn!(
                "[sandbox] leaving {} out of the sandbox: {error:#}",
                root.display()
            );
            false
        }
        Err(_) => true,
    }
}

fn top_level_directories(root: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!(
                "[sandbox] failed to list {} for writable grants: {error}",
                root.display()
            );
            return Vec::new();
        }
    };
    entries
        .filter_map(|entry| entry.ok())
        // Junctions such as `C:\Documents and Settings` report as symlinks and
        // are skipped; their targets are granted directly.
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_dir()))
        // One the launcher couldn't pin (`System Volume Information`) is left
        // out rather than fail every command.
        .filter(|entry| can_be_pinned(&entry.path()))
        .filter_map(|entry| match dunce::canonicalize(entry.path()) {
            Ok(directory) => Some(directory),
            Err(error) => {
                log::warn!(
                    "[sandbox] failed to resolve {} for writable grants: {error}",
                    entry.path().display()
                );
                None
            }
        })
        .collect()
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

type RawExport = unsafe extern "system" fn() -> isize;
type CreateProcessSecurityEnvironmentFn = unsafe extern "system" fn(
    sandbox_specification: *const c_void,
    sandbox_specification_size: u32,
    flags: u32,
    process_security_environment: *mut HANDLE,
) -> HRESULT;
type CloseProcessSecurityEnvironmentFn =
    unsafe extern "system" fn(process_security_environment: HANDLE);
type IsProcessSecurityEnvironmentVersionSupportedFn =
    unsafe extern "system" fn(major: u32, available: *mut u8, minor: *mut u32) -> HRESULT;
type QueryProcessSecurityEnvironmentSupportFn =
    unsafe extern "system" fn(support_flags: *mut u64) -> HRESULT;

/// The `processmodel.dll` exports, which only exist on recent Windows builds.
struct Exports {
    create: CreateProcessSecurityEnvironmentFn,
    close: CloseProcessSecurityEnvironmentFn,
    version_supported: Option<IsProcessSecurityEnvironmentVersionSupportedFn>,
    query_support: Option<QueryProcessSecurityEnvironmentSupportFn>,
}

fn exports() -> Result<&'static Exports> {
    static EXPORTS: OnceLock<Option<Exports>> = OnceLock::new();
    EXPORTS
        .get_or_init(|| unsafe {
            let dll = wide("processmodel.dll");
            let module =
                LoadLibraryExW(PCWSTR(dll.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let export = |name: &CStr| GetProcAddress(module, PCSTR(name.as_ptr().cast()));
            Some(Exports {
                create: std::mem::transmute::<RawExport, CreateProcessSecurityEnvironmentFn>(
                    export(c"CreateProcessSecurityEnvironment")?,
                ),
                close: std::mem::transmute::<RawExport, CloseProcessSecurityEnvironmentFn>(
                    export(c"CloseProcessSecurityEnvironment")?,
                ),
                version_supported: export(c"IsProcessSecurityEnvironmentVersionSupported").map(
                    |function| {
                        std::mem::transmute::<RawExport, IsProcessSecurityEnvironmentVersionSupportedFn>(
                            function,
                        )
                    },
                ),
                query_support: export(c"QueryProcessSecurityEnvironmentSupport").map(
                    |function| {
                        std::mem::transmute::<RawExport, QueryProcessSecurityEnvironmentSupportFn>(
                            function,
                        )
                    },
                ),
            })
        })
        .as_ref()
        .context("Process Security Environment is unavailable: processmodel.dll is missing or incomplete")
}

impl Exports {
    fn supports_version(&self, major: u32, minor: u32) -> Result<bool> {
        // Builds that predate the version query only implement 1.0.
        let Some(version_supported) = self.version_supported else {
            return Ok(major == 1 && minor == 0);
        };
        let mut available = 0u8;
        let mut supported_minor = 0u32;
        unsafe { version_supported(major, &mut available, &mut supported_minor) }
            .ok()
            .context("IsProcessSecurityEnvironmentVersionSupported failed")?;
        Ok(available != 0 && supported_minor >= minor)
    }

    fn support_flags(&self) -> Result<u64> {
        let Some(query_support) = self.query_support else {
            return Ok(0);
        };
        let mut flags = 0u64;
        unsafe { query_support(&mut flags) }
            .ok()
            .context("QueryProcessSecurityEnvironmentSupport failed")?;
        Ok(flags)
    }
}

/// Whether this Windows build can deny access to paths (`fs_deny`).
pub(crate) fn supports_fs_deny() -> bool {
    const PSE_SUPPORT_FS_DENY: u64 = 0x1;
    exports()
        .and_then(Exports::support_flags)
        .is_ok_and(|flags| flags & PSE_SUPPORT_FS_DENY != 0)
}

/// An open `HPROCESS_SECURITY_ENVIRONMENT`, closed on drop.
struct SecurityEnvironment(HANDLE);

impl SecurityEnvironment {
    fn create(spec: &[u8]) -> Result<Self> {
        const TERMINATE_ON_CLOSE: u32 = 1;
        let size = u32::try_from(spec.len()).context("sandbox policy is too large")?;
        let mut handle = HANDLE::default();
        let status = unsafe {
            (exports()?.create)(spec.as_ptr().cast(), size, TERMINATE_ON_CLOSE, &mut handle)
        };
        // Only the launcher's failure line and the log carry this detail; the
        // editor explains `dev-drive-filter` to the user in their language.
        status.ok().with_context(|| {
            if status == ERROR_INVALID_DRIVE.to_hresult() {
                "CreateProcessSecurityEnvironment failed: a path is on a Dev Drive that doesn't \
                 allow the `bfs` filter"
            } else {
                "CreateProcessSecurityEnvironment failed"
            }
        })?;
        Ok(Self(handle))
    }
}

impl Drop for SecurityEnvironment {
    fn drop(&mut self) {
        if let Ok(exports) = exports() {
            unsafe { (exports.close)(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn psec_available() -> bool {
        match check_version_supported() {
            Ok(()) => true,
            Err(error) => {
                eprintln!("skipping PSEC test: {error:#}");
                false
            }
        }
    }

    /// Run `cmd /c <script>` through the launcher in-process, with the
    /// launcher's own environment. Returns `None` (skipping the test) when this
    /// host has no PSEC support.
    fn run_sandboxed(spec: &[u8], script: &str) -> Option<u32> {
        run_sandboxed_with(
            spec,
            INHERIT_ENVIRONMENT_TOKEN,
            script,
            &std::env::temp_dir(),
        )
    }

    fn run_sandboxed_with(
        spec: &[u8],
        environment_token: &str,
        script: &str,
        current_directory: &Path,
    ) -> Option<u32> {
        if !psec_available() {
            return None;
        }
        let command_line = format!(
            "zed.exe {LAUNCHER_FLAG} {} {environment_token} cmd.exe /c {script}",
            URL_SAFE_NO_PAD.encode(spec)
        );
        Some(
            run_launcher(&command_line, Some(current_directory))
                .map_err(|failure| failure.line())
                .expect("launcher failed"),
        )
    }

    fn canonical(paths: &[&Path]) -> Vec<PathBuf> {
        paths
            .iter()
            .map(|path| dunce::canonicalize(path).unwrap())
            .collect()
    }

    fn fs_setup(
        allow_fs_write: bool,
        writable_paths: &[&Path],
        protected_paths: &[&Path],
        paths_disallowing_reads: &[&Path],
        paths_allowing_reads: &[&Path],
    ) -> PsecFsInput {
        PsecFsInput {
            allow_fs_write,
            writable: canonical(writable_paths),
            protected: canonical(protected_paths),
            denied: canonical(paths_disallowing_reads),
            allowing: canonical(paths_allowing_reads),
            carve_targets: Vec::new(),
        }
    }

    struct Layout {
        project: tempfile::TempDir,
        outside: tempfile::TempDir,
    }

    impl Layout {
        fn new() -> Self {
            let layout = Self {
                project: tempfile::tempdir().unwrap(),
                outside: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir(layout.protected()).unwrap();
            std::fs::write(layout.protected().join("config"), "protected").unwrap();
            std::fs::write(layout.outside.path().join("secret.txt"), "outside").unwrap();
            layout
        }

        fn protected(&self) -> PathBuf {
            self.project.path().join(".git")
        }

        fn spec(&self, allow_fs_write: bool) -> Vec<u8> {
            let writable_paths: &[&Path] = if allow_fs_write {
                &[]
            } else {
                &[self.project.path()]
            };
            let fs = fs_setup(
                allow_fs_write,
                writable_paths,
                &[&self.protected()],
                &[],
                &[],
            );
            build_spec(&fs, NetworkAccess::None).unwrap()
        }
    }

    #[test]
    fn restricted_policy_confines_writes_and_protects_paths() {
        let layout = Layout::new();
        let spec = layout.spec(false);
        let project = layout.project.path();
        let protected = layout.protected();
        let outside = layout.outside.path();

        let Some(exit_code) = run_sandboxed(
            &spec,
            &format!("echo x> {}", project.join("a.txt").display()),
        ) else {
            return;
        };
        assert_eq!(exit_code, 0, "project should be writable");
        assert!(project.join("a.txt").exists());
        assert_eq!(
            run_sandboxed(&spec, "exit 7"),
            Some(7),
            "exit codes should pass through"
        );

        // `%TEMP%` is expanded inside the sandbox, where PSEC points it at
        // the environment's own AppContainer folder.
        assert_eq!(
            run_sandboxed(&spec, r"echo x> %TEMP%\t.txt"),
            Some(0),
            "PSEC's temp dir should be writable"
        );
        assert_eq!(
            run_sandboxed(
                &spec,
                &format!("type {}", outside.join("secret.txt").display())
            ),
            Some(0),
            "reads should be allowed everywhere"
        );
        assert_eq!(
            run_sandboxed(
                &spec,
                &format!("type {}", protected.join("config").display())
            ),
            Some(0),
            "protected paths should stay readable"
        );

        assert_ne!(
            run_sandboxed(
                &spec,
                &format!("echo x> {}", outside.join("b.txt").display())
            ),
            Some(0)
        );
        assert!(
            !outside.join("b.txt").exists(),
            "outside should be read-only"
        );
        assert_ne!(
            run_sandboxed(
                &spec,
                &format!("echo x>> {}", protected.join("config").display())
            ),
            Some(0)
        );
        assert_ne!(
            run_sandboxed(&spec, &format!("ren {} moved", protected.display())),
            Some(0)
        );
        assert_eq!(
            std::fs::read_to_string(protected.join("config")).unwrap(),
            "protected",
            "protected paths should not be writable or movable"
        );
    }

    #[test]
    fn unrestricted_policy_allows_writes_but_protects_paths() {
        let layout = Layout::new();
        let spec = layout.spec(true);
        let protected = layout.protected();
        let outside = layout.outside.path();

        let Some(exit_code) = run_sandboxed(
            &spec,
            &format!("echo x> {}", outside.join("b.txt").display()),
        ) else {
            return;
        };
        assert_eq!(exit_code, 0, "writes outside the project should be allowed");
        assert!(outside.join("b.txt").exists());

        assert_ne!(
            run_sandboxed(
                &spec,
                &format!("echo x>> {}", protected.join("config").display())
            ),
            Some(0)
        );
        assert_eq!(
            std::fs::read_to_string(protected.join("config")).unwrap(),
            "protected"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking on `mklink` is fine in a test"
    )]
    fn launcher_rejects_a_write_grant_that_is_now_a_junction() {
        if !psec_available() {
            return;
        }
        let layout = Layout::new();
        let project = dunce::canonicalize(layout.project.path()).unwrap();
        let grant = project.join("grant");
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&grant)
            .arg(layout.outside.path())
            .status()
            .unwrap();
        assert!(status.success());

        // Encoded directly: building the policy would resolve the junction first.
        let paths = PolicyPaths {
            read_write: vec![grant],
            ..Default::default()
        };
        let spec = encode_spec(&paths, NetworkAccess::None).unwrap();
        let command_line = format!(
            "zed.exe {LAUNCHER_FLAG} {} {INHERIT_ENVIRONMENT_TOKEN} cmd.exe /c exit 0",
            URL_SAFE_NO_PAD.encode(spec)
        );
        let failure = run_launcher(&command_line, None).unwrap_err();
        assert_eq!(failure.code, LauncherCode::GrantRedirected);
        assert!(
            failure.line().contains("was redirected"),
            "{}",
            failure.line()
        );
        assert!(
            failure
                .line()
                .starts_with("zed-windows-sandbox: grant-redirected: "),
            "{}",
            failure.line()
        );
    }

    #[test]
    fn proxy_policy_only_reaches_the_proxy_port() {
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy.local_addr().unwrap().port();
        let other_port = other.local_addr().unwrap().port();
        let spec = build_spec(
            &fs_setup(false, &[], &[], &[], &[]),
            NetworkAccess::LocalhostPort(proxy_port),
        )
        .unwrap();
        let connect = |port: u16| {
            run_sandboxed(
                &spec,
                &format!(
                    "powershell -NoProfile -NonInteractive -Command \"(New-Object Net.Sockets.TcpClient).Connect('127.0.0.1', {port})\""
                ),
            )
        };

        let Some(exit_code) = connect(proxy_port) else {
            return;
        };
        assert_eq!(exit_code, 0, "the sandbox should reach the proxy port");
        assert_ne!(
            connect(other_port),
            Some(0),
            "the sandbox should not reach other loopback ports"
        );
    }

    #[test]
    fn unrestricted_network_policy_reaches_loopback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let spec = build_spec(&fs_setup(false, &[], &[], &[], &[]), NetworkAccess::All).unwrap();
        let Some(exit_code) = run_sandboxed(
            &spec,
            &format!(
                "powershell -NoProfile -NonInteractive -Command \"(New-Object Net.Sockets.TcpClient).Connect('127.0.0.1', {port})\""
            ),
        ) else {
            return;
        };
        assert_eq!(exit_code, 0, "the sandbox should reach loopback listeners");
    }

    #[test]
    fn hidden_paths_are_unreadable_except_for_exceptions() {
        let root = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(root.path()).unwrap();
        let hidden = project.join("hidden");
        let exception = hidden.join("exception");
        std::fs::create_dir_all(&exception).unwrap();
        std::fs::write(hidden.join("file.txt"), "hidden").unwrap();
        std::fs::write(exception.join("file.txt"), "visible").unwrap();
        let fs = fs_setup(false, &[&project], &[], &[&hidden], &[&exception]);
        let spec = build_spec(&fs, NetworkAccess::None).unwrap();

        let Some(exit_code) = run_sandboxed(
            &spec,
            &format!("type {}", hidden.join("file.txt").display()),
        ) else {
            return;
        };
        assert_ne!(exit_code, 0, "a hidden file should not be readable");
        assert_eq!(
            run_sandboxed(
                &spec,
                &format!("type {}", exception.join("file.txt").display())
            ),
            Some(0),
            "an exception should be readable"
        );
        assert_eq!(
            run_sandboxed(&spec, &format!(r"echo x> {}\new.txt", exception.display())),
            Some(0),
            "an exception inside the project should be writable"
        );
    }

    #[test]
    fn grants_inside_hidden_paths_are_dropped_unless_an_exception_covers_them() {
        let root = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(root.path()).unwrap();
        let directory = |relative: &str| {
            let path = root.join(relative);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let home = directory("home");
        let project = directory(r"home\project");
        let project_git = directory(r"home\project\.git");
        let other = directory(r"home\other");
        let other_git = directory(r"home\other\.git");
        let config = directory(r"home\.config");
        let fs = fs_setup(
            false,
            &[&project, &other],
            &[&project_git, &other_git],
            &[&home],
            &[&project, &config],
        );

        let paths = policy_paths(&fs);
        assert!(paths.read_write.contains(&project));
        assert!(!paths.read_write.contains(&other));
        assert!(paths.read_only.contains(&project_git));
        assert!(paths.read_only.contains(&config));
        assert!(!paths.read_only.contains(&other_git));
        assert_eq!(paths.denied, [home]);
    }

    /// R3: a protected entry that isn't there can't be protected by PSEC, so the
    /// root holding it is carved: nothing new can be created directly in it,
    /// while what it already holds stays writable.
    #[test]
    fn a_missing_protected_entry_cannot_be_created_in_a_carved_root() {
        let root = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(root.path()).unwrap();
        std::fs::create_dir(project.join("src")).unwrap();
        std::fs::write(project.join("top.txt"), "top").unwrap();
        let fs = PsecFsInput {
            carve_targets: vec![project.join(".claude")],
            ..fs_setup(false, &[&project], &[], &[], &[])
        };
        let paths = policy_paths(&fs);
        assert!(!paths.read_write.contains(&project), "{paths:?}");
        assert!(paths.read_write.contains(&project.join("src")), "{paths:?}");
        let spec = build_spec(&fs, NetworkAccess::None).unwrap();

        let Some(exit_code) =
            run_sandboxed(&spec, &format!(r"mkdir {}\.claude", project.display()))
        else {
            return;
        };
        assert_ne!(exit_code, 0, "the missing `.claude` must not be creatable");
        assert!(!project.join(".claude").exists());
        assert_ne!(
            run_sandboxed(&spec, &format!(r"echo x> {}\.mcp.json", project.display())),
            Some(0),
            "nothing new can be created at the top of a carved root"
        );
        assert_eq!(
            run_sandboxed(&spec, &format!(r"echo x>> {}\top.txt", project.display())),
            Some(0),
            "an existing top-level file stays writable"
        );
        assert_eq!(
            run_sandboxed(
                &spec,
                &format!(r"echo x> {}\src\new.txt", project.display())
            ),
            Some(0),
            "an existing subfolder stays writable"
        );
    }

    /// R4: a protected path inside a hidden one stays hidden — the
    /// `AppData\Roaming\GitHub CLI\hosts.yml` case.
    #[test]
    fn a_protected_path_inside_a_hidden_one_stays_unreadable() {
        let root = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(root.path()).unwrap();
        let app_data = root.join("AppData");
        let github = app_data.join(r"Roaming\GitHub CLI");
        std::fs::create_dir_all(&github).unwrap();
        std::fs::write(github.join("hosts.yml"), "oauth_token: secret").unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        let fs = fs_setup(false, &[&project], &[&github], &[&app_data], &[]);
        let paths = policy_paths(&fs);
        assert!(!paths.read_only.contains(&github), "{paths:?}");
        let spec = build_spec(&fs, NetworkAccess::None).unwrap();

        let Some(exit_code) = run_sandboxed(
            &spec,
            &format!("type \"{}\"", github.join("hosts.yml").display()),
        ) else {
            return;
        };
        assert_ne!(exit_code, 0, "hosts.yml must not be readable");
    }

    /// R5: the command's environment is the file's and nothing of the
    /// launcher's own, and the file is gone once the launcher has read it.
    #[test]
    fn the_command_sees_only_the_environment_file() {
        if !psec_available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(root.path()).unwrap();
        let fs = fs_setup(false, &[&project], &[], &[], &[]);
        let spec = build_spec(&fs, NetworkAccess::None).unwrap();
        let mut variables = std::collections::HashMap::new();
        for name in ["SystemRoot", "ComSpec", "PATH", "PATHEXT"] {
            if let Some(value) = std::env::var_os(name) {
                variables.insert(name.to_string(), value.to_string_lossy().into_owned());
            }
        }
        variables.insert("SANDBOX_GREETING".to_string(), "hello world".to_string());
        assert!(
            std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
            "cargo sets this for the test process"
        );
        let file = windows_native::EnvironmentFile::write(&spec, &variables).unwrap();
        let path = file.path().to_path_buf();
        assert!(path.exists());
        let listing = project.join("environment.txt");

        let command_line = format!(
            "zed.exe {LAUNCHER_FLAG} {POLICY_IN_FILE} {} cmd.exe /c set > {}",
            file.token(),
            listing.display()
        );
        let exit_code = run_launcher(&command_line, Some(&project))
            .map_err(|failure| failure.line())
            .expect("launcher failed");
        assert_eq!(exit_code, 0);
        assert!(!path.exists(), "the launcher deletes the environment file");
        let listing = std::fs::read_to_string(&listing).unwrap();
        let names: Vec<&str> = listing
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .collect();
        eprintln!("environment inside the sandbox: {names:?}");
        for replaced in ["LOCALAPPDATA", "TEMP"] {
            let host = std::env::var(replaced).unwrap();
            let inside = listing
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{replaced}=")))
                .unwrap_or_default();
            assert!(
                !inside.is_empty() && !inside.eq_ignore_ascii_case(&host),
                "PSEC gives the command its own {replaced}, not `{inside}`"
            );
        }
        assert!(
            listing.contains("SANDBOX_GREETING=hello world"),
            "{listing}"
        );
        for absent in ["CARGO_MANIFEST_DIR", "USERNAME", "RUST_TEST_THREADS"] {
            assert!(
                !names.iter().any(|name| name.eq_ignore_ascii_case(absent)),
                "{absent} leaked into the sandbox: {listing}"
            );
        }
        let allowed = [
            "SystemRoot",
            "ComSpec",
            "PATH",
            "PATHEXT",
            "SANDBOX_GREETING",
            "TEMP",
            "TMP",
            "LOCALAPPDATA",
            "PROMPT",
        ];
        for name in &names {
            assert!(
                allowed
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name)),
                "unexpected variable `{name}` inside the sandbox: {listing}"
            );
        }
    }

    /// A launcher that fails after reading the environment file has still
    /// deleted it.
    #[test]
    fn the_environment_file_is_deleted_when_the_launch_fails() {
        let variables =
            std::collections::HashMap::from([("SECRET".to_string(), "value".to_string())]);
        let file = windows_native::EnvironmentFile::write(&[], &variables).unwrap();
        let path = file.path().to_path_buf();
        let command_line = format!(
            "zed.exe {LAUNCHER_FLAG} !!not-a-policy!! {} cmd.exe /c exit 0",
            file.token()
        );
        let failure = run_launcher(&command_line, None).unwrap_err();
        assert_eq!(
            failure.code,
            LauncherCode::LauncherArgs,
            "{}",
            failure.line()
        );
        assert!(
            !path.exists(),
            "the environment file must not outlive the launcher"
        );

        let command_line = format!("zed.exe {LAUNCHER_FLAG} AAAA bm90LWEtZmlsZQ cmd.exe /c exit 0");
        let failure = run_launcher(&command_line, None).unwrap_err();
        assert_eq!(failure.code, LauncherCode::EnvFile, "{}", failure.line());

        let file = windows_native::EnvironmentFile::write(&[], &variables).unwrap();
        let command_line = format!(
            "zed.exe {LAUNCHER_FLAG} {POLICY_IN_FILE} {} cmd.exe /c exit 0",
            file.token()
        );
        let failure = run_launcher(&command_line, None).unwrap_err();
        assert_eq!(failure.code, LauncherCode::EnvFile, "{}", failure.line());
    }

    /// PSEC accepts `fs_deny` and `fs_read_only` entries that don't exist. A
    /// missing read-only entry can still be created, which is why a missing
    /// protected entry needs the carve; a missing denied one cannot.
    #[test]
    fn missing_paths_in_a_policy() {
        if !psec_available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(root.path()).unwrap();
        let paths = PolicyPaths {
            read_write: vec![project.clone()],
            read_only: vec![project.join("missing-read-only")],
            denied: vec![project.join("missing-denied")],
        };
        let spec = encode_spec(&paths, NetworkAccess::None).unwrap();
        assert!(SecurityEnvironment::create(&spec).is_ok());
        assert_eq!(
            run_sandboxed(
                &spec,
                &format!(r"mkdir {}\missing-read-only", project.display()),
            ),
            Some(0),
            "a missing read-only entry is creatable"
        );
        assert!(project.join("missing-read-only").exists());
        assert_ne!(
            run_sandboxed(
                &spec,
                &format!(r"mkdir {}\missing-denied", project.display()),
            ),
            Some(0),
            "a missing denied entry is not creatable"
        );
        assert!(!project.join("missing-denied").exists());
    }

    /// The real home's `AppData` is hidden whole; PSEC's own per-command temp
    /// folder, which lies inside it, must stay writable.
    #[test]
    fn the_command_temp_folder_stays_writable_when_app_data_is_hidden() {
        if !psec_available() {
            return;
        }
        let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) else {
            return;
        };
        let app_data = dunce::canonicalize(home.join("AppData")).unwrap();
        let secret_directory = tempfile::tempdir().unwrap();
        let secret_directory = dunce::canonicalize(secret_directory.path()).unwrap();
        if !windows_native::path_is_within(&secret_directory, &app_data) {
            eprintln!("skipping: the temp folder is not inside AppData");
            return;
        }
        let secret = secret_directory.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let fs = PsecFsInput {
            denied: vec![app_data],
            ..fs_setup(false, &[], &[], &[], &[])
        };
        let spec = build_spec(&fs, NetworkAccess::None).unwrap();
        let windows = PathBuf::from(r"C:\Windows");
        assert_eq!(
            run_sandboxed_with(
                &spec,
                INHERIT_ENVIRONMENT_TOKEN,
                r"echo x> %TEMP%\t.txt",
                &windows
            ),
            Some(0),
            "the per-command temp folder must stay writable"
        );
        assert_ne!(
            run_sandboxed_with(
                &spec,
                INHERIT_ENVIRONMENT_TOKEN,
                &format!("type {}", secret.display()),
                &windows
            ),
            Some(0),
            "a file in AppData must not be readable"
        );
    }

    #[test]
    fn launcher_arguments_keep_the_command_verbatim() {
        let arguments = LauncherArguments::parse(
            r#""C:\a b\cli.exe" --windows-sandbox-launcher c3BlYw token "C:\x y\p.exe" "a b" c"#,
        )
        .unwrap();
        assert_eq!(arguments.spec, "c3BlYw");
        assert_eq!(arguments.environment_token, "token");
        assert_eq!(arguments.command, r#""C:\x y\p.exe" "a b" c"#);
        assert!(LauncherArguments::parse("cli.exe --windows-sandbox-launcher spec token").is_err());
    }

    #[test]
    fn the_environment_block_is_sorted_and_has_one_entry_per_name() {
        let block = environment_block(vec![
            ("b".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "3".to_string()),
        ]);
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(text, "A=1\0B=3\0\0");
        assert_eq!(environment_block(Vec::new()), [0, 0]);
    }

    /// H1: a launch file changed after the editor wrote it is refused, and
    /// deleted all the same.
    #[test]
    fn the_launcher_refuses_a_changed_launch_file() {
        let root = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(root.path()).unwrap();
        let spec = build_spec(
            &fs_setup(false, &[&project], &[], &[], &[]),
            NetworkAccess::None,
        )
        .unwrap();
        let file = windows_native::EnvironmentFile::write(&spec, &std::collections::HashMap::new())
            .unwrap();
        let wider = build_spec(&fs_setup(true, &[], &[], &[], &[]), NetworkAccess::All).unwrap();
        let mut contents = u32::try_from(wider.len()).unwrap().to_le_bytes().to_vec();
        contents.extend_from_slice(&wider);
        std::fs::write(file.path(), &contents).unwrap();
        let command_line = format!(
            "zed.exe {LAUNCHER_FLAG} {POLICY_IN_FILE} {} cmd.exe /c exit 0",
            file.token()
        );
        let failure = run_launcher(&command_line, None).unwrap_err();
        assert_eq!(failure.code, LauncherCode::EnvFile, "{}", failure.line());
        assert!(!file.path().exists());
    }

    /// L1: a write grant that cannot be pinned is not granted unchecked.
    #[test]
    fn a_write_grant_that_cannot_be_pinned_fails_the_launch() {
        let root = tempfile::tempdir().unwrap();
        let grant = dunce::canonicalize(root.path()).unwrap();
        let wide_path: Vec<u16> = grant.as_os_str().encode_wide().chain([0]).collect();
        let held = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                windows::Win32::Storage::FileSystem::FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .unwrap();
        let held = unsafe { OwnedHandle::from_raw_handle(held.0) };
        let result = pin_folder(&grant.to_string_lossy());
        drop(held);
        assert!(
            result.is_err(),
            "a folder held without sharing must not be skipped"
        );
    }
}
