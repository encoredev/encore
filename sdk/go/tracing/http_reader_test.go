package tracing_test

import (
	"errors"
	"io"
	"log"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"go.opentelemetry.io/otel/codes"

	"sdk.encore.dev/v2/tracing/tracingtest"
)

type failedCopySource struct{}

func (failedCopySource) Read([]byte) (int, error) { return 0, io.ErrUnexpectedEOF }

func TestHTTPReadFromZeroByteFailure(t *testing.T) {
	for _, tc := range []struct {
		name           string
		source         func() io.Reader
		copyError      error
		panicAfterCopy bool
		status         int
	}{
		{name: "rejected body then status", source: func() io.Reader { return strings.NewReader("body") }, copyError: http.ErrContentLength, status: 200},
		{name: "rejected body then panic", source: func() io.Reader { return strings.NewReader("body") }, copyError: http.ErrContentLength, panicAfterCopy: true, status: 200},
		{name: "source failure", source: func() io.Reader { return failedCopySource{} }, copyError: io.ErrUnexpectedEOF, status: 503},
		{name: "empty source", source: func() io.Reader { return strings.NewReader("") }, status: 503},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := tracingtest.Install(t)
			type result struct {
				n          int64
				err        error
				panicValue any
			}
			var copied result
			done := make(chan result, 1)
			h := traced("/copy", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Length", "0")
				copied.n, copied.err = w.(io.ReaderFrom).ReadFrom(tc.source())
				if tc.panicAfterCopy {
					panic("copy failed")
				}
				w.WriteHeader(http.StatusServiceUnavailable)
			}))
			server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				defer func() { copied.panicValue = recover(); done <- copied }()
				h.ServeHTTP(w, r)
			}))
			server.Config.ErrorLog = log.New(io.Discard, "", 0)
			server.Start()
			defer server.Close()
			client := server.Client()
			client.Timeout = 5 * time.Second
			response, err := client.Get(server.URL + "/copy")
			if err != nil {
				t.Fatal(err)
			}
			defer response.Body.Close()
			select {
			case copied = <-done:
			case <-time.After(5 * time.Second):
				t.Fatal("copy handler did not finish")
			}
			if copied.n != 0 || !errors.Is(copied.err, tc.copyError) {
				t.Errorf("ReadFrom = %d, %v; want 0, %v", copied.n, copied.err, tc.copyError)
			}
			if tc.panicAfterCopy {
				if copied.panicValue != "copy failed" {
					t.Errorf("panic %v", copied.panicValue)
				}
			} else if copied.panicValue != nil {
				t.Errorf("unexpected panic %v", copied.panicValue)
			}
			if response.StatusCode != tc.status {
				t.Errorf("HTTP status %d, want %d", response.StatusCode, tc.status)
			}
			span := rec.Find(t, "GET /copy")
			if status, ok := span.Attr("http.response.status_code"); !ok || status.AsInt64() != int64(response.StatusCode) {
				t.Errorf("recorded HTTP status %v (present=%v), sent %d", status, ok, response.StatusCode)
			}
			if tc.copyError != nil {
				if span.StatusCode != codes.Error || len(span.Events) == 0 || span.Events[0].Name != "exception" {
					t.Errorf("copy failure not recorded: %+v", span)
				}
			}
		})
	}
}

type delegatedReaderFrom struct {
	*bareWriter
	source io.Reader
	calls  int
}

func (w *delegatedReaderFrom) ReadFrom(source io.Reader) (int64, error) {
	w.source = source
	w.calls++
	n, err := io.Copy(w.bareWriter, source)
	if err != nil {
		return n, err
	}
	return n, io.ErrClosedPipe
}

func TestHTTPReadFromDelegation(t *testing.T) {
	for _, committed := range []bool{false, true} {
		t.Run(map[bool]string{false: "uncommitted", true: "committed"}[committed], func(t *testing.T) {
			rec := tracingtest.Install(t)
			original := &delegatedReaderFrom{bareWriter: &bareWriter{header: http.Header{}}}
			source := strings.NewReader("body")
			h := traced("/copy", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if committed {
					w.WriteHeader(http.StatusCreated)
				}
				if n, err := w.(io.ReaderFrom).ReadFrom(source); n != 4 || !errors.Is(err, io.ErrClosedPipe) {
					t.Errorf("delegated ReadFrom = %d, %v", n, err)
				}
				w.WriteHeader(http.StatusServiceUnavailable)
			}))
			h.ServeHTTP(original, httptest.NewRequest("GET", "/copy", nil))
			if original.calls != 1 {
				t.Errorf("ReadFrom calls %d", original.calls)
			}
			if committed && original.source != source {
				t.Error("committed copy lost original source fast paths")
			}
			span := rec.Find(t, "GET /copy")
			if v, _ := span.Attr("http.response.status_code"); v.AsInt64() != int64(original.code) {
				t.Errorf("recorded status %v, sent %d", v, original.code)
			}
			if span.StatusCode != codes.Error || span.StatusMessage != io.ErrClosedPipe.Error() {
				t.Errorf("copy error not recorded: %+v", span)
			}
		})
	}
}

func TestHTTPReadFromFallback(t *testing.T) {
	for _, tc := range []struct {
		name    string
		source  io.Reader
		broken  bool
		wantN   int64
		wantErr error
		status  int64
	}{
		{name: "empty", source: strings.NewReader(""), status: 503},
		{name: "source error", source: failedCopySource{}, wantErr: io.ErrUnexpectedEOF, status: 503},
		{name: "write error", source: strings.NewReader("body"), broken: true, wantErr: io.ErrClosedPipe, status: 200},
		{name: "body", source: strings.NewReader("body"), wantN: 4, status: 200},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := tracingtest.Install(t)
			base := &bareWriter{header: http.Header{}}
			var original http.ResponseWriter = base
			if tc.broken {
				original = &brokenWriter{base}
			}
			h := traced("/copy", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if n, err := w.(io.ReaderFrom).ReadFrom(tc.source); n != tc.wantN || !errors.Is(err, tc.wantErr) {
					t.Errorf("ReadFrom = %d, %v; want %d, %v", n, err, tc.wantN, tc.wantErr)
				}
				w.WriteHeader(http.StatusServiceUnavailable)
			}))
			h.ServeHTTP(original, httptest.NewRequest("GET", "/copy", nil))
			s := rec.Find(t, "GET /copy")
			if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != tc.status || (!tc.broken && base.code != int(tc.status)) {
				t.Errorf("recorded status %v, sent %d, want %d", v, base.code, tc.status)
			}
			wantEvents := 0
			if tc.wantErr != nil {
				wantEvents = 1
			}
			if len(s.Events) != wantEvents {
				t.Errorf("error events %+v", s.Events)
			}
		})
	}
}
