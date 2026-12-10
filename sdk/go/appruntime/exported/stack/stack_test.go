package stack

import (
	"runtime"
	"testing"
)

func TestBuildStartsAtTheCaller(t *testing.T) {
	s := Build(2)
	f, _ := runtime.CallersFrames(s.Frames).Next()
	if want := "stack.TestBuildStartsAtTheCaller"; f.Function[len(f.Function)-len(want):] != want {
		t.Errorf("first frame %s, want %s", f.Function, want)
	}
}

func BenchmarkBuild(b *testing.B) {
	sum := 0
	for b.Loop() {
		sum += len(Build(2).Frames)
	}
	b.Log(sum)
}
