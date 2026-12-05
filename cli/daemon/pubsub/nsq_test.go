package pubsub

import (
	"os"
	"testing"

	"github.com/nsqio/nsq/nsqd"
)

func TestNSQDaemonStopRemovesDataDir(t *testing.T) {
	d := &NSQDaemon{}
	if err := d.Start(); err != nil {
		t.Fatalf("Start: %v", err)
	}
	t.Cleanup(d.Stop)

	dir := d.dataDir
	if dir == "" {
		t.Fatal("Start did not record the data directory it created")
	}
	if _, err := os.Stat(dir); err != nil {
		t.Fatalf("data directory missing before Stop: %v", err)
	}

	d.Stop()

	if _, err := os.Stat(dir); !os.IsNotExist(err) {
		t.Fatalf("data directory still exists after Stop: %v", err)
	}
	if d.dataDir != "" {
		t.Fatalf("dataDir = %q after Stop, want empty", d.dataDir)
	}
}

func TestNSQDaemonStopKeepsCallerDataDir(t *testing.T) {
	dir := t.TempDir()
	opts := nsqd.NewOptions()
	opts.DataPath = dir
	opts.TCPAddress = "127.0.0.1:0"
	opts.HTTPAddress = "127.0.0.1:0"
	opts.HTTPSAddress = "127.0.0.1:0"

	d := &NSQDaemon{Opts: opts}
	if err := d.Start(); err != nil {
		t.Fatalf("Start: %v", err)
	}
	d.Stop()

	if _, err := os.Stat(dir); err != nil {
		t.Fatalf("caller-provided data directory was removed: %v", err)
	}
}
