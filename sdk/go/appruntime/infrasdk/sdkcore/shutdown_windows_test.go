package sdkcore

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"syscall"
	"testing"
	"time"
	"unsafe"

	"sdk.encore.dev/v2/appruntime/shared/drain"
)

// TestStopRequestShutsDown asks a child process running the runtime to stop
// as the daemon does, through its stop event, and sends it nothing else.
func TestStopRequestShutsDown(t *testing.T) {
	if os.Getenv("SDKCORE_STOP_REQUEST_CHILD") != "" {
		drain.Register(func(ctx context.Context) error {
			os.Stdout.WriteString("drained\n")
			return nil
		})
		Get()
		os.Stdout.WriteString("ready\n")
		select {}
	}

	for name, flags := range consoles {
		t.Run(name, func(t *testing.T) {
			out := requestStop(t, "^TestStopRequestShutsDown$", "SDKCORE_STOP_REQUEST_CHILD=1", flags)
			if out != "drained\n" {
				t.Errorf("output after the request: %q", out)
			}
		})
	}
}

// TestStopRequestReachesAnAppIgnoringSignals: an app that takes the signals
// after the SDK began waiting for the request, which the daemon then sends
// no Ctrl-Break, still sees the request, as os.Interrupt.
func TestStopRequestReachesAnAppIgnoringSignals(t *testing.T) {
	if os.Getenv("SDKCORE_STOP_REQUEST_IGNORING_CHILD") != "" {
		Get()
		IgnoreShutdownSignals()
		sig := make(chan os.Signal, 1)
		signal.Notify(sig, os.Interrupt)
		os.Stdout.WriteString("ready\n")
		os.Stdout.WriteString("the app got " + (<-sig).String() + "\n")
		os.Exit(FinishShutdown().Code())
	}

	for name, flags := range consoles {
		t.Run(name, func(t *testing.T) {
			out := requestStop(t, "^TestStopRequestReachesAnAppIgnoringSignals$", "SDKCORE_STOP_REQUEST_IGNORING_CHILD=1", flags)
			if out != "the app got interrupt\n" {
				t.Errorf("output after the request: %q", out)
			}
		})
	}
}

// TestStopRequestUnderAWrapperIsLeftToCtrlBreak: an app the daemon did not
// start itself, as under `go run`, leads no process group, so it does not
// wait for the request, and the daemon sends the wrapper's group Ctrl-Break.
func TestStopRequestUnderAWrapperIsLeftToCtrlBreak(t *testing.T) {
	if os.Getenv("SDKCORE_STOP_REQUEST_WRAPPER") != "" {
		signal.Notify(make(chan os.Signal, 1), os.Interrupt) // Outlives it.
		cmd := exec.Command(os.Args[0], "-test.run=^TestStopRequestShutsDown$")
		cmd.Env = append(os.Environ(), "SDKCORE_STOP_REQUEST_CHILD=1")
		cmd.Stdout = os.Stdout
		cmd.Run()
		os.Exit(cmd.ProcessState.ExitCode())
	}

	name := fmt.Sprintf(`Local\encore-stop-%d-test-%x`, os.Getpid(), time.Now().UnixNano())
	createEvent(t, name)
	listening := createEvent(t, name+"-listening")
	cmd := exec.Command(os.Args[0], "-test.run=^TestStopRequestUnderAWrapperIsLeftToCtrlBreak$")
	cmd.Env = append(os.Environ(), "SDKCORE_STOP_REQUEST_WRAPPER=1", "ENCORE_STOP_EVENT="+name)
	cmd.SysProcAttr = &syscall.SysProcAttr{CreationFlags: syscall.CREATE_NEW_PROCESS_GROUP}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { cmd.Process.Kill() })
	r := bufio.NewReader(stdout)
	if line, err := r.ReadString('\n'); err != nil || line != "ready\n" {
		t.Fatalf("child said %q, %v", line, err)
	}
	if ev, err := syscall.WaitForSingleObject(listening, 1_000); ev != syscall.WAIT_TIMEOUT {
		t.Fatalf("the app under a wrapper waits for the stop request: %d, %v", ev, err)
	}
	if ok, _, err := generateConsoleCtrlEvent.Call(syscall.CTRL_BREAK_EVENT, uintptr(cmd.Process.Pid)); ok == 0 {
		t.Fatal(err)
	}
	rest, _ := io.ReadAll(r)
	if err := cmd.Wait(); err != nil {
		t.Fatalf("wrapper exited with %v; output:\n%s", err, rest)
	}
	if string(rest) != "drained\n" {
		t.Errorf("output after Ctrl-Break: %q", rest)
	}
}

// consoles are the creation flags the daemon starts a service with: sharing
// its console, or with a console of its own, and no window, when the daemon
// has none.
var consoles = map[string]uint32{
	"shared console": syscall.CREATE_NEW_PROCESS_GROUP,
	"own console":    syscall.CREATE_NEW_PROCESS_GROUP | createNoWindow,
}

const createNoWindow = 0x08000000

var (
	kernel32     = syscall.NewLazyDLL("kernel32.dll")
	createEventW = kernel32.NewProc("CreateEventW")
	setEvent     = kernel32.NewProc("SetEvent")
)

// requestStop starts the test run in a child with env and the creation flags,
// and with a stop event, as the daemon starts a service. Once the child says
// it is ready and waits on the event, it sets the event, and returns what the
// child wrote after, once it has exited successfully.
func requestStop(t *testing.T, run, env string, flags uint32) string {
	// As encore_os::stop_event names and creates them.
	name := fmt.Sprintf(`Local\encore-stop-%d-test-%x`, os.Getpid(), time.Now().UnixNano())
	stop := createEvent(t, name)
	listening := createEvent(t, name+"-listening")

	cmd := exec.Command(os.Args[0], "-test.run="+run)
	cmd.Env = append(os.Environ(), env, "ENCORE_STOP_EVENT="+name)
	cmd.SysProcAttr = &syscall.SysProcAttr{CreationFlags: flags}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { cmd.Process.Kill() })
	r := bufio.NewReader(stdout)
	if line, err := r.ReadString('\n'); err != nil || line != "ready\n" {
		t.Fatalf("child said %q, %v", line, err)
	}
	if ev, err := syscall.WaitForSingleObject(listening, 10_000); ev != syscall.WAIT_OBJECT_0 {
		t.Fatalf("the child does not wait for the stop request: %d, %v", ev, err)
	}
	if ok, _, err := setEvent.Call(uintptr(stop)); ok == 0 {
		t.Fatal(err)
	}
	rest, _ := io.ReadAll(r)
	if err := cmd.Wait(); err != nil {
		t.Fatalf("child exited with %v; output:\n%s", err, rest)
	}
	return string(rest)
}

// createEvent creates an unset, manual-reset event named name.
func createEvent(t *testing.T, name string) syscall.Handle {
	p, err := syscall.UTF16PtrFromString(name)
	if err != nil {
		t.Fatal(err)
	}
	h, _, err := createEventW.Call(0, 1, 0, uintptr(unsafe.Pointer(p)))
	if h == 0 {
		t.Fatal(err)
	}
	t.Cleanup(func() { syscall.CloseHandle(syscall.Handle(h)) })
	return syscall.Handle(h)
}
