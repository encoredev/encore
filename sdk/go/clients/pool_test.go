package clients

import (
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	"sdk.encore.dev/v2/internal/svclookup"
)

func TestServiceClientReusesBurstConnections(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Peer", r.RemoteAddr)
		io.WriteString(w, "ok")
	}))
	defer srv.Close()

	prev := svclookup.Resolve
	svclookup.Resolve = func(string) (string, bool, error) { return srv.URL, true, nil }
	defer func() { svclookup.Resolve = prev }()
	client := NewServiceClient("billing")
	defer client.HTTPClient().CloseIdleConnections()

	// Hold each HTTP/1.1 response open to force one connection per call
	// without relying on concurrent request scheduling.
	const width = http.DefaultMaxIdleConnsPerHost + 2
	peers := make(map[string]bool)
	burst := func() {
		var bodies []io.ReadCloser
		for range width {
			resp, err := client.Get(t.Context(), "/invoices")
			if err != nil {
				t.Fatal(err)
			}
			peers[resp.Header.Get("Peer")] = true
			bodies = append(bodies, resp.Body)
		}
		for _, body := range bodies {
			_, err := io.Copy(io.Discard, body)
			body.Close()
			if err != nil {
				t.Fatal(err)
			}
		}
	}
	burst()
	burst()
	if len(peers) != width {
		t.Fatalf("two bursts used %d connections, want %d", len(peers), width)
	}
	client.HTTPClient().CloseIdleConnections()
	burst()
	if len(peers) != 2*width {
		t.Fatalf("after CloseIdleConnections used %d connections, want %d", len(peers), 2*width)
	}
}

func TestServicePool(t *testing.T) {
	base := &http.Transport{MaxIdleConns: 20}
	pool := servicePool(base).(lazyPool)
	base.MaxIdleConns = 30 // configured before first use
	got := pool()
	if got == base || base.MaxIdleConnsPerHost != 0 || got.MaxIdleConnsPerHost != 30 || got.MaxIdleConns != 30 || pool() != got {
		t.Fatal("expected a single independent pool with the configured idle limit")
	}
	for _, explicit := range []*http.Transport{
		{MaxIdleConns: 100, MaxIdleConnsPerHost: 4},
		{MaxIdleConns: 100, MaxConnsPerHost: 5},
		{},
	} {
		if servicePool(explicit).(lazyPool)() != explicit {
			t.Errorf("replaced explicitly configured transport %+v", explicit)
		}
	}
	custom := http.NewFileTransport(http.Dir("."))
	if servicePool(custom) != custom {
		t.Error("replaced custom RoundTripper")
	}
}
