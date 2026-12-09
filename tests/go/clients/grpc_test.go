package clients_test

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"net/http"
	"path"
	"slices"
	"strings"
	"testing"
	"time"

	spb "google.golang.org/genproto/googleapis/rpc/status"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	_ "google.golang.org/grpc/encoding/gzip"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protowire"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/anypb"
	"google.golang.org/protobuf/types/known/durationpb"
	"google.golang.org/protobuf/types/known/fieldmaskpb"
	"google.golang.org/protobuf/types/known/structpb"
	"google.golang.org/protobuf/types/known/timestamppb"
	"google.golang.org/protobuf/types/known/wrapperspb"

	"sdk.encore.dev/v2/clients"

	"encore.dev/tests/clients/encore_gen/clients/conformancegrpc"
	"encore.dev/tests/clients/encore_gen/clients/edgegrpc"
	conformancev1 "encore.dev/tests/clients/encore_gen/protos/conformance/v1"
	edgev1 "encore.dev/tests/clients/encore_gen/protos/edge/v1"
)

// grpcServer is a grpc-go server of the conformance protos' Conformance
// and edge's Edge, as the suite's reference server answers them, at the
// base URL service discovery gives the services conformance and edge.
var grpcServer string

// newer is what Newer answers: a Values from a newer schema, with an enum
// value, a field and an Any type it lacks, in field order.
var newer = slices.Concat(
	protowire.AppendVarint(protowire.AppendTag(nil, 7, protowire.VarintType), 1),
	protowire.AppendVarint(protowire.AppendTag(nil, 11, protowire.VarintType), 7),
	protowire.AppendBytes(protowire.AppendTag(nil, 55, protowire.BytesType), slices.Concat(
		text(1, "type.googleapis.com/conformance.v1.Unknown"),
		protowire.AppendBytes(protowire.AppendTag(nil, 2, protowire.BytesType), text(1, "x")),
	)),
	text(99, "added"),
)

// startGRPC starts the grpc-go server, serving h2c, and returns its base
// URL.
func startGRPC() string {
	srv := grpc.NewServer(grpc.ForceServerCodec(grpcRawCodec{}), grpc.UnknownServiceHandler(serveConformance))
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	go srv.Serve(ln)
	return "http://" + ln.Addr().String()
}

// serveConformance answers a call of Conformance or Edge, compressing its
// answers with gzip, as the reference servers do.
func serveConformance(_ any, stream grpc.ServerStream) error {
	ctx := stream.Context()
	if err := grpc.SetSendCompressor(ctx, "gzip"); err != nil {
		return err
	}
	method, _ := grpc.MethodFromServerStream(stream)
	recv := func() (*raw, error) {
		var m raw
		err := stream.RecvMsg(&m)
		return &m, err
	}
	switch path.Base(method) {
	case "Echo":
		m, err := recv()
		if err != nil {
			return err
		}
		mu.Lock()
		echoed = append(echoed, m.data)
		mu.Unlock()
		return stream.SendMsg(m)
	case "Newer":
		if _, err := recv(); err != nil {
			return err
		}
		return stream.SendMsg(&raw{newer})
	case "Inspect":
		if _, err := recv(); err != nil {
			return err
		}
		md, _ := metadata.FromIncomingContext(ctx)
		get := func(name string) string {
			if v := md.Get(name); len(v) > 0 {
				return v[0]
			}
			return ""
		}
		var seen []byte
		if get("traceparent") != "" {
			seen = protowire.AppendVarint(protowire.AppendTag(seen, 1, protowire.VarintType), 1)
		}
		if plan := get("x-encore-meta-ctx-plan"); plan != "" {
			data, _ := base64.RawURLEncoding.DecodeString(plan)
			var s string
			json.Unmarshal(data, &s)
			seen = append(seen, text(2, s)...)
		}
		seen = append(seen, text(3, get("x-conformance"))...)
		return stream.SendMsg(&raw{seen})
	case "Fail":
		m, err := recv()
		if err != nil {
			return err
		}
		st := &spb.Status{Code: int32(varintField(m.data, 1)), Message: stringField(m.data, 2)}
		if reason := stringField(m.data, 3); reason != "" {
			st.Details = []*anypb.Any{
				{TypeUrl: "type.googleapis.com/conformance.v1.Detail", Value: text(1, reason)},
				{TypeUrl: "type.googleapis.com/other.v1.Thing", Value: text(1, "?")},
			}
		}
		return status.ErrorProto(st)
	case "Stall":
		m, err := recv()
		if err != nil {
			return err
		}
		if !sleep(ctx, varintField(m.data, 1)) {
			return ctx.Err()
		}
		return stream.SendMsg(&raw{})
	case "Count":
		m, err := recv()
		if err != nil {
			return err
		}
		for i := range varintField(m.data, 1) {
			if i == 1 && !sleep(ctx, varintField(m.data, 3)) {
				return ctx.Err()
			}
			if err := stream.SendMsg(&raw{item(int64(i) + 1)}); err != nil {
				return err
			}
		}
		if code := varintField(m.data, 2); code != 0 {
			return status.Error(codes.Code(code), "count failed")
		}
		return nil
	case "Sum":
		var sum int64
		for {
			m, err := recv()
			if errors.Is(err, io.EOF) {
				return stream.SendMsg(&raw{item(sum)})
			} else if err != nil {
				return err
			}
			sum += int64(varintField(m.data, 1))
		}
	case "Chat":
		for {
			m, err := recv()
			if errors.Is(err, io.EOF) {
				return nil
			} else if err != nil {
				return err
			}
			if err := stream.SendMsg(&raw{item(2 * int64(varintField(m.data, 1)))}); err != nil {
				return err
			}
		}
	}
	return status.Error(codes.Unimplemented, "no such method "+method)
}

// echoed are the requests Echo received, as they arrived.
var echoed [][]byte

// lastEcho is the last request Echo received.
func lastEcho(t *testing.T) []byte {
	t.Helper()
	mu.Lock()
	defer mu.Unlock()
	if len(echoed) == 0 {
		t.Fatal("Echo received nothing")
	}
	return echoed[len(echoed)-1]
}

func sleep(ctx context.Context, ms uint64) bool {
	select {
	case <-time.After(time.Duration(ms) * time.Millisecond):
		return true
	case <-ctx.Done():
		return false
	}
}

// item is a conformance.v1.Item with n.
func item(n int64) []byte {
	if n == 0 {
		return nil
	}
	return protowire.AppendVarint(protowire.AppendTag(nil, 1, protowire.VarintType), uint64(n))
}

// varintField is the last value of varint field num of a message.
func varintField(data []byte, num protowire.Number) uint64 {
	var out uint64
	for len(data) > 0 {
		n, typ, size := protowire.ConsumeTag(data)
		if size < 0 {
			return out
		}
		data = data[size:]
		if n == num && typ == protowire.VarintType {
			v, size := protowire.ConsumeVarint(data)
			if size < 0 {
				return out
			}
			out, data = v, data[size:]
			continue
		}
		size = protowire.ConsumeFieldValue(n, typ, data)
		if size < 0 {
			return out
		}
		data = data[size:]
	}
	return out
}

// fields are a message's fields, each as it is on the wire, sorted: what
// two encodings of the same fields have alike, whatever their order.
func fields(data []byte) []string {
	var out []string
	for len(data) > 0 {
		n, typ, size := protowire.ConsumeTag(data)
		if size < 0 {
			return append(out, "invalid")
		}
		value := protowire.ConsumeFieldValue(n, typ, data[size:])
		if value < 0 {
			return append(out, "invalid")
		}
		out = append(out, string(data[:size+value]))
		data = data[size+value:]
	}
	slices.Sort(out)
	return out
}

type grpcRawCodec struct{}

func (grpcRawCodec) Name() string { return "proto" }

func (grpcRawCodec) Marshal(v any) ([]byte, error) { return v.(*raw).data, nil }

func (grpcRawCodec) Unmarshal(data []byte, v any) error {
	v.(*raw).data = append([]byte(nil), data...)
	return nil
}

// TestGRPCServer calls a grpc-go server, which speaks nothing but gRPC over
// HTTP/2, as h2c: every kind of call, with the trace, Request Context and
// headers they carry, and answers compressed with gzip.
func TestGRPCServer(t *testing.T) {
	ctx := callContext()
	c := conformancegrpc.Conformance

	seen, err := c.Inspect(ctx, nil, clients.WithHeader("x-conformance", "yes"))
	if err != nil {
		t.Fatal(err)
	}
	if !seen.Traceparent || seen.Plan != "pro" || seen.Header != "yes" {
		t.Errorf("Inspect = %+v", seen)
	}

	count, err := c.Count(ctx, &conformancev1.CountRequest{N: 3})
	if err != nil {
		t.Fatal(err)
	}
	var got []int64
	for count.Receive() {
		got = append(got, count.Msg().N)
	}
	if err := count.Err(); err != nil || fmt.Sprint(got) != "[1 2 3]" {
		t.Errorf("Count = %v, %v", got, err)
	}

	sum, err := c.Sum(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for n := range int64(4) {
		if err := sum.Send(&conformancev1.Item{N: n + 1}); err != nil {
			t.Fatal(err)
		}
	}
	total, err := sum.CloseAndReceive()
	if err != nil || total.N != 10 {
		t.Errorf("Sum = %v, %v", total, err)
	}

	// Full duplex: each answer arrives before the next request is sent.
	chat, err := c.Chat(ctx)
	if err != nil {
		t.Fatal(err)
	}
	got = nil
	for n := range int64(3) {
		if err := chat.Send(&conformancev1.Item{N: n + 1}); err != nil {
			t.Fatal(err)
		}
		answer, err := chat.Receive()
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, answer.N)
	}
	if err := chat.CloseRequest(); err != nil {
		t.Fatal(err)
	}
	if _, err := chat.Receive(); !errors.Is(err, io.EOF) {
		t.Errorf("Chat ended with %v", err)
	}
	if fmt.Sprint(got) != "[2 4 6]" {
		t.Errorf("Chat = %v", got)
	}

	large, err := c.Echo(ctx, &conformancev1.Values{S: strings.Repeat("x", 262144)})
	if err != nil || len(large.S) != 262144 {
		t.Errorf("Echo of 256KiB = %v", err)
	}
}

// TestGRPCValues sends every kind of value protobuf has and reads it back:
// those JSON has no form for, empty bytes with presence, well-known types,
// and an Any of a message that only an Any holds.
func TestGRPCValues(t *testing.T) {
	ctx := context.Background()
	c := conformancegrpc.Conformance

	scalars := &conformancev1.Values{
		D: 1.5, F: -2.25, I64: 9007199254740993, U64: math.MaxUint64, S64: -9007199254740993,
		X64: math.MaxUint64 - 1, I32: -7, B: true, S: "héllo ✓", Raw: []byte{0, 0xff, 0x10},
		Color: conformancev1.Color_COLOR_GREEN, Opt: proto.Int32(0),
	}
	got, err := c.Echo(ctx, scalars)
	if err != nil {
		t.Fatal(err)
	}
	if !proto.Equal(got, scalars) || got.Opt == nil {
		t.Errorf("Echo(scalars) = %v", got)
	}

	// NaN and the infinities, and maps keyed by bools and 64-bit integers.
	got, err = c.Echo(ctx, &conformancev1.Values{
		D: math.NaN(), F: float32(math.Inf(1)), Ds: []float64{math.Inf(-1), math.NaN(), 0.5},
		ByFlag: map[bool]string{true: "t", false: "f"},
		ById:   map[int64]string{-1: "m", 9007199254740993: "big"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if !math.IsNaN(got.D) || !math.IsInf(float64(got.F), 1) || len(got.Ds) != 3 ||
		!math.IsInf(got.Ds[0], -1) || !math.IsNaN(got.Ds[1]) || got.Ds[2] != 0.5 {
		t.Errorf("Echo(specials) = %v %v %v", got.D, got.F, got.Ds)
	}
	if fmt.Sprint(got.ByFlag) != "map[false:f true:t]" || fmt.Sprint(got.ById) != "map[-1:m 9007199254740993:big]" {
		t.Errorf("Echo(specials) = %v %v", got.ByFlag, got.ById)
	}

	// A oneof's bytes, set to empty, is set: sent, and read as set.
	got, err = c.Echo(ctx, &conformancev1.Values{Choice: &conformancev1.Values_ChoiceRaw{ChoiceRaw: []byte{}}})
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(lastEcho(t), protowire.AppendBytes(protowire.AppendTag(nil, 40, protowire.BytesType), nil)) {
		t.Errorf("Echo(empty oneof bytes) sent %x", lastEcho(t))
	}
	if _, ok := got.Choice.(*conformancev1.Values_ChoiceRaw); !ok {
		t.Errorf("Echo(empty oneof bytes) = %v", got)
	}

	at := time.Date(2026, 1, 2, 3, 4, 5, 5e8, time.UTC)
	doc, err := structpb.NewStruct(map[string]any{"a": []any{1, "x", nil, true}, "b": map[string]any{"c": "d"}})
	if err != nil {
		t.Fatal(err)
	}
	list, err := structpb.NewList([]any{1, "two"})
	if err != nil {
		t.Fatal(err)
	}
	packed, err := anypb.New(&conformancev1.Packed{Note: "p"})
	if err != nil {
		t.Fatal(err)
	}
	wellKnown := &conformancev1.Values{
		At: timestamppb.New(at), Took: durationpb.New(1500 * time.Millisecond),
		Doc: doc, AnyValue: structpb.NewStringValue("v"), List: list,
		Packed:    packed,
		Mask:      &fieldmaskpb.FieldMask{Paths: []string{"a.b", "c"}},
		MaybeText: wrapperspb.String(""), MaybeI64: wrapperspb.Int64(9007199254740993), MaybeFlag: wrapperspb.Bool(false),
		MaybeRaw: wrapperspb.Bytes([]byte("hi")), MaybeD: wrapperspb.Double(0.5),
	}
	got, err = c.Echo(ctx, wellKnown)
	if err != nil {
		t.Fatal(err)
	}
	if !proto.Equal(got, wellKnown) || !got.At.AsTime().Equal(at) || got.Took.AsDuration() != 1500*time.Millisecond {
		t.Errorf("Echo(well-known) = %v", got)
	}
	if inner, err := got.Packed.UnmarshalNew(); err != nil || inner.(*conformancev1.Packed).Note != "p" {
		t.Errorf("Echo(well-known) packed %v, %v", inner, err)
	}

	// A message from a newer schema: an enum value, an Any type and a
	// field this one lacks are kept, and sent on unchanged.
	newerValues, err := c.Newer(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	if newerValues.Color != 7 || newerValues.Color.String() != "7" || newerValues.I32 != 1 {
		t.Errorf("Newer = %v", newerValues)
	}
	unknown := newerValues.Packed
	if unknown.GetTypeUrl() != "type.googleapis.com/conformance.v1.Unknown" || !bytes.Equal(unknown.GetValue(), text(1, "x")) {
		t.Errorf("Newer packed %v", unknown)
	}
	if _, err := unknown.UnmarshalNew(); err == nil {
		t.Errorf("Newer packed a type the binary has")
	}
	if _, err := c.Echo(ctx, newerValues); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(fields(lastEcho(t)), fields(newer)) {
		t.Errorf("Newer sent back as %x, not %x", lastEcho(t), newer)
	}

	// A message that cannot be encoded fails before the call.
	_, err = c.Echo(ctx, &conformancev1.Values{S: "\xff"})
	if clients.Code(err) != clients.InvalidArgument {
		t.Errorf("Echo(a string that is not UTF-8) = %v", err)
	}
}

// TestGRPCNames calls with messages whose fields are named like Go
// keywords, or alike once Pascal-cased, or like their getters.
func TestGRPCNames(t *testing.T) {
	ctx := context.Background()
	names := &conformancev1.Names{
		Field: "field", Classmethod: "classmethod", ToString: "to_string", Constructor: "constructor",
		ValueOf: "value_of", Type: "type", Self: "self", From: "from", Async: "async", Func: "func",
		Default: "default", None: "none", String_: "string", Reset_: "reset",
	}
	got, err := conformancegrpc.Conformance.Echo(ctx, &conformancev1.Values{Names: names})
	if err != nil {
		t.Fatal(err)
	}
	if !proto.Equal(got.Names, names) {
		t.Errorf("Echo(names) = %v", got.Names)
	}

	clash := &edgev1.Clash{N: proto.Int32(1), GetN_: proto.Int32(2), FooBar: proto.String("a"), FooBar_: proto.String("b")}
	echoedClash, err := edgegrpc.Edge.Echo(ctx, clash)
	if err != nil {
		t.Fatal(err)
	}
	if echoedClash.GetN() != 1 || echoedClash.GetGetN_() != 2 || echoedClash.GetFooBar() != "a" || echoedClash.GetFooBar_() != "b" {
		t.Errorf("Echo(clash) = %v", echoedClash)
	}
}

// TestGRPCPresence sends a proto2 field set to its zero value, which is
// sent, and reads unset ones as their defaults.
func TestGRPCPresence(t *testing.T) {
	ctx := context.Background()
	got, err := conformancegrpc.Conformance.Echo(ctx, &conformancev1.Values{
		Defaults: &conformancev1.Defaults{Z: proto.Int32(0)},
	})
	if err != nil {
		t.Fatal(err)
	}
	// Field 71, holding field 3 (z) set to 0.
	if want := []byte{0xba, 0x04, 0x02, 0x18, 0x00}; !bytes.Equal(lastEcho(t), want) {
		t.Errorf("Echo(defaults) sent %x, not %x", lastEcho(t), want)
	}
	d := got.Defaults
	if d == nil || d.Z == nil || *d.Z != 0 || d.N != nil || d.S != nil || d.GetN() != 5 || d.GetS() != "x" || d.GetZ() != 0 {
		t.Errorf("Echo(defaults) = %v", d)
	}

	clash, err := edgegrpc.Edge.Echo(ctx, &edgev1.Clash{
		Unpacked: []int32{1, 2}, Packed: []int32{3, 4},
		Grouped: &edgev1.Clash_Grouped{X: proto.Int32(5)},
		Many:    []*edgev1.Clash_Many{{Y: proto.Int32(6)}, {}},
		Codec:   &edgev1.Codec{X: proto.Int32(7)},
		Zig:     proto.Int32(-3), Zags: []int64{-4, 5}, F32: proto.Uint32(8), Sf64: proto.Int64(-9),
		Alias: edgev1.Alias_ALIAS_UNO.Enum(),
	})
	if err != nil {
		t.Fatal(err)
	}
	// proto2 lists are unpacked unless they say otherwise.
	sent := lastEcho(t)
	if !bytes.HasPrefix(sent, []byte{0x50, 0x01, 0x50, 0x02, 0x5a, 0x02, 0x03, 0x04}) {
		t.Errorf("Echo(clash) sent %x", sent)
	}
	if fmt.Sprint(clash.Unpacked, clash.Packed) != "[1 2] [3 4]" || clash.GetGrouped().GetX() != 5 || len(clash.Many) != 2 ||
		clash.Many[0].GetY() != 6 || clash.GetCodec().GetX() != 7 || clash.GetZig() != -3 || fmt.Sprint(clash.Zags) != "[-4 5]" ||
		clash.GetF32() != 8 || clash.GetSf64() != -9 || clash.GetAlias().String() != "ALIAS_ONE" {
		t.Errorf("Echo(clash) = %v", clash)
	}
	if !math.IsInf(clash.GetInf(), 1) || !math.IsNaN(float64(clash.GetNan())) || clash.GetLevel() != edgev1.Level_LEVEL_LOW ||
		!bytes.Equal(clash.GetBlob(), []byte{0, 0xff}) || clash.GetQuoted() != "a\"b\n" || clash.GetN() != 5 {
		t.Errorf("Echo(clash) defaults: %v %v %v %v %q %v", clash.GetInf(), clash.GetNan(), clash.GetLevel(), clash.GetBlob(), clash.GetQuoted(), clash.GetN())
	}
}

// TestGRPCErrors reads a status's code, message and details, and the
// status a stream ends with, whatever timeout the call has.
func TestGRPCErrors(t *testing.T) {
	ctx := context.Background()
	c := conformancegrpc.Conformance

	_, err := c.Fail(ctx, &conformancev1.FailRequest{Code: 5, Message: "nope", Reason: "why"})
	var callErr *clients.CallError
	if !errors.As(err, &callErr) || callErr.Code != clients.NotFound || callErr.Message != "nope" || callErr.Status != 404 {
		t.Fatalf("Fail = %v", err)
	}
	if len(callErr.Details) != 2 {
		t.Fatalf("Fail details = %#v", callErr.Details)
	}
	if detail, ok := callErr.Details[0].(*conformancev1.Detail); !ok || detail.Reason != "why" {
		t.Errorf("Fail detail %v", callErr.Details[0])
	}
	if other, ok := callErr.Details[1].(*anypb.Any); !ok || other.TypeUrl != "type.googleapis.com/other.v1.Thing" || !bytes.Equal(other.Value, text(1, "?")) {
		t.Errorf("Fail detail %v", callErr.Details[1])
	}

	// The status a stream ends with is its error, with a timeout too.
	count, err := c.Count(ctx, &conformancev1.CountRequest{N: 2, FailCode: 7}, clients.WithTimeout(10*time.Second))
	if err != nil {
		t.Fatal(err)
	}
	var got []int64
	for count.Receive() {
		got = append(got, count.Msg().N)
	}
	if err := count.Err(); fmt.Sprint(got) != "[1 2]" || clients.Code(err) != clients.PermissionDenied || err.Error() != "permission_denied: count failed" {
		t.Errorf("Count = %v, %v", got, err)
	}
}

// TestGRPCDeadlines checks that a call's timeout covers the whole call and
// every message of a stream, and that a call that got no answer is
// Unavailable.
func TestGRPCDeadlines(t *testing.T) {
	ctx := context.Background()
	c := conformancegrpc.Conformance

	quick := func(name string, f func() error, want clients.ErrCode) {
		t.Helper()
		start := time.Now()
		err := f()
		if took := time.Since(start); took > 2*time.Second {
			t.Errorf("%s took %v", name, took)
		}
		if clients.Code(err) != want {
			t.Errorf("%s = %v, not %s", name, err, want)
		}
	}

	quick("Stall", func() error {
		_, err := c.Stall(ctx, &conformancev1.StallRequest{StallMs: 3000}, clients.WithTimeout(300*time.Millisecond))
		return err
	}, clients.DeadlineExceeded)

	quick("Count stalling", func() error {
		count, err := c.Count(ctx, &conformancev1.CountRequest{N: 3, StallMs: 3000}, clients.WithTimeout(500*time.Millisecond))
		if err != nil {
			return err
		}
		n := 0
		for count.Receive() {
			n++
		}
		if n != 1 {
			t.Errorf("Count stalling received %d", n)
		}
		return count.Err()
	}, clients.DeadlineExceeded)

	// A listener that never answers.
	silent, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer silent.Close()
	go func() {
		for {
			conn, err := silent.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
		}
	}()
	quick("a silent server", func() error {
		_, err := (&conformancegrpc.Client{BaseURL: "http://" + silent.Addr().String(), Timeout: 300 * time.Millisecond}).
			Conformance().Echo(ctx, nil)
		return err
	}, clients.DeadlineExceeded)

	// A listener that resets every connection.
	reset, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer reset.Close()
	go func() {
		for {
			conn, err := reset.Accept()
			if err != nil {
				return
			}
			conn.(*net.TCPConn).SetLinger(0)
			conn.Close()
		}
	}()
	quick("a server resetting the connection", func() error {
		_, err := (&conformancegrpc.Client{BaseURL: "http://" + reset.Addr().String()}).Conformance().Echo(ctx, nil,
			clients.WithTimeout(300*time.Millisecond))
		return err
	}, clients.Unavailable)

	// An HTTP/1.1 proxy answering 502.
	bad := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain")
		w.WriteHeader(http.StatusBadGateway)
		io.WriteString(w, "bad gateway")
	})}
	badLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go bad.Serve(badLn)
	defer bad.Close()
	quick("a 502", func() error {
		_, err := (&conformancegrpc.Client{BaseURL: "http://" + badLn.Addr().String()}).Conformance().Echo(ctx, nil,
			clients.WithTimeout(300*time.Millisecond))
		return err
	}, clients.Unavailable)
}
