// Package teststop stops a test's child process as a shutdown signal does:
// SIGTERM on Unix, and on Windows, which has no SIGTERM, Ctrl-Break, which Go
// delivers as os.Interrupt (SIGINT) and the SDK shuts down on as it does on
// SIGTERM.
//
// Start the child with Command, or a command passed to Prepare, and stop it
// with Signal.
package teststop

import (
	"os"
	"os/exec"
)

// Command is exec.Command, prepared for Signal.
func Command(name string, args ...string) *exec.Cmd {
	cmd := exec.Command(name, args...)
	Prepare(cmd)
	return cmd
}

// Prepare readies cmd, not yet started, for Signal. On Windows the child
// starts a process group of its own, which Ctrl-Break is sent to, so that it
// reaches the child alone; it then shares this process's console, which the
// event goes through.
func Prepare(cmd *exec.Cmd) {
	prepare(cmd)
}

// Signal sends the child, started from a command readied by Prepare, the
// signal that stops it: SIGTERM on Unix, Ctrl-Break on Windows.
func Signal(p *os.Process) error {
	return signal(p)
}
