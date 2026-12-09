package tracing_test

import (
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"go.opentelemetry.io/otel/codes"

	"sdk.encore.dev/v2/tracing/tracingtest"
)

type unwrapOnlyWriter struct{ http.ResponseWriter }

func (w *unwrapOnlyWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

type flushErrorWriter struct{ *bareWriter }

func (w *flushErrorWriter) FlushError() error {
	w.WriteHeader(http.StatusOK)
	return io.ErrClosedPipe
}

func TestHTTPResponseControllerUnwrap(t *testing.T) {
	for _, tc := range []struct {
		name      string
		writer    func(*bareWriter) http.ResponseWriter
		operation func(*http.ResponseController) error
		wantError bool
		hijacked  bool
	}{
		{name: "Flush", writer: func(w *bareWriter) http.ResponseWriter { return &capableWriter{bareWriter: w} }, operation: func(c *http.ResponseController) error { return c.Flush() }},
		{name: "FlushError", writer: func(w *bareWriter) http.ResponseWriter { return &flushErrorWriter{w} }, operation: func(c *http.ResponseController) error { return c.Flush() }, wantError: true},
		{name: "Hijack", writer: func(w *bareWriter) http.ResponseWriter { return &hijackWriter{w} }, operation: func(c *http.ResponseController) error { _, _, err := c.Hijack(); return err }, hijacked: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := tracingtest.Install(t)
			base := &bareWriter{header: http.Header{}}
			original := &unwrapOnlyWriter{&unwrapOnlyWriter{tc.writer(base)}}
			h := traced("/controller", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				err := tc.operation(http.NewResponseController(w))
				if tc.wantError {
					if !errors.Is(err, io.ErrClosedPipe) {
						t.Errorf("controller error %v", err)
					}
				} else if err != nil {
					t.Errorf("controller error %v", err)
				}
				if !tc.hijacked {
					w.WriteHeader(http.StatusServiceUnavailable)
				}
			}))
			h.ServeHTTP(original, httptest.NewRequest("GET", "/controller", nil))
			s := rec.Find(t, "GET /controller")
			if tc.hijacked {
				if v, ok := s.Attr("http.response.status_code"); ok {
					t.Errorf("hijack invented status %v", v)
				}
			} else if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != int64(base.code) {
				t.Errorf("recorded HTTP status %v, sent %d", v, base.code)
			}
			if tc.wantError {
				if s.StatusCode != codes.Error || len(s.Events) != 1 || s.Events[0].Name != "exception" || s.StatusMessage != io.ErrClosedPipe.Error() {
					t.Errorf("flush error not recorded: status=%v message=%q events=%+v", s.StatusCode, s.StatusMessage, s.Events)
				}
			} else if s.StatusCode != codes.Unset {
				t.Errorf("span status %v, want Unset", s.StatusCode)
			}
		})
	}
}

type allCapabilitiesWriter struct {
	*capableWriter
	readDeadline, writeDeadline time.Time
	fullDuplex                  bool
}

func (w *allCapabilitiesWriter) FlushError() error { w.Flush(); return io.ErrClosedPipe }
func (w *allCapabilitiesWriter) SetReadDeadline(deadline time.Time) error {
	w.readDeadline = deadline
	return nil
}
func (w *allCapabilitiesWriter) SetWriteDeadline(deadline time.Time) error {
	w.writeDeadline = deadline
	return nil
}
func (w *allCapabilitiesWriter) EnableFullDuplex() error  { w.fullDuplex = true; return nil }
func (w *allCapabilitiesWriter) CloseNotify() <-chan bool { return nil }

func TestHTTPResponseControllerCapabilities(t *testing.T) {
	for _, hidden := range []bool{false, true} {
		t.Run(map[bool]string{false: "direct", true: "unwrapped"}[hidden], func(t *testing.T) {
			tracingtest.Install(t)
			base := &allCapabilitiesWriter{capableWriter: &capableWriter{bareWriter: &bareWriter{header: http.Header{}}}}
			var original http.ResponseWriter = base
			if hidden {
				original = &unwrapOnlyWriter{original}
			}
			deadline := time.Unix(100, 0)
			h := traced("/controller", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if w.(interface{ Unwrap() http.ResponseWriter }).Unwrap() != original {
					t.Error("Unwrap lost the original writer")
				}
				if _, ok := w.(http.CloseNotifier); ok {
					t.Error("deprecated CloseNotifier exposed")
				}
				controller := http.NewResponseController(w)
				if err := controller.SetReadDeadline(deadline); err != nil {
					t.Error(err)
				}
				if err := controller.SetWriteDeadline(deadline); err != nil {
					t.Error(err)
				}
				if err := controller.EnableFullDuplex(); err != nil {
					t.Error(err)
				}
				w.WriteHeader(http.StatusServiceUnavailable)
			}))
			h.ServeHTTP(original, httptest.NewRequest("GET", "/controller", nil))
			if base.readDeadline != deadline || base.writeDeadline != deadline || !base.fullDuplex {
				t.Errorf("controller delegation: %+v", base)
			}
		})
	}
}

func TestHTTPResponseControllerUnsupported(t *testing.T) {
	rec := tracingtest.Install(t)
	original := &unwrapOnlyWriter{&bareWriter{header: http.Header{}}}
	h := traced("/controller", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		controller := http.NewResponseController(w)
		_, _, hijackErr := controller.Hijack()
		for _, err := range []error{controller.Flush(), hijackErr, controller.SetReadDeadline(time.Time{}), controller.SetWriteDeadline(time.Time{}), controller.EnableFullDuplex()} {
			if !errors.Is(err, http.ErrNotSupported) {
				t.Errorf("unsupported operation: %v", err)
			}
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	h.ServeHTTP(original, httptest.NewRequest("GET", "/controller", nil))
	s := rec.Find(t, "GET /controller")
	if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 204 {
		t.Errorf("status %v", v)
	}
	if s.StatusCode != codes.Unset || len(s.Events) != 0 {
		t.Errorf("unsupported controller changed span: %+v", s)
	}
}

type deadlineCalls struct {
	deadline time.Time
	count    int
}

type readOnlyDeadlineWriter struct {
	http.ResponseWriter
	calls *deadlineCalls
}

func (w *readOnlyDeadlineWriter) SetReadDeadline(deadline time.Time) error {
	w.calls.deadline = deadline
	w.calls.count++
	return io.ErrClosedPipe
}

type writeOnlyDeadlineWriter struct {
	http.ResponseWriter
	calls *deadlineCalls
}

func (w *writeOnlyDeadlineWriter) SetWriteDeadline(deadline time.Time) error {
	w.calls.deadline = deadline
	w.calls.count++
	return io.ErrClosedPipe
}

func TestHTTPSingleDeadlineCapabilities(t *testing.T) {
	for _, read := range []bool{true, false} {
		t.Run(map[bool]string{true: "read", false: "write"}[read], func(t *testing.T) {
			for _, hidden := range []bool{false, true} {
				t.Run(map[bool]string{false: "direct", true: "unwrapped"}[hidden], func(t *testing.T) {
					tracingtest.Install(t)
					calls := &deadlineCalls{}
					base := &bareWriter{header: http.Header{}}
					var original http.ResponseWriter = &writeOnlyDeadlineWriter{ResponseWriter: base, calls: calls}
					if read {
						original = &readOnlyDeadlineWriter{ResponseWriter: base, calls: calls}
					}
					if hidden {
						original = &unwrapOnlyWriter{original}
					}
					count := calls.count
					deadline := time.Unix(200, 0)
					h := traced("/deadline", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
						controller := http.NewResponseController(w)
						supported, unsupported := controller.SetWriteDeadline, controller.SetReadDeadline
						if read {
							supported, unsupported = controller.SetReadDeadline, controller.SetWriteDeadline
						}
						if err := supported(deadline); !errors.Is(err, io.ErrClosedPipe) {
							t.Errorf("controller delegate: %v", err)
						}
						if err := unsupported(deadline); !errors.Is(err, http.ErrNotSupported) {
							t.Errorf("unsupported deadline: %v", err)
						}
					}))
					h.ServeHTTP(original, httptest.NewRequest("GET", "/deadline", nil))
					if calls.count != count+1 || calls.deadline != deadline {
						t.Errorf("controller delegation: %+v", calls)
					}
				})
			}
		})
	}
}

type distinctFlushWriter struct {
	*bareWriter
	flushes, errorFlushes int
}

func (w *distinctFlushWriter) Flush() { w.flushes++; w.WriteHeader(http.StatusOK) }
func (w *distinctFlushWriter) FlushError() error {
	w.errorFlushes++
	w.WriteHeader(http.StatusOK)
	return io.ErrClosedPipe
}

func TestHTTPFlushDelegation(t *testing.T) {
	for _, hidden := range []bool{false, true} {
		for _, operation := range []string{"Flush", "FlushError", "controller"} {
			t.Run(operation+map[bool]string{false: "/direct", true: "/unwrapped"}[hidden], func(t *testing.T) {
				rec := tracingtest.Install(t)
				base := &distinctFlushWriter{bareWriter: &bareWriter{header: http.Header{}}}
				var original http.ResponseWriter = base
				if hidden {
					original = &unwrapOnlyWriter{original}
				}
				h := traced("/flush", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					var err error
					switch operation {
					case "Flush":
						w.(http.Flusher).Flush()
					case "FlushError":
						err = w.(interface{ FlushError() error }).FlushError()
					case "controller":
						err = http.NewResponseController(w).Flush()
					}
					if operation != "Flush" && !errors.Is(err, io.ErrClosedPipe) {
						t.Errorf("FlushError = %v", err)
					}
					w.WriteHeader(http.StatusServiceUnavailable)
				}))
				h.ServeHTTP(original, httptest.NewRequest("GET", "/flush", nil))
				wantFlush, wantErrorFlush := 0, 1
				if operation == "Flush" && !hidden {
					wantFlush, wantErrorFlush = 1, 0
				}
				if base.flushes != wantFlush || base.errorFlushes != wantErrorFlush {
					t.Errorf("Flush calls=%d FlushError calls=%d", base.flushes, base.errorFlushes)
				}
				s := rec.Find(t, "GET /flush")
				if status, _ := s.Attr("http.response.status_code"); status.AsInt64() != 200 {
					t.Errorf("status %v", status)
				}
				if len(s.Events) != wantErrorFlush || (s.StatusCode == codes.Error) != (wantErrorFlush != 0) {
					t.Errorf("flush error recording: %+v", s)
				}
			})
		}
	}
}
