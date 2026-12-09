package main

// The reference servers, checked with grpc-go's client and with plain
// HTTP/2 requests rather than with the clients the suite tests: each server
// binary is started as the runner starts it, for every stack, over h2c and
// TLS, and every RPC is held to the README's "The servers".
//
// The tonic server is built with cargo, or is the binary
// CONFORMANCE_TONIC_SERVER names; without either, its targets are skipped.

import (
	"bufio"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/base64"
	"encoding/binary"
	"encoding/json/v2"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"math/big"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/encoding"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protowire"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/anypb"
	"google.golang.org/protobuf/types/known/emptypb"

	v1 "encore.dev/tests/conformance/grpcclients/servers/gen/conformance/v1"
)

// target is a server under test.
type target struct {
	name string
	addr string
	tls  bool
}

var (
	targets []target
	// roots trusts the CA the TLS servers' certificate is signed by.
	roots *x509.CertPool
)

func TestMain(m *testing.M) {
	code, err := setup(m)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	os.Exit(code)
}

// setup starts every server, runs the tests, and stops the servers.
func setup(m *testing.M) (int, error) {
	dir, err := os.MkdirTemp("", "grpc-conformance-servers")
	if err != nil {
		return 0, err
	}
	defer os.RemoveAll(dir)

	certFile, keyFile, err := makeCerts(dir)
	if err != nil {
		return 0, err
	}

	goServer := filepath.Join(dir, "server")
	if out, err := exec.Command("go", "build", "-o", goServer, ".").CombinedOutput(); err != nil {
		return 0, fmt.Errorf("go build: %v\n%s", err, out)
	}
	type server struct {
		name string
		bin  string
		args []string
	}
	servers := []server{
		{"grpc-go", goServer, []string{"--stack", "grpc-go"}},
		{"connect-go", goServer, []string{"--stack", "connect-go"}},
	}
	if tonic, err := tonicServer(); err != nil {
		fmt.Fprintf(os.Stderr, "skipping the tonic server: %v\n", err)
	} else {
		servers = append(servers, server{"tonic", tonic, []string{"--stack", "tonic"}})
	}

	for _, s := range servers {
		for _, useTLS := range []bool{false, true} {
			args := append(s.args, "--listen", "127.0.0.1:0")
			name := s.name + " h2c"
			if useTLS {
				args = append(args, "--cert", certFile, "--key", keyFile)
				name = s.name + " tls"
			}
			cmd, addr, err := start(s.bin, args...)
			if err != nil {
				return 0, fmt.Errorf("starting %s: %v", name, err)
			}
			defer func() {
				_ = cmd.Process.Kill()
				_ = cmd.Wait()
			}()
			targets = append(targets, target{name, addr, useTLS})
		}
	}
	return m.Run(), nil
}

// start runs a server, and answers the address it says it listens at.
func start(bin string, args ...string) (*exec.Cmd, string, error) {
	cmd := exec.Command(bin, args...)
	cmd.Stderr = os.Stderr
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, "", err
	}
	if err := cmd.Start(); err != nil {
		return nil, "", err
	}
	line := make(chan string, 1)
	go func() {
		s := bufio.NewScanner(stdout)
		s.Scan()
		line <- s.Text()
		_, _ = io.Copy(io.Discard, stdout)
	}()
	select {
	case l := <-line:
		addr, ok := strings.CutPrefix(l, "listening ")
		if !ok {
			_ = cmd.Process.Kill()
			return nil, "", fmt.Errorf("it printed %q", l)
		}
		return cmd, addr, nil
	case <-time.After(30 * time.Second):
		_ = cmd.Process.Kill()
		return nil, "", errors.New("it did not say where it listens")
	}
}

// tonicServer is the tonic server's binary, built with cargo unless
// CONFORMANCE_TONIC_SERVER names one.
func tonicServer() (string, error) {
	if bin := os.Getenv("CONFORMANCE_TONIC_SERVER"); bin != "" {
		return bin, nil
	}
	if _, err := exec.LookPath("cargo"); err != nil {
		return "", errors.New("no cargo, and CONFORMANCE_TONIC_SERVER is not set")
	}
	build := exec.Command("cargo", "build", "-p", "encore-grpc-conformance-server")
	build.Stdout = os.Stderr
	build.Stderr = os.Stderr
	if err := build.Run(); err != nil {
		return "", fmt.Errorf("cargo build: %v", err)
	}
	out, err := exec.Command("cargo", "metadata", "--format-version", "1", "--no-deps").Output()
	if err != nil {
		return "", fmt.Errorf("cargo metadata: %v", err)
	}
	var meta struct {
		TargetDirectory string `json:"target_directory"`
	}
	if err := json.Unmarshal(out, &meta); err != nil {
		return "", err
	}
	return filepath.Join(meta.TargetDirectory, "debug", "encore-grpc-conformance-server"), nil
}

// makeCerts writes a certificate for localhost and 127.0.0.1, and its key,
// signed by a CA that roots trusts.
func makeCerts(dir string) (certFile, keyFile string, err error) {
	caKey, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return "", "", err
	}
	caTemplate := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "conformance test CA"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(24 * time.Hour),
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
		BasicConstraintsValid: true,
		IsCA:                  true,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, caTemplate, caTemplate, &caKey.PublicKey, caKey)
	if err != nil {
		return "", "", err
	}
	ca, err := x509.ParseCertificate(caDER)
	if err != nil {
		return "", "", err
	}
	roots = x509.NewCertPool()
	roots.AddCert(ca)

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return "", "", err
	}
	template := &x509.Certificate{
		SerialNumber: big.NewInt(2),
		Subject:      pkix.Name{CommonName: "localhost"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(24 * time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     []string{"localhost"},
		IPAddresses:  []net.IP{net.IPv4(127, 0, 0, 1)},
	}
	der, err := x509.CreateCertificate(rand.Reader, template, ca, &key.PublicKey, caKey)
	if err != nil {
		return "", "", err
	}
	keyDER, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		return "", "", err
	}
	certFile = filepath.Join(dir, "cert.pem")
	keyFile = filepath.Join(dir, "key.pem")
	if err := os.WriteFile(certFile, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o600); err != nil {
		return "", "", err
	}
	if err := os.WriteFile(keyFile, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: keyDER}), 0o600); err != nil {
		return "", "", err
	}
	return certFile, keyFile, nil
}

// each runs f against every target, with a grpc-go client of it.
func each(t *testing.T, f func(t *testing.T, tg target, conn *grpc.ClientConn)) {
	t.Helper()
	for _, tg := range targets {
		t.Run(tg.name, func(t *testing.T) {
			t.Parallel()
			creds := insecure.NewCredentials()
			if tg.tls {
				creds = credentials.NewTLS(&tls.Config{RootCAs: roots})
			}
			conn, err := grpc.NewClient("passthrough:///"+tg.addr, grpc.WithTransportCredentials(creds))
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = conn.Close() })
			f(t, tg, conn)
		})
	}
}

func timeout(t *testing.T, d time.Duration) context.Context {
	ctx, cancel := context.WithTimeout(t.Context(), d)
	t.Cleanup(cancel)
	return ctx
}

// rawCall calls method with the bytes of a request, and answers the bytes
// of the answer, neither encoded nor decoded.
func rawCall(ctx context.Context, conn *grpc.ClientConn, method string, req []byte) ([]byte, error) {
	var out rawFrame
	err := conn.Invoke(ctx, method, &rawFrame{req}, &out,
		grpc.ForceCodecV2(grpcCodec{encoding.GetCodecV2("proto")}))
	return out.b, err
}

func TestEchoAnswersTheBytesThatArrived(t *testing.T) {
	// Bytes no encoder writes, so that decoding and encoding them again
	// would change them: fields out of order, a varint longer than it
	// needs to be, a field twice, and a field Values lacks.
	var req []byte
	req = protowire.AppendTag(req, 9, protowire.BytesType)
	req = protowire.AppendString(req, "a")
	req = protowire.AppendTag(req, 7, protowire.VarintType)
	req = append(req, 0x81, 0x80, 0x00)
	req = protowire.AppendTag(req, 9, protowire.BytesType)
	req = protowire.AppendString(req, "b")
	req = protowire.AppendTag(req, 1000, protowire.Fixed32Type)
	req = protowire.AppendFixed32(req, 7)

	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		for _, in := range [][]byte{req, nil, bytes.Repeat([]byte{0x4a, 0x01, 'x'}, 100_000)} {
			got, err := rawCall(timeout(t, 10*time.Second), conn, v1.Conformance_Echo_FullMethodName, in)
			if err != nil {
				t.Fatal(err)
			}
			if !bytes.Equal(got, in) {
				t.Fatalf("Echo answered %d bytes %x, not the %d sent", len(got), trim(got), len(in))
			}
		}
	})
}

func TestEchoAnswersValues(t *testing.T) {
	req := &v1.Values{
		D: 1.5, F: -2.25, I64: 9007199254740993, U64: 18446744073709551615,
		S64: -9007199254740993, X64: 18446744073709551614, I32: -7, B: true,
		S: "héllo ✓", Raw: []byte{0, 0xff, 0x10}, Color: v1.Color_COLOR_GREEN,
		Opt:      proto.Int32(0),
		ByName:   map[string]int64{"a": 1, "b": -2},
		ById:     map[int64]string{-1: "m", 9007199254740993: "big"},
		Choice:   &v1.Values_ChoiceRaw{ChoiceRaw: []byte{}},
		Defaults: &v1.Defaults{Z: proto.Int32(0)},
	}
	large := &v1.Values{S: strings.Repeat("x", 262144)}
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		c := v1.NewConformanceClient(conn)
		for _, in := range []*v1.Values{req, large} {
			got, err := c.Echo(timeout(t, 10*time.Second), in)
			if err != nil {
				t.Fatal(err)
			}
			if !proto.Equal(got, in) {
				t.Fatalf("Echo answered %v", trim([]byte(got.String())))
			}
		}
	})
}

func TestNewerAnswersAValuesOfANewerSchema(t *testing.T) {
	// What README says Newer answers, decoded as this schema decodes it.
	var unknown []byte
	unknown = protowire.AppendTag(unknown, 99, protowire.BytesType)
	unknown = protowire.AppendString(unknown, "added")
	got := new(v1.Values)
	if err := proto.Unmarshal(newer, got); err != nil {
		t.Fatal(err)
	}
	if got.I32 != 1 || got.Color != 7 ||
		got.Packed.GetTypeUrl() != "type.googleapis.com/conformance.v1.Unknown" ||
		!bytes.Equal(got.Packed.GetValue(), []byte{0x0a, 0x01, 'x'}) ||
		!bytes.Equal(got.ProtoReflect().GetUnknown(), unknown) {
		t.Fatalf("newer decodes as %v", got)
	}
	got.ProtoReflect().SetUnknown(nil)
	want := &v1.Values{I32: 1, Color: 7, Packed: got.Packed}
	if !proto.Equal(got, want) {
		t.Fatalf("newer holds more than README says: %v", got)
	}

	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		got, err := rawCall(timeout(t, 10*time.Second), conn, v1.Conformance_Newer_FullMethodName, nil)
		if err != nil {
			t.Fatal(err)
		}
		if !bytes.Equal(got, newer) {
			t.Fatalf("Newer answered %x", got)
		}
	})
}

func TestInspectAnswersWhatTheCallCarried(t *testing.T) {
	plan := base64.RawURLEncoding.EncodeToString([]byte(`"pro"`))
	cases := []struct {
		name string
		md   metadata.MD
		want *v1.Seen
	}{
		{"nothing", nil, &v1.Seen{}},
		{"everything", metadata.Pairs(
			"traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
			"x-encore-meta-ctx-plan", plan,
			"x-conformance", "yes",
		), &v1.Seen{Traceparent: true, Plan: "pro", Header: "yes"}},
		// Padded, which a field never is.
		{"padded", metadata.Pairs("x-encore-meta-ctx-plan", base64.URLEncoding.EncodeToString([]byte(`"pro"`))),
			&v1.Seen{Plan: `not base64url "InBybyI="`}},
		{"not a string", metadata.Pairs("x-encore-meta-ctx-plan", base64.RawURLEncoding.EncodeToString([]byte(`1`))),
			&v1.Seen{Plan: `not a JSON string "1"`}},
	}
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		c := v1.NewConformanceClient(conn)
		for _, tc := range cases {
			ctx := metadata.NewOutgoingContext(timeout(t, 10*time.Second), tc.md)
			got, err := c.Inspect(ctx, &emptypb.Empty{})
			if err != nil {
				t.Fatal(err)
			}
			if !proto.Equal(got, tc.want) {
				t.Errorf("%s: Inspect answered %v, not %v", tc.name, got, tc.want)
			}
		}
	})
}

func TestFailFailsWithTheStatusAskedFor(t *testing.T) {
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		c := v1.NewConformanceClient(conn)
		_, err := c.Fail(timeout(t, 10*time.Second), &v1.FailRequest{Code: 5, Message: "nope", Reason: "why"})
		st := status.Convert(err)
		if st.Code() != codes.NotFound || st.Message() != "nope" {
			t.Fatalf("Fail failed with %v", err)
		}
		details := st.Proto().GetDetails()
		if len(details) != 1 {
			t.Fatalf("Fail's status has the details %v", details)
		}
		detail := new(v1.Detail)
		if details[0].GetTypeUrl() != "type.googleapis.com/conformance.v1.Detail" ||
			anypb.UnmarshalTo(details[0], detail, proto.UnmarshalOptions{}) != nil ||
			detail.Reason != "why" {
			t.Fatalf("Fail's status has the detail %v", details[0])
		}

		_, err = c.Fail(timeout(t, 10*time.Second), &v1.FailRequest{Code: 7, Message: "no reason"})
		st = status.Convert(err)
		if st.Code() != codes.PermissionDenied || st.Message() != "no reason" || len(st.Proto().GetDetails()) != 0 {
			t.Fatalf("Fail without a reason failed with %v %v", err, st.Proto().GetDetails())
		}
	})
}

func TestStallAnswersLate(t *testing.T) {
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		c := v1.NewConformanceClient(conn)
		began := time.Now()
		_, err := c.Stall(timeout(t, 300*time.Millisecond), &v1.StallRequest{StallMs: 3000})
		if status.Code(err) != codes.DeadlineExceeded {
			t.Fatalf("Stall past its deadline answered %v", err)
		}
		if took := time.Since(began); took > 2*time.Second {
			t.Fatalf("Stall past its deadline took %v", took)
		}

		began = time.Now()
		if _, err := c.Stall(timeout(t, 10*time.Second), &v1.StallRequest{StallMs: 200}); err != nil {
			t.Fatal(err)
		}
		if took := time.Since(began); took < 200*time.Millisecond {
			t.Fatalf("Stall answered after %v, before its 200ms", took)
		}
	})
}

// recvAll receives the n of each item of a stream, and its end: "end", or
// its error's code; and the error.
func recvAll(stream grpc.ServerStreamingClient[v1.Item]) ([]string, error) {
	var got []string
	for {
		item, err := stream.Recv()
		if errors.Is(err, io.EOF) {
			return append(got, "end"), nil
		} else if err != nil {
			return append(got, status.Code(err).String()), err
		}
		got = append(got, fmt.Sprint(item.N))
	}
}

func TestCountStreamsItems(t *testing.T) {
	cases := []struct {
		name    string
		req     *v1.CountRequest
		timeout time.Duration
		want    string
	}{
		{"count", &v1.CountRequest{N: 3}, 10 * time.Second, "1 2 3 end"},
		{"count.fail", &v1.CountRequest{N: 2, FailCode: 7}, 10 * time.Second, "1 2 PermissionDenied"},
		// Item 1 arrives before the deadline only if it is sent as it is
		// made, rather than with the next.
		{"count.stall", &v1.CountRequest{N: 3, StallMs: 3000}, 500 * time.Millisecond, "1 DeadlineExceeded"},
	}
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		c := v1.NewConformanceClient(conn)
		for _, tc := range cases {
			began := time.Now()
			stream, err := c.Count(timeout(t, tc.timeout), tc.req)
			if err != nil {
				t.Fatal(err)
			}
			items, err := recvAll(stream)
			if got := strings.Join(items, " "); got != tc.want {
				t.Errorf("%s: got %s, not %s", tc.name, got, tc.want)
			}
			if tc.req.FailCode != 0 && status.Convert(err).Message() != "count failed" {
				t.Errorf("%s failed with %v", tc.name, err)
			}
			if took := time.Since(began); took > 2*time.Second {
				t.Errorf("%s took %v", tc.name, took)
			}
		}
	})
}

func TestSumAnswersTheSum(t *testing.T) {
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		stream, err := v1.NewConformanceClient(conn).Sum(timeout(t, 10*time.Second))
		if err != nil {
			t.Fatal(err)
		}
		for n := range int64(4) {
			if err := stream.Send(&v1.Item{N: n + 1}); err != nil {
				t.Fatal(err)
			}
		}
		got, err := stream.CloseAndRecv()
		if err != nil {
			t.Fatal(err)
		}
		if got.N != 10 {
			t.Fatalf("Sum answered %d", got.N)
		}
	})
}

func TestChatAnswersEachRequestBeforeTheNext(t *testing.T) {
	each(t, func(t *testing.T, _ target, conn *grpc.ClientConn) {
		// A server that read on before answering would leave each Recv
		// waiting until the deadline.
		stream, err := v1.NewConformanceClient(conn).Chat(timeout(t, 5*time.Second))
		if err != nil {
			t.Fatal(err)
		}
		for n := int64(1); n <= 3; n++ {
			if err := stream.Send(&v1.Item{N: n}); err != nil {
				t.Fatal(err)
			}
			got, err := stream.Recv()
			if err != nil {
				t.Fatal(err)
			}
			if got.N != 2*n {
				t.Fatalf("Chat answered %d to %d", got.N, n)
			}
		}
		if err := stream.CloseSend(); err != nil {
			t.Fatal(err)
		}
		if _, err := stream.Recv(); !errors.Is(err, io.EOF) {
			t.Fatalf("Chat ended with %v", err)
		}
	})
}

// The answers' compression is checked with plain HTTP/2 requests: grpc-go's
// client decompresses without telling, and asks for gzip whenever it is
// registered, as it is in this binary.

// httpClient is a plain HTTP/2 client of tg.
func httpClient(tg target) (*http.Client, string) {
	tr := &http.Transport{DisableCompression: true, Protocols: new(http.Protocols)}
	if tg.tls {
		tr.Protocols.SetHTTP2(true)
		tr.TLSClientConfig = &tls.Config{RootCAs: roots}
		return &http.Client{Transport: tr}, "https://" + tg.addr
	}
	tr.Protocols.SetUnencryptedHTTP2(true)
	return &http.Client{Transport: tr}, "http://" + tg.addr
}

// frame is a gRPC message as it travels.
type frame struct {
	compressed bool
	msg        []byte
}

// post calls method with the message req, accepting gzip if gzip is set,
// and answers the response's grpc-encoding, its frames, decompressed, and
// its grpc-status.
func post(t *testing.T, tg target, method string, req []byte, gzip bool) (string, []frame, string) {
	t.Helper()
	client, base := httpClient(tg)
	body := append(binary.BigEndian.AppendUint32([]byte{0}, uint32(len(req))), req...)
	r, err := http.NewRequestWithContext(timeout(t, 10*time.Second), http.MethodPost, base+method, bytes.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	r.Header.Set("content-type", "application/grpc")
	r.Header.Set("te", "trailers")
	if gzip {
		r.Header.Set("grpc-accept-encoding", "gzip")
	}
	resp, err := client.Do(r)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	var frames []frame
	for len(data) > 0 {
		if len(data) < 5 || len(data) < 5+int(binary.BigEndian.Uint32(data[1:5])) {
			t.Fatalf("the answer ends within a frame: %x", data)
		}
		n := int(binary.BigEndian.Uint32(data[1:5]))
		f := frame{data[0] == 1, data[5 : 5+n]}
		if f.compressed {
			f.msg = gunzip(t, f.msg)
		}
		frames = append(frames, f)
		data = data[5+n:]
	}
	grpcStatus := resp.Trailer.Get("grpc-status")
	if grpcStatus == "" {
		grpcStatus = resp.Header.Get("grpc-status")
	}
	return resp.Header.Get("grpc-encoding"), frames, grpcStatus
}

func gunzip(t *testing.T, b []byte) []byte {
	t.Helper()
	r, err := gzip.NewReader(bytes.NewReader(b))
	if err != nil {
		t.Fatalf("a frame flagged compressed is not gzip: %v", err)
	}
	out, err := io.ReadAll(r)
	if err != nil {
		t.Fatalf("a frame flagged compressed is not gzip: %v", err)
	}
	return out
}

func TestAnswersAreGzippedWhenAccepted(t *testing.T) {
	msg := []byte{0x4a, 0x03, 'a', 'b', 'c'}
	count, err := proto.Marshal(&v1.CountRequest{N: 3})
	if err != nil {
		t.Fatal(err)
	}
	for _, tg := range targets {
		t.Run(tg.name, func(t *testing.T) {
			t.Parallel()
			for _, accept := range []bool{false, true} {
				for _, c := range []struct {
					method string
					req    []byte
					want   int
				}{
					{v1.Conformance_Echo_FullMethodName, msg, 1},
					{v1.Conformance_Count_FullMethodName, count, 3},
				} {
					enc, frames, st := post(t, tg, c.method, c.req, accept)
					if st != "0" || len(frames) != c.want {
						t.Fatalf("%s answered %d frames, with grpc-status %q", c.method, len(frames), st)
					}
					if accept && enc != "gzip" {
						t.Errorf("%s accepting gzip answered with grpc-encoding %q", c.method, enc)
					}
					for _, f := range frames {
						if f.compressed != accept {
							t.Errorf("%s accepting gzip %v answered a frame compressed %v", c.method, accept, f.compressed)
						}
					}
					if c.method == v1.Conformance_Echo_FullMethodName && !bytes.Equal(frames[0].msg, msg) {
						t.Errorf("Echo answered %x", frames[0].msg)
					}
				}
			}
		})
	}
}

// trim shortens what a failure prints.
func trim(b []byte) []byte {
	if len(b) > 64 {
		return b[:64]
	}
	return b
}

func TestStallSendsNothingBeforeItAnswers(t *testing.T) {
	req, err := proto.Marshal(&v1.StallRequest{StallMs: 200})
	if err != nil {
		t.Fatal(err)
	}
	for _, tg := range targets {
		t.Run(tg.name, func(t *testing.T) {
			t.Parallel()
			client, base := httpClient(tg)
			body := append(binary.BigEndian.AppendUint32([]byte{0}, uint32(len(req))), req...)
			r, err := http.NewRequestWithContext(timeout(t, 10*time.Second), http.MethodPost,
				base+v1.Conformance_Stall_FullMethodName, bytes.NewReader(body))
			if err != nil {
				t.Fatal(err)
			}
			r.Header.Set("content-type", "application/grpc")
			r.Header.Set("te", "trailers")
			began := time.Now()
			// Do answers once the response's headers arrive.
			resp, err := client.Do(r)
			if err != nil {
				t.Fatal(err)
			}
			defer resp.Body.Close()
			if took := time.Since(began); took < 200*time.Millisecond {
				t.Fatalf("Stall sent its headers after %v, before its 200ms", took)
			}
		})
	}
}
