//! The flags Windows creates a supervised child with. Apart from the Windows
//! API calls, so that they are tested on every system.

// WinBase.h process creation flags:
// https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags
const CREATE_SUSPENDED: u32 = 0x0000_0004;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The creation flags of a child [`spawn_supervised`](super::spawn_supervised)
/// starts: suspended until it is in its job; leading a process group of its
/// own, what Ctrl-Break can be sent to, so that it can be asked to stop; and,
/// when this process has no console (`has_console`), with a console of its
/// own that has no window. A console program started by a process without a console, as the daemon is
/// (it runs detached), is otherwise given a new console, and a window opens
/// for each service, build and dev server. A process with a console shares it
/// with the child, as before.
pub(super) fn supervised(has_console: bool) -> u32 {
    let flags = CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP;
    if has_console {
        flags
    } else {
        flags | CREATE_NO_WINDOW
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_supervised_child_leads_a_group_and_opens_no_window() {
        // Each in a group of its own, which Ctrl-Break can be sent to.
        // The daemon, which runs detached: no window for each service and build.
        assert_eq!(
            supervised(false),
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        );
        // `encore daemon -f` in a terminal: the children share its console.
        assert_eq!(
            supervised(true),
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP
        );
    }
}
