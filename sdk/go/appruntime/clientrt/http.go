package clientrt

import (
	"bytes"
	"context"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"io"
	"net/http"
	"net/url"
	"strings"

	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/internal/clientcall"
)

// A Request is one call of a generated OpenAPI client. For the generated
// code.
type Request struct {
	// Method is the call's HTTP method.
	Method string
	// Path is the operation's path, its parameters already escaped.
	Path string
	// Query holds the query parameters.
	Query url.Values
	// Header holds the header parameters, which go over every other header.
	Header http.Header
	// JSON, when not nil, is sent as the body, as JSON.
	JSON any
	// Body, when JSON is nil and ContentType is set, is sent as the body.
	Body []byte
	// ContentType is the type of Body.
	ContentType string
}

// CallJSON sends req to the service, and decodes its answer from JSON.
// For the generated code.
func CallJSON[T any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *Request) (T, error) {
	var out T
	err := send(ctx, s, settings, opts, req, func(body []byte) error {
		return decode(body, &out)
	})
	return out, err
}

// CallBytes sends req to the service, and reads its answer's body. For the
// generated code.
func CallBytes(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *Request) ([]byte, error) {
	var out []byte
	err := send(ctx, s, settings, opts, req, func(body []byte) error {
		out = body
		return nil
	})
	return out, err
}

// CallEmpty sends req to the service, and drops its answer. For the
// generated code.
func CallEmpty(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *Request) error {
	return send(ctx, s, settings, opts, req, func([]byte) error { return nil })
}

// send sends req, and hands answer the body of a success.
func send(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *Request, answer func([]byte) error) error {
	p, err := Prepare(ctx, s, settings, opts)
	if err != nil {
		return err
	}
	defer p.Cancel()

	var body io.Reader
	contentType := ""
	switch {
	case req.JSON != nil:
		data, err := json.Marshal(req.JSON)
		if err != nil {
			return WrapError(clients.InvalidArgument, "encoding the body: "+err.Error(), err)
		}
		body, contentType = bytes.NewReader(data), "application/json"
	case req.ContentType != "":
		body, contentType = bytes.NewReader(req.Body), req.ContentType
	}
	u := p.BaseURL + req.Path
	if len(req.Query) > 0 {
		u += "?" + req.Query.Encode()
	}
	httpReq, err := http.NewRequestWithContext(p.Ctx, req.Method, u, body)
	if err != nil {
		return WrapError(clients.InvalidArgument, err.Error(), err)
	}
	httpReq.Header = p.Header
	if contentType != "" {
		httpReq.Header.Set("Content-Type", contentType)
	}
	for name, values := range req.Header {
		httpReq.Header[http.CanonicalHeaderKey(name)] = values
	}
	if err := clientcall.CheckHeader(req.Header); err != nil {
		return WrapError(clients.InvalidArgument, err.Error(), err)
	}
	resp, err := p.Client.Do(httpReq)
	if resp != nil {
		p.RecordHeader(resp.StatusCode, resp.Header)
	}
	if err != nil {
		if resp != nil && resp.Body != nil {
			_ = resp.Body.Close()
		}
		return noAnswer(p.Ctx, req.Method, u, err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	p.RecordTrailer(resp.Trailer)
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		if err != nil {
			// The status still says what went wrong, unless the call ran out
			// of time while the error was read.
			if ctxErr := p.Ctx.Err(); ctxErr != nil {
				callErr := ContextError(ctxErr)
				callErr.Status = resp.StatusCode
				return callErr
			}
			data = nil
		}
		return errorBody(resp.StatusCode, data)
	}
	if err != nil {
		return readFailed(p.Ctx, err)
	}
	return answer(data)
}

// Address is where call p of req goes, with its query. It adds req's headers
// to p's. For a call that is sent other than by this package, as a stream's
// handshake is.
func Address(p *clientcall.Prepared, req *Request) (string, error) {
	if err := clientcall.CheckHeader(req.Header); err != nil {
		return "", WrapError(clients.InvalidArgument, err.Error(), err)
	}
	for name, values := range req.Header {
		p.Header[http.CanonicalHeaderKey(name)] = values
	}
	u := p.BaseURL + req.Path
	if len(req.Query) > 0 {
		u += "?" + req.Query.Encode()
	}
	return u, nil
}

// HandshakeError is the error of a WebSocket's handshake with u, made in ctx,
// that failed with err: the service's answer resp, if it refused it, whose
// body has been read as far as it was kept.
func HandshakeError(ctx context.Context, u string, resp *http.Response, err error) *clients.CallError {
	if ctx.Err() != nil || resp == nil || resp.StatusCode == http.StatusSwitchingProtocols {
		return noAnswer(ctx, http.MethodGet, u, err)
	}
	body, _ := io.ReadAll(resp.Body)
	return errorBody(resp.StatusCode, body)
}

// GraphQL sends GraphQL document with variables to the service's path,
// and decodes the answer's field of its data. A variable left out of
// variables is the argument's default, which a null would not be. A
// GraphQLExecute POSTs a GraphQL document and variables to s's path and decodes
// the entire response data object into T.
func GraphQLExecute[T any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, path, document string, variables map[string]any) (T, error) {
	var out T
	raw, err := graphqlRaw(ctx, s, settings, opts, path, document, variables)
	if err != nil {
		return out, err
	}
	if err := decode(raw, &out); err != nil {
		return out, err
	}
	return out, nil
}

// GraphQLExecuteInto POSTs a GraphQL document and variables to s's path and
// decodes the entire response data object into dest. If dest is nil, the data
// payload is discarded after checking for errors.
func GraphQLExecuteInto(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, path, document string, variables map[string]any, dest any) error {
	raw, err := graphqlRaw(ctx, s, settings, opts, path, document, variables)
	if err != nil {
		return err
	}
	if dest == nil {
		return nil
	}
	return decode(raw, dest)
}

// GraphQL sends a GraphQL document and variables to s's path, returning the
// named field of the response data object.
func GraphQL[T any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, path, document string, variables map[string]any, field string, required bool) (T, error) {
	var out T
	raw, err := graphqlRaw(ctx, s, settings, opts, path, document, variables)
	if err != nil {
		return out, err
	}
	var fields map[string]jsontext.Value
	if err := json.Unmarshal(raw, &fields); err != nil {
		return out, WrapError(clients.Internal, "decoding the answer: "+err.Error(), err)
	}
	value := fields[field]
	if required && (len(value) == 0 || string(bytes.TrimSpace(value)) == "null") {
		return out, WrapError(clients.Internal, "graphql: the answer's "+field+" is missing or null", nil)
	}
	if err := decode(value, &out); err != nil {
		return out, err
	}
	return out, nil
}

func graphqlRaw(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, path, document string, variables map[string]any) (jsontext.Value, error) {
	p, err := Prepare(ctx, s, settings, opts)
	if err != nil {
		return nil, err
	}
	defer p.Cancel()

	if variables == nil {
		variables = map[string]any{}
	}
	data, err := json.Marshal(map[string]any{"query": document, "variables": variables})
	if err != nil {
		return nil, WrapError(clients.InvalidArgument, "encoding the variables: "+err.Error(), err)
	}
	u := p.BaseURL + path
	httpReq, err := http.NewRequestWithContext(p.Ctx, http.MethodPost, u, bytes.NewReader(data))
	if err != nil {
		return nil, WrapError(clients.InvalidArgument, err.Error(), err)
	}
	httpReq.Header = p.Header
	httpReq.Header.Set("Content-Type", "application/json")
	resp, err := p.Client.Do(httpReq)
	if resp != nil {
		p.RecordHeader(resp.StatusCode, resp.Header)
	}
	if err != nil {
		if resp != nil && resp.Body != nil {
			_ = resp.Body.Close()
		}
		return nil, noAnswer(p.Ctx, http.MethodPost, u, err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	p.RecordTrailer(resp.Trailer)
	if err != nil {
		return nil, readFailed(p.Ctx, err)
	}

	var envelope struct {
		Data   jsontext.Value `json:"data"`
		Errors jsontext.Value `json:"errors"`
	}
	parsed := json.Unmarshal(body, &envelope) == nil
	if parsed && hasErrors(envelope.Errors) {
		return nil, graphqlError(envelope.Errors, resp.StatusCode)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, errorBody(resp.StatusCode, body)
	}
	trimmed := bytes.TrimSpace(envelope.Data)
	if !parsed || len(trimmed) == 0 || string(trimmed) == "null" {
		return nil, WrapError(clients.Unknown, "graphql: the answer has neither data nor errors", nil)
	}
	return envelope.Data, nil
}

// HasGraphQLErrors reports whether a GraphQL answer's errors field is
// non-empty (not absent, null, or []). For the streamclient package.
func HasGraphQLErrors(raw jsontext.Value) bool {
	return hasErrors(raw)
}

// GraphQLError turns a GraphQL errors payload into a [*clients.CallError].
// For the streamclient package.
func GraphQLError(raw jsontext.Value, status int) *clients.CallError {
	return graphqlError(raw, status)
}

// hasErrors reports whether a GraphQL answer's errors are some: not left
// out, null or empty.
func hasErrors(raw jsontext.Value) bool {
	s := strings.TrimSpace(string(raw))
	return s != "" && s != "null" && s != "[]"
}

// graphqlError is the error a GraphQL answer with errors in it is.
func graphqlError(raw jsontext.Value, status int) *clients.CallError {
	var items []jsontext.Value
	if err := json.Unmarshal(raw, &items); err != nil {
		items = []jsontext.Value{raw}
	}
	errs := make([]clients.GraphQLError, 0, len(items))
	for _, item := range items {
		var e clients.GraphQLError
		if json.Unmarshal(item, &e) != nil || !bytes.HasPrefix(bytes.TrimSpace(item), []byte("{")) {
			e = clients.GraphQLError{Message: string(item)}
		}
		errs = append(errs, e)
	}
	code := clients.Unknown
	if len(errs) > 0 {
		if c, ok := errs[0].Extensions["code"].(string); ok {
			if parsed, ok := ParseCode(c); ok {
				code = parsed
			}
		}
	}
	messages := make([]string, len(errs))
	for i, e := range errs {
		messages[i] = e.Message
	}
	err := clients.NewCallError(code, strings.Join(messages, "; "))
	if status >= 400 {
		err.Status = status
	}
	err.GraphQLErrors = errs
	return err
}

// decode decodes JSON body into out: an empty body is JSON's null, which
// leaves out as it is.
func decode(body []byte, out any) error {
	if len(bytes.TrimSpace(body)) == 0 {
		return nil
	}
	if err := json.Unmarshal(body, out); err != nil {
		return WrapError(clients.Internal, "decoding the answer: "+err.Error(), err)
	}
	return nil
}

// noAnswer is the error a call to u that got no answer is.
func noAnswer(ctx context.Context, method, u string, err error) *clients.CallError {
	if ctxErr := ctx.Err(); ctxErr != nil {
		callErr := ContextError(ctxErr)
		callErr.Err = errors.Join(ctxErr, err)
		return callErr
	}
	// net/http's error names u in full: the message names it as shownURL
	// does, and says only what went wrong.
	cause := err
	var urlErr *url.Error
	if errors.As(err, &urlErr) {
		cause = urlErr.Err
	}
	return WrapError(clients.Unavailable, method+" "+shownURL(u)+": "+topLine(cause), err)
}

// shownURL is u as an error shows it: without its query, fragment or
// credentials, which may hold secrets, as an error that escapes a handler
// is logged.
func shownURL(u string) string {
	parsed, err := url.Parse(u)
	if err != nil {
		return "(an invalid URL)"
	}
	parsed.User = nil
	parsed.RawQuery, parsed.ForceQuery = "", false
	parsed.Fragment, parsed.RawFragment = "", ""
	return parsed.String()
}

// readFailed is the error reading an answer's body failed with: the call's
// deadline covers the body too.
func readFailed(ctx context.Context, err error) *clients.CallError {
	if ctxErr := ctx.Err(); ctxErr != nil {
		callErr := ContextError(ctxErr)
		callErr.Err = errors.Join(ctxErr, err)
		return callErr
	}
	return WrapError(clients.Unavailable, "reading the answer: "+topLine(err), err)
}

// topLine is err's message up to its first line break.
func topLine(err error) string {
	msg := err.Error()
	if i := strings.IndexByte(msg, '\n'); i >= 0 {
		return msg[:i]
	}
	return msg
}

// errorBody is the error an error answer with body is: the code and
// message of Encore's error body, else those its status means.
func errorBody(status int, body []byte) *clients.CallError {
	var parsed struct {
		Code    *string `json:"code"`
		Message *string `json:"message"`
	}
	ok := json.Unmarshal(body, &parsed) == nil
	code, known := clients.ErrCode(""), false
	if ok && parsed.Code != nil {
		code, known = ParseCode(*parsed.Code)
	}
	if !known {
		code = statusCode(status)
	}
	var message string
	switch {
	case ok && parsed.Message != nil:
		message = *parsed.Message
	case len(body) > 0:
		message = string(body)
	default:
		message = http.StatusText(status)
	}
	err := clients.NewCallError(code, message)
	if status >= 400 {
		err.Status = status
	}
	return err
}

// statusCode is the code an error answer without Encore's error body
// means, as the other SDKs' generated clients read it.
func statusCode(status int) clients.ErrCode {
	switch status {
	case 400:
		return clients.InvalidArgument
	case 401:
		return clients.Unauthenticated
	case 403:
		return clients.PermissionDenied
	case 404:
		return clients.NotFound
	case 408, 504:
		return clients.DeadlineExceeded
	case 409:
		return clients.AlreadyExists
	case 429:
		return clients.ResourceExhausted
	case 499:
		return clients.Canceled
	case 500:
		return clients.Internal
	case 501:
		return clients.Unimplemented
	case 502, 503:
		return clients.Unavailable
	default:
		return clients.Unknown
	}
}

// NullJSON is v, or JSON's null when v is nil: the JSON body of an
// operation whose body may be any JSON, which a nil one is sent as rather
// than left out. For the generated code.
func NullJSON(v any) any {
	if v == nil {
		return jsontext.Value("null")
	}
	return v
}

// JSONText is a parameter of a structured type, as its JSON text, with a
// map's keys sorted so that a URL is the same for the same value. For the
// generated code.
func JSONText(v any) string {
	data, err := json.Marshal(v, json.Deterministic(true))
	if err != nil {
		// Only a non-finite float, or a type of the caller's making, has no
		// JSON form.
		return ""
	}
	return string(data)
}
