// Package redaction applies deployed policy to telemetry copies, not live data.
package redaction

import (
	"encoding/json"
	"errors"
	"net/http"
	"unicode/utf8"

	"google.golang.org/protobuf/reflect/protoreflect"
	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Redactor uses the current service's runtime policy.
type Redactor struct{}

// New returns a redactor for the current service.
func New() Redactor { return Redactor{} }

// RequestURL contains safe URL components. Nil values must not be replaced
// with originals. Path and Query are separate; Query excludes the leading '?'.
type RequestURL struct {
	Route *string `json:"route"`
	Path  *string `json:"path"`
	Query *string `json:"query"`
}

// PayloadKind describes whether telemetry contains a payload.
type PayloadKind string

const (
	Recorded PayloadKind = "recorded"
	Withheld PayloadKind = "withheld"
	Omit     PayloadKind = "omit"
)

// Payload is safe to record.
type Payload struct {
	Kind      PayloadKind `json:"kind"`
	Body      []byte      `json:"body"`
	Truncated bool        `json:"truncated"`
	Reason    string      `json:"reason"`
}

type spec struct {
	Kind            string      `json:"kind"`
	Operation       string      `json:"operation,omitempty"`
	Method          string      `json:"method,omitempty"`
	Target          string      `json:"target,omitempty"`
	Service         string      `json:"service,omitempty"`
	Name            string      `json:"name,omitempty"`
	Subscription    string      `json:"subscription,omitempty"`
	Response        bool        `json:"response"`
	Capture         bool        `json:"capture"`
	ClientStreaming bool        `json:"client_streaming"`
	ServerStreaming bool        `json:"server_streaming"`
	Headers         [][2]string `json:"headers"`
	Metadata        [][2]string `json:"metadata"`
	Trailers        [][2]string `json:"trailers"`
}

func apply(input spec, body []byte, out any) error {
	if !sdkcore.Available() {
		return errors.New("redaction: runtime unavailable")
	}
	for _, pairs := range [][][2]string{input.Headers, input.Metadata, input.Trailers} {
		for _, pair := range pairs {
			if !utf8.ValidString(pair[0]) || !utf8.ValidString(pair[1]) {
				return errors.New("redaction: non-UTF-8 header")
			}
		}
	}
	b, err := json.Marshal(input)
	if err != nil {
		return err
	}
	result, err := sdkcore.Redact(b, body)
	if err != nil {
		return err
	}
	return json.Unmarshal(result, out)
}

// HTTP resolves policy using the original path and query.
func (Redactor) HTTP(method, pathAndQuery string) HTTP {
	return HTTP{spec{Kind: "http", Method: method, Target: pathAndQuery}}
}

type HTTP struct{ spec spec }

// HTTPInput contains original wire headers and an optional complete body.
// Nil Body skips capture; a non-nil empty slice captures an empty body.
type HTTPInput struct {
	Headers http.Header
	Body    []byte
}

// HTTPResult contains only safe telemetry. Nil Body means capture was skipped.
type HTTPResult struct {
	Headers http.Header
	Body    *Payload
}

func (h HTTP) RequestURL() (RequestURL, error) {
	s := h.spec
	s.Operation = "request_url"
	var out RequestURL
	err := apply(s, nil, &out)
	return out, err
}

func (h HTTP) Request(input HTTPInput) (HTTPResult, error) {
	return h.exchange(false, input)
}

func (h HTTP) Response(input HTTPInput) (HTTPResult, error) {
	return h.exchange(true, input)
}

func (h HTTP) exchange(response bool, input HTTPInput) (HTTPResult, error) {
	s := h.spec
	s.Operation, s.Response, s.Capture = "exchange", response, input.Body != nil
	s.Headers = encodeHeaders(input.Headers)
	var out struct {
		Headers [][2]string `json:"headers"`
		Body    *Payload    `json:"body"`
	}
	if err := apply(s, input.Body, &out); err != nil {
		return HTTPResult{}, err
	}
	return HTTPResult{Headers: decodeHeaders(out.Headers), Body: out.Body}, nil
}

func encodeHeaders(original http.Header) [][2]string {
	out := make([][2]string, 0, len(original))
	for name, values := range original {
		for _, value := range values {
			out = append(out, [2]string{name, value})
		}
	}
	return out
}

func decodeHeaders(pairs [][2]string) http.Header {
	safe := make(http.Header, len(pairs))
	for _, pair := range pairs {
		safe.Add(pair[0], pair[1])
	}
	return safe
}

// GRPC uses the method's protobuf descriptor to select deployed policy.
func (Redactor) GRPC(method protoreflect.MethodDescriptor) GRPC {
	return GRPC{spec{
		Kind: "grpc", Service: string(method.Parent().FullName()), Method: string(method.Name()),
		ClientStreaming: method.IsStreamingClient(), ServerStreaming: method.IsStreamingServer(),
	}}
}

type GRPC struct{ spec spec }

// GRPCInput contains original metadata in HTTP wire form, including base64 for
// binary entries, and an optional unframed protobuf message. Nil skips capture;
// a non-nil empty slice captures an empty message.
type GRPCInput struct {
	Metadata http.Header
	Message  []byte
}

// GRPCResponseInput includes response-only trailers in HTTP wire form.
type GRPCResponseInput struct {
	Metadata http.Header
	Message  []byte
	Trailers http.Header
}

// GRPCResult contains only safe telemetry. Nil Message means capture was skipped.
type GRPCResult struct {
	Metadata http.Header
	Message  *Payload
}

// GRPCResponseResult includes safe response trailers.
type GRPCResponseResult struct {
	Metadata http.Header
	Message  *Payload
	Trailers http.Header
}

func (g GRPC) Request(input GRPCInput) (GRPCResult, error) {
	out, err := g.exchange(false, input.Metadata, input.Message, nil)
	return GRPCResult{Metadata: out.Metadata, Message: out.Message}, err
}

func (g GRPC) Response(input GRPCResponseInput) (GRPCResponseResult, error) {
	return g.exchange(true, input.Metadata, input.Message, input.Trailers)
}

func (g GRPC) exchange(response bool, metadata http.Header, message []byte, trailers http.Header) (GRPCResponseResult, error) {
	s := g.spec
	s.Operation, s.Response, s.Capture = "exchange", response, message != nil
	s.Metadata, s.Trailers = encodeHeaders(metadata), encodeHeaders(trailers)
	var out struct {
		Metadata [][2]string `json:"metadata"`
		Message  *Payload    `json:"message"`
		Trailers [][2]string `json:"trailers"`
	}
	if err := apply(s, message, &out); err != nil {
		return GRPCResponseResult{}, err
	}
	return GRPCResponseResult{Metadata: decodeHeaders(out.Metadata), Message: out.Message, Trailers: decodeHeaders(out.Trailers)}, nil
}

func (Redactor) Topic(name string) Topic { return Topic{name} }

type Topic struct{ name string }

// Publish redacts a publish payload using the topic's deployed policy.
func (t Topic) Publish(original []byte) (Payload, error) {
	return redactPayload(spec{Kind: "topic", Name: t.name, Operation: "publish"}, original)
}

// Delivery redacts a delivery payload using the subscription's deployed policy.
func (t Topic) Delivery(subscription string, original []byte) (Payload, error) {
	return redactPayload(spec{Kind: "topic", Name: t.name, Operation: "delivery", Subscription: subscription}, original)
}

func redactPayload(s spec, original []byte) (Payload, error) {
	var out Payload
	err := apply(s, original, &out)
	return out, err
}
