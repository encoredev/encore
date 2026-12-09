//go:build !windows

package teststop

import (
	"os"
	"os/exec"
	"syscall"
)

func prepare(*exec.Cmd) {}

func signal(p *os.Process) error {
	return p.Signal(syscall.SIGTERM)
}
