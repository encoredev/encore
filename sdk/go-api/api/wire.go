package api

import (
	"bytes"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"reflect"
	"strings"

	"framework.encore.dev/v2/errs"
)

// queryMethod reports whether the untagged fields of a request made with
// method travel in its query string rather than its body.
func queryMethod(method string) bool {
	return method == http.MethodGet || method == http.MethodHead || method == http.MethodDelete
}

// request is how a request struct travels.
type request struct {
	typ      reflect.Type
	fields   []field
	bodyType reflect.Type // optional wrapper built by requestBodyType
	// Only the fallback decoder filters the body before unmarshaling.
	// These are the JSON names of fields that travel elsewhere.
	bodyless    map[string]bool
	quotedNames [][]byte
	// Query names, including untagged fields for methods without a body.
	queryNames map[string]bool
}

// newRequest returns how a request of struct type t travels on a route
// with the path parameters params.
func newRequest(t reflect.Type, params map[string]bool) (*request, error) {
	fs, err := fields(t, requestTags)
	if err != nil {
		return nil, err
	}
	for _, f := range fs {
		switch f.loc {
		case locUntagged:
			// Checked against the route's methods: see checkMethods.
		case locPath:
			if !params[f.name] {
				return nil, fmt.Errorf("the field %s is the path parameter %q, which the route does not have", f.goName, f.name)
			}
			fallthrough
		default:
			if f.loc == locHeader {
				if err := checkHeaderName(f); err != nil {
					return nil, err
				}
			}
			if err := checkParamType(f, f.loc); err != nil {
				return nil, err
			}
		}
	}
	q := &request{typ: t, fields: fs}
	var outside []field
	for _, f := range fs {
		if f.loc == locQuery || f.loc == locUntagged {
			if q.queryNames == nil {
				q.queryNames = make(map[string]bool)
			}
			q.queryNames[f.name] = true
		}
		if f.loc != locUntagged && !f.jsonSkipped {
			outside = append(outside, f)
		}
	}
	if len(outside) > 0 {
		q.bodyType = requestBodyType(t, outside)
		if q.bodyType == nil {
			q.bodyless = make(map[string]bool, len(outside))
			for _, f := range outside {
				q.bodyless[f.jsonName] = true
				q.quotedNames = append(q.quotedNames, []byte(`"`+f.jsonName+`"`))
			}
		}
	}
	return q, nil
}

// A discarded member still has to be valid JSON, regardless of its type.
type discarded struct{}

func (*discarded) UnmarshalJSONFrom(dec *jsontext.Decoder) error {
	return dec.SkipValue()
}

// requestBodyType embeds the request beneath a field for each name taken
// from outside the body. The shallower fields win, even over an embedded
// map that would otherwise capture those names as unknown members.
func requestBodyType(t reflect.Type, outside []field) reflect.Type {
	// json/v2 cannot embed a type with its own marshaling methods.
	// Nested fields can still decode their original JSON directly.
	if encodesItself(t) {
		return nil
	}
	fields := make([]reflect.StructField, 0, len(outside)+1)
	for _, f := range outside {
		// Keep the original decoder for quoted names and custom matching.
		if strings.HasPrefix(f.jsonName, "'") || strings.Contains(f.tag.Get("json"), "case:ignore") {
			return nil
		}
		fields = append(fields, reflect.StructField{
			Name: fmt.Sprintf("Discard%d", len(fields)),
			Type: reflect.TypeFor[discarded](),
			Tag:  reflect.StructTag(fmt.Sprintf("json:%q", f.jsonName)),
		})
	}
	// Keep the zero-sized fields first so they add no trailing padding.
	return reflect.StructOf(append(fields, reflect.StructField{
		Name: "Request", Type: t, Tag: `json:",embed"`,
	}))
}

// checkMethods checks that the untagged fields of the request can travel
// in the query string, if any of methods sends them there.
func (q *request) checkMethods(methods []string) error {
	query := len(methods) == 0
	for _, m := range methods {
		query = query || queryMethod(m)
	}
	if !query {
		return nil
	}
	for _, f := range q.fields {
		if f.loc != locUntagged {
			continue
		}
		if err := checkParamType(f, locQuery); err != nil {
			return err
		}
	}
	return nil
}

// parseQuery leaves short queries to net/url. At the default parameter
// limit, let net/url check the count before doing any filtering work.
func (q *request) parseQuery(raw string) url.Values {
	if len(raw) >= 128 && strings.Count(raw, "&") < 10000 {
		raw = q.filterQuery(raw)
	}
	values, _ := url.ParseQuery(raw)
	return values
}

// filterQuery drops unused pairs, retaining every ampersand so net/url
// still enforces the configured parameter limit. Keep escaped names for
// net/url to decode in case they match a field.
func (q *request) filterQuery(raw string) string {
	var filtered strings.Builder
	var ignored string
	// start is the beginning of the next range to keep, pos the next pair.
	pos, start, matched := 0, 0, 0
	for pos < len(raw) {
		pair, _, _ := strings.Cut(raw[pos:], "&")
		name, _, _ := strings.Cut(pair, "=")
		// Repeated values of an ignored parameter need only one lookup.
		if name != ignored && (q.queryNames[name] || strings.ContainsAny(name, "+%")) {
			// Leave the rest intact when many values would need copying.
			matched++
			if matched == 3 || len(pair) >= 128 {
				break
			}
		} else {
			ignored = name
			filtered.WriteString(raw[start:pos])
			start = pos + len(pair)
		}
		pos += len(pair) + 1
	}
	if filtered.Len() == 0 {
		return raw[start:]
	}
	// Don't copy a large suffix for a small saving.
	if filtered.Len()+len(raw)-start > len(raw)/2 {
		return raw
	}
	filtered.WriteString(raw[start:])
	return filtered.String()
}

// decode decodes r into a new request: the JSON body into the whole struct
// with encoding/json/v2, for a method whose untagged fields travel there,
// then every other field from its location, whatever the body held. An
// empty body is no fields. The decoded request is then validated.
func (q *request) decode(r *http.Request) (reflect.Value, error) {
	inQuery := queryMethod(r.Method)
	typ := q.typ
	if !inQuery && q.bodyType != nil {
		typ = q.bodyType
	}
	dst := reflect.New(typ)
	ptr := dst
	if typ != q.typ {
		ptr = dst.Elem().Field(typ.NumField() - 1).Addr()
	}
	if !inQuery && r.Body != nil {
		// The server limits the body as it routes the request.
		body, err := io.ReadAll(r.Body)
		if maxErr := (*http.MaxBytesError)(nil); errors.As(err, &maxErr) {
			return reflect.Value{}, tooLarge(maxErr.Limit)
		}
		if err != nil {
			return reflect.Value{}, invalid("reading the request body: %v", err)
		}
		if trimmed := bytes.TrimSpace(body); len(trimmed) > 0 {
			if trimmed[0] != '{' {
				// Report type errors against the real request type.
				dst = ptr
			} else if len(q.bodyless) > 0 && q.needsBodyFilter(body) {
				if body, err = withoutKeys(body, q.bodyless); err != nil {
					return reflect.Value{}, invalid("the request body is not the JSON of the request: %v", err)
				}
			}
			if err := json.Unmarshal(body, dst.Interface()); err != nil {
				return reflect.Value{}, invalid("the request body is not the JSON of the request: %v", err)
			}
		}
	}
	var query map[string][]string
	for _, f := range q.fields {
		loc, name := f.loc, f.name
		if loc == locUntagged {
			if !inQuery {
				continue
			}
			loc = locQuery
		}
		v, err := fieldByIndex(ptr.Elem(), f.index)
		if err != nil {
			return reflect.Value{}, fmt.Errorf("api: the request field %s: %w", f.goName, err)
		}
		v.SetZero()
		var values []string
		switch loc {
		case locPath:
			values = []string{r.PathValue(name)}
		case locQuery:
			if query == nil {
				query = q.parseQuery(r.URL.RawQuery)
			}
			values = query[name]
		case locHeader:
			values = r.Header.Values(name)
		case locCookie:
			if c, err := r.Cookie(name); err == nil {
				values = []string{c.Value}
			}
		}
		if len(values) == 0 {
			continue
		}
		if err := setParam(v, values); err != nil {
			return reflect.Value{}, invalid("the %s %q: %v", loc, name, err)
		}
	}
	if err := validate(ptr); err != nil {
		return reflect.Value{}, err
	}
	return ptr, nil
}

// validate runs the request's Validate method, if it has one. An *errs.Error
// it returns is answered as it is; any other error is an InvalidArgument whose
// text the client sees, since it describes what is wrong with their request.
func validate(req reflect.Value) error {
	v, ok := req.Interface().(interface{ Validate() error })
	if !ok {
		return nil
	}
	err := v.Validate()
	if err == nil {
		return nil
	}
	if e := (*errs.Error)(nil); errors.As(err, &e) {
		return err
	}
	return invalid("validation failed: %v", err)
}

// response is how a response struct travels.
type response struct {
	headers []field
	cookies []field
	// status is the field holding the status code, if any.
	status *field
	// bodyless holds the JSON keys encoding/json/v2 gives the header fields,
	// which the body leaves out.
	bodyless map[string]bool
}

func newResponse(t reflect.Type) (*response, error) {
	fs, err := fields(t, []string{"header", "cookie"})
	if err != nil {
		return nil, err
	}
	resp := &response{bodyless: map[string]bool{}}
	for _, f := range fs {
		switch f.loc {
		case locHeader:
			if err := checkParamType(f, locHeader); err != nil {
				return nil, err
			}
			if err := checkHeaderName(f); err != nil {
				return nil, err
			}
			resp.headers = append(resp.headers, f)
		case locCookie:
			if !isHTTPCookie(f.typ) {
				if err := checkParamType(f, locCookie); err != nil {
					return nil, err
				}
			}
			resp.cookies = append(resp.cookies, f)
		case locStatus:
			if resp.status != nil {
				return nil, fmt.Errorf("the fields %s and %s are both its status code", resp.status.goName, f.goName)
			}
			if !isStatusType(f.typ) {
				return nil, fmt.Errorf("the field %s is the status code, a %s, which must be an integer of at least 16 bits", f.goName, f.typ)
			}
			resp.status = &f
		default:
			continue
		}
		if !f.jsonSkipped {
			resp.bodyless[f.jsonName] = true
		}
	}
	return resp, nil
}

// write commits the final result only after the whole chain has returned.
func (resp Response[T]) write(ep *endpoint, codec *response, w http.ResponseWriter, r *http.Request) {
	status := resp.HTTPStatus
	if status != 0 && (status < 100 || status > 999) {
		ep.fail(w, r, fmt.Errorf("api: interceptor returned invalid HTTP status %d", status))
		return
	}
	for name := range resp.header {
		if strings.HasPrefix(strings.ToLower(name), "x-encore-") {
			ep.fail(w, r, fmt.Errorf("api: interceptor set reserved header %q", name))
			return
		}
	}
	switch {
	case resp.Err != nil:
		addHeaders(w, resp.header)
		errs.HTTPErrorWithCode(w, ep.answer(r, resp.Err), status)
	case codec == nil:
		addHeaders(w, resp.header)
		if status == 0 {
			status = http.StatusOK
		}
		w.WriteHeader(status)
	default:
		if err := codec.write(w, reflect.ValueOf(resp.Payload), status, resp.header); err != nil {
			ep.fail(w, r, err)
		}
	}
}

func addHeaders(w http.ResponseWriter, headers http.Header) {
	for name, values := range headers {
		for _, v := range values {
			w.Header().Add(name, v)
		}
	}
}

// write writes v, a pointer to the response: its header fields as headers,
// its cookie fields as cookies, its status code field as the status (200
// when it has none, or it is zero), and the rest as the JSON body, encoded
// with encoding/json/v2. A nil response is the JSON null.
func (p *response) write(w http.ResponseWriter, v reflect.Value, status int, headers http.Header) error {
	body, err := json.Marshal(v.Interface())
	if err != nil {
		return fmt.Errorf("api: the response cannot be encoded as JSON: %w", err)
	}
	if v.IsNil() {
		addHeaders(w, headers)
		if status == 0 {
			status = http.StatusOK
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(status)
		_, _ = w.Write(body)
		return nil
	}
	// Everything that can fail first: a failure answers 500 with nothing
	// of the response, its headers and cookies included.
	if len(p.bodyless) > 0 {
		if body, err = withoutResponseKeys(body, p.bodyless); err != nil {
			return fmt.Errorf("api: the response cannot be encoded as JSON: %w", err)
		}
	}
	if status == 0 && p.status != nil {
		if fv, ok := fieldByIndexRead(v.Elem(), p.status.index); ok {
			var code int64
			if fv.CanInt() {
				code = fv.Int()
			} else {
				code = int64(min(fv.Uint(), 1000))
			}
			switch {
			case code == 0:
			case code < 100 || code > 999:
				return fmt.Errorf("api: the response's status code %d is not an HTTP status", code)
			default:
				status = int(code)
			}
		}
	}
	if status == 0 {
		status = http.StatusOK
	}
	addHeaders(w, headers)
	for _, f := range p.cookies {
		fv, ok := fieldByIndexRead(v.Elem(), f.index)
		if !ok {
			continue
		}
		if c := cookieOf(f, fv); c != nil {
			http.SetCookie(w, c)
		}
	}
	for _, f := range p.headers {
		fv, ok := fieldByIndexRead(v.Elem(), f.index)
		if !ok {
			continue
		}
		// An empty string or slice is no header.
		if (fv.Kind() == reflect.String || fv.Kind() == reflect.Slice) && fv.Len() == 0 {
			continue
		}
		for _, s := range formatParam(fv) {
			w.Header().Add(f.name, s)
		}
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_, _ = w.Write(body)
	return nil
}

var cookieType = reflect.TypeFor[http.Cookie]()

// isHTTPCookie reports whether t is an http.Cookie or a pointer to one: a
// cookie with its options.
func isHTTPCookie(t reflect.Type) bool {
	return t == cookieType || (t.Kind() == reflect.Pointer && t.Elem() == cookieType)
}

// isStatusType reports whether t can hold a status code: an integer of at
// least 16 bits, as v1 took it.
func isStatusType(t reflect.Type) bool {
	switch t.Kind() {
	case reflect.Int, reflect.Int16, reflect.Int32, reflect.Int64,
		reflect.Uint, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		return true
	}
	return false
}

// cookieOf is the cookie a response's cookie field f, of value fv, sets;
// nil for none: a nil cookie, an empty value, or an http.Cookie with no
// value that does not delete the cookie either (MaxAge < 0, or Expires
// set), as the zero http.Cookie. An http.Cookie keeps its options, and is
// named by the tag when it names itself nothing.
func cookieOf(f field, fv reflect.Value) *http.Cookie {
	if isHTTPCookie(f.typ) {
		if fv.Kind() == reflect.Pointer {
			if fv.IsNil() {
				return nil
			}
			fv = fv.Elem()
		}
		c := fv.Interface().(http.Cookie)
		if c.Value == "" && c.MaxAge >= 0 && c.Expires.IsZero() {
			return nil
		}
		if c.Name == "" {
			c.Name = f.name
		}
		return &c
	}
	if fv.Kind() == reflect.String && fv.Len() == 0 {
		return nil
	}
	return &http.Cookie{Name: f.name, Value: formatScalar(fv)}
}

// withoutResponseKeys removes top-level fields from the compact, validated
// output of json.Marshal in place. Once all the names are found, the rest
// can be kept as-is since Marshal rejects duplicate object names.
func withoutResponseKeys(b []byte, keys map[string]bool) ([]byte, error) {
	if len(b) == 0 || b[0] != '{' {
		return b, nil
	}
	dec := jsontext.NewDecoder(bytes.NewBuffer(b), jsontext.AllowDuplicateNames(true))
	if _, err := dec.ReadToken(); err != nil {
		return nil, err
	}
	type span struct{ start, end int64 }
	var drop []span
	for dec.PeekKind() != '}' {
		start := dec.InputOffset()
		key, err := dec.ReadToken()
		if err != nil {
			return nil, err
		}
		remove := keys[key.String()]
		if _, err := dec.ReadValue(); err != nil {
			return nil, err
		}
		if remove {
			drop = append(drop, span{start, dec.InputOffset()})
			if len(drop) == len(keys) {
				break
			}
		}
	}

	// Wait until the decoder is done before changing its buffer.
	// Each span includes the comma preceding its member, if any. If
	// the first member was removed, skip the first surviving comma.
	out := b[:0]
	var pos int64
	for _, d := range drop {
		out = append(out, b[pos:d.start]...)
		pos = d.end
	}
	out = append(out, b[pos:]...)
	if len(out) > 1 && out[1] == ',' {
		out[1] = '{'
		out = out[1:]
	}
	return out, nil
}

// needsBodyFilter reports whether withoutKeys might change a valid body.
// For compact JSON with no escapes, a missing quoted name rules out a
// matching key. Let json.Unmarshal validate and decode that body in one
// pass. Keep the usual normalization of escapes and whitespace for custom
// unmarshaling methods, even if the body contains no keys to remove.
func (q *request) needsBodyFilter(b []byte) bool {
	// Bound the number of searches for endpoints with many parameters.
	if len(q.quotedNames) > 4 {
		return true
	}
	for _, c := range []byte("\\ \t\r\n") {
		if bytes.IndexByte(b, c) >= 0 {
			return true
		}
	}
	for _, name := range q.quotedNames {
		if bytes.Contains(b, name) {
			return true
		}
	}
	return false
}

// withoutKeys is the JSON object in b without its top-level members named
// by keys. Anything but an object is returned as is.
func withoutKeys(b []byte, keys map[string]bool) ([]byte, error) {
	if len(bytes.TrimSpace(b)) == 0 || bytes.TrimSpace(b)[0] != '{' {
		return b, nil
	}
	dec := jsontext.NewDecoder(bytes.NewBuffer(b))
	var out bytes.Buffer
	// The decoder already rejects duplicate names, and removing members
	// cannot introduce any.
	enc := jsontext.NewEncoder(&out, jsontext.AllowDuplicateNames(true))
	if _, err := dec.ReadToken(); err != nil {
		return nil, err
	}
	if err := enc.WriteToken(jsontext.BeginObject); err != nil {
		return nil, err
	}
	for dec.PeekKind() != '}' {
		// A token is valid only until the next read.
		key, err := dec.ReadToken()
		if err != nil {
			return nil, err
		}
		name := key.String()
		val, err := dec.ReadValue()
		if err != nil {
			return nil, err
		}
		if keys[name] {
			continue
		}
		if err := enc.WriteToken(jsontext.String(name)); err != nil {
			return nil, err
		}
		if err := enc.WriteValue(val); err != nil {
			return nil, err
		}
	}
	if _, err := dec.ReadToken(); err != nil {
		return nil, err
	}
	if len(bytes.Trim(b[dec.InputOffset():], " \t\r\n")) != 0 {
		return nil, errors.New("unexpected data after the JSON object")
	}
	if err := enc.WriteToken(jsontext.EndObject); err != nil {
		return nil, err
	}
	return bytes.TrimRight(out.Bytes(), "\n"), nil
}

// invalid is an InvalidArgument error, answered with 400.
func invalid(format string, args ...any) error {
	return &errs.Error{Code: errs.InvalidArgument, Message: fmt.Sprintf(format, args...)}
}

// tooLargeError is the error of a request whose body is over its endpoint's
// limit: an InvalidArgument error, answered with 413 rather than 400.
type tooLargeError struct{ err *errs.Error }

func (e *tooLargeError) Error() string { return e.err.Error() }
func (e *tooLargeError) Unwrap() error { return e.err }

func tooLarge(limit int64) error {
	return &tooLargeError{&errs.Error{
		Code:    errs.InvalidArgument,
		Message: fmt.Sprintf("the request body is larger than the endpoint's limit of %d bytes", limit),
	}}
}
