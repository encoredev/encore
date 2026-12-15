package env_test

import (
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/internal/svclookup"
	"sdk.encore.dev/v2/internal/testruntime"
)

// obj is a message of the runtime config, written as JSON.
type obj = testruntime.Object

var deployedAt = time.Date(2026, 8, 11, 9, 30, 0, 0, time.UTC)

// Marks the re-executed child in TestMetaWithoutEncore.
const noConfigChildEnv = "ENCORE_META_NO_CONFIG_CHILD"

// TestMain installs a runtime config in the environment before any test can
// trigger env.AppMeta(), which lazily boots the Rust core from it. The core —
// not this package — is what turns the config into metadata, so the assertions
// below run against the real C ABI round trip rather than a Go-side stub.
func TestMain(m *testing.M) {
	// TestMetaWithoutEncore re-runs this binary to check the unconfigured path.
	// Leave that child's environment alone.
	if os.Getenv(noConfigChildEnv) == "1" {
		os.Exit(m.Run())
	}

	encoded := testruntime.Set(obj{
		"environment": obj{
			"app_id": "app-id-opaque", "app_slug": "my-app", "env_id": "env-1", "env_name": "staging",
			"env_type": "development", "cloud": "gcp",
		},
		"deployment": obj{
			"deploy_id":   "deploy-1",
			"deployed_at": deployedAt.Format(time.RFC3339Nano),
			"revision":    "abc123",
			"service_discovery": obj{"services": obj{
				"users":  obj{"base_url": "http://users.internal:8080/api/"},
				"orders": obj{"base_url": "https://reader@orders.internal/api/"},
			}},
			"hosted_services": []obj{{"name": "orders"}, {"name": "users"}},
		},
		"infra": obj{"resources": obj{
			"gateways": []obj{
				{"rid": "gw:api", "encore_name": "api", "origins": []string{"https://api.example.com", "*"}},
				{"rid": "gw:admin", "encore_name": "admin", "origins": []string{"https://admin.example.com"}},
			},
			"frontends": []obj{
				{"rid": "fe:web", "encore_name": "web", "origins": []string{"https://example.com", "https://*.example.com"}},
			},
		}},
	})
	// testruntime.Set puts it in the process environment, which the core reads
	// when it boots (later, on first use). encoreenv snapshots ENCORE_* at
	// package init — already past by the time TestMain runs — so the Go side
	// has to be told directly.
	encoreenv.Set("ENCORE_RUNTIME_CONFIG", encoded)

	os.Exit(m.Run())
}

func TestAppMeta(t *testing.T) {
	md := env.AppMeta()
	if md == nil {
		t.Fatal("AppMeta() returned nil")
	}

	// AppID is the slug, not the platform's opaque app id.
	if md.AppID != "my-app" {
		t.Errorf("AppID = %q, want %q", md.AppID, "my-app")
	}

	if md.Environment.Name != "staging" {
		t.Errorf("Environment.Name = %q, want %q", md.Environment.Name, "staging")
	}
	if md.Environment.Type != env.EnvDevelopment {
		t.Errorf("Environment.Type = %q, want %q", md.Environment.Type, env.EnvDevelopment)
	}
	if md.Environment.Cloud != env.CloudGCP {
		t.Errorf("Environment.Cloud = %q, want %q", md.Environment.Cloud, env.CloudGCP)
	}

	if md.Build.Revision != "abc123" {
		t.Errorf("Build.Revision = %q, want %q", md.Build.Revision, "abc123")
	}

	if md.Deploy.ID != "deploy-1" {
		t.Errorf("Deploy.ID = %q, want %q", md.Deploy.ID, "deploy-1")
	}
	if !md.Deploy.Time.Equal(deployedAt) {
		t.Errorf("Deploy.Time = %v, want %v", md.Deploy.Time, deployedAt)
	}
	if len(md.Deploy.HostedServices) != 2 {
		t.Errorf("Deploy.HostedServices = %v, want 2 entries", md.Deploy.HostedServices)
	}
	// No Worker: a process of no one service runs none.
	if md.Deploy.Worker != "" {
		t.Errorf("Deploy.Worker = %q, want none", md.Deploy.Worker)
	}
}

// An app can declare several gateways, so each is looked up by its own name.
func TestGateway(t *testing.T) {
	for name, wantURL := range map[string]string{
		"api":   "https://api.example.com",
		"admin": "https://admin.example.com",
	} {
		gw := env.Gateway(name)
		if gw.Name != name {
			t.Errorf("gateway %q: Name = %q", name, gw.Name)
		}
		if got := gw.URL.String(); got != wantURL {
			t.Errorf("gateway %q: URL = %q, want %q", name, got, wantURL)
		}
		// The URL is parsed, not merely carried as a string.
		if gw.URL.Scheme != "https" {
			t.Errorf("gateway %q: Scheme = %q, want https", name, gw.URL.Scheme)
		}
		if len(gw.Origins) == 0 || gw.Origins[0] != wantURL {
			t.Errorf("gateway %q: Origins = %v, want %q first", name, gw.Origins, wantURL)
		}
	}
	if got := env.Gateway("api").Origins; len(got) != 2 || got[1] != "*" {
		t.Errorf("gateway api: Origins = %v, want its URL and *", got)
	}
	if env.Gateway("api") != env.Gateway("api") {
		t.Error("Gateway() returned different pointers across calls")
	}
	if msg := panicOf(func() { env.Gateway("a_pi") }); !strings.Contains(msg, "no gateway of that name") {
		t.Errorf(`Gateway("a_pi") panicked with %q, want an unknown gateway`, msg)
	}
}

func TestFrontend(t *testing.T) {
	fe := env.Frontend("web")
	if fe.Name != "web" || fe.URL.String() != "https://example.com" {
		t.Errorf("web = %+v", fe)
	}
	if len(fe.Origins) != 2 || fe.Origins[1] != "https://*.example.com" {
		t.Errorf("web: Origins = %v", fe.Origins)
	}
	for _, name := range []string{"missing", "we-b"} {
		if panicOf(func() { env.Frontend(name) }) == "" {
			t.Errorf("Frontend(%q) did not panic", name)
		}
	}
}

func panicOf(f func()) (msg string) {
	defer func() {
		if r := recover(); r != nil {
			msg, _ = r.(string)
			if msg == "" {
				msg = "panicked"
			}
		}
	}()
	f()
	return ""
}

// AppMeta() caches: repeated calls hand back the same value rather than re-crossing
// the FFI boundary.
func TestAppMetaIsCached(t *testing.T) {
	if env.AppMeta() != env.AppMeta() {
		t.Error("AppMeta() returned different pointers across calls")
	}
}

// Outside an Encore process there is no configuration to report. AppMeta() must
// still answer — booting the core to find out would be fatal, and calling AppMeta()
// from a plain `go test` is not an error.
//
// Runs in a subprocess: the core is a process-wide singleton already initialized
// by the tests above, so the environment can only be cleared in a fresh process.
func TestMetaWithoutEncore(t *testing.T) {
	if os.Getenv(noConfigChildEnv) == "1" {
		md := env.AppMeta()
		if md == nil {
			t.Fatal("AppMeta() returned nil")
		}
		if md.AppID != "" {
			t.Errorf("AppID = %q, want empty", md.AppID)
		}
		if msg := panicOf(func() { env.Gateway("api") }); !strings.Contains(msg, "no gateway of that name") {
			t.Errorf(`Gateway("api") panicked with %q, want no gateway`, msg)
		}
		return
	}

	cmd := exec.Command(os.Args[0], "-test.run=TestMetaWithoutEncore", "-test.v")
	// A clean environment: no ENCORE_* variables at all, so appconf sees nothing
	// and the core is never booted.
	cmd.Env = []string{
		noConfigChildEnv + "=1",
		"PATH=" + os.Getenv("PATH"),
		"HOME=" + os.Getenv("HOME"),
	}
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("subprocess failed: %v\n%s", err, out)
	}
}

func TestServiceURLIsIndependent(t *testing.T) {
	svc := env.Service("orders")
	if !svclookup.IsService(svc.URL) {
		t.Fatal("service origin was not registered")
	}
	svc.Name = "changed"
	svc.URL.Host = "external.example"
	svc.URL.Path = "/changed"
	*svc.URL.User = *url.User("changed")

	again := env.Service("orders")
	if again.Name != "orders" || again.URL.String() != "https://reader@orders.internal/api" {
		t.Errorf("Service returned %q at %v after mutating a previous result", again.Name, again.URL)
	}
	if svclookup.IsService(svc.URL) {
		t.Error("changing the returned URL registered an external origin")
	}
}

func BenchmarkService(b *testing.B) {
	env.Service("users")
	for b.Loop() {
		env.Service("users")
	}
}

func BenchmarkServiceParallel(b *testing.B) {
	env.Service("users")
	b.ResetTimer()
	b.RunParallel(func(pb *testing.PB) {
		for pb.Next() {
			env.Service("users")
		}
	})
}

func BenchmarkServiceRequest(b *testing.B) {
	ctx := b.Context()
	env.Service("users")
	for b.Loop() {
		_, err := http.NewRequestWithContext(ctx, http.MethodGet, env.Service("users").URL.JoinPath("users", "42").String(), nil)
		if err != nil {
			b.Fatal(err)
		}
	}
}
