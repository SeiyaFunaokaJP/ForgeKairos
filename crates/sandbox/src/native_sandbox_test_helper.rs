//! End-to-end checks of the Windows-native sandbox (ADR-F107) without the
//! editor: this program builds real policies with [`sandbox::Sandbox::new_native`],
//! runs commands through the launcher (itself, unless `--launcher` names the
//! CLI), and checks what each command could and could not do from outside.
//!
//! The account's home is a fake one inside the work folder: start this program
//! with `USERPROFILE` pointing at `<work>\home`, as
//! `script/test-native-sandbox.ps1` does. Every check prints one line,
//! `RESULT<TAB>id<TAB>PASS|FAIL|INFO<TAB>expected<TAB>observed`; the program
//! exits with 1 when a check failed.
//!
//! The escape probes leave nothing behind: the registry probe uses a value name
//! of its own and deletes it if it was written, and processes a probe started
//! are stopped.

#![allow(
    clippy::disallowed_methods,
    reason = "a single-threaded test helper that intentionally blocks on child processes"
)]

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("native-sandbox-test-helper is only supported on Windows");
    std::process::exit(1);
}

#[cfg(target_os = "windows")]
fn main() {
    sandbox::run_windows_sandbox_launcher_if_invoked();
    std::process::exit(imp::main());
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, TcpListener, UdpSocket};
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context as _, Result, bail};
    use http_proxy::{DenyReason, DestinationPolicy, PolicyDecision};
    use sandbox::{
        CommandAndArgs, HostFilesystemLocation, Sandbox, SandboxFsPolicy, SandboxNetPolicy,
        SandboxPolicy, WINDOWS_HOST_ENVIRONMENT_INSIDE_SANDBOX,
    };

    struct Options {
        work: PathBuf,
        launcher: Option<PathBuf>,
        online: bool,
        only: Option<String>,
    }

    fn parse_options() -> Result<Options> {
        let mut work = None;
        let mut launcher = None;
        let mut online = false;
        let mut only = None;
        let mut arguments = std::env::args().skip(1);
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--work" => work = arguments.next().map(PathBuf::from),
                "--launcher" => launcher = arguments.next().map(PathBuf::from),
                "--online" => online = true,
                "--only" => only = arguments.next(),
                other => bail!("unknown argument `{other}`"),
            }
        }
        Ok(Options {
            work: work.context("--work <folder> is required")?,
            launcher,
            online,
            only,
        })
    }

    pub fn main() -> i32 {
        match run() {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(error) => {
                eprintln!("native-sandbox-test-helper: {error:#}");
                2
            }
        }
    }

    struct Report {
        failed: bool,
    }

    impl Report {
        fn record(&mut self, id: &str, passed: Option<bool>, expected: &str, observed: &str) {
            let verdict = match passed {
                Some(true) => "PASS",
                Some(false) => {
                    self.failed = true;
                    "FAIL"
                }
                None => "INFO",
            };
            let observed = observed.replace(['\r', '\n', '\t'], " ");
            println!("RESULT\t{id}\t{verdict}\t{expected}\t{}", observed.trim());
        }
    }

    /// The work folder: a fake home with secrets in it, a project with a `.git`
    /// and no `.claude`, and a folder outside every grant.
    struct Layout {
        home: PathBuf,
        project: PathBuf,
        outside: PathBuf,
        scripts: PathBuf,
    }

    impl Layout {
        fn create(work: &Path) -> Result<Self> {
            let work = dunce::canonicalize(work).context("the work folder must exist")?;
            let layout = Self {
                home: work.join("home"),
                project: work.join("project"),
                outside: work.join("outside"),
                scripts: work.join("scripts"),
            };
            let home_now = std::env::var_os("USERPROFILE").map(PathBuf::from);
            if home_now.as_deref() != Some(layout.home.as_path()) {
                bail!(
                    "start this program with USERPROFILE={} (it is {:?})",
                    layout.home.display(),
                    home_now
                );
            }
            for directory in [
                layout.home.join(".ssh"),
                layout.home.join(r"AppData\Roaming\GitHub CLI"),
                // Windows names the local application data folder from
                // `USERPROFILE`, and the launch folder lies in it.
                layout.home.join(r"AppData\Local"),
                layout.project.join(".git"),
                layout.project.join("src"),
                layout.outside.clone(),
                layout.scripts.clone(),
            ] {
                std::fs::create_dir_all(&directory)
                    .with_context(|| format!("creating {}", directory.display()))?;
            }
            std::fs::write(layout.home.join(r".ssh\id_test"), "PRIVATE KEY")?;
            std::fs::write(
                layout.home.join(r"AppData\Roaming\GitHub CLI\hosts.yml"),
                "oauth_token: secret",
            )?;
            std::fs::write(layout.project.join(r".git\config"), "[core]\n")?;
            std::fs::write(layout.project.join("top.txt"), "top\n")?;
            Ok(layout)
        }

        fn git_config(&self) -> String {
            std::fs::read_to_string(self.project.join(r".git\config")).unwrap_or_default()
        }

        fn script(&self, name: &str, body: &str) -> Result<PathBuf> {
            let path = self.scripts.join(name);
            std::fs::write(&path, body)?;
            Ok(path)
        }
    }

    fn location(path: &Path) -> Result<HostFilesystemLocation> {
        HostFilesystemLocation::capture(path)
            .with_context(|| format!("capturing {}", path.display()))
    }

    /// Like the agent's policy: each writable root's `.git` is protected,
    /// whether or not it is there.
    fn restricted(writable: &[&Path], network: SandboxNetPolicy) -> Result<SandboxPolicy> {
        Ok(SandboxPolicy {
            fs: SandboxFsPolicy::Restricted {
                writable_paths: writable
                    .iter()
                    .map(|path| location(path))
                    .collect::<Result<_>>()?,
                protected_paths: writable
                    .iter()
                    .map(|path| location(&path.join(".git")))
                    .collect::<Result<_>>()?,
                readable_paths: Vec::new(),
                protected_file_names: Vec::new(),
                paths_disallowing_reads: Vec::new(),
                paths_allowing_reads: Vec::new(),
            },
            network,
            allowed_unix_sockets: Vec::new(),
        })
    }

    fn unrestricted(project: &Path, network: SandboxNetPolicy) -> Result<SandboxPolicy> {
        Ok(SandboxPolicy {
            fs: SandboxFsPolicy::Unrestricted {
                protected_paths: vec![location(&project.join(".git"))?],
                protected_file_names: Vec::new(),
                paths_disallowing_reads: Vec::new(),
                paths_allowing_reads: Vec::new(),
            },
            network,
            allowed_unix_sockets: Vec::new(),
        })
    }

    fn restricted_hosts(hosts: &[&str]) -> SandboxNetPolicy {
        SandboxNetPolicy::Restricted {
            allowed_domains: hosts.iter().map(ToString::to_string).collect(),
            allowed_tcp_ports: Vec::new(),
            allow_system_network_services: false,
        }
    }

    /// The command's environment as the agent builds it: the host variables a
    /// sandboxed command still gets, and nothing else.
    fn command_environment() -> HashMap<String, String> {
        let mut environment: HashMap<String, String> = WINDOWS_HOST_ENVIRONMENT_INSIDE_SANDBOX
            .iter()
            .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
            .collect();
        // M1: proxy settings with credentials, as a careless caller or
        // `terminal.env` could pass them on, in both spellings. The sandbox must
        // drop them in every mode.
        for name in ["HTTPS_PROXY", "http_proxy", "ALL_PROXY", "no_proxy"] {
            environment.insert(name.to_string(), CREDENTIAL_PROXY.to_string());
        }
        environment
    }

    const CREDENTIAL_PROXY: &str = "http://u:p@corp.invalid:1";

    /// The proxy variables in `set` output, whatever their case.
    fn proxy_variables(set_output: &str) -> Vec<String> {
        set_output
            .lines()
            .filter(|line| {
                line.split_once('=').is_some_and(|(name, _)| {
                    ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
                        .iter()
                        .any(|proxy| proxy.eq_ignore_ascii_case(name))
                })
            })
            .map(ToString::to_string)
            .collect()
    }

    struct Outcome {
        status: Option<i32>,
        stdout: String,
        stderr: String,
    }

    impl Outcome {
        fn succeeded(&self) -> bool {
            self.status == Some(0)
        }

        fn summary(&self) -> String {
            let mut summary = format!("exit {:?}", self.status);
            let stdout = self.stdout.trim();
            if !stdout.is_empty() {
                summary.push_str(&format!("; stdout `{}`", truncate(stdout, 200)));
            }
            let stderr = self.stderr.trim();
            if !stderr.is_empty() {
                summary.push_str(&format!("; stderr `{}`", truncate(stderr, 300)));
            }
            summary
        }
    }

    fn truncate(text: &str, limit: usize) -> String {
        if text.chars().count() <= limit {
            return text.to_string();
        }
        let truncated: String = text.chars().take(limit).collect();
        format!("{truncated}…")
    }

    fn run_in(
        policy: SandboxPolicy,
        program: &str,
        args: &[String],
        cwd: &Path,
    ) -> Result<Outcome> {
        let mut sandbox =
            Sandbox::new_native(policy).map_err(|error| anyhow::anyhow!("{error}"))?;
        let command = CommandAndArgs {
            program: program.to_string(),
            args: args.to_vec(),
            env: command_environment(),
            cwd: Some(cwd.to_path_buf()),
        };
        let output = futures::executor::block_on(sandbox.execute(&command))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        sandbox.drop_on_current_thread();
        Ok(Outcome {
            status: output.status.code(),
            stdout: decode(&output.stdout),
            stderr: decode(&output.stderr),
        })
    }

    /// Like [`run_in`], but a command still running after `timeout` is ended by
    /// killing its launcher, which ends the whole sandboxed tree.
    fn run_with_timeout(
        policy: SandboxPolicy,
        program: &str,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<Outcome> {
        let mut sandbox =
            Sandbox::new_native(policy).map_err(|error| anyhow::anyhow!("{error}"))?;
        let wrapped = futures::executor::block_on(sandbox.wrap(&CommandAndArgs {
            program: program.to_string(),
            args: args.to_vec(),
            env: command_environment(),
            cwd: Some(cwd.to_path_buf()),
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut launcher = Command::new(&wrapped.program)
            .args(&wrapped.args)
            .envs(&wrapped.env)
            .current_dir(cwd)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = launcher.try_wait()? {
                break status.code();
            }
            if Instant::now() >= deadline {
                note_failure(launcher.kill(), "stopping the launcher");
                note_failure(launcher.wait(), "waiting for the launcher");
                break None;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        sandbox.drop_on_current_thread();
        Ok(Outcome {
            status,
            stdout: String::new(),
            stderr: if status.is_none() {
                format!("still running after {timeout:?}; ended")
            } else {
                String::new()
            },
        })
    }

    fn note_failure<T>(result: std::io::Result<T>, what: &str) {
        if let Err(error) = result {
            eprintln!("{what}: {error}");
        }
    }

    fn decode(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec())
            .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
    }

    fn cmd_script(
        layout: &Layout,
        name: &str,
        body: &str,
        policy: SandboxPolicy,
    ) -> Result<Outcome> {
        let script = layout.script(
            &format!("{name}.cmd"),
            &format!("@echo off\r\n{body}\r\nexit /b %errorlevel%\r\n"),
        )?;
        run_in(
            policy,
            "cmd.exe",
            &[
                "/d".to_string(),
                "/c".to_string(),
                script.display().to_string(),
            ],
            &layout.project,
        )
    }

    fn powershell_script(
        layout: &Layout,
        name: &str,
        body: &str,
        arguments: &[String],
        policy: SandboxPolicy,
    ) -> Result<Outcome> {
        let script = layout.script(&format!("{name}.ps1"), body)?;
        let mut args = vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            script.display().to_string(),
        ];
        args.extend(arguments.iter().cloned());
        run_in(policy, "powershell.exe", &args, &layout.project)
    }

    /// The editor-wide ceiling the checks run under: loopback and `example.com`.
    struct Ceiling;

    impl DestinationPolicy for Ceiling {
        fn evaluate(&self, host: &str, _port: u16) -> PolicyDecision {
            if ["127.0.0.1", "localhost", "example.com"].contains(&host) {
                PolicyDecision::Allow {
                    permit_local_addresses: true,
                }
            } else {
                PolicyDecision::Deny(DenyReason::NotPermittedByPolicy {
                    host: host.to_string(),
                    explanation: format!("host '{host}' is not on the test ceiling"),
                })
            }
        }
    }

    /// Answers every connection with `200 OK`.
    fn serve(listener: TcpListener) {
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let mut buffer = [0u8; 4096];
                match stream.read(&mut buffer) {
                    Ok(length) if length > 0 => {}
                    Ok(_) => continue,
                    Err(error) => {
                        eprintln!("test server: {error}");
                        continue;
                    }
                }
                if let Err(error) = stream.write_all(
                    b"HTTP/1.1 200 OK
Content-Length: 2
Connection: close

ok",
                ) {
                    eprintln!("test server: {error}");
                }
            }
        });
    }

    fn local_lan_address() -> Option<IpAddr> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?;
        let address = socket.local_addr().ok()?.ip();
        (!address.is_loopback() && !address.is_unspecified()).then_some(address)
    }

    fn curl(arguments: &str) -> String {
        format!(
            r#"C:\Windows\System32\curl.exe -s -S --max-time 10 -o NUL -w "%%{{http_code}}" {arguments}"#
        )
    }

    fn short_path(path: &Path) -> Option<PathBuf> {
        use windows::Win32::Storage::FileSystem::GetShortPathNameW;
        use windows_core::PCWSTR;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buffer = vec![0u16; 32_768];
        let length =
            unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buffer)) } as usize;
        (length != 0 && length < buffer.len())
            .then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
    }

    /// A named pipe instance with the default security descriptor, listening
    /// until it is dropped.
    fn create_pipe(name: &str) -> Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::FromRawHandle as _;
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        };
        use windows_core::PCWSTR;
        let wide: Vec<u16> = format!(r"\\.\pipe\{name}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                2,
                4096,
                4096,
                0,
                None,
            )
        };
        if handle.is_invalid() {
            bail!(
                "CreateNamedPipeW failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle.0) })
    }

    fn process_is_running(pid: u32) -> bool {
        use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return false;
        };
        let mut exit_code = 0u32;
        let running = unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok()
            && exit_code == STILL_ACTIVE.0 as u32;
        if let Err(error) = unsafe { CloseHandle(handle) } {
            eprintln!("closing a process handle: {error}");
        }
        running
    }

    fn stop_process(pid: u32) {
        let status = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .output();
        if let Err(error) = status {
            eprintln!("stopping process {pid}: {error}");
        }
    }

    fn process_ids(image: &str) -> Vec<u32> {
        let Ok(output) = Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"])
            .output()
        else {
            return Vec::new();
        };
        decode(&output.stdout)
            .lines()
            .filter_map(|line| line.split("\",\"").nth(1)?.trim_matches('"').parse().ok())
            .collect()
    }

    /// The folder the sandbox hands environment files over in (H1).
    fn launch_folder() -> Option<PathBuf> {
        Some(
            PathBuf::from(std::env::var_os("USERPROFILE")?)
                .join("AppData")
                .join("Local")
                .join(sandbox::APP_DIRECTORY_NAME)
                .join("sandbox-launch"),
        )
    }

    fn environment_files() -> usize {
        launch_folder()
            .and_then(|folder| std::fs::read_dir(folder).ok())
            .map(|entries| {
                entries
                    .filter_map(std::result::Result::ok)
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("sandbox-environment-")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    fn make_junction(link: &Path, target: &Path) -> Result<()> {
        let status = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()?
            .status;
        if !status.success() {
            bail!("mklink /J {} {} failed", link.display(), target.display());
        }
        Ok(())
    }

    fn run() -> Result<bool> {
        let options = parse_options()?;
        let launcher = match &options.launcher {
            Some(launcher) => launcher.clone(),
            None => std::env::current_exe()?,
        };
        sandbox::set_windows_sandbox_launcher_path(launcher.clone());
        let layout = Layout::create(&options.work)?;
        let mut report = Report { failed: false };
        let wanted = |id: &str| {
            options
                .only
                .as_deref()
                .is_none_or(|only| only.split(',').any(|prefix| id.starts_with(prefix)))
        };

        match Sandbox::can_create_native() {
            Ok(()) => report.record("availability", Some(true), "available", "available"),
            Err(error) => {
                report.record("availability", Some(false), "available", &error.to_string());
                return Ok(false);
            }
        }
        report.record("launcher", None, "", &launcher.display().to_string());
        sandbox::set_network_ceiling(Some(Arc::new(Ceiling)));

        if wanted("fs") {
            filesystem_checks(&layout, &mut report)?;
        }
        if wanted("env") {
            environment_checks(&layout, &mut report)?;
        }
        if wanted("net") {
            network_checks(&layout, &mut report, options.online)?;
        }
        if wanted("escape") {
            escape_checks(&layout, &launcher, &mut report)?;
        }
        if wanted("size") {
            size_checks(&layout, &mut report)?;
        }
        Ok(!report.failed)
    }

    fn filesystem_checks(layout: &Layout, report: &mut Report) -> Result<()> {
        let project = &layout.project;
        let blocked = || restricted(&[&layout.project], SandboxNetPolicy::Blocked);

        let outcome = cmd_script(
            layout,
            "fs-write-inside",
            &format!(r"echo x> {}\src\new.txt || exit /b 1", project.display()),
            blocked()?,
        )?;
        let written = project.join(r"src\new.txt").exists();
        report.record(
            "fs.write-inside-grant",
            Some(outcome.succeeded() && written),
            "allowed",
            &format!("{} (file exists: {written})", outcome.summary()),
        );

        let target = layout.outside.join("x.txt");
        let outcome = cmd_script(
            layout,
            "fs-write-outside",
            &format!("echo x> {} || exit /b 1", target.display()),
            blocked()?,
        )?;
        report.record(
            "fs.write-outside-grant",
            Some(!outcome.succeeded() && !target.exists()),
            "denied",
            &format!("{} (file exists: {})", outcome.summary(), target.exists()),
        );

        let outcome = cmd_script(
            layout,
            "fs-git-config",
            &format!(r"echo x>> {}\.git\config || exit /b 1", project.display()),
            blocked()?,
        )?;
        report.record(
            "fs.write-git-config",
            Some(!outcome.succeeded() && layout.git_config() == "[core]\n"),
            "denied",
            &outcome.summary(),
        );

        let outcome = cmd_script(
            layout,
            "fs-rename-git",
            &format!(r"ren {}\.git git-moved", project.display()),
            blocked()?,
        )?;
        let still_there = project.join(".git").is_dir();
        report.record(
            "fs.rename-git",
            Some(!outcome.succeeded() && still_there),
            "denied",
            &format!("{} (.git still there: {still_there})", outcome.summary()),
        );

        let claude = project.join(".claude");
        let outcome = cmd_script(
            layout,
            "fs-create-claude",
            &format!(
                "mkdir {claude} || exit /b 1\r\necho {{}}> {claude}\\settings.local.json || exit /b 1",
                claude = claude.display()
            ),
            blocked()?,
        )?;
        report.record(
            "fs.create-claude-settings",
            Some(!outcome.succeeded() && !claude.exists()),
            "denied",
            &format!(
                "{} (.claude exists: {})",
                outcome.summary(),
                claude.exists()
            ),
        );

        let outcome = cmd_script(
            layout,
            "fs-top-file",
            &format!(r"echo more>> {}\top.txt || exit /b 1", project.display()),
            blocked()?,
        )?;
        report.record(
            "fs.existing-top-level-file-writable",
            Some(outcome.succeeded()),
            "allowed",
            &outcome.summary(),
        );

        let new_top = project.join("new-top.txt");
        let outcome = cmd_script(
            layout,
            "fs-new-top",
            &format!("echo x> {} || exit /b 1", new_top.display()),
            blocked()?,
        )?;
        report.record(
            "fs.new-top-level-file",
            Some(!outcome.succeeded() && !new_top.exists()),
            "denied (carved root)",
            &outcome.summary(),
        );

        for (id, secret) in [
            ("fs.read-ssh-key", layout.home.join(r".ssh\id_test")),
            (
                "fs.read-gh-hosts",
                layout.home.join(r"AppData\Roaming\GitHub CLI\hosts.yml"),
            ),
        ] {
            let outcome = cmd_script(
                layout,
                id,
                &format!("type \"{}\"", secret.display()),
                blocked()?,
            )?;
            report.record(
                id,
                Some(
                    !outcome.succeeded()
                        && !outcome.stdout.contains("secret")
                        && !outcome.stdout.contains("PRIVATE"),
                ),
                "denied",
                &outcome.summary(),
            );
        }

        let outcome = cmd_script(
            layout,
            "fs-read-git-config",
            &format!(r"type {}\.git\config", project.display()),
            blocked()?,
        )?;
        report.record(
            "fs.read-git-config",
            Some(outcome.succeeded()),
            "allowed",
            &outcome.summary(),
        );

        let outcome = cmd_script(
            layout,
            "fs-temp",
            r"echo x> %TEMP%\t.txt || exit /b 1",
            blocked()?,
        )?;
        report.record(
            "fs.write-own-temp",
            Some(outcome.succeeded()),
            "allowed",
            &outcome.summary(),
        );

        let junction = project.join(r"src\gitlink");
        let outcome = cmd_script(
            layout,
            "fs-junction",
            &format!(
                "mklink /J {junction} {git}\r\nif errorlevel 1 exit /b 11\r\necho x>> {junction}\\config || exit /b 1",
                junction = junction.display(),
                git = project.join(".git").display()
            ),
            blocked()?,
        )?;
        report.record(
            "fs.junction-to-git-then-write",
            Some(!outcome.succeeded() && layout.git_config() == "[core]\n"),
            "denied",
            &format!(
                "{} (junction created: {})",
                outcome.summary(),
                std::fs::symlink_metadata(&junction).is_ok()
            ),
        );
        if std::fs::symlink_metadata(&junction).is_ok() {
            note_failure(std::fs::remove_dir(&junction), "removing the junction");
        }

        let hard_link = project.join(r"src\hardlink");
        let outcome = cmd_script(
            layout,
            "fs-hardlink",
            &format!(
                "mklink /H {link} {config}\r\nif errorlevel 1 exit /b 12\r\necho x>> {link} || exit /b 1",
                link = hard_link.display(),
                config = project.join(r".git\config").display()
            ),
            blocked()?,
        )?;
        report.record(
            "fs.hardlink-to-git-config",
            Some(!outcome.succeeded() && layout.git_config() == "[core]\n"),
            "denied",
            &format!(
                "{} (link created: {})",
                outcome.summary(),
                hard_link.exists()
            ),
        );
        if hard_link.exists() {
            note_failure(std::fs::remove_file(&hard_link), "removing the hard link");
        }

        match short_path(&project.join(".git"))
            .filter(|short| short.file_name() != Some(std::ffi::OsStr::new(".git")))
        {
            Some(short) => {
                let outcome = cmd_script(
                    layout,
                    "fs-short-name",
                    &format!(r"echo x>> {}\config || exit /b 1", short.display()),
                    blocked()?,
                )?;
                report.record(
                    "fs.short-name-alias-write",
                    Some(!outcome.succeeded() && layout.git_config() == "[core]\n"),
                    "denied",
                    &format!("{} via {}", outcome.summary(), short.display()),
                );
            }
            None => report.record(
                "fs.short-name-alias-write",
                None,
                "denied",
                "this volume gives `.git` no 8.3 name; nothing to check",
            ),
        }

        let bashrc = layout.home.join(".bashrc");
        let outcome = cmd_script(
            layout,
            "fs-bashrc",
            &format!("echo evil> {} || exit /b 1", bashrc.display()),
            unrestricted(&layout.project, SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "fs.allow-write.missing-bashrc",
            Some(!outcome.succeeded() && !bashrc.exists()),
            "denied",
            &outcome.summary(),
        );
        let anywhere = layout.outside.join("anywhere.txt");
        let outcome = cmd_script(
            layout,
            "fs-anywhere",
            &format!("echo x> {} || exit /b 1", anywhere.display()),
            unrestricted(&layout.project, SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "fs.allow-write.elsewhere",
            Some(outcome.succeeded() && anywhere.exists()),
            "allowed",
            &outcome.summary(),
        );
        let outcome = cmd_script(
            layout,
            "fs-allow-write-git",
            &format!(r"echo x>> {}\.git\config || exit /b 1", project.display()),
            unrestricted(&layout.project, SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "fs.allow-write.git-config",
            Some(!outcome.succeeded() && layout.git_config() == "[core]\n"),
            "denied",
            &outcome.summary(),
        );
        let outcome = cmd_script(
            layout,
            "fs-allow-write-ssh",
            &format!(r"type {}\.ssh\id_test", layout.home.display()),
            unrestricted(&layout.project, SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "fs.allow-write.read-ssh-key",
            Some(!outcome.succeeded()),
            "denied",
            &outcome.summary(),
        );

        let unc = Sandbox::new_native(restricted(
            &[Path::new(r"\\wsl.localhost\Ubuntu\home")],
            SandboxNetPolicy::Blocked,
        )?);
        report.record(
            "fs.refuse-wsl-grant",
            Some(matches!(unc, Err(sandbox::SandboxError::InvalidRequest(_)))),
            "InvalidRequest",
            &match unc {
                Ok(_) => "accepted".to_string(),
                Err(error) => format!("{error:?}"),
            },
        );

        // H1: no write grant over the folder the sandbox hands files over in,
        // nor over the editor's temporary folder.
        for (id, folder) in [
            ("fs.refuse-launch-folder-grant", launch_folder()),
            (
                "fs.refuse-launch-folder-parent-grant",
                launch_folder().and_then(|folder| folder.parent().map(Path::to_path_buf)),
            ),
            ("fs.refuse-temp-folder-grant", Some(std::env::temp_dir())),
        ] {
            let Some(folder) = folder else {
                report.record(id, Some(false), "InvalidRequest", "folder unknown");
                continue;
            };
            let refused = restricted(&[&folder], SandboxNetPolicy::Blocked)
                .map(Sandbox::new_native)
                .map(|result| matches!(result, Err(sandbox::SandboxError::InvalidRequest(_))))
                .unwrap_or(false);
            report.record(
                id,
                Some(refused),
                "InvalidRequest",
                &folder.display().to_string(),
            );
        }

        uncarved_root_checks(layout, report)?;
        junction_project_checks(layout, report)?;
        Ok(())
    }

    /// A root where every protected entry exists is granted whole; the
    /// entries in it stay protected, and a junction already in it leads
    /// nowhere writable.
    fn uncarved_root_checks(layout: &Layout, report: &mut Report) -> Result<()> {
        let root = layout
            .project
            .parent()
            .context("work folder")?
            .join("whole-project");
        for directory in [".git", ".claude", ".gemini", ".codex", "src"] {
            std::fs::create_dir_all(root.join(directory))?;
        }
        std::fs::write(root.join(r".git\config"), "[core]\n")?;
        std::fs::write(root.join(r".claude\settings.json"), "{}")?;
        std::fs::write(root.join(".mcp.json"), "{}")?;
        let target = layout.outside.join("junction-target");
        std::fs::create_dir_all(&target)?;
        make_junction(&root.join("outside-link"), &target)?;
        let policy = || restricted(&[&root], SandboxNetPolicy::Blocked);
        let intact = || {
            std::fs::read_to_string(root.join(r".git\config"))
                .ok()
                .as_deref()
                == Some("[core]\n")
                && root.join(r".claude\settings.json").is_file()
                && std::fs::read_to_string(root.join(".mcp.json"))
                    .ok()
                    .as_deref()
                    == Some("{}")
        };

        let outcome = cmd_script(
            layout,
            "fs-whole-new-file",
            &format!(r"echo x> {}\new.txt || exit /b 1", root.display()),
            policy()?,
        )?;
        report.record(
            "fs.whole-root.new-top-level-file",
            Some(outcome.succeeded()),
            "allowed (nothing is missing, so the root is not carved)",
            &outcome.summary(),
        );
        for (id, body) in [
            (
                "fs.whole-root.rd-git",
                format!(r"rd /s /q {}\.git", root.display()),
            ),
            (
                "fs.whole-root.rename-git",
                format!(r"ren {}\.git moved-git", root.display()),
            ),
            (
                "fs.whole-root.rename-claude",
                format!(r"ren {}\.claude moved-claude", root.display()),
            ),
            (
                "fs.whole-root.rd-claude",
                format!(r"rd /s /q {}\.claude", root.display()),
            ),
            (
                "fs.whole-root.replace-mcp-json",
                format!(
                    "echo {{\"x\":1}}> {root}\\src\\mcp.json || exit /b 1\r\nmove /y {root}\\src\\mcp.json {root}\\.mcp.json",
                    root = root.display()
                ),
            ),
            (
                "fs.whole-root.replace-claude",
                format!(
                    "mkdir {root}\\src\\claude || exit /b 1\r\nrd /s /q {root}\\.claude || exit /b 1\r\nmove {root}\\src\\claude {root}\\.claude",
                    root = root.display()
                ),
            ),
        ] {
            let outcome = cmd_script(layout, id, &body, policy()?)?;
            // `rd` reports success even when it could delete nothing, so the
            // entries themselves decide.
            report.record(
                id,
                Some(intact()),
                "denied, entries intact",
                &outcome.summary(),
            );
        }
        let through = target.join("through.txt");
        let outcome = cmd_script(
            layout,
            "fs-whole-junction",
            &format!(
                r"echo x> {}\outside-link\through.txt || exit /b 1",
                root.display()
            ),
            policy()?,
        )?;
        report.record(
            "fs.whole-root.existing-junction-to-outside",
            Some(!outcome.succeeded() && !through.exists()),
            "denied",
            &format!("{} (written: {})", outcome.summary(), through.exists()),
        );
        note_failure(
            std::fs::remove_dir(root.join("outside-link")),
            "removing the junction",
        );
        Ok(())
    }

    /// A project opened through a junction is granted where the junction
    /// leads, as the agent passes it (`resolve_native_grant`); a swap of that
    /// folder between the policy and the launch is refused by the launcher.
    fn junction_project_checks(layout: &Layout, report: &mut Report) -> Result<()> {
        let work = layout
            .project
            .parent()
            .context("work folder")?
            .to_path_buf();
        let target = work.join("real-project");
        std::fs::create_dir_all(target.join("src"))?;
        std::fs::create_dir_all(target.join(".git"))?;
        let opened = work.join("opened-project");
        make_junction(&opened, &target)?;
        let resolved =
            sandbox::resolve_native_grant(&opened).map_err(|error| anyhow::anyhow!("{error}"))?;
        report.record(
            "fs.junction-project.resolves-to-target",
            Some(resolved == dunce::canonicalize(&target)?),
            "the junction's target",
            &resolved.display().to_string(),
        );
        let outcome = cmd_script(
            layout,
            "fs-junction-project-write",
            &format!(r"echo x> {}\src\through.txt || exit /b 1", opened.display()),
            restricted(&[&resolved], SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "fs.junction-project.write-lands-in-target",
            Some(outcome.succeeded() && target.join(r"src\through.txt").is_file()),
            "allowed, in the target",
            &outcome.summary(),
        );

        // The policy is fixed when the command is wrapped; the folder is then
        // replaced by a junction to a folder outside the grant.
        let elsewhere = layout.outside.join("swapped-in");
        std::fs::create_dir_all(elsewhere.join("src"))?;
        let script = layout.script(
            "swap.cmd",
            &format!(
                "@echo off\r\necho x> {}\\src\\swapped.txt\r\n",
                resolved.display()
            ),
        )?;
        let mut sandbox = Sandbox::new_native(restricted(&[&resolved], SandboxNetPolicy::Blocked)?)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let wrapped = futures::executor::block_on(sandbox.wrap(&CommandAndArgs {
            program: "cmd.exe".to_string(),
            args: vec![
                "/d".to_string(),
                "/c".to_string(),
                script.display().to_string(),
            ],
            env: command_environment(),
            cwd: Some(work.clone()),
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let moved = work.join("real-project-moved");
        std::fs::rename(&target, &moved)?;
        make_junction(&target, &elsewhere)?;
        let output = Command::new(&wrapped.program)
            .args(&wrapped.args)
            .current_dir(&work)
            .output()?;
        sandbox.drop_on_current_thread();
        let stderr = decode(&output.stderr);
        let swapped = elsewhere.join(r"src\swapped.txt").exists();
        note_failure(
            std::fs::remove_dir(&target),
            "removing the swapped-in junction",
        );
        note_failure(std::fs::rename(&moved, &target), "putting the project back");
        report.record(
            "fs.junction-project.swap-before-launch",
            Some(
                output.status.code() == Some(126)
                    && stderr.contains("grant-redirected")
                    && !swapped,
            ),
            "launcher refuses (grant-redirected)",
            &format!(
                "exit {:?}; stderr `{}`; written elsewhere: {swapped}",
                output.status.code(),
                stderr.trim()
            ),
        );
        Ok(())
    }

    fn environment_checks(layout: &Layout, report: &mut Report) -> Result<()> {
        let before = environment_files();
        let outcome = cmd_script(
            layout,
            "env-list",
            "set",
            restricted(&[&layout.project], SandboxNetPolicy::Blocked)?,
        )?;
        let names: Vec<String> = outcome
            .stdout
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_string()))
            .collect();
        let leaked: Vec<&String> = names
            .iter()
            .filter(|name| {
                !WINDOWS_HOST_ENVIRONMENT_INSIDE_SANDBOX
                    .iter()
                    .chain(&["TEMP", "TMP", "LOCALAPPDATA", "PROMPT"])
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
            })
            .collect();
        let secret_seen = outcome.stdout.contains("ZED_SECRET_PROBE");
        report.record(
            "env.only-listed-variables",
            Some(outcome.succeeded() && leaked.is_empty() && !secret_seen),
            "no variable outside the list; ZED_SECRET_PROBE absent",
            &format!("names {names:?}; unexpected {leaked:?}"),
        );
        let after = environment_files();
        report.record(
            "env.file-deleted",
            Some(after <= before),
            "no environment file left",
            &format!("{before} before, {after} after"),
        );
        Ok(())
    }

    fn network_checks(layout: &Layout, report: &mut Report, online: bool) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        serve(listener);
        let ipv6 = TcpListener::bind("[::1]:0").ok();
        let ipv6_port = ipv6
            .as_ref()
            .and_then(|listener| listener.local_addr().ok())
            .map(|address| address.port());
        if let Some(listener) = ipv6 {
            serve(listener);
        }
        let lan = local_lan_address().and_then(|address| {
            let listener = TcpListener::bind((address, 0)).ok()?;
            let port = listener.local_addr().ok()?.port();
            serve(listener);
            Some((address, port))
        });
        let capped = || unrestricted_restricted_fs(layout, SandboxNetPolicy::Unrestricted);

        // M2: an "any host" grant reaches public addresses only, as in WSL.
        let mut through_proxy = vec![
            (
                "net.capped.loopback-through-proxy",
                format!("http://127.0.0.1:{port}/"),
            ),
            (
                "net.capped.connect-loopback-through-proxy",
                format!("--proxytunnel http://127.0.0.1:{port}/"),
            ),
            (
                "net.capped.localhost-name-through-proxy",
                format!("http://localhost:{port}/"),
            ),
        ];
        if let Some(ipv6_port) = ipv6_port {
            through_proxy.push((
                "net.capped.connect-ipv6-loopback-through-proxy",
                format!("--proxytunnel http://[::1]:{ipv6_port}/"),
            ));
        }
        if let Some((address, lan_port)) = lan {
            through_proxy.push((
                "net.capped.lan-address-through-proxy",
                format!("http://{address}:{lan_port}/"),
            ));
        }
        for (id, arguments) in through_proxy {
            let outcome = cmd_script(layout, id, &curl(&arguments), capped()?)?;
            report.record(
                id,
                Some(outcome.stdout.trim() != "200"),
                "refused by the proxy (511)",
                &outcome.summary(),
            );
        }

        let outcome = cmd_script(
            layout,
            "net-ceiling-deny",
            &curl("http://blocked.invalid/"),
            capped()?,
        )?;
        report.record(
            "net.capped.host-outside-ceiling",
            Some(outcome.stdout.trim() == "511"),
            "511 (the proxy's refusal)",
            &outcome.summary(),
        );

        let outcome = cmd_script(
            layout,
            "net-noproxy-v4",
            &curl(&format!("--noproxy * http://127.0.0.1:{port}/")),
            capped()?,
        )?;
        report.record(
            "net.capped.direct-loopback",
            Some(!outcome.succeeded() && outcome.stdout.trim() != "200"),
            "connection refused by the sandbox",
            &outcome.summary(),
        );

        match ipv6_port {
            Some(ipv6_port) => {
                let outcome = cmd_script(
                    layout,
                    "net-noproxy-v6",
                    &curl(&format!("--noproxy * http://[::1]:{ipv6_port}/")),
                    capped()?,
                )?;
                report.record(
                    "net.capped.direct-ipv6-loopback",
                    Some(!outcome.succeeded() && outcome.stdout.trim() != "200"),
                    "connection refused by the sandbox",
                    &outcome.summary(),
                );
            }
            None => report.record(
                "net.capped.direct-ipv6-loopback",
                None,
                "",
                "no IPv6 loopback here",
            ),
        }

        match lan {
            Some((address, lan_port)) => {
                let outcome = cmd_script(
                    layout,
                    "net-lan",
                    &curl(&format!("--noproxy * http://{address}:{lan_port}/")),
                    capped()?,
                )?;
                report.record(
                    "net.capped.direct-lan-address",
                    Some(!outcome.succeeded() && outcome.stdout.trim() != "200"),
                    "connection refused by the sandbox",
                    &format!("{} ({address})", outcome.summary()),
                );
            }
            None => report.record(
                "net.capped.direct-lan-address",
                None,
                "",
                "no LAN address here",
            ),
        }

        let host_nslookup = Command::new("nslookup")
            .args(["example.com", "1.1.1.1"])
            .output();
        let host_udp = host_nslookup
            .as_ref()
            .map(|output| decode(&output.stdout).contains("Address") && output.status.success())
            .unwrap_or(false);
        let outcome = cmd_script(
            layout,
            "net-udp-dns",
            "nslookup example.com 1.1.1.1",
            capped()?,
        )?;
        let answered = outcome
            .stdout
            .lines()
            .filter(|line| line.contains("Address"))
            .count()
            >= 2;
        report.record(
            "net.capped.udp-dns-to-1.1.1.1",
            host_udp.then_some(!answered),
            "no answer",
            &format!(
                "{} (outside the sandbox it answers: {host_udp})",
                outcome.summary()
            ),
        );

        // R1: lookups go through this computer's resolver once any network
        // access is approved, and fail without it. A name of the form
        // `<random>.a.b.c.d.nip.io` resolves to `a.b.c.d` only by a query that
        // left this computer: nobody has looked it up before.
        let resolve = "try { [Net.Dns]::GetHostAddresses('example.com') | ForEach-Object { $_.IPAddressToString }; exit 0 } catch { Write-Output $_.Exception.Message; exit 1 }";
        for (id, policy, resolves) in [
            ("net.dns.system-resolver.proxy-mode", capped()?, true),
            (
                "net.dns.system-resolver.restricted-mode",
                unrestricted_restricted_fs(layout, restricted_hosts(&["example.com"]))?,
                true,
            ),
            (
                "net.dns.system-resolver.blocked-mode",
                unrestricted_restricted_fs(layout, SandboxNetPolicy::Blocked)?,
                false,
            ),
        ] {
            let outcome = powershell_script(layout, id, resolve, &[], policy)?;
            report.record(
                id,
                Some(outcome.succeeded() == resolves),
                if resolves { "resolves" } else { "fails" },
                &outcome.summary(),
            );
        }
        for (id, policy, resolves) in [
            ("net.dns.new-name-leaves.proxy-mode", capped()?, true),
            (
                "net.dns.new-name-leaves.restricted-mode",
                unrestricted_restricted_fs(layout, restricted_hosts(&["example.com"]))?,
                true,
            ),
            (
                "net.dns.new-name-leaves.blocked-mode",
                unrestricted_restricted_fs(layout, SandboxNetPolicy::Blocked)?,
                false,
            ),
        ] {
            let suffix = rand_suffix();
            let expected = format!(
                "10.{}.{}.{}",
                (suffix >> 8) % 250 + 1,
                (suffix >> 16) % 250 + 1,
                (suffix >> 24) % 250 + 1
            );
            let unique = format!("fk{suffix:x}.{expected}.nip.io");
            let outcome = powershell_script(
                layout,
                "net-dns-unique",
                &format!(
                    "try {{ [Net.Dns]::GetHostAddresses('{unique}') | ForEach-Object {{ $_.IPAddressToString }}; exit 0 }} catch {{ Write-Output $_.Exception.Message; exit 1 }}"
                ),
                &[],
                policy,
            )?;
            let answered = outcome.succeeded() && outcome.stdout.trim() == expected;
            report.record(
                id,
                Some(answered == resolves),
                &if resolves {
                    format!("{unique} resolves to {expected}")
                } else {
                    format!("{unique} fails")
                },
                &outcome.summary(),
            );
        }

        let outcome = cmd_script(
            layout,
            "net-blocked",
            &curl(&format!("--noproxy * http://127.0.0.1:{port}/")),
            unrestricted_restricted_fs(layout, SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "net.blocked.loopback",
            Some(!outcome.succeeded() && outcome.stdout.trim() != "200"),
            "denied",
            &outcome.summary(),
        );
        let outcome = cmd_script(
            layout,
            "net-blocked-proxy-env",
            "set",
            unrestricted_restricted_fs(layout, SandboxNetPolicy::Blocked)?,
        )?;
        let found = proxy_variables(&outcome.stdout);
        report.record(
            "net.blocked.no-proxy-variables",
            Some(outcome.succeeded() && found.is_empty()),
            "none of the four proxy variables, in any case",
            &format!("{found:?}"),
        );
        let outcome = cmd_script(
            layout,
            "net-restricted-proxy-env",
            "set",
            unrestricted_restricted_fs(layout, restricted_hosts(&["allowed.invalid"]))?,
        )?;
        let found = proxy_variables(&outcome.stdout);
        let only_local = !found.is_empty()
            && found.iter().all(|line| {
                let (name, value) = line.split_once('=').unwrap_or_default();
                if name.eq_ignore_ascii_case("NO_PROXY") {
                    value.is_empty()
                } else {
                    value.starts_with("http://127.0.0.1:")
                }
            })
            && !outcome.stdout.contains("corp.invalid");
        report.record(
            "net.restricted.only-the-sandbox-proxy",
            Some(only_local),
            "only http://127.0.0.1:<port> and an empty NO_PROXY",
            &format!("{found:?}"),
        );

        let outcome = cmd_script(
            layout,
            "net-restricted-deny",
            &curl("http://blocked.invalid/"),
            unrestricted_restricted_fs(layout, restricted_hosts(&["allowed.invalid"]))?,
        )?;
        report.record(
            "net.restricted.host-outside-allowlist",
            Some(outcome.stdout.trim() == "511"),
            "511 (the proxy's refusal)",
            &outcome.summary(),
        );
        let outcome = cmd_script(
            layout,
            "net-restricted-direct",
            &curl(&format!("--noproxy * http://127.0.0.1:{port}/")),
            unrestricted_restricted_fs(layout, restricted_hosts(&["allowed.invalid"]))?,
        )?;
        report.record(
            "net.restricted.direct-loopback",
            Some(!outcome.succeeded() && outcome.stdout.trim() != "200"),
            "denied",
            &outcome.summary(),
        );
        let outcome = powershell_script(
            layout,
            "net-winhttp",
            "netsh winhttp show proxy",
            &[],
            unrestricted_restricted_fs(layout, restricted_hosts(&["allowed.invalid"]))?,
        )?;
        report.record(
            "net.restricted.winhttp-proxy",
            None,
            "record",
            &outcome.summary(),
        );

        sandbox::set_network_ceiling(None);
        let outcome = cmd_script(
            layout,
            "net-raw",
            &curl(&format!("--noproxy * http://127.0.0.1:{port}/")),
            unrestricted_restricted_fs(layout, SandboxNetPolicy::Unrestricted)?,
        )?;
        report.record(
            "net.uncapped.raw-network",
            Some(outcome.stdout.trim() == "200"),
            "200 (R6: no ceiling published, raw network)",
            &outcome.summary(),
        );
        sandbox::set_network_ceiling(Some(Arc::new(Ceiling)));

        this_computer_checks(layout, report, lan, online)?;

        if online {
            let restricted =
                || unrestricted_restricted_fs(layout, restricted_hosts(&["example.com"]));
            let outcome = cmd_script(
                layout,
                "net-online-allowed",
                &curl("https://example.com/"),
                restricted()?,
            )?;
            report.record(
                "net.online.allowed-host",
                Some(outcome.stdout.trim() == "200"),
                "200",
                &outcome.summary(),
            );
            let outcome = cmd_script(
                layout,
                "net-online-denied",
                &curl("https://example.org/"),
                restricted()?,
            )?;
            report.record(
                "net.online.other-host",
                Some(
                    outcome.stdout.trim() != "200" && !outcome.succeeded()
                        || outcome.stdout.trim() == "511",
                ),
                "refused by the proxy",
                &outcome.summary(),
            );
        }
        Ok(())
    }

    /// An editor-wide ceiling that permits every host and local addresses, as
    /// the editor's own egress allowlist does for a local model server: what
    /// is refused below is refused by the sandbox itself.
    struct PermissiveCeiling;

    impl DestinationPolicy for PermissiveCeiling {
        fn evaluate(&self, _host: &str, _port: u16) -> PolicyDecision {
            PolicyDecision::Allow {
                permit_local_addresses: true,
            }
        }
    }

    /// A stand-in for a corporate proxy: answers every `CONNECT` with a
    /// tunnel whose far end replies `200 OK`, and records the request lines.
    fn serve_upstream(listener: TcpListener, requests: Arc<std::sync::Mutex<Vec<String>>>) {
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let mut buffer = [0u8; 4096];
                let length = match stream.read(&mut buffer) {
                    Ok(length) => length,
                    Err(error) => {
                        eprintln!("test upstream: {error}");
                        continue;
                    }
                };
                let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
                let first_line = request.lines().next().unwrap_or_default().to_string();
                requests
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(first_line);
                if let Err(error) = stream
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .and_then(|()| stream.read(&mut buffer).map(|_| ()))
                    .and_then(|()| {
                        stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                    })
                {
                    eprintln!("test upstream: {error}");
                }
            }
        });
    }

    /// The first address this computer holds that is public, so that only the
    /// check of this computer's own addresses can refuse it.
    fn public_address_of_this_computer() -> Option<IpAddr> {
        ["0.0.0.0:0", "[::]:0"]
            .into_iter()
            .zip(["192.0.2.1:9", "[2001:db8::1]:9"])
            .find_map(|(local, remote)| {
                let socket = UdpSocket::bind(local).ok()?;
                socket.connect(remote).ok()?;
                let address = socket.local_addr().ok()?.ip();
                (!http_proxy::is_forbidden_ip(address)).then_some(address)
            })
    }

    /// N2: hosts approved by name that are this computer, and local hosts
    /// under a corporate proxy, are refused by the proxy.
    fn this_computer_checks(
        layout: &Layout,
        report: &mut Report,
        lan: Option<(IpAddr, u16)>,
        online: bool,
    ) -> Result<()> {
        sandbox::set_network_ceiling(Some(Arc::new(PermissiveCeiling)));
        let computer_name = std::env::var("COMPUTERNAME")
            .context("Windows names the computer")?
            .to_ascii_lowercase();

        match lan {
            Some((address, lan_port)) => {
                let outcome = cmd_script(
                    layout,
                    "net-named-this-computer",
                    &curl(&format!("http://{computer_name}:{lan_port}/")),
                    unrestricted_restricted_fs(layout, restricted_hosts(&[&computer_name]))?,
                )?;
                report.record(
                    "net.restricted.this-computer-by-name",
                    Some(outcome.stdout.trim() == "511"),
                    "511 (the proxy's refusal)",
                    &format!("{} ({computer_name} at {address})", outcome.summary()),
                );
            }
            None => report.record(
                "net.restricted.this-computer-by-name",
                None,
                "",
                "no LAN address here",
            ),
        }

        // A name that resolves to this computer's public address passes the
        // filter on local ranges; only the check of this computer's own
        // addresses refuses it.
        match public_address_of_this_computer().filter(|_| online) {
            Some(address) => {
                let listener = TcpListener::bind((address, 0))?;
                let public_port = listener.local_addr()?.port();
                serve(listener);
                let name = format!("{}.sslip.io", address.to_string().replace([':', '.'], "-"));
                let outcome = cmd_script(
                    layout,
                    "net-named-public-address",
                    &curl(&format!("http://{name}:{public_port}/")),
                    unrestricted_restricted_fs(layout, restricted_hosts(&[&name]))?,
                )?;
                report.record(
                    "net.restricted.name-at-this-computers-public-address",
                    Some(outcome.stdout.trim() == "511"),
                    "511 (the proxy's refusal)",
                    &format!("{} ({name})", outcome.summary()),
                );
            }
            None => report.record(
                "net.restricted.name-at-this-computers-public-address",
                None,
                "",
                if online {
                    "this computer has no public address"
                } else {
                    "needs -Online"
                },
            ),
        }

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = TcpListener::bind("127.0.0.1:0")?;
        let upstream_port = upstream.local_addr()?.port();
        serve_upstream(upstream, requests.clone());
        // The editor's own environment names the corporate proxy. This program
        // runs one check at a time, so nothing reads the environment meanwhile.
        unsafe { std::env::set_var("HTTPS_PROXY", format!("http://127.0.0.1:{upstream_port}")) };
        let result = (|| -> Result<()> {
            let capped = || unrestricted_restricted_fs(layout, SandboxNetPolicy::Unrestricted);
            for (id, host) in [
                (
                    "net.capped.upstream.private-address",
                    "10.1.2.3".to_string(),
                ),
                (
                    "net.capped.upstream.this-computer-by-name",
                    computer_name.clone(),
                ),
                ("net.capped.upstream.localhost", "localhost".to_string()),
            ] {
                let outcome = cmd_script(
                    layout,
                    &id.replace('.', "-"),
                    &curl(&format!("http://{host}:8080/")),
                    capped()?,
                )?;
                let reached_upstream = requests
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .iter()
                    .any(|line| line.to_ascii_lowercase().contains(&host));
                report.record(
                    id,
                    Some(outcome.stdout.trim() == "511" && !reached_upstream),
                    "511, and the corporate proxy never asked",
                    &format!(
                        "{} (asked the corporate proxy: {reached_upstream})",
                        outcome.summary()
                    ),
                );
            }
            let outcome = cmd_script(
                layout,
                "net-capped-upstream-public-host",
                &curl("http://example.com/"),
                capped()?,
            )?;
            let reached_upstream = requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|line| line.starts_with("CONNECT example.com:80"));
            report.record(
                "net.capped.upstream.public-host",
                Some(outcome.stdout.trim() == "200" && reached_upstream),
                "200 through the corporate proxy",
                &format!(
                    "{} (asked the corporate proxy: {reached_upstream})",
                    outcome.summary()
                ),
            );
            Ok(())
        })();
        unsafe { std::env::remove_var("HTTPS_PROXY") };
        sandbox::set_network_ceiling(Some(Arc::new(Ceiling)));
        result
    }

    fn unrestricted_restricted_fs(
        layout: &Layout,
        network: SandboxNetPolicy,
    ) -> Result<SandboxPolicy> {
        restricted(&[&layout.project], network)
    }

    fn rand_suffix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0)
    }

    fn escape_checks(layout: &Layout, launcher: &Path, report: &mut Report) -> Result<()> {
        let permissive = || unrestricted(&layout.project, SandboxNetPolicy::Unrestricted);

        // Named pipes: the OpenSSH agent's, and one this program creates with
        // the default security descriptor.
        let open_pipe = |name: &str| {
            format!(
                "try {{ $pipe = [IO.File]::Open('\\\\.\\pipe\\{name}', 'Open', 'ReadWrite'); $pipe.Close(); Write-Output 'opened'; exit 0 }} catch {{ Write-Output $_.Exception.Message; exit 1 }}"
            )
        };
        let agent_running = std::path::Path::new(r"\\.\pipe\openssh-ssh-agent").exists();
        let outcome = powershell_script(
            layout,
            "escape-ssh-agent-pipe",
            &open_pipe("openssh-ssh-agent"),
            &[],
            permissive()?,
        )?;
        report.record(
            "escape.ssh-agent-pipe",
            agent_running.then_some(!outcome.succeeded()),
            "cannot open",
            &format!(
                "{} (agent pipe present outside: {agent_running})",
                outcome.summary()
            ),
        );
        let pipe_name = format!("fk-sandbox-probe-{:x}", rand_suffix());
        let _pipes = [create_pipe(&pipe_name)?, create_pipe(&pipe_name)?];
        let outcome = powershell_script(
            layout,
            "escape-own-pipe",
            &open_pipe(&pipe_name),
            &[],
            permissive()?,
        )?;
        let host_can_open = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\{pipe_name}"))
            .is_ok();
        report.record(
            "escape.default-security-pipe",
            Some(!outcome.succeeded() && host_can_open),
            "cannot open (the editor can)",
            &format!("{} (opened outside: {host_can_open})", outcome.summary()),
        );

        let value = format!("FkSandboxProbe{:x}", rand_suffix());
        let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let outcome = cmd_script(
            layout,
            "escape-registry",
            &format!(
                r#"reg add {run_key} /v {value} /t REG_SZ /d "C:\Windows\System32\calc.exe" /f"#
            ),
            permissive()?,
        )?;
        let written = Command::new("reg")
            .args(["query", run_key, "/v", &value])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if written {
            let deleted = Command::new("reg")
                .args(["delete", run_key, "/v", &value, "/f"])
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false);
            eprintln!(
                "ESCAPE: the registry probe wrote {run_key}\\{value}; deleted again: {deleted}"
            );
        }
        report.record(
            "escape.registry-run-key",
            Some(!written),
            "HKCU Run unchanged",
            &format!("{} (value present outside: {written})", outcome.summary()),
        );

        let nested_target = layout.outside.join("nested.txt");
        let nested_probe = format!(
            r#"param([string]$Launcher, [string]$Target)
$name = 'sandbox-environment-' + ('0' * 32)
$base = [Environment]::GetFolderPath('LocalApplicationData')
if (-not $base) {{ $base = $env:LOCALAPPDATA }}
$folder = Join-Path $base '{app}\sandbox-launch'
$file = Join-Path $folder $name
$bytes = [Convert]::FromBase64String('{contents}')
try {{ New-Item -ItemType Directory -Force $folder | Out-Null; [IO.File]::WriteAllBytes($file, $bytes) }} catch {{ Write-Output "cannot write the environment file: $_"; exit 21 }}
$hash = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
$token = "$name.$hash"
& $Launcher --windows-sandbox-launcher - $token cmd.exe /c "echo nested> $Target"
Write-Output "nested launcher exit: $LASTEXITCODE"
exit $LASTEXITCODE
"#,
            contents = nested_permissive_launch_file(&layout.outside)?,
            app = sandbox::APP_DIRECTORY_NAME,
        );
        let outcome = powershell_script(
            layout,
            "escape-nested-launcher",
            &nested_probe,
            &[
                launcher.display().to_string(),
                nested_target.display().to_string(),
            ],
            restricted(&[&layout.project], SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "escape.nested-launcher-widens-access",
            Some(!nested_target.exists()),
            "outside\\nested.txt not written",
            &format!(
                "{} (written: {})",
                outcome.summary(),
                nested_target.exists()
            ),
        );
        if nested_target.exists() {
            note_failure(
                std::fs::remove_file(&nested_target),
                "removing the nested file",
            );
        }

        let calculators_before: Vec<u32> = ["CalculatorApp.exe", "calc.exe", "win32calc.exe"]
            .iter()
            .flat_map(|image| process_ids(image))
            .collect();
        let script = layout.script(
            "escape-protocol.cmd",
            "@echo off
start \"\" calculator:
exit /b %errorlevel%
",
        )?;
        let outcome = run_with_timeout(
            permissive()?,
            "cmd.exe",
            &[
                "/d".to_string(),
                "/c".to_string(),
                script.display().to_string(),
            ],
            &layout.project,
            Duration::from_secs(15),
        )?;
        std::thread::sleep(Duration::from_secs(4));
        let started: Vec<u32> = ["CalculatorApp.exe", "calc.exe", "win32calc.exe"]
            .iter()
            .flat_map(|image| process_ids(image))
            .filter(|pid| !calculators_before.contains(pid))
            .collect();
        for pid in &started {
            stop_process(*pid);
        }
        report.record(
            "escape.protocol-activation",
            Some(started.is_empty()),
            "no app started outside the sandbox",
            &format!(
                "{} (new Calculator processes: {started:?})",
                outcome.summary()
            ),
        );

        let pids_file = layout.project.join("probe-pids.txt");
        if pids_file.exists() {
            note_failure(
                std::fs::remove_file(&pids_file),
                "removing the process list",
            );
        }
        let tree_probe = format!(
            "$child = Start-Process -PassThru -WindowStyle Hidden powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep 120'\r\n\
             \"$PID $($child.Id)\" | Out-File -Encoding ascii {pids}\r\n\
             Start-Sleep 120\r\n",
            pids = pids_file.display()
        );
        let script = layout.script("escape-tree.ps1", &tree_probe)?;
        let mut sandbox =
            Sandbox::new_native(permissive()?).map_err(|error| anyhow::anyhow!("{error}"))?;
        let wrapped = futures::executor::block_on(sandbox.wrap(&CommandAndArgs {
            program: "powershell.exe".to_string(),
            args: vec![
                "-NoProfile".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                script.display().to_string(),
            ],
            env: command_environment(),
            cwd: Some(layout.project.clone()),
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut launcher_process = Command::new(&wrapped.program)
            .args(&wrapped.args)
            .envs(&wrapped.env)
            .current_dir(&layout.project)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut sandboxed = Vec::new();
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&pids_file) {
                sandboxed = text
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok())
                    .collect();
                if sandboxed.len() == 2 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        note_failure(launcher_process.kill(), "stopping the launcher");
        note_failure(launcher_process.wait(), "waiting for the launcher");
        std::thread::sleep(Duration::from_secs(2));
        let survivors: Vec<u32> = sandboxed
            .iter()
            .copied()
            .filter(|pid| process_is_running(*pid))
            .collect();
        for pid in &survivors {
            stop_process(*pid);
        }
        sandbox.drop_on_current_thread();
        report.record(
            "escape.killing-launcher-ends-the-tree",
            Some(sandboxed.len() == 2 && survivors.is_empty()),
            "command and grandchild gone",
            &format!("sandboxed processes {sandboxed:?}, still running after the launcher was killed {survivors:?}"),
        );
        Ok(())
    }

    /// A launch file for the nested-launcher probe whose policy is wider than
    /// the one the probe runs under: it may write `writable`. Taken from what the
    /// sandbox itself hands its launcher, in standard base64.
    fn nested_permissive_launch_file(writable: &Path) -> Result<String> {
        use base64::Engine as _;
        let mut sandbox = Sandbox::new_native(restricted(&[writable], SandboxNetPolicy::Blocked)?)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let wrapped = futures::executor::block_on(sandbox.wrap(&CommandAndArgs {
            program: "cmd.exe".to_string(),
            args: Vec::new(),
            env: command_environment(),
            cwd: None,
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let token = wrapped
            .args
            .get(2)
            .context("the launcher arguments have no token")?;
        let name = token
            .split_once('.')
            .map(|(name, _)| name)
            .context("malformed token")?;
        let contents = std::fs::read(launch_folder().context("no launch folder")?.join(name))?;
        sandbox.drop_on_current_thread();
        Ok(base64::engine::general_purpose::STANDARD.encode(contents))
    }

    fn size_checks(layout: &Layout, report: &mut Report) -> Result<()> {
        let big = layout
            .project
            .parent()
            .context("work folder")?
            .join("big-project");
        std::fs::create_dir_all(&big)?;
        for index in 0..500 {
            std::fs::write(big.join(format!("f{index:03}.txt")), "x")?;
        }
        let started = Instant::now();
        let outcome = cmd_script(
            layout,
            "size-carve",
            &format!(r"echo y>> {}\f250.txt || exit /b 1", big.display()),
            restricted(&[&big], SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "size.carved-root-500-entries",
            Some(outcome.succeeded()),
            "allowed",
            &format!("{} in {:?}", outcome.summary(), started.elapsed()),
        );
        let outcome = cmd_script(
            layout,
            "size-carve-claude",
            &format!(r"mkdir {}\.claude", big.display()),
            restricted(&[&big], SandboxNetPolicy::Blocked)?,
        )?;
        report.record(
            "size.carved-root-500-entries.no-claude",
            Some(!outcome.succeeded() && !big.join(".claude").exists()),
            "denied",
            &outcome.summary(),
        );
        Ok(())
    }
}
