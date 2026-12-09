//! Process creation and lifecycle primitives.

use std::io;
use std::process::{Child, Command};

#[cfg(unix)]
#[path = "unix.rs"]
mod imp;

#[cfg(unix)]
pub use imp::{kill_group, terminate_group};

#[cfg(unix)]
pub mod guard;

mod usage;
pub use usage::{Usage, usage};

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[cfg(any(windows, test))]
mod creation_flags;

/// A supervised child and its platform-specific process-tree ownership.
///
/// Unix uses a process group; Windows uses a non-inheritable Job Object.
/// Dropping this value while the child runs kills the whole tree: its process
/// group on Unix, its job on Windows. Use explicit termination and wait to
/// observe process exit.
///
/// Should this process die without dropping it, the tree is killed too: on
/// Windows when the OS closes the job's handle, on Unix by the
/// [`guard`] (or the next [`guard::sweep`]), once installed.
pub struct SupervisedChild {
    child: tokio::process::Child,
    #[cfg(windows)]
    job: imp::Job,
    #[cfg(windows)]
    stop: imp::Stop,
    /// The group's record for the guard, until the child is reaped.
    #[cfg(unix)]
    _record: Option<guard::GroupRecord>,
}

/// Spawns a command with isolated process-tree ownership, preserving its I/O
/// configuration. Requires a Tokio runtime with I/O enabled.
///
/// On Windows this replaces creation flags with CREATE_SUSPENDED and
/// CREATE_NEW_PROCESS_GROUP (for [`SupervisedChild::terminate_tree`]), and
/// CREATE_NO_WINDOW when this process has no console (so the child opens
/// no console window), sets the child's stop event in
/// its environment ([`crate::signal::STOP_EVENT_ENV`]), assigns the child to
/// its job, then resumes it. Setup failure kills and waits for the suspended child.
/// Existing parent job restrictions remain in effect.
pub fn spawn_supervised(mut command: tokio::process::Command) -> io::Result<SupervisedChild> {
    command.kill_on_drop(true);
    #[cfg(unix)]
    {
        new_process_group(command.as_std_mut());
        let child = command.spawn()?;
        let record = child.id().and_then(guard::record);
        Ok(SupervisedChild {
            child,
            _record: record,
        })
    }
    #[cfg(windows)]
    {
        let (child, job, stop) = imp::spawn_supervised(command)?;
        Ok(SupervisedChild { child, job, stop })
    }
}

impl SupervisedChild {
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// Asks the child's process group to stop, and returns once it has been
    /// asked: wait for it to exit, and kill the tree should it not in time.
    /// Does nothing once the child has exited.
    ///
    /// Unix sends SIGTERM. Windows has no SIGTERM. A child that listens for
    /// its stop event ([`crate::signal::listen_stop_request`], which
    /// [`crate::signal::shutdown_signal`] does) is asked through that, and
    /// is sent nothing else; [`wait_tree`](Self::wait_tree) sends the rest of
    /// its group Ctrl-Break once every process that took the event is gone.
    /// Any other is sent Ctrl-Break, the one console
    /// event that can be sent to a process group, which a process with no
    /// handler for it is ended by. The event reaches only processes attached
    /// to the sender's console: a child that shares this process's is sent it
    /// directly, one with a console of its own (the children of a process
    /// with none, such as the daemon) through the helper
    /// [`set_ctrl_break_helper`] sets, and without one this fails with
    /// [`io::ErrorKind::Unsupported`].
    pub async fn terminate_tree(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            terminate_group(&self.child)
        }
        #[cfg(windows)]
        {
            imp::stop(&mut self.child, &mut self.stop).await
        }
    }

    /// Forcefully terminates the process group or job. Call wait afterwards.
    pub fn kill_tree(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let group_result = kill_group(&self.child);
            let child_result = self.child.start_kill();
            group_result.and(child_result)
        }
        #[cfg(windows)]
        {
            self.job.kill()
        }
    }

    /// Waits for the tree to stop of its own accord, once asked to with
    /// [`terminate_tree`](Self::terminate_tree), and reports how the direct
    /// child exited. Bound it with a grace period, and [`kill_tree`] after.
    ///
    /// On Unix this is [`wait`](Self::wait): the rest of the group was asked
    /// too, and is on its own timeline. On Windows the direct child may be a
    /// wrapper that Ctrl-Break ends at once while what it started handles it
    /// and finishes its work (`uv run` does this): this waits for every
    /// process of the job, and kills none of them, as [`wait`](Self::wait)
    /// would once the direct child is gone. When the child was asked through
    /// its stop event, it sends the rest of the group Ctrl-Break once the
    /// processes that took the event are gone, so that a process they started
    /// that doesn't listen is asked to stop too.
    ///
    /// [`kill_tree`]: Self::kill_tree
    pub async fn wait_tree(&mut self) -> io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        {
            self.wait().await
        }
        #[cfg(windows)]
        {
            imp::wait_tree(&mut self.child, &self.job, &mut self.stop).await
        }
    }

    /// Waits for the direct child. On Windows, also terminates any remaining
    /// job members and waits for the job to empty before reporting exit.
    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        #[cfg(unix)]
        {
            // Reaped: the group's ID may now name another's.
            self._record = None;
        }
        #[cfg(windows)]
        {
            self.job.kill()?;
            while self.job.has_processes()? {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        Ok(status)
    }
}

/// Kills the child's process group when the child is dropped still running.
/// Tokio's kill-on-drop reaches only the child itself, so without this a
/// wrapper (`uv run`, `npm run`, a shell script) dies and leaves what it
/// started running, holding its port.
///
/// Only while the child is unreaped: until then its PID is taken, so the
/// group ID cannot name another process's group.
#[cfg(unix)]
impl Drop for SupervisedChild {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = kill_group(&self.child);
        }
    }
}

/// Sets the helper [`SupervisedChild::terminate_tree`] sends Ctrl-Break
/// through to a child with a console of its own: `helper` returns, for the ID
/// of the group to send it to and those of processes that may be on its
/// console, to try in turn (the group's leader while it runs, otherwise the
/// rest of its tree), a command that runs [`send_ctrl_break`] with them
/// (typically this program, with a hidden subcommand). Call it once, before
/// stopping anything; a second call fails.
///
/// A process sends a console event on the console it is attached to, and
/// attaching to another changes the console of the whole process, which is
/// not safe beside the threads of a process that is doing other things. A
/// helper, started with no console, attaches to the child's, sends the event
/// and exits.
#[cfg(windows)]
pub fn set_ctrl_break_helper(
    helper: impl Fn(u32, &[u32]) -> Command + Send + Sync + 'static,
) -> io::Result<()> {
    imp::set_ctrl_break_helper(Box::new(helper))
}

/// Sends Ctrl-Break to the process group `group`, on the console of the
/// first of the processes `consoles` that has one: what the helper of
/// [`set_ctrl_break_helper`] runs. It leaves the
/// console this process has, if any, for that one, and ignores the event
/// itself should it reach it; so call it from a process that does nothing
/// else.
#[cfg(windows)]
pub fn send_ctrl_break(group: u32, consoles: &[u32]) -> io::Result<()> {
    imp::send_ctrl_break(group, consoles)
}

/// Spawns a child detached from the caller's controlling terminal.
///
/// On Unix the child starts a new session. On Windows a console program starts in a new
/// process group with its own windowless console that its children can inherit. This does not
/// remove Windows Job Object restrictions imposed by the parent environment.
///
/// Configure arguments, environment, working directory, and standard streams
/// on `command` first. Standard streams are preserved: background daemons should
/// redirect them to files or [`std::process::Stdio::null`]. On Windows this
/// operation replaces any previously configured process creation flags, and
/// makes this process's own standard handles non-inheritable, so that the
/// child does not hold them open.
///
/// The command is consumed because detachment changes its spawn configuration.
/// The returned child has the usual [`Child`] lifetime: dropping it does not
/// kill or reap it. Callers that remain running should arrange to wait for it.
pub fn spawn_detached(command: Command) -> io::Result<Child> {
    imp::spawn_detached(command)
}

/// Hands control of this CLI process to a foreground command.
///
/// On Unix this replaces the current process with `exec`. On Windows this
/// spawns a child in the same console, waits, and exits with its exit code.
/// Ctrl-C and Ctrl-Break are left to the child while the parent waits.
/// Arguments, environment, and working directory are preserved; standard
/// streams are explicitly inherited from this process, overriding any command
/// redirections. Do not configure detachment or process-group creation flags.
///
/// Like `exec`, this returns only on error (including a Windows wait error).
/// Success terminates or replaces the caller without running Rust destructors:
/// finish cleanup before calling. This is a process-wide CLI handoff, not an API
/// for running concurrent foreground commands from a long-lived application.
pub fn run_foreground(mut command: Command) -> io::Error {
    inherit_stdio(&mut command);
    imp::run_foreground(command)
}

/// Runs a foreground command to completion and returns its exit status, for
/// a CLI that has more to do once the command is done.
///
/// The command keeps the terminal as with [`run_foreground`], and while it
/// runs the interrupts a terminal sends are left to it: Ctrl-C and Ctrl-Break
/// on Windows, SIGINT and SIGQUIT on Unix (the terminal sends them to the
/// whole foreground process group, so the command gets them anyway). On Unix,
/// SIGTERM and SIGHUP sent to this process are forwarded to the command, so
/// that ending the CLI ends the command too. Standard streams are inherited
/// from this process, overriding any command redirections. Not for running
/// concurrent foreground commands.
pub fn wait_foreground(mut command: Command) -> io::Result<std::process::ExitStatus> {
    inherit_stdio(&mut command);
    imp::wait_foreground(command, |_| ()).map(|(status, ())| status)
}

/// Like [`wait_foreground`], but with the command's standard output piped to
/// `read`, which runs while the command does: for a CLI that turns a command's
/// output into something else as it goes. `read` should read to the end, or
/// the command can block on a full pipe; the command is waited for once `read`
/// returns. If `read` panics, the command is killed and waited for before the
/// panic carries on, so it does not outlive the caller. Standard input and
/// error are inherited.
pub fn wait_foreground_reading<T>(
    mut command: Command,
    read: impl FnOnce(std::process::ChildStdout) -> T,
) -> io::Result<(std::process::ExitStatus, T)> {
    inherit_stdio(&mut command);
    command.stdout(std::process::Stdio::piped());
    imp::wait_foreground(command, |child| {
        let stdout = child.stdout.take().expect("the command's stdout is piped");
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(stdout))) {
            Ok(read) => read,
            Err(panic) => {
                let _ = child.kill();
                let _ = child.wait();
                std::panic::resume_unwind(panic)
            }
        }
    })
}

fn inherit_stdio(command: &mut Command) {
    command
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
}

/// Makes the child start a process group of its own when `command` is
/// spawned, so that [`interrupt`] can reach it. Descendants join the group
/// unless they explicitly leave it.
///
/// The child is then out of the reach of a terminal's Ctrl-C, which goes to
/// the terminal's foreground group (on Windows, a process that starts a group
/// has Ctrl-C disabled, though Ctrl-Break still reaches it).
///
/// On Unix the child leads a new process group. On Windows the command is
/// created with `CREATE_NEW_PROCESS_GROUP`, which replaces the creation flags
/// set on it before, as std offers no way to read them back: a caller that
/// needs other flags too sets them all at once with
/// `CommandExt::creation_flags` afterwards, `CREATE_NEW_PROCESS_GROUP`
/// (`0x200`) among them. For a Tokio command, pass `command.as_std_mut()`.
pub fn new_process_group(command: &mut Command) {
    imp::new_process_group(command);
}

/// Interrupts the child as Ctrl-C does in a terminal, and returns once the
/// interrupt is sent; wait for the child to see how it exited. Does nothing
/// if the child has already exited.
///
/// On Unix this sends SIGINT to the child's process group, as a terminal
/// sends it to its whole foreground group, so that the processes the child
/// started get it too; if the child leads no group, to the child alone.
///
/// Windows has no SIGINT, and its Ctrl-C cannot be sent to a single process
/// or group, so this sends Ctrl-Break to the child's process group, which
/// Tokio's `ctrl_break` and [`crate::signal::shutdown_signal`] receive. Two
/// requirements, which this cannot check:
///
/// - The child must have been spawned with [`new_process_group`]. Otherwise
///   its ID names no group, and Windows can send the event to every process
///   attached to the console instead, this one included.
/// - The child must share this process's console: the event reaches only
///   processes attached to the caller's console, so not a child created
///   detached or with a console of its own (such as by [`spawn_detached`]).
///   A caller with no console gets an error.
pub fn interrupt(child: &mut Child) -> io::Result<()> {
    imp::interrupt(child)
}

mod ancestry;
pub use ancestry::ancestry;
