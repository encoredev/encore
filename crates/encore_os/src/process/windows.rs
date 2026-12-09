use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_MORE_DATA, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::System::Console::{
    AttachConsole, CTRL_BREAK_EVENT, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
    GetConsoleCP, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, INFINITE, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME, TerminateProcess,
    WaitForSingleObject,
};

pub(super) struct Job(OwnedHandle);

impl Job {
    fn new() -> io::Result<Self> {
        // SAFETY: null security attributes create a non-inheritable handle;
        // null name creates a private job. The returned handle is owned here.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the handle is valid and limits matches the information class.
        if unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    pub(super) fn kill(&self) -> io::Result<()> {
        // SAFETY: this owned handle refers to our service's job.
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn has_processes(&self) -> io::Result<bool> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: info is writable storage matching the information class.
        if unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ActiveProcesses != 0)
    }

    /// The IDs of the job's processes.
    fn pids(&self) -> io::Result<Vec<u32>> {
        // The list's counts, in units of its entries.
        const HEADER: usize = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
            / std::mem::size_of::<usize>();
        let mut capacity = 16;
        loop {
            let mut buf = vec![0usize; HEADER + capacity];
            let list = buf.as_mut_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: `buf` is writable, aligned for the list, and as large
            // as the length given.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    std::mem::size_of_val(buf.as_slice()) as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                    return Err(error);
                }
            }
            // SAFETY: the counts were written, whether or not all IDs fit.
            let (assigned, listed) = unsafe {
                (
                    (*list).NumberOfAssignedProcesses as usize,
                    (*list).NumberOfProcessIdsInList as usize,
                )
            };
            if ok == 0 || listed < assigned {
                capacity = assigned.max(capacity * 2);
                continue;
            }
            return Ok(buf[HEADER..HEADER + listed]
                .iter()
                .map(|&pid| pid as u32)
                .collect());
        }
    }
}

/// How a supervised child is asked to stop.
pub(super) struct Stop {
    /// Whether the child shares this process's console, rather than having
    /// one of its own.
    shares_console: bool,
    /// The child's stop event, unless it could not be created.
    event: Option<crate::stop_event::Requester>,
    /// The child's ID, its process group's, kept for once it has exited.
    group: u32,
    /// Whether the child was asked through its stop event, and the rest of
    /// its tree is yet to be sent Ctrl-Break, once the processes that took
    /// the event are gone.
    rest_unasked: bool,
}

/// Spawns the child suspended, in a process group of its own and with a stop
/// event, assigns it to its job and resumes it.
pub(super) fn spawn_supervised(
    mut command: tokio::process::Command,
) -> io::Result<(tokio::process::Child, Job, Stop)> {
    let job = Job::new()?;
    // Should it not be made, the child is asked with Ctrl-Break, as it is
    // when it does not listen; nor does it listen to one it inherited.
    let event = crate::stop_event::Requester::create().ok();
    match &event {
        Some(event) => command.env(crate::signal::STOP_EVENT_ENV, event.name()),
        None => command.env_remove(crate::signal::STOP_EVENT_ENV),
    };
    // SAFETY: GetConsoleCP only queries the calling process's console.
    let has_console = unsafe { GetConsoleCP() } != 0;
    command.creation_flags(super::creation_flags::supervised(has_console));
    let mut child = command.spawn()?;
    let handle = child.raw_handle().expect("new child has a process handle");
    let pid = child.id().expect("new child has a PID");
    let setup = (|| {
        // SAFETY: both handles remain owned here throughout assignment. The
        // child is suspended, so it cannot create descendants before joining.
        if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), handle) } == 0 {
            return Err(io::Error::last_os_error());
        }
        resume_initial_thread(pid)
    })();
    if let Err(error) = setup {
        // No user code has run. Terminate and wait before returning the setup
        // error, including when parent job restrictions reject assignment.
        // SAFETY: child still owns this process handle.
        if unsafe { TerminateProcess(handle, 1) } != 0 {
            unsafe { WaitForSingleObject(handle, INFINITE) };
        }
        let _ = child.try_wait();
        return Err(error);
    }
    let stop = Stop {
        shares_console: has_console,
        event,
        group: pid,
        rest_unasked: false,
    };
    Ok((child, job, stop))
}

/// Asks the child, as [`spawn_supervised`] started it, to stop: through its
/// stop event when a process listens on it, otherwise with Ctrl-Break to the
/// process group it leads. Does nothing once it has exited.
///
/// Through the event, the processes of the tree that don't listen on it are
/// asked too, with Ctrl-Break, by [`wait_tree`], once those that do are gone.
pub(super) async fn stop(child: &mut tokio::process::Child, stop: &mut Stop) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    if let Some(event) = &stop.event
        && event.listened()
    {
        // Not Ctrl-Break too: it ends some runtimes whatever they listen for.
        event.request()?;
        stop.rest_unasked = true;
        return Ok(());
    }
    // Unreaped, so `child` holds its handle, which keeps its ID, the group's,
    // from naming another process.
    send_break(stop, &[stop.group]).await
}

/// How long the processes of a tree that took its stop event must have been
/// gone before the rest is sent Ctrl-Break: a wrapper of one (`uv run`)
/// exits of its own accord just after it.
const LISTENERS_GONE: Duration = Duration::from_millis(250);

/// [`super::SupervisedChild::wait_tree`]: waits for the child and every
/// process of its job to exit. Once the child was asked through its stop
/// event and no process that took it is left, sends the rest of the tree
/// Ctrl-Break, as the group would have been sent without the event: a
/// process an app started that doesn't listen (a subprocess, a worker, a
/// supervisor of workers that do) is asked to stop too, and never one that
/// listens, which may end on Ctrl-Break (Bun) or take it as a second signal.
pub(super) async fn wait_tree(
    child: &mut tokio::process::Child,
    job: &Job,
    stop: &mut Stop,
) -> io::Result<std::process::ExitStatus> {
    let mut listeners_gone: Option<Instant> = None;
    loop {
        let status = child.try_wait()?;
        let pids = job.pids()?;
        if let Some(status) = status
            && pids.is_empty()
        {
            return Ok(status);
        }
        if stop.rest_unasked
            && let Some(event) = &stop.event
            && !pids.is_empty()
        {
            if pids.iter().any(|&pid| event.listened_by(pid)) {
                listeners_gone = None;
            } else if listeners_gone.get_or_insert_with(Instant::now).elapsed() >= LISTENERS_GONE {
                stop.rest_unasked = false;
                // On the console of a process of the tree: the child's, if it
                // is still running, otherwise one of the others', which they
                // share. Not every one is on it: the console's own host
                // (conhost.exe) is in the job too. The group outlives the
                // child that led it.
                let consoles: Vec<u32> = pids
                    .iter()
                    .copied()
                    .filter(|&pid| pid == stop.group)
                    .chain(pids.iter().copied().filter(|&pid| pid != stop.group))
                    .collect();
                // Should it fail, the kill after the grace period ends them.
                let _ = send_break(stop, &consoles).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Sends Ctrl-Break to the child's process group: directly when it shares
/// this process's console, otherwise through the helper, which attaches to
/// the console of the first of `consoles`, processes of the tree, that has
/// one.
async fn send_break(stop: &Stop, consoles: &[u32]) -> io::Result<()> {
    if stop.shares_console {
        generate_break(stop.group)
    } else {
        run_break_helper(stop.group, consoles).await
    }
}

type BreakHelper = Box<dyn Fn(u32, &[u32]) -> Command + Send + Sync>;

static BREAK_HELPER: OnceLock<BreakHelper> = OnceLock::new();

/// How long the helper has to send the event and exit; it takes milliseconds.
const BREAK_HELPER_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn set_ctrl_break_helper(helper: BreakHelper) -> io::Result<()> {
    BREAK_HELPER.set(helper).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a Ctrl-Break helper is already set",
        )
    })
}

async fn run_break_helper(group: u32, consoles: &[u32]) -> io::Result<()> {
    let helper = BREAK_HELPER.get().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "no Ctrl-Break helper is set to reach a child with a console of its own",
        )
    })?;
    let mut command = tokio::process::Command::from(helper(group, consoles));
    // With no console, so that it can attach to the child's, and opens no
    // window of its own.
    command
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(BREAK_HELPER_TIMEOUT, command.output())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "the Ctrl-Break helper did not exit in time",
            )
        })??;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "the Ctrl-Break helper exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

pub(super) fn send_ctrl_break(group: u32, consoles: &[u32]) -> io::Result<()> {
    // Attaching fails while attached to a console; this process's own, if it
    // has one, is not the group's.
    // SAFETY: takes no arguments; failing means there was no console.
    unsafe { FreeConsole() };
    let mut error = io::Error::new(io::ErrorKind::InvalidInput, "no process to attach to");
    if !consoles.iter().any(|&pid| {
        // SAFETY: takes no pointers.
        let attached = unsafe { AttachConsole(pid) } != 0;
        if !attached {
            error = io::Error::last_os_error();
        }
        attached
    }) {
        return Err(error);
    }
    // This process is not in the group, so the event is not sent to it;
    // should it be, it is ignored rather than ending the process before it
    // has reported.
    // SAFETY: as in `ForegroundHandler::install`.
    unsafe { SetConsoleCtrlHandler(Some(foreground_control), 1) };
    generate_break(group)
}

/// Sends Ctrl-Break to the group `group` leads on this process's console.
fn generate_break(group: u32) -> io::Result<()> {
    // SAFETY: takes no pointers; the event goes to that group only.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn resume_initial_thread(pid: u32) -> io::Result<()> {
    // Stable Rust does not expose the primary thread handle. A freshly created
    // suspended child has not executed user code; locate its thread through
    // the documented ToolHelp API instead of relying on NtResumeProcess.
    // SAFETY: snapshot creation has no pointer arguments.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: snapshot is live and entry is initialized writable storage.
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: the suspended child is still owned by the caller, so its
            // initial thread cannot have exited and had its ID reused.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "suspended child's thread not found",
    ))
}

pub(super) fn run_foreground(command: Command) -> io::Error {
    match wait_foreground(command, |_| ()) {
        Ok((status, ())) => {
            std::process::exit(status.code().expect("Windows always supplies an exit code"))
        }
        Err(error) => error,
    }
}

pub(super) fn wait_foreground<T>(
    mut command: Command,
    attend: impl FnOnce(&mut Child) -> T,
) -> io::Result<(std::process::ExitStatus, T)> {
    let _handler = ForegroundHandler::install()?;
    let mut child = command.spawn()?;
    let attended = attend(&mut child);
    Ok((child.wait()?, attended))
}

// A non-null handler affects only this process. Using a null handler to ignore
// Ctrl-C would cause the child to inherit the ignore setting too.
unsafe extern "system" fn foreground_control(event: u32) -> i32 {
    i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
}

struct ForegroundHandler(bool);

impl ForegroundHandler {
    fn install() -> io::Result<Self> {
        // SAFETY: GetConsoleCP only queries the calling process's console.
        if unsafe { GetConsoleCP() } == 0 {
            return Ok(Self(false));
        }
        // SAFETY: the callback has the required ABI, lives for the process's
        // lifetime, and neither allocates nor accesses mutable state.
        if unsafe { SetConsoleCtrlHandler(Some(foreground_control), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(true))
    }
}

impl Drop for ForegroundHandler {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: unregister the same static callback installed above.
            unsafe { SetConsoleCtrlHandler(Some(foreground_control), 0) };
        }
    }
}

// WinBase.h process creation flags:
// https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

pub(super) fn spawn_detached(mut command: Command) -> io::Result<Child> {
    // A child gets every inheritable handle of this process, whatever its own
    // standard streams are, so it would keep this process's: a reader of its
    // output (a shell's `$(…)`, a CI step) would wait for their end for as
    // long as the child runs. They need not be inheritable for later
    // children, which std gives inheritable duplicates of them.
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: takes no pointers; a handle it returns stays this process's.
        let handle = unsafe { GetStdHandle(which) };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            // SAFETY: the handle is valid; failing leaves it as it was.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
    // Give ordinary descendants (such as initdb) a windowless console to
    // inherit. DETACHED_PROCESS would leave the daemon without a console,
    // so Windows would allocate one with a window for each such child.
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    command.spawn()
}

pub(super) fn new_process_group(command: &mut Command) {
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
}

pub(super) fn interrupt(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    // A group's ID is its first process's, which the child is when it was
    // created with CREATE_NEW_PROCESS_GROUP. Its handle, held by `child`,
    // keeps the ID from being reused.
    generate_break(child.id())
}
