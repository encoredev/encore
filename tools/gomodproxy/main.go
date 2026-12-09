// Command gomodproxy publishes the Go SDK's modules at one version into a
// directory laid out as a Go module proxy (the GOPROXY protocol, which a
// `file://` GOPROXY or any static file server serves): sdk.encore.dev/v2,
// framework.encore.dev/v2, and sdk.encore.dev/runtime/<platform>/v2 for each
// platform, the last holding the SDK core's static archive. Their paths end
// in /v2 as the version, the CLI's, is v2.x.
//
// A published module is what a build downloads, so it is built from the tree
// and the build's outputs rather than from a VCS tag: the SDK's C header and
// the archives are build outputs, which the repository doesn't hold. They come
// from the checkout, where `cargo xtask build-go-runtime` stages
// the host's, or with -components from what a release build writes for them,
// one per platform: dist.yml's go-module-<platform> artifacts (a release's
// runtime/go component no longer holds the static archive; one from before
// that, which does, is read the same way). Every requirement of one of these modules on
// another is set to the version published, the replacements that point them
// at this repository's directories are dropped, and each module gets the
// repository's LICENSE: the module mirror keeps only a temporary copy of a
// module without a license it detects, and pkg.go.dev shows no docs for it.
//
//	go run ./tools/gomodproxy -version v2.0.0-beta.11 -out ./proxy
//	go run ./tools/gomodproxy -version v2.0.0-beta.11 -out ./proxy \
//	    -components ./components -require-archives
//
// golang.org/x/mod/zip writes the zips, so a module that breaks the go
// command's limits (500 MiB a module, extracted or not) fails here rather
// than in a user's build.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"io/fs"
	"log"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"golang.org/x/mod/modfile"
	"golang.org/x/mod/module"
	"golang.org/x/mod/semver"
	"golang.org/x/mod/zip"
)

func main() {
	repo := flag.String("repo", ".", "the repository's root")
	version := flag.String("version", "", "the version to publish, e.g. v2.0.0-beta.11")
	out := flag.String("out", "", "the module proxy directory to publish into")
	components := flag.String("components", "",
		"a directory holding runtime/go/<platform>.tar.gz, as a release build writes them (its "+
			"go-module-<platform> artifacts), to take the archives and the C header from instead of the checkout")
	requireArchives := flag.Bool("require-archives", false,
		"fail when a platform's archive is missing, rather than publishing its module without one")
	flag.Parse()
	if *version == "" || *out == "" {
		log.Fatal("gomodproxy: -version and -out are required")
	}
	if err := run(*repo, *version, *out, *components, *requireArchives); err != nil {
		log.Fatalf("gomodproxy: %v", err)
	}
}

func run(repo, version, out, components string, requireArchives bool) error {
	if !semver.IsValid(version) || semver.Canonical(version) != version {
		return fmt.Errorf("%q is no canonical module version", version)
	}
	license := filepath.Join(repo, "LICENSE")
	if _, err := os.Stat(license); err != nil {
		return fmt.Errorf("the repository's LICENSE, which every module is published with: %w", err)
	}
	sdk := filepath.Join(repo, "sdk", "go")
	runtimes, err := runtimeModules(sdk)
	if err != nil {
		return err
	}

	var in inputs
	if components != "" {
		in, err = fromComponents(components, runtimes)
	} else {
		in, err = fromCheckout(sdk, runtimes)
	}
	if err != nil {
		return err
	}
	if len(in.headers) == 0 {
		return errors.New("no C header for the SDK (run `cargo xtask build-go-runtime`, or give -components)")
	}

	p := publisher{version: version, out: out, license: license}
	var missing []string
	for _, name := range runtimes {
		archive := in.archives[name]
		if archive == "" {
			missing = append(missing, name)
		}
		if err := p.publishCore(filepath.Join(sdk, "runtime", name), archive); err != nil {
			return fmt.Errorf("runtime module %s: %w", name, err)
		}
	}
	if len(missing) > 0 {
		if requireArchives {
			return fmt.Errorf("no archive for %s", strings.Join(missing, ", "))
		}
		log.Printf("gomodproxy: warning: published without an archive, so a build for it fails to link: %s",
			strings.Join(missing, ", "))
	}
	if err := p.publishTree(sdk, in.headers); err != nil {
		return fmt.Errorf("%s: %w", sdk, err)
	}
	api := filepath.Join(repo, "sdk", "go-api")
	if err := p.publishTree(api, nil); err != nil {
		return fmt.Errorf("%s: %w", api, err)
	}
	return nil
}

// runtimeModules lists the runtime modules under sdk/go/runtime by their
// directory names, the platforms, such as "linux-amd64", sorted.
func runtimeModules(sdk string) ([]string, error) {
	gomods, err := filepath.Glob(filepath.Join(sdk, "runtime", "*", "go.mod"))
	if err != nil {
		return nil, err
	}
	var names []string
	for _, gomod := range gomods {
		names = append(names, filepath.Base(filepath.Dir(gomod)))
	}
	if len(names) == 0 {
		return nil, fmt.Errorf("no runtime modules under %s", filepath.Join(sdk, "runtime"))
	}
	slices.Sort(names)
	return names, nil
}

// inputs are the build outputs the modules are published with.
type inputs struct {
	// archives are the static archives, by runtime module.
	archives map[string]string
	// headers are the C headers the SDK's cgo preamble includes, by their
	// path in the SDK's module.
	headers map[string]string
}

// The SDK's C headers and native libraries, under its module's root.
const (
	headerDir  = "appruntime/infrasdk/sdkcore/include"
	libraryDir = "appruntime/infrasdk/sdkcore/lib"
)

// fromCheckout takes the archives `cargo xtask build-go-runtime`
// staged in the runtime modules, and the header it staged in the SDK.
func fromCheckout(sdk string, runtimes []string) (inputs, error) {
	in := inputs{archives: map[string]string{}, headers: map[string]string{}}
	for _, name := range runtimes {
		archive := filepath.Join(sdk, "runtime", name, moduleArchive)
		if _, err := os.Stat(archive); err == nil {
			in.archives[name] = archive
		} else if !errors.Is(err, fs.ErrNotExist) {
			return in, err
		}
	}
	headers, err := filepath.Glob(filepath.Join(sdk, filepath.FromSlash(headerDir), "*.h"))
	if err != nil {
		return in, err
	}
	for _, h := range headers {
		in.headers[headerDir+"/"+filepath.Base(h)] = h
	}
	return in, nil
}

// moduleArchive is the static archive a runtime module holds: the gateway
// variant of the SDK core, a superset of the plain library, which services
// and gateway programs alike link (sdk/go/runtime/README.md). A component's
// plain archive is for `encore build` alone, and isn't published.
const moduleArchive = "libencore_sdk_core_gateway.a"

// moduleDir is the runtime module whose directory name is name, if there is one.
func moduleDir(runtimes []string, name string) bool { return slices.Contains(runtimes, name) }

// fromComponents takes the archives and the header from what a release build
// writes for them under dir: runtime/go/<platform>.tar.gz, holding them at
// their paths in the SDK module (an older build's runtime/go component, the
// whole SDK module with its native libraries, has them there too). Every
// platform's header must be the same.
func fromComponents(dir string, runtimes []string) (inputs, error) {
	in := inputs{archives: map[string]string{}, headers: map[string]string{}}
	tarballs, err := filepath.Glob(filepath.Join(dir, "runtime", "go", "*.tar.gz"))
	if err != nil {
		return in, err
	}
	if len(tarballs) == 0 {
		return in, fmt.Errorf("no runtime/go components under %s", dir)
	}
	slices.Sort(tarballs)
	tmp, err := os.MkdirTemp("", "gomodproxy-components")
	if err != nil {
		return in, err
	}
	var headersFrom string
	for _, tarball := range tarballs {
		platform := strings.TrimSuffix(filepath.Base(tarball), ".tar.gz")
		// Only a platform sdk/go/runtime has a module for, which also keeps
		// a name such as `..` from extracting outside tmp.
		if !moduleDir(runtimes, platform) {
			return in, fmt.Errorf("%s: a component for %q, which sdk/go/runtime has no module for", tarball, platform)
		}
		into := filepath.Join(tmp, platform)
		extracted, err := extract(tarball, into, func(name string) bool {
			dir, file := pathDir(name)
			return (dir == libraryDir && file == moduleArchive) ||
				(dir == headerDir && strings.HasSuffix(file, ".h"))
		})
		if err != nil {
			return in, fmt.Errorf("%s: %w", tarball, err)
		}
		headers := map[string]string{}
		for _, name := range extracted {
			dir, _ := pathDir(name)
			path := filepath.Join(into, filepath.FromSlash(name))
			if dir == headerDir {
				headers[name] = path
				continue
			}
			in.archives[platform] = path
		}
		if len(headers) == 0 {
			return in, fmt.Errorf("%s: no C header under %s", tarball, headerDir)
		}
		if headersFrom == "" {
			in.headers, headersFrom = headers, tarball
			continue
		}
		if err := sameFiles(in.headers, headers); err != nil {
			return in, fmt.Errorf("the C headers of %s and %s differ: %w", headersFrom, tarball, err)
		}
	}
	return in, nil
}

// pathDir splits a slash-separated path into its directory and file name.
func pathDir(name string) (string, string) {
	i := strings.LastIndex(name, "/")
	if i < 0 {
		return "", name
	}
	return name[:i], name[i+1:]
}

func sameFiles(a, b map[string]string) error {
	if len(a) != len(b) {
		return fmt.Errorf("%d files against %d", len(a), len(b))
	}
	for name, path := range a {
		other, ok := b[name]
		if !ok {
			return fmt.Errorf("%s is in one only", name)
		}
		x, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		y, err := os.ReadFile(other)
		if err != nil {
			return err
		}
		if !bytes.Equal(x, y) {
			return fmt.Errorf("%s differs", name)
		}
	}
	return nil
}

type publisher struct {
	version, out string
	// license is the repository's LICENSE, which every module gets.
	license string
}

// ours reports whether a module path is one this command publishes.
func ours(path string) bool {
	return strings.HasPrefix(path, "sdk.encore.dev/") || strings.HasPrefix(path, "framework.encore.dev/")
}

// publishTree publishes the module rooted at dir: its files, but those of the
// modules nested in it, the SDK's staged native libraries and headers, and
// extra, by their paths in the module.
func (p publisher) publishTree(dir string, extra map[string]string) error {
	var files []zip.File
	err := filepath.WalkDir(dir, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, _ := filepath.Rel(dir, path)
		rel = filepath.ToSlash(rel)
		if d.IsDir() {
			if rel == "." {
				return nil
			}
			if _, err := os.Stat(filepath.Join(path, "go.mod")); err == nil {
				return filepath.SkipDir // a module of its own
			}
			// The libraries `cargo xtask build-go-runtime` stages for the
			// SDK's own development: a published SDK links the core from its
			// platform's module instead. The headers come from extra.
			if rel == libraryDir || rel == headerDir || d.Name() == ".git" {
				return filepath.SkipDir
			}
			return nil
		}
		if rel == "go.mod" {
			return nil // rewritten below
		}
		files = append(files, diskFile{path: rel, file: path})
		return nil
	})
	if err != nil {
		return err
	}
	names := make([]string, 0, len(extra))
	for name := range extra {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		files = append(files, diskFile{path: name, file: extra[name]})
	}
	return p.publish(dir, files)
}

// publishCore publishes a platform's runtime module: its files, with archive,
// when there is one, in place of any it holds.
func (p publisher) publishCore(dir, archive string) error {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return err
	}
	var files []zip.File
	for _, e := range entries {
		name := e.Name()
		if e.IsDir() || name == "go.mod" || strings.HasSuffix(name, ".a") {
			continue
		}
		files = append(files, diskFile{path: name, file: filepath.Join(dir, name)})
	}
	if archive != "" {
		if err := checkArchive(archive); err != nil {
			return err
		}
		files = append(files, diskFile{path: filepath.Base(archive), file: archive})
	}
	return p.publish(dir, files)
}

// publish writes the module rooted at dir into the proxy: its go.mod,
// rewritten, files, and the repository's LICENSE unless files has one.
func (p publisher) publish(dir string, files []zip.File) error {
	data, err := os.ReadFile(filepath.Join(dir, "go.mod"))
	if err != nil {
		return err
	}
	gomod, path, err := p.rewriteGoMod(filepath.Join(dir, "go.mod"), data)
	if err != nil {
		return err
	}
	files = append(files, memFile{path: "go.mod", data: gomod})
	if !slices.ContainsFunc(files, func(f zip.File) bool { return f.Path() == "LICENSE" }) {
		files = append(files, diskFile{path: "LICENSE", file: p.license})
	}

	escaped, err := module.EscapePath(path)
	if err != nil {
		return err
	}
	at := filepath.Join(p.out, filepath.FromSlash(escaped), "@v")
	if err := os.MkdirAll(at, 0o755); err != nil {
		return err
	}
	zipPath := filepath.Join(at, p.version+".zip")
	zf, err := os.Create(zipPath)
	if err != nil {
		return err
	}
	if err := zip.Create(zf, module.Version{Path: path, Version: p.version}, files); err != nil {
		zf.Close()
		os.Remove(zipPath)
		return fmt.Errorf("zipping %s: %w", path, err)
	}
	if err := zf.Close(); err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(at, p.version+".mod"), gomod, 0o644); err != nil {
		return err
	}
	info, _ := json.Marshal(map[string]string{"Version": p.version, "Time": time.Now().UTC().Format(time.RFC3339)})
	if err := os.WriteFile(filepath.Join(at, p.version+".info"), info, 0o644); err != nil {
		return err
	}
	if err := addToList(filepath.Join(at, "list"), p.version); err != nil {
		return err
	}
	log.Printf("gomodproxy: %s@%s: %s zipped", path, p.version, mib(size(zipPath)))
	return nil
}

// rewriteGoMod sets every requirement on a module this command publishes to
// the version published, and drops the replacements of them. The new go.mod
// and the module's path.
func (p publisher) rewriteGoMod(file string, data []byte) ([]byte, string, error) {
	f, err := modfile.Parse(file, data, nil)
	if err != nil {
		return nil, "", err
	}
	if f.Module == nil {
		return nil, "", errors.New("go.mod names no module")
	}
	for _, r := range f.Require {
		if ours(r.Mod.Path) {
			if err := f.AddRequire(r.Mod.Path, p.version); err != nil {
				return nil, "", err
			}
		}
	}
	for _, r := range slices.Clone(f.Replace) {
		if ours(r.Old.Path) {
			if err := f.DropReplace(r.Old.Path, r.Old.Version); err != nil {
				return nil, "", err
			}
		}
	}
	f.Cleanup()
	out, err := f.Format()
	if err != nil {
		return nil, "", err
	}
	return out, f.Module.Mod.Path, nil
}

func addToList(list, version string) error {
	data, err := os.ReadFile(list)
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	versions := strings.Fields(string(data))
	if !slices.Contains(versions, version) {
		versions = append(versions, version)
	}
	return os.WriteFile(list, []byte(strings.Join(versions, "\n")+"\n"), 0o644)
}

// diskFile is a file of a module, read from disk.
type diskFile struct{ path, file string }

func (f diskFile) Path() string                 { return f.path }
func (f diskFile) Lstat() (os.FileInfo, error)  { return os.Lstat(f.file) }
func (f diskFile) Open() (io.ReadCloser, error) { return os.Open(f.file) }

// memFile is a file of a module, written here.
type memFile struct {
	path string
	data []byte
}

func (f memFile) Path() string { return f.path }
func (f memFile) Lstat() (os.FileInfo, error) {
	return memInfo{name: filepath.Base(f.path), size: int64(len(f.data))}, nil
}
func (f memFile) Open() (io.ReadCloser, error) { return io.NopCloser(bytes.NewReader(f.data)), nil }

type memInfo struct {
	name string
	size int64
}

func (i memInfo) Name() string       { return i.name }
func (i memInfo) Size() int64        { return i.size }
func (i memInfo) Mode() fs.FileMode  { return 0o644 }
func (i memInfo) ModTime() time.Time { return time.Time{} }
func (i memInfo) IsDir() bool        { return false }
func (i memInfo) Sys() any           { return nil }

func size(path string) int64 {
	st, err := os.Stat(path)
	if err != nil {
		return 0
	}
	return st.Size()
}

func mib(n int64) string { return fmt.Sprintf("%.1f MiB", float64(n)/(1<<20)) }
