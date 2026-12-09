// Package clientcall prepares the calls of the service clients Encore
// generates, for sdk.encore.dev/v2/appruntime/clientrt and its gRPC package
// alike: where a call goes, with which headers, through which transport and
// by when. sdk.encore.dev/v2/clients' CallOption sets its Options.
package clientcall

import (
	"context"
	"fmt"
	"net/http"
	"strings"
	"sync"
	"time"

	"sdk.encore.dev/v2/internal/svclookup"
)

// A Service is a service the generated clients call: its base URL is looked
// up on the first call that needs it.
type Service struct {
	name string
	once sync.Once
	base string
	err  error
}

// NewService is the named service, looked up on the first call that needs
// it.
func NewService(name string) *Service {
	return &Service{name: name}
}

// baseURL is the service's base URL, without a trailing slash.
func (s *Service) baseURL() (string, error) {
	s.once.Do(func() {
		s.base, s.err = svclookup.BaseURL(s.name)
	})
	return s.base, s.err
}

// Settings are a client's settings, as clients.ClientSettings has them,
// which converts to Settings.
type Settings struct {
	BaseURL   string
	Timeout   time.Duration
	Header    http.Header
	Transport http.RoundTripper
}

// Options are what a call's options set.
type Options struct {
	// Header is sent with the call, over its client's.
	Header http.Header
	// Timeout limits the call, in place of its client's, when TimeoutSet.
	Timeout    time.Duration
	TimeoutSet bool
	// ResetResponse clears any caller-supplied response metadata holder at the
	// start of a call.
	ResetResponse func()
	// SetResponseHeader records the HTTP status and response headers.
	SetResponseHeader func(status int, header http.Header)
	// SetResponseTrailer records the response trailers.
	SetResponseTrailer func(trailer http.Header)
}

// Apply is the options opts set, as clients.CallOption values are.
func Apply[O ~func(*Options)](opts []O) Options {
	var o Options
	for _, opt := range opts {
		if opt != nil {
			opt(&o)
		}
	}
	return o
}

// Prepared is one call, ready to be sent: where to, with which headers, and
// how.
type Prepared struct {
	// BaseURL is the service's, or the client's own.
	BaseURL string
	// Header holds the client's headers, and over them the call's.
	Header http.Header
	// Client sends the call.
	Client *http.Client
	// Ctx is the call's context, limited by the call's or the client's
	// timeout.
	Ctx context.Context
	// Cancel ends Ctx; call it when the call and its answer are done with.
	Cancel context.CancelFunc

	setResponseHeader  func(status int, header http.Header)
	setResponseTrailer func(trailer http.Header)
}

// HasResponseInfo reports whether the caller requested response metadata capture.
func (p *Prepared) HasResponseInfo() bool {
	return p != nil && p.setResponseHeader != nil
}

// RecordHeader records the response status and headers for the caller, if
// requested.
func (p *Prepared) RecordHeader(status int, header http.Header) {
	if p != nil && p.setResponseHeader != nil {
		p.setResponseHeader(status, header)
	}
}

// RecordTrailer records the response trailers for the caller, if requested.
func (p *Prepared) RecordTrailer(trailer http.Header) {
	if p != nil && p.setResponseTrailer != nil {
		p.setResponseTrailer(trailer)
	}
}

// Prepare is a call to s with settings and opts, made in ctx. It fails with
// ctx's error when ctx has ended, and with the lookup's when s has no base
// URL.
func Prepare(ctx context.Context, s *Service, settings Settings, opts Options) (*Prepared, error) {
	if opts.ResetResponse != nil {
		opts.ResetResponse()
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	base := strings.TrimRight(settings.BaseURL, "/")
	if base == "" {
		// Encore gives a service every service it has clients of, so a
		// lookup that fails is a broken deployment: panic, as env.Service
		// does.
		var err error
		if base, err = s.baseURL(); err != nil {
			panic(err.Error())
		}
	}
	header := make(http.Header, len(settings.Header))
	for name, values := range settings.Header {
		header[http.CanonicalHeaderKey(name)] = append([]string(nil), values...)
	}
	for name, values := range opts.Header {
		header[name] = values
	}
	if err := CheckHeader(header); err != nil {
		return nil, err
	}
	client := &http.Client{Transport: svclookup.Transport}
	if settings.Transport != nil {
		client = &http.Client{Transport: svclookup.Wrap(settings.Transport)}
	}
	timeout := settings.Timeout
	if opts.TimeoutSet {
		timeout = opts.Timeout
	}
	cancel := context.CancelFunc(func() {})
	if timeout > 0 {
		ctx, cancel = context.WithTimeout(ctx, timeout)
	}
	return &Prepared{
		BaseURL:            base,
		Header:             header,
		Client:             client,
		Ctx:                ctx,
		Cancel:             cancel,
		setResponseHeader:  opts.SetResponseHeader,
		setResponseTrailer: opts.SetResponseTrailer,
	}, nil
}

// A HeaderError is a header no HTTP request can carry, as net/http would
// refuse to send it.
type HeaderError struct {
	Name string
}

func (e *HeaderError) Error() string {
	return fmt.Sprintf("invalid header %q", e.Name)
}

// CheckHeader is a *HeaderError for the first header of h that no HTTP
// request can carry: a name that is not a token, or a value with a control
// character other than tab.
func CheckHeader(h http.Header) error {
	for name, values := range h {
		if !validName(name) {
			return &HeaderError{Name: name}
		}
		for _, v := range values {
			if !validValue(v) {
				return &HeaderError{Name: name}
			}
		}
	}
	return nil
}

func validName(name string) bool {
	if name == "" {
		return false
	}
	for i := 0; i < len(name); i++ {
		c := name[i]
		if c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' {
			continue
		}
		if !strings.ContainsRune("!#$%&'*+-.^_`|~", rune(c)) {
			return false
		}
	}
	return true
}

func validValue(v string) bool {
	for i := 0; i < len(v); i++ {
		if c := v[i]; c < ' ' && c != '\t' || c == 0x7f {
			return false
		}
	}
	return true
}
