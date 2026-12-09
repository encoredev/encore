// Command server is the suite's reference server in Go: the Conformance
// service served with grpc-go or with connect-go, as the README's "The
// servers" describes it.
//
//	server --stack grpc-go|connect-go --listen 127.0.0.1:0 [--cert FILE --key FILE]
//
// It serves h2c, or TLS with ALPN h2 when given a certificate, and prints
// "listening <host:port>" on stdout once it does, the port being the one it
// got when asked for 0.
package main

import (
	"crypto/tls"
	"flag"
	"fmt"
	"net"
	"net/http"
	"os"
)

func main() {
	stack := flag.String("stack", "", "what serves: grpc-go or connect-go")
	listen := flag.String("listen", "127.0.0.1:0", "the address to listen at")
	certFile := flag.String("cert", "", "a PEM certificate to serve TLS with")
	keyFile := flag.String("key", "", "the PEM key of --cert")
	flag.Parse()
	if err := run(*stack, *listen, *certFile, *keyFile); err != nil {
		fmt.Fprintln(os.Stderr, "server:", err)
		os.Exit(1)
	}
}

func run(stack, listen, certFile, keyFile string) error {
	if (certFile == "") != (keyFile == "") {
		return fmt.Errorf("--cert and --key go together")
	}
	var tlsConfig *tls.Config
	if certFile != "" {
		cert, err := tls.LoadX509KeyPair(certFile, keyFile)
		if err != nil {
			return err
		}
		tlsConfig = &tls.Config{Certificates: []tls.Certificate{cert}}
	}

	var serve func(net.Listener) error
	switch stack {
	case "grpc-go":
		serve = newGRPCServer(tlsConfig).Serve
	case "connect-go":
		srv := &http.Server{Handler: newConnectHandler(), TLSConfig: tlsConfig}
		// HTTP/1.1 as well, for the Connect protocol, which connect-go
		// also speaks; HTTP/2 over TLS through ALPN, else with prior
		// knowledge.
		srv.Protocols = new(http.Protocols)
		srv.Protocols.SetHTTP1(true)
		if tlsConfig != nil {
			srv.Protocols.SetHTTP2(true)
			serve = func(ln net.Listener) error { return srv.ServeTLS(ln, "", "") }
		} else {
			srv.Protocols.SetUnencryptedHTTP2(true)
			serve = srv.Serve
		}
	default:
		return fmt.Errorf("--stack is grpc-go or connect-go, not %q", stack)
	}

	ln, err := net.Listen("tcp", listen)
	if err != nil {
		return err
	}
	// Connections made from now on wait in the listener's backlog until
	// served, so the address can be used as soon as it is printed.
	fmt.Printf("listening %s\n", ln.Addr())
	return serve(ln)
}
