package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

import (
	"os"
	"strconv"
	"strings"
	"syscall"
)

// watchStopRequest takes the stop the daemon asks for through its stop event
// as Ctrl-Break is taken: Windows has no SIGTERM, and Ctrl-Break ends some
// runtimes, so the daemon sets the event instead once a process waits on it.
// Waiting tells it to send no Ctrl-Break, so this is called only where the
// signals begin the shutdown, and only in the process the daemon started.
func watchStopRequest() {
	if !startedByDaemon() {
		return
	}
	go func() {
		var requested C.int
		var cErr *C.char
		if C.encore_stop_requested_wait(&requested, &cErr) != C.ENCORE_OK {
			Log(LogWarn, "sdk.encore.dev/v2/shutdown", "cannot wait for the stop request", map[string]any{"exception.message": goErr(cErr).Error()})
			return
		}
		if requested == 0 {
			return
		}
		shutdown.signalsMu.Lock()
		defer shutdown.signalsMu.Unlock()
		if shutdown.signals != nil {
			select {
			case shutdown.signals <- os.Interrupt:
			default: // Full, as signal.Notify finds it: a second signal is on its way.
			}
			return
		}
		// The app has taken the signals since, and is sent no Ctrl-Break now
		// that this waits: raise it for the app's handler, to the process
		// group this process leads, as startedByDaemon says.
		if ok, _, err := generateConsoleCtrlEvent.Call(syscall.CTRL_BREAK_EVENT, uintptr(os.Getpid())); ok == 0 {
			Log(LogError, "sdk.encore.dev/v2/shutdown", "cannot raise the stop request as Ctrl-Break", map[string]any{"exception.message": err.Error()})
		}
	}()
}

// startedByDaemon reports whether the daemon that made the stop event, whose
// ID encore_os::stop_event puts first in its name, started this process: it
// then leads a process group of its own. Under a wrapper, such as `go run`,
// the group is the wrapper's, Ctrl-Break raised to this process's own ID
// reaches the wrapper and not this process, and the daemon's Ctrl-Break to
// the group reaches it as it does without the event.
func startedByDaemon() bool {
	rest, ok := strings.CutPrefix(os.Getenv("ENCORE_STOP_EVENT"), `Local\encore-stop-`)
	daemon, _, _ := strings.Cut(rest, "-")
	return ok && daemon == strconv.Itoa(os.Getppid())
}

var generateConsoleCtrlEvent = syscall.NewLazyDLL("kernel32.dll").NewProc("GenerateConsoleCtrlEvent")
