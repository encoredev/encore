// Command driver is the Go driver of the conformance suite for generated
// gRPC clients (../README.md): it calls the Conformance service at
// $CONFORMANCE_URL, through service discovery, with the client Encore
// generates in encore_gen, and prints the transcript of
// $CONFORMANCE_TARGET on stdout.
//
// The messages it receives are protobuf-go's, which protoc-gen-go
// generated into encore_gen/protos, and are printed in protojson's form,
// as they are held.
package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"os"
	"slices"
	"strconv"
	"strings"
	"time"

	"go.opentelemetry.io/otel/trace"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/encoding/protowire"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"
	"google.golang.org/protobuf/reflect/protoregistry"
	"google.golang.org/protobuf/types/known/anypb"
	"google.golang.org/protobuf/types/known/durationpb"
	"google.golang.org/protobuf/types/known/fieldmaskpb"
	"google.golang.org/protobuf/types/known/structpb"
	"google.golang.org/protobuf/types/known/timestamppb"
	"google.golang.org/protobuf/types/known/wrapperspb"

	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/clients/grpcclient"
	"sdk.encore.dev/v2/reqctx"

	cg "encore.dev/tests/conformance/grpcclients/go/encore_gen/clients/conformancegrpc"
	pb "encore.dev/tests/conformance/grpcclients/go/encore_gen/protos/conformance/v1"
)

// plan is the Request Context field Inspect reads.
var plan = reqctx.NewField[string]("plan", reqctx.FieldConfig{})

// slowAfter is how long a case with a deadline may take.
const slowAfter = 2 * time.Second

func main() {
	target, url := os.Getenv("CONFORMANCE_TARGET"), os.Getenv("CONFORMANCE_URL")
	if target == "" || url == "" {
		fmt.Fprintln(os.Stderr, "driver: CONFORMANCE_TARGET and CONFORMANCE_URL are required")
		os.Exit(2)
	}
	// Service discovery gives the service conformance the target's URL,
	// so that the calls are to one of the app's own services.
	config, _ := json.Marshal(map[string]any{
		"environment": map[string]any{
			"app_id": "conformance", "app_slug": "conformance", "env_id": "conformance",
			"env_name": "conformance", "env_type": "development", "cloud": "local",
		},
		"deployment": map[string]any{
			"deploy_id":       "conformance",
			"hosted_services": []any{map[string]any{"name": "driver"}},
			"service_discovery": map[string]any{"services": map[string]any{
				"conformance": map[string]any{"base_url": url},
			}},
		},
	})
	os.Setenv("ENCORE_RUNTIME_CONFIG", string(config))
	encoreenv.Set("ENCORE_RUNTIME_CONFIG", string(config))

	client := &cg.Client{}
	if strings.HasPrefix(url, "https://") {
		// The default transport trusts the system's CAs; the target's is
		// the run's own, so this client's transport trusts it too.
		t, err := trusting(os.Getenv("CONFORMANCE_CA"))
		if err != nil {
			fmt.Fprintln(os.Stderr, "driver:", err)
			os.Exit(1)
		}
		client.Transport = t
	}
	d := &driver{c: client.Conformance()}
	switch target {
	case "reset", "http502", "silent":
		d.timed("echo", func(ctx context.Context) string {
			_, err := d.c.Echo(ctx, nil, clients.WithTimeout(300*time.Millisecond))
			return d.errorResult(err)
		})
	default:
		d.all()
	}
}

// trusting is a gRPC transport that trusts the CA in the PEM file caFile,
// besides the system's.
func trusting(caFile string) (*http.Transport, error) {
	pool, err := x509.SystemCertPool()
	if err != nil {
		pool = x509.NewCertPool()
	}
	if caFile != "" {
		pem, err := os.ReadFile(caFile)
		if err != nil {
			return nil, err
		}
		if !pool.AppendCertsFromPEM(pem) {
			return nil, fmt.Errorf("%s holds no certificate", caFile)
		}
	}
	t := grpcclient.NewTransport()
	t.TLSClientConfig = &tls.Config{RootCAs: pool}
	return t, nil
}

type driver struct {
	c cg.ConformanceClient
}

// line prints a case's result.
func (d *driver) line(name, result string) {
	fmt.Printf("%s: %s\n", name, result)
}

// run runs a case without a deadline.
func (d *driver) run(name string, f func(ctx context.Context) string) {
	d.line(name, f(context.Background()))
}

// timed runs a case with a deadline, which must return within slowAfter.
func (d *driver) timed(name string, f func(ctx context.Context) string) {
	start := time.Now()
	result := f(context.Background())
	if took := time.Since(start); took > slowAfter {
		result = fmt.Sprintf("too slow (%dms)", took.Milliseconds())
	}
	d.line(name, result)
}

func (d *driver) all() {
	echo := func(name string, in *pb.Values) {
		d.run(name, func(ctx context.Context) string {
			out, err := d.c.Echo(ctx, in)
			if err != nil {
				return d.errorResult(err)
			}
			return d.message(out)
		})
	}
	echo("echo.scalars", &pb.Values{
		D: 1.5, F: -2.25, I64: 9007199254740993, U64: math.MaxUint64, S64: -9007199254740993,
		X64: math.MaxUint64 - 1, I32: -7, B: true, S: "héllo ✓", Raw: []byte{0x00, 0xff, 0x10},
		Color: pb.Color_COLOR_GREEN, Opt: proto.Int32(0),
	})
	echo("echo.specials", &pb.Values{
		D: math.NaN(), F: float32(math.Inf(1)), Ds: []float64{math.Inf(-1), math.NaN(), 0.5},
		ByFlag: map[bool]string{true: "t", false: "f"},
		ById:   map[int64]string{-1: "m", 9007199254740993: "big"},
	})
	echo("echo.collections", &pb.Values{
		I64S:       []int64{1, -1, 9007199254740993},
		Colors:     []pb.Color{pb.Color_COLOR_RED, pb.Color_COLOR_GREEN},
		Items:      []*pb.Item{{N: 1}, {}},
		ByName:     map[string]int64{"a": 1, "b": -2},
		ItemByName: map[string]*pb.Item{"x": {N: 3}},
	})
	echo("echo.oneof_empty", &pb.Values{Choice: &pb.Values_ChoiceRaw{ChoiceRaw: []byte{}}})
	doc, _ := structpb.NewStruct(map[string]any{"a": []any{1, "x", nil, true}, "b": map[string]any{"c": "d"}})
	list, _ := structpb.NewList([]any{1, "two"})
	packed, _ := anypb.New(&pb.Packed{Note: "p"})
	echo("echo.wellknown", &pb.Values{
		At:        timestamppb.New(time.Date(2026, 1, 2, 3, 4, 5, 500_000_000, time.UTC)),
		Took:      durationpb.New(1500 * time.Millisecond),
		Doc:       doc,
		AnyValue:  structpb.NewStringValue("v"),
		List:      list,
		Packed:    packed,
		Mask:      &fieldmaskpb.FieldMask{Paths: []string{"a.b", "c"}},
		MaybeText: wrapperspb.String(""),
		MaybeI64:  wrapperspb.Int64(9007199254740993),
		MaybeFlag: wrapperspb.Bool(false),
		MaybeRaw:  wrapperspb.Bytes([]byte("hi")),
		MaybeD:    wrapperspb.Double(0.5),
	})
	echo("echo.names", &pb.Values{Names: &pb.Names{
		Field: "field", Classmethod: "classmethod", ToString: "to_string", Constructor: "constructor",
		ValueOf: "value_of", Type: "type", Self: "self", From: "from", Async: "async", Func: "func",
		Default: "default", None: "none", String_: "string", Reset_: "reset",
	}})
	d.run("echo.presence", func(ctx context.Context) string {
		out, err := d.c.Echo(ctx, &pb.Values{Defaults: &pb.Defaults{Z: proto.Int32(0)}})
		if err != nil {
			return d.errorResult(err)
		}
		return fmt.Sprintf("%s n=%d s=%s", d.message(out), out.Defaults.GetN(), out.Defaults.GetS())
	})

	var newer *pb.Values
	d.run("newer", func(ctx context.Context) string {
		out, err := d.c.Newer(ctx, nil)
		if err != nil {
			return d.errorResult(err)
		}
		newer = out
		return d.message(out)
	})
	echo("newer.roundtrip", newer)

	d.run("inspect", func(ctx context.Context) string {
		sc := trace.NewSpanContext(trace.SpanContextConfig{
			TraceID:    trace.TraceID{1, 2, 3},
			SpanID:     trace.SpanID{4, 5, 6},
			TraceFlags: trace.FlagsSampled,
		})
		ctx = plan.With(trace.ContextWithSpanContext(ctx, sc), "pro")
		seen, err := d.c.Inspect(ctx, nil, clients.WithHeader("x-conformance", "yes"))
		if err != nil {
			return d.errorResult(err)
		}
		return fmt.Sprintf("traceparent=%t plan=%s header=%s", seen.Traceparent, seen.Plan, seen.Header)
	})

	d.run("fail", func(ctx context.Context) string {
		_, err := d.c.Fail(ctx, &pb.FailRequest{Code: 5, Message: "nope", Reason: "why"})
		var callErr *clients.CallError
		if !errors.As(err, &callErr) {
			return d.errorResult(err)
		}
		var details []string
		for _, detail := range callErr.Details {
			details = append(details, d.detail(detail))
		}
		return fmt.Sprintf("error %s %s details=[%s]", callErr.Code, jsonString(callErr.Message), strings.Join(details, ","))
	})

	d.timed("stall", func(ctx context.Context) string {
		_, err := d.c.Stall(ctx, &pb.StallRequest{StallMs: 3000}, clients.WithTimeout(300*time.Millisecond))
		if err == nil {
			return "answered"
		}
		return d.errorResult(err)
	})

	count := func(ctx context.Context, req *pb.CountRequest, opts ...clients.CallOption) string {
		stream, err := d.c.Count(ctx, req, opts...)
		if err != nil {
			return d.errorResult(err)
		}
		var out []string
		for stream.Receive() {
			out = append(out, strconv.FormatInt(stream.Msg().N, 10))
		}
		if err := stream.Err(); err != nil {
			out = append(out, d.errorResult(err))
		} else {
			out = append(out, "end")
		}
		return strings.Join(out, " ")
	}
	d.run("count", func(ctx context.Context) string {
		return count(ctx, &pb.CountRequest{N: 3})
	})
	d.timed("count.fail", func(ctx context.Context) string {
		return count(ctx, &pb.CountRequest{N: 2, FailCode: 7}, clients.WithTimeout(10*time.Second))
	})
	d.timed("count.stall", func(ctx context.Context) string {
		return count(ctx, &pb.CountRequest{N: 3, StallMs: 3000}, clients.WithTimeout(500*time.Millisecond))
	})

	d.run("sum", func(ctx context.Context) string {
		stream, err := d.c.Sum(ctx)
		if err != nil {
			return d.errorResult(err)
		}
		for n := range int64(4) {
			if err := stream.Send(&pb.Item{N: n + 1}); err != nil {
				break
			}
		}
		out, err := stream.CloseAndReceive()
		if err != nil {
			return d.errorResult(err)
		}
		return strconv.FormatInt(out.N, 10)
	})

	d.run("chat", func(ctx context.Context) string {
		stream, err := d.c.Chat(ctx)
		if err != nil {
			return d.errorResult(err)
		}
		defer stream.CloseResponse()
		var out []string
		for n := range int64(3) {
			if err := stream.Send(&pb.Item{N: n + 1}); err != nil && !errors.Is(err, io.EOF) {
				return d.errorResult(err)
			}
			answer, err := stream.Receive()
			if err != nil {
				return strings.Join(append(out, d.errorResult(err)), " ")
			}
			out = append(out, strconv.FormatInt(answer.N, 10))
		}
		if err := stream.CloseRequest(); err != nil {
			return strings.Join(append(out, d.errorResult(err)), " ")
		}
		for {
			answer, err := stream.Receive()
			if errors.Is(err, io.EOF) {
				return strings.Join(append(out, "end"), " ")
			} else if err != nil {
				return strings.Join(append(out, d.errorResult(err)), " ")
			}
			out = append(out, strconv.FormatInt(answer.N, 10))
		}
	})

	d.run("large", func(ctx context.Context) string {
		out, err := d.c.Echo(ctx, &pb.Values{S: strings.Repeat("x", 262144)})
		if err != nil {
			return d.errorResult(err)
		}
		return strconv.Itoa(len(out.S))
	})
}

// errorResult is the result of a call that failed with err.
func (d *driver) errorResult(err error) string {
	if err == nil {
		return "no error"
	}
	return "error " + string(clients.Code(err))
}

// detail is a status's detail, as the fail case prints it: its type URL
// and its JSON.
func (d *driver) detail(v any) string {
	switch v := v.(type) {
	case *anypb.Any:
		return v.TypeUrl + `{"value":` + jsonString(base64.StdEncoding.EncodeToString(v.Value)) + "}"
	case proto.Message:
		return "type.googleapis.com/" + string(v.ProtoReflect().Descriptor().FullName()) + d.message(v)
	}
	return fmt.Sprintf("%T", v)
}

// message is m as the transcript prints it: its JSON, and the numbers of
// the fields its schema lacks.
func (d *driver) message(m proto.Message) string {
	unknown := unknownNumbers(m.ProtoReflect().GetUnknown())

	// An Any of a type the schema lacks has no protojson form: it is
	// printed as its type URL and value, in place of a placeholder, in a
	// copy of m.
	m = proto.Clone(m)
	var holes []map[string]any
	d.stashUnresolvable(m.ProtoReflect(), &holes)
	text, err := protojson.Marshal(m)
	if err != nil {
		return "protojson failed: " + err.Error()
	}
	tree, err := readTree(jsontext.NewDecoder(bytes.NewReader(text)))
	if err != nil {
		return err.Error()
	}
	tree = fillHoles(tree, holes)
	var b strings.Builder
	writeSorted(&b, tree)
	if len(unknown) > 0 {
		b.WriteString(" unknown=[")
		for i, n := range unknown {
			if i > 0 {
				b.WriteString(",")
			}
			b.WriteString(strconv.Itoa(int(n)))
		}
		b.WriteString("]")
	}
	return b.String()
}

// holeMarker starts the value of a placeholder Any.
const holeMarker = "\x00hole:"

// stashUnresolvable replaces each Any in m whose type d does not have with
// a StringValue naming its entry in holes, which holds its protojson form.
func (d *driver) stashUnresolvable(m protoreflect.Message, holes *[]map[string]any) {
	if m.Descriptor().FullName() == "google.protobuf.Any" {
		return
	}
	m.Range(func(fd protoreflect.FieldDescriptor, v protoreflect.Value) bool {
		if fd.Message() == nil {
			return true
		}
		visit := func(inner protoreflect.Message) {
			if inner.Descriptor().FullName() != "google.protobuf.Any" {
				d.stashUnresolvable(inner, holes)
				return
			}
			fields := inner.Descriptor().Fields()
			typeURL := inner.Get(fields.ByName("type_url")).String()
			if _, err := protoregistry.GlobalTypes.FindMessageByURL(typeURL); err == nil {
				return
			}
			value := inner.Get(fields.ByName("value")).Bytes()
			*holes = append(*holes, map[string]any{
				"@type": typeURL,
				"value": base64.StdEncoding.EncodeToString(value),
			})
			// A StringValue of the marker and the hole's index.
			placeholder := protowire.AppendString(protowire.AppendTag(nil, 1, protowire.BytesType),
				fmt.Sprintf("%s%d", holeMarker, len(*holes)-1))
			inner.Set(fields.ByName("type_url"), protoreflect.ValueOfString("type.googleapis.com/google.protobuf.StringValue"))
			inner.Set(fields.ByName("value"), protoreflect.ValueOfBytes(placeholder))
		}
		switch {
		case fd.IsList():
			for i := range v.List().Len() {
				visit(v.List().Get(i).Message())
			}
		case fd.IsMap():
			if fd.MapValue().Message() != nil {
				v.Map().Range(func(_ protoreflect.MapKey, mv protoreflect.Value) bool {
					visit(mv.Message())
					return true
				})
			}
		default:
			visit(v.Message())
		}
		return true
	})
}

// fillHoles is tree with each placeholder Any replaced by its hole.
func fillHoles(tree any, holes []map[string]any) any {
	switch v := tree.(type) {
	case map[string]any:
		if v["@type"] == "type.googleapis.com/google.protobuf.StringValue" {
			if s, ok := v["value"].(string); ok && strings.HasPrefix(s, holeMarker) {
				i, _ := strconv.Atoi(strings.TrimPrefix(s, holeMarker))
				return holes[i]
			}
		}
		for k, inner := range v {
			v[k] = fillHoles(inner, holes)
		}
	case []any:
		for i, inner := range v {
			v[i] = fillHoles(inner, holes)
		}
	}
	return tree
}

// readTree reads the next value from dec as a map[string]any, []any,
// string, bool or nil, and a number as its text, a jsontext.Value, so
// that it is printed as protojson wrote it.
func readTree(dec *jsontext.Decoder) (any, error) {
	switch dec.PeekKind() {
	case '{':
		if _, err := dec.ReadToken(); err != nil {
			return nil, err
		}
		obj := map[string]any{}
		for dec.PeekKind() != '}' {
			name, err := dec.ReadToken()
			if err != nil {
				return nil, err
			}
			if obj[name.String()], err = readTree(dec); err != nil {
				return nil, err
			}
		}
		_, err := dec.ReadToken()
		return obj, err
	case '[':
		if _, err := dec.ReadToken(); err != nil {
			return nil, err
		}
		arr := []any{}
		for dec.PeekKind() != ']' {
			v, err := readTree(dec)
			if err != nil {
				return nil, err
			}
			arr = append(arr, v)
		}
		_, err := dec.ReadToken()
		return arr, err
	case '0':
		num, err := dec.ReadValue()
		return num.Clone(), err
	default:
		tok, err := dec.ReadToken()
		if err != nil {
			return nil, err
		}
		switch tok.Kind() {
		case '"':
			return tok.String(), nil
		case 't', 'f':
			return tok.Bool(), nil
		}
		return nil, nil
	}
}

// writeSorted writes v as JSON without whitespace, with the keys of every
// object sorted by code point.
func writeSorted(b *strings.Builder, v any) {
	switch v := v.(type) {
	case map[string]any:
		keys := make([]string, 0, len(v))
		for k := range v {
			keys = append(keys, k)
		}
		slices.Sort(keys)
		b.WriteString("{")
		for i, k := range keys {
			if i > 0 {
				b.WriteString(",")
			}
			b.WriteString(jsonString(k))
			b.WriteString(":")
			writeSorted(b, v[k])
		}
		b.WriteString("}")
	case []any:
		b.WriteString("[")
		for i, inner := range v {
			if i > 0 {
				b.WriteString(",")
			}
			writeSorted(b, inner)
		}
		b.WriteString("]")
	case string:
		b.WriteString(jsonString(v))
	case jsontext.Value:
		b.Write(v)
	case bool:
		b.WriteString(strconv.FormatBool(v))
	case nil:
		b.WriteString("null")
	}
}

// jsonString is s as a JSON string, its non-ASCII characters as they are
// and invalid UTF-8 as U+FFFD.
func jsonString(s string) string {
	b, _ := jsontext.AppendQuote(nil, s)
	return string(b)
}

// unknownNumbers are the numbers of the fields in raw, ascending, each
// once.
func unknownNumbers(raw []byte) []protowire.Number {
	var out []protowire.Number
	for len(raw) > 0 {
		num, typ, n := protowire.ConsumeTag(raw)
		if n < 0 {
			break
		}
		m := protowire.ConsumeFieldValue(num, typ, raw[n:])
		if m < 0 {
			break
		}
		if !slices.Contains(out, num) {
			out = append(out, num)
		}
		raw = raw[n+m:]
	}
	slices.Sort(out)
	return out
}

func ptr[T any](v T) *T { return &v }
