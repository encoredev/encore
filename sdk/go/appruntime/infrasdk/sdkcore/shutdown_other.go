//go:build !windows

package sdkcore

// watchStopRequest does nothing: outside Windows the daemon asks for the stop
// with SIGTERM.
func watchStopRequest() {}
