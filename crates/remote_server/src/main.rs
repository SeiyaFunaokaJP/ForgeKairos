use clap::Parser;
use remote_server::Commands;
use std::io::Write as _;
use std::path::PathBuf;

#[cfg(target_env = "musl")]
mod musl_allocator;

#[derive(Parser)]
#[command(disable_version_flag = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    /// Used for SSH/Git password authentication, to remove the need for netcat as a dependency,
    /// by having Zed act like netcat communicating over a Unix socket.
    #[arg(long, hide = true)]
    askpass: Option<String>,
    /// Used for recording minidumps on crashes by having the server run a separate
    /// process communicating over a socket.
    #[arg(long, hide = true)]
    crash_handler: Option<PathBuf>,
    /// Used for loading the environment from the project.
    #[arg(long, hide = true)]
    printenv: bool,
}

#[cfg(unix)]
#[ctor::ctor(unsafe)]
fn capture_inherited_signals() {
    remote_server::capture_inherited_signals();
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_env = "musl")]
    musl_allocator::configure();

    // ADR-F18: when this binary is re-invoked on the remote host as the sandbox
    // helper (`--remote-sandbox-helper …`), handle it before clap sees the
    // helper's own argv. Neither stage returns if it matched.
    sandbox::run_remote_sandbox_helper_if_invoked();

    let cli = Cli::parse();

    // Only the proxy, which the client starts on every connection, moves the
    // directories. The daemon it spawns, the crash handlers, askpass and
    // terminal sessions serve a running proxy or daemon, so they resolve the
    // same directories without moving them out from under it.
    if matches!(cli.command, Some(Commands::Proxy { .. })) {
        let legacy_migration = paths::migrate_legacy_remote_server_dirs(&|pid| {
            let pid = sysinfo::Pid::from_u32(pid);
            let mut system = sysinfo::System::new();
            system.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::Some(&[pid]),
                false,
                sysinfo::ProcessRefreshKind::nothing(),
            );
            system.process(pid).is_some()
        });
        // Logging is set up per command, after this, so standard error is
        // all there is.
        for directory in legacy_migration.legacy_directories_in_use() {
            eprintln!(
                "using {:?} instead of {:?}: {:?}",
                directory.legacy, directory.current, directory.outcome
            );
        }
    } else {
        paths::resolve_app_dirs_without_migrating();
    }

    if let Some(socket_path) = &cli.askpass {
        askpass::main(socket_path);
        return Ok(());
    }

    if let Some(socket) = &cli.crash_handler {
        crashes::crash_server(socket.as_path(), paths::logs_dir().clone());
        return Ok(());
    }

    if cli.printenv {
        util::shell_env::print_env();
        return Ok(());
    }

    if let Some(command) = cli.command {
        use remote_server::ExecuteProxyError;

        let res = remote_server::run(command);
        if let Err(e) = &res
            && let Some(e) = e.downcast_ref::<ExecuteProxyError>()
        {
            std::io::stderr().write_fmt(format_args!("{e:#}\n")).ok();
            // It is important for us to report the proxy spawn exit code here
            // instead of the generic 1 that result returns
            // The client reads the exit code to determine if the server process has died when trying to reconnect
            // signaling that it needs to try spawning a new server
            std::process::exit(e.to_exit_code());
        }
        #[cfg(unix)]
        if let Err(error) = &res
            && let Some(exec_error) = error.downcast_ref::<remote_server::ExecuteCommandError>()
        {
            std::io::stderr()
                .write_fmt(format_args!("Error: {error:?}\n"))
                .ok();
            std::process::exit(exec_error.to_exit_code());
        }
        res
    } else {
        std::io::stderr()
            .write_all(if cfg!(unix) {
                b"usage: remote <daemon|proxy|version|terminal-session|exec|tcp>\n"
            } else {
                b"usage: remote <daemon|proxy|version|terminal-session|tcp>\n"
            })
            .ok();
        std::process::exit(1);
    }
}
