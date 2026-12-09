package main

import (
	"archive/tar"
	"archive/zip"
	"compress/gzip"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

// emptyArchive is a static archive without members, which checkArchive
// accepts.
const emptyArchive = "!<arch>\n"

// writeFiles writes files, by slash-separated path, under dir.
func writeFiles(t *testing.T, dir string, files map[string]string) {
	t.Helper()
	for name, data := range files {
		path := filepath.Join(dir, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(data), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

// testRepo is a repository with the SDK, one platform's runtime module and the
// API framework.
func testRepo(t *testing.T) string {
	t.Helper()
	repo := t.TempDir()
	writeFiles(t, repo, map[string]string{
		"LICENSE": "Mozilla Public License, version 2.0\n",
		"sdk/go/go.mod": "module sdk.encore.dev/v2\n\ngo 1.27\n\n" +
			"require sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0\n\n" +
			"replace sdk.encore.dev/runtime/linux-amd64/v2 => ./runtime/linux-amd64\n",
		"sdk/go/encore.go":                        "package encore\n",
		"sdk/go/appruntime/infrasdk/sdkcore/x.go": "package sdkcore\n",
		// What a checkout's build-go-runtime leaves, which is never published.
		"sdk/go/appruntime/infrasdk/sdkcore/lib/libencore_sdk_core.dylib": "dylib",
		"sdk/go/runtime/linux-amd64/go.mod":                               "module sdk.encore.dev/runtime/linux-amd64/v2\n\ngo 1.27\n",
		"sdk/go/runtime/linux-amd64/link.go":                              "package runtime\n",
		"sdk/go-api/go.mod": "module framework.encore.dev/v2\n\ngo 1.27\n\n" +
			"require sdk.encore.dev/v2 v2.0.0\n",
		"sdk/go-api/api.go": "package api\n",
	})
	return repo
}

// writeComponent writes runtime/go/<platform>.tar.gz under dir, holding files
// as a release build's component does, under "./".
func writeComponent(t *testing.T, dir, platform string, files map[string]string) {
	t.Helper()
	path := filepath.Join(dir, "runtime", "go", platform+".tar.gz")
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	gz := gzip.NewWriter(f)
	tw := tar.NewWriter(gz)
	names := make([]string, 0, len(files))
	for name := range files {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		data := files[name]
		if err := tw.WriteHeader(&tar.Header{Name: "./" + name, Mode: 0o644, Size: int64(len(data)), Typeflag: tar.TypeReg}); err != nil {
			t.Fatal(err)
		}
		if _, err := tw.Write([]byte(data)); err != nil {
			t.Fatal(err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gz.Close(); err != nil {
		t.Fatal(err)
	}
}

// zipFiles lists the files of the module zip at path, without the
// "<module>@<version>/" prefix, with their contents.
func zipFiles(t *testing.T, path string) map[string]string {
	t.Helper()
	r, err := zip.OpenReader(path)
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	files := map[string]string{}
	for _, f := range r.File {
		rc, err := f.Open()
		if err != nil {
			t.Fatal(err)
		}
		data, err := io.ReadAll(rc)
		rc.Close()
		if err != nil {
			t.Fatal(err)
		}
		// "<module>@<version>/<name>": the module's path has slashes of its
		// own, the version none.
		_, rest, _ := strings.Cut(f.Name, "@")
		_, name, _ := strings.Cut(rest, "/")
		files[name] = string(data)
	}
	return files
}

func TestPublishesFromComponents(t *testing.T) {
	repo := testRepo(t)
	components := t.TempDir()
	writeComponent(t, components, "linux-amd64", map[string]string{
		"go.mod": "module sdk.encore.dev/v2\n",
		"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core.a":         "the plain archive",
		"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core_gateway.a": emptyArchive,
		"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core.so":        "so",
		"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h":        "// header\n",
	})
	out := t.TempDir()
	if err := run(repo, "v2.1.3", out, components, true); err != nil {
		t.Fatal(err)
	}

	// Every module gets the repository's LICENSE.
	for _, module := range []string{"sdk.encore.dev/v2", "sdk.encore.dev/runtime/linux-amd64/v2", "framework.encore.dev/v2"} {
		files := zipFiles(t, filepath.Join(out, filepath.FromSlash(module), "@v", "v2.1.3.zip"))
		if !strings.HasPrefix(files["LICENSE"], "Mozilla Public License") {
			t.Errorf("%s: LICENSE = %q", module, files["LICENSE"])
		}
	}

	// The runtime module holds the component's gateway archive, and not its
	// plain one.
	core := zipFiles(t, filepath.Join(out, "sdk.encore.dev/runtime/linux-amd64/v2/@v/v2.1.3.zip"))
	if core["libencore_sdk_core_gateway.a"] != emptyArchive {
		t.Errorf("runtime module's archive = %q", core["libencore_sdk_core_gateway.a"])
	}
	if _, ok := core["libencore_sdk_core.a"]; ok {
		t.Error("runtime module holds the plain archive")
	}

	// The SDK holds the component's header, and none of the checkout's
	// staged libraries.
	sdk := zipFiles(t, filepath.Join(out, "sdk.encore.dev/v2/@v/v2.1.3.zip"))
	if sdk["appruntime/infrasdk/sdkcore/include/encore_sdk_core.h"] != "// header\n" {
		t.Errorf("SDK's header = %q", sdk["appruntime/infrasdk/sdkcore/include/encore_sdk_core.h"])
	}
	for name := range sdk {
		if strings.HasPrefix(name, "appruntime/infrasdk/sdkcore/lib/") || strings.HasPrefix(name, "core/") {
			t.Errorf("SDK zip holds %s", name)
		}
	}

	// Requirements on our modules are at the version published, and their
	// replacements are gone.
	mod, err := os.ReadFile(filepath.Join(out, "sdk.encore.dev/v2/@v/v2.1.3.mod"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(mod), "sdk.encore.dev/runtime/linux-amd64/v2 v2.1.3") || strings.Contains(string(mod), "replace") {
		t.Errorf("SDK go.mod:\n%s", mod)
	}
	if sdk["go.mod"] != string(mod) {
		t.Errorf("the zip's go.mod differs from the .mod file")
	}
	api, err := os.ReadFile(filepath.Join(out, "framework.encore.dev/v2/@v/v2.1.3.mod"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(api), "sdk.encore.dev/v2 v2.1.3") {
		t.Errorf("API go.mod:\n%s", api)
	}
	list, err := os.ReadFile(filepath.Join(out, "sdk.encore.dev/v2/@v/list"))
	if err != nil {
		t.Fatal(err)
	}
	if string(list) != "v2.1.3\n" {
		t.Errorf("list = %q", list)
	}
}

func TestRefusesWhatABuildWouldNot(t *testing.T) {
	header := map[string]string{"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h": "// header\n"}
	for _, tc := range []struct {
		name       string
		components map[string]map[string]string
		version    string
		want       string
	}{
		{
			name:       "a missing archive",
			components: map[string]map[string]string{"linux-amd64": header},
			version:    "v2.1.3",
			want:       "no archive for linux-amd64",
		},
		{
			name: "an archive for a platform without a module",
			components: map[string]map[string]string{"linux-arm64": {
				"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core_gateway.a": emptyArchive,
				"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h":        "// header\n",
			}},
			version: "v2.1.3",
			want:    `a component for "linux-arm64", which sdk/go/runtime has no module for`,
		},
		{
			name: "a component whose name isn't a platform",
			components: map[string]map[string]string{"..": {
				"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core_gateway.a": emptyArchive,
				"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h":        "// header\n",
			}},
			version: "v2.1.3",
			want:    `a component for "..", which sdk/go/runtime has no module for`,
		},
		{
			// The module links the gateway variant, which a component
			// without one can't give it.
			name: "only the plain archive",
			components: map[string]map[string]string{"linux-amd64": {
				"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core.a":  emptyArchive,
				"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h": "// header\n",
			}},
			version: "v2.1.3",
			want:    "no archive for linux-amd64",
		},
		{
			name: "headers that differ between platforms",
			components: map[string]map[string]string{
				"linux-amd64": {
					"appruntime/infrasdk/sdkcore/lib/libencore_sdk_core_gateway.a": emptyArchive,
					"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h":        "// one\n",
				},
				"windows-amd64": {"appruntime/infrasdk/sdkcore/include/encore_sdk_core.h": "// other\n"},
			},
			version: "v2.1.3",
			want:    "differ",
		},
		{
			name:       "a version that isn't canonical",
			components: map[string]map[string]string{"linux-amd64": header},
			version:    "v1.2",
			want:       "no canonical module version",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			repo := testRepo(t)
			components := t.TempDir()
			for platform, files := range tc.components {
				writeComponent(t, components, platform, files)
			}
			err := run(repo, tc.version, t.TempDir(), components, true)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want an error containing %q", err, tc.want)
			}
		})
	}
}

func TestAModuleKeepsALicenseOfItsOwn(t *testing.T) {
	repo := testRepo(t)
	writeFiles(t, repo, map[string]string{
		"sdk/go-api/LICENSE": "its own\n",
		"sdk/go/runtime/linux-amd64/libencore_sdk_core_gateway.a":      emptyArchive,
		"sdk/go/appruntime/infrasdk/sdkcore/include/encore_sdk_core.h": "// header\n",
	})
	out := t.TempDir()
	if err := run(repo, "v2.1.3", out, "", true); err != nil {
		t.Fatal(err)
	}
	api := zipFiles(t, filepath.Join(out, "framework.encore.dev/v2/@v/v2.1.3.zip"))
	if api["LICENSE"] != "its own\n" {
		t.Errorf("LICENSE = %q", api["LICENSE"])
	}
}
