//! Starting the programs an action names (a shell command, an application, a
//! document's opener) so that they outlive the agent.
//!
//! Such a program belongs to the user, not to the agent: restarting,
//! upgrading or crashing the agent must not reach it. Every one starts here
//! and leaves with
//!
//! - stdin and stdout on the null device, and stderr wherever the platform's
//!   `error_output` sends it. Never a pipe the agent reads: its read end
//!   closes with the agent, and the program's next write then dies of
//!   `SIGPIPE`.
//! - Its own process group on Unix, so nothing aimed at the agent's group
//!   reaches it: launchd kills a job's whole group when the job exits on
//!   macOS, and a terminal's job control does the same to a dev run.
//! - Whatever else the platform's `spawn_user_program` gives it. On Linux
//!   that is no inherited descriptor beyond stdio, and a systemd scope of its
//!   own when the agent runs as a user service, entered before the program
//!   runs: stopping the service kills everything left in the service's
//!   cgroup.
//!
//! The agent stays the parent and reaps each program, so one that runs for
//! hours costs a parked thread, not a zombie.

use std::ffi::OsStr;
use std::process::{Child, Command, Stdio};

use super::platform;

/// A user program's command, with the stdio and process group every program
/// the agent starts gets, and where its error output goes. Add arguments,
/// then hand it to [`run_script`] or `launch`.
///
/// The command stays private, so the only way to spawn it is the platform's
/// `spawn_user_program`: a bare `spawn` would skip what that adds.
pub(super) struct UserProgram {
    command: Command,
    /// Where the program's stderr goes, named in the agent's log line when
    /// the program fails. Set together with the stderr itself.
    error_output: &'static str,
}

impl UserProgram {
    /// Add an argument.
    #[cfg(unix)]
    pub(super) fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.command.arg(arg);
        self
    }

    /// Add text to the command line as written, unquoted (`cmd.exe` parses
    /// its own command line).
    #[cfg(windows)]
    pub(super) fn raw_arg(&mut self, text: impl AsRef<OsStr>) -> &mut Self {
        std::os::windows::process::CommandExt::raw_arg(&mut self.command, text);
        self
    }

    /// Set the process creation flags.
    #[cfg(windows)]
    pub(super) fn creation_flags(&mut self, flags: u32) -> &mut Self {
        std::os::windows::process::CommandExt::creation_flags(&mut self.command, flags);
        self
    }

    /// Spawn it the way [`run_script`] and `launch` do, for a test that
    /// needs the child itself.
    #[cfg(test)]
    pub(super) fn spawn(self) -> std::io::Result<Child> {
        start(self).map(|(child, _)| child)
    }
}

/// The [`UserProgram`] for `program`.
pub(super) fn user_program(program: impl AsRef<OsStr>) -> UserProgram {
    let mut command = Command::new(program);
    let (stderr, error_output) = platform::error_output();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    UserProgram {
        command,
        error_output,
    }
}

/// Run a script's process to its end and log a failure, which would
/// otherwise vanish. The caller is a thread of the script's own
/// (`dispatch_script`), so the wait holds only the script, or the workflow
/// whose next step needs it done, never the hook.
pub(super) fn run_script(program: UserProgram, kind: &'static str) {
    match start(program) {
        Ok((child, error_output)) => wait(child, kind, error_output),
        Err(error) => tracing::warn!(kind, %error, "script could not start"),
    }
}

/// Start `program` and leave it running, reaped on a thread of its own.
///
/// The spawn happens on the caller's thread and returns the exec's result,
/// so a program the kernel refuses to run comes back as an error the caller
/// can act on.
///
/// Only Linux starts applications itself; macOS and Windows hand them to the
/// system's opener.
#[cfg(target_os = "linux")]
pub(super) fn launch(program: UserProgram, kind: &'static str) -> std::io::Result<()> {
    let (child, error_output) = start(program)?;
    std::thread::spawn(move || wait(child, kind, error_output));
    Ok(())
}

/// Spawn `program`, dropping the agent's copy of the child's stderr once it
/// has one.
fn start(mut program: UserProgram) -> std::io::Result<(Child, &'static str)> {
    let child = platform::spawn_user_program(&mut program.command)?;
    Ok((child, program.error_output))
}

/// Wait for `child` and log how it failed, if it did.
fn wait(mut child: Child, kind: &'static str, error_output: &'static str) {
    match child.wait() {
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!(kind, %status, error_output, "program exited with an error"),
        // `wait` fails only when there is no child left to wait for.
        Err(error) => tracing::warn!(kind, %error, "could not wait for the program"),
    }
}

#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tests {
    use std::time::{Duration, Instant};

    use super::user_program;

    fn sh(script: &str) -> super::UserProgram {
        let mut program = user_program("/bin/sh");
        program.arg("-c").arg(script);
        program
    }

    /// A script's exit status reaches the caller, which logs a failure.
    #[test]
    fn a_script_reports_its_exit_status() {
        let mut child = sh("exit 3").spawn().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(3));
    }

    /// A child the script leaves in the background keeps the script's
    /// stdout open. That must not keep the script, and so a workflow,
    /// waiting: there is no pipe for the agent to read to its end.
    #[test]
    fn a_background_child_does_not_keep_the_script_waiting() {
        let started = Instant::now();
        let mut child = sh("sleep 3 2>/dev/null &").spawn().unwrap();
        assert!(child.wait().unwrap().success());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// A program that cannot start is reported at spawn, not later.
    #[test]
    fn a_missing_program_fails_at_spawn() {
        user_program("/nonexistent/openlogi-test")
            .spawn()
            .unwrap_err();
    }

    /// The child leads a process group of its own, so a signal to the
    /// agent's group, such as launchd's teardown of the agent's job, does
    /// not reach it.
    #[test]
    fn a_user_program_leads_its_own_process_group() {
        let mut program = user_program("/bin/sleep");
        program.arg("30");
        let mut child = program.spawn().unwrap();
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "pgid=", "-p"])
            .arg(child.id().to_string())
            .output()
            .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let group: u32 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(group, child.id());
    }
}
