package tracing

import (
	"bufio"
	"io"
	"net"
	"net/http"
	"time"
)

// trackingResponseWriter exposes a fixed method set, not capability detection.
// Controller operations follow the original writer's Unwrap chain.
type trackingResponseWriter struct {
	http.ResponseWriter
	span     *Span
	status   int
	hijacked bool
}

func (w *trackingResponseWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

func (w *trackingResponseWriter) commit(code int) {
	if w.status == 0 && !w.hijacked {
		w.status = code
	}
}

func (w *trackingResponseWriter) WriteHeader(code int) {
	w.ResponseWriter.WriteHeader(code)
	if code >= 200 || code == http.StatusSwitchingProtocols {
		w.commit(code)
	}
}

func (w *trackingResponseWriter) Write(p []byte) (int, error) {
	w.commit(http.StatusOK)
	n, err := w.ResponseWriter.Write(p)
	w.span.RecordError(err)
	return n, err
}

func (w *trackingResponseWriter) WriteString(text string) (int, error) {
	w.commit(http.StatusOK)
	var n int
	var err error
	if writer, ok := w.ResponseWriter.(io.StringWriter); ok {
		n, err = writer.WriteString(text)
	} else {
		n, err = w.ResponseWriter.Write([]byte(text))
	}
	w.span.RecordError(err)
	return n, err
}

func (w *trackingResponseWriter) ReadFrom(source io.Reader) (int64, error) {
	if writer, ok := w.ResponseWriter.(io.ReaderFrom); ok {
		if w.status == 0 && !w.hijacked {
			source = &readFromSource{Reader: source, onData: func() { w.commit(http.StatusOK) }}
		}
		n, err := writer.ReadFrom(source)
		if n > 0 {
			w.commit(http.StatusOK)
		}
		w.span.RecordError(err)
		return n, err
	}
	// Hide ReadFrom to avoid recursion. Write records its own errors;
	// source errors and io.ErrShortWrite are recorded here.
	writeFailed := false
	n, err := io.Copy(writeFunc(func(p []byte) (int, error) {
		n, err := w.Write(p)
		writeFailed = err != nil
		return n, err
	}), source)
	if !writeFailed {
		w.span.RecordError(err)
	}
	return n, err
}

type writeFunc func([]byte) (int, error)

func (f writeFunc) Write(p []byte) (int, error) { return f(p) }

// readFromSource observes write attempts even when the writer accepts no bytes.
// Hiding the source's optional interfaces can disable zero-copy fast paths.
type readFromSource struct {
	io.Reader
	onData func()
}

func (r *readFromSource) Read(p []byte) (int, error) {
	n, err := r.Reader.Read(p)
	if n > 0 {
		r.onData()
	}
	return n, err
}

func (w *trackingResponseWriter) Flush() {
	if writer, ok := w.ResponseWriter.(http.Flusher); ok {
		w.commit(http.StatusOK)
		writer.Flush()
		return
	}
	_ = w.FlushError()
}

func (w *trackingResponseWriter) FlushError() error {
	current := w.ResponseWriter
	for {
		switch writer := current.(type) {
		case interface{ FlushError() error }:
			w.commit(http.StatusOK)
			err := writer.FlushError()
			w.span.RecordError(err)
			return err
		case http.Flusher:
			w.commit(http.StatusOK)
			writer.Flush()
			return nil
		case interface{ Unwrap() http.ResponseWriter }:
			current = writer.Unwrap()
		default:
			return http.ErrNotSupported
		}
	}
}

func (w *trackingResponseWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	conn, rw, err := http.NewResponseController(w.ResponseWriter).Hijack()
	if err == nil {
		w.hijacked = true
	}
	return conn, rw, err
}

func (w *trackingResponseWriter) Push(target string, options *http.PushOptions) error {
	if writer, ok := w.ResponseWriter.(http.Pusher); ok {
		return writer.Push(target, options)
	}
	return http.ErrNotSupported
}

func (w *trackingResponseWriter) SetReadDeadline(deadline time.Time) error {
	return http.NewResponseController(w.ResponseWriter).SetReadDeadline(deadline)
}

func (w *trackingResponseWriter) SetWriteDeadline(deadline time.Time) error {
	return http.NewResponseController(w.ResponseWriter).SetWriteDeadline(deadline)
}

func (w *trackingResponseWriter) EnableFullDuplex() error {
	return http.NewResponseController(w.ResponseWriter).EnableFullDuplex()
}
