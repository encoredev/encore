package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"debug/elf"
	"debug/macho"
	"debug/pe"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"strconv"
	"strings"
)

// checkArchive reports an object in the static archive at path that the go
// command would refuse from a module: one with an LTO segment or section,
// which holds the LLVM bitcode rustc embeds for link-time optimization.
//
// The go command refuses an archive a `#cgo LDFLAGS` directive names, or
// that is in a directory one names with -L, when it holds such an object and
// is in the module cache, the working directory or the temp directory
// (cmd/go/internal/work/security.go: isLocalLinkerPath,
// isDisallowedLTOSection), which is where a published module is. `cargo
// xtask build-go-runtime` builds the archives without it; this
// is the check that no module holds one a build would refuse.
func checkArchive(path string) error {
	data, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	const magic = "!<arch>\n"
	if !bytes.HasPrefix(data, []byte(magic)) {
		return fmt.Errorf("%s is no archive", path)
	}
	for off := len(magic); off+60 <= len(data); {
		hdr := data[off : off+60]
		name := strings.TrimSpace(string(hdr[0:16]))
		size, err := strconv.Atoi(strings.TrimSpace(string(hdr[48:58])))
		if err != nil {
			return fmt.Errorf("%s: bad member header at %d", path, off)
		}
		body := data[off+60 : min(off+60+size, len(data))]
		// A BSD long name, "#1/<len>", is the start of the member's body.
		if n, ok := strings.CutPrefix(name, "#1/"); ok {
			l, _ := strconv.Atoi(n)
			name, body = strings.TrimRight(string(body[:l]), "\x00"), body[l:]
		}
		if err := checkObject(body); err != nil {
			return fmt.Errorf("%s: member %s: %w (build it with `cargo xtask build-go-runtime`)",
				path, name, err)
		}
		off += 60 + size + size%2
	}
	return nil
}

// checkObject reports an LTO segment or section in an object, as the go
// command finds them. Members that are no object, such as symbol tables,
// pass.
func checkObject(body []byte) error {
	r := bytes.NewReader(body)
	if f, err := macho.NewFile(r); err == nil {
		for _, l := range f.Loads {
			if seg, ok := l.(*macho.Segment); ok && (seg.Name == "__LLVM" || seg.Name == "__GNU_LTO") {
				return fmt.Errorf("LTO segment %s", seg.Name)
			}
		}
		for _, s := range f.Sections {
			if s.Seg == "__LLVM" || s.Seg == "__GNU_LTO" || ltoSection(s.Name) {
				return fmt.Errorf("LTO section %s,%s", s.Seg, s.Name)
			}
		}
		return nil
	}
	if f, err := elf.NewFile(r); err == nil {
		for _, s := range f.Sections {
			if ltoSection(s.Name) {
				return fmt.Errorf("LTO section %s", s.Name)
			}
		}
		return nil
	}
	if f, err := pe.NewFile(r); err == nil {
		for _, s := range f.Sections {
			if ltoSection(strings.TrimSpace(s.Name)) {
				return fmt.Errorf("LTO section %s", s.Name)
			}
		}
		return nil
	}
	return nil
}

// ltoSection is cmd/go's isDisallowedLTOSection.
func ltoSection(name string) bool {
	return strings.HasPrefix(name, ".gnu.lto_") ||
		strings.HasPrefix(name, ".gnu.debuglto_") ||
		strings.HasPrefix(name, ".llvm.lto") ||
		name == ".llvmbc" ||
		name == ".llvmcmd"
}

// extract writes the regular files of the gzipped tarball at archive that
// want selects into dir, by their slash-separated paths in it (a leading "./"
// dropped), and returns those paths.
func extract(archive, dir string, want func(name string) bool) ([]string, error) {
	f, err := os.Open(archive)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return nil, err
	}
	tr := tar.NewReader(gz)
	var names []string
	for {
		hdr, err := tr.Next()
		if errors.Is(err, io.EOF) {
			return names, nil
		}
		if err != nil {
			return nil, err
		}
		if hdr.Typeflag != tar.TypeReg {
			continue
		}
		name := path.Clean(strings.TrimPrefix(hdr.Name, "./"))
		if !want(name) {
			continue
		}
		if !filepath.IsLocal(filepath.FromSlash(name)) {
			return nil, fmt.Errorf("entry %q leaves the archive", hdr.Name)
		}
		dest := filepath.Join(dir, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(dest), 0o755); err != nil {
			return nil, err
		}
		out, err := os.Create(dest)
		if err != nil {
			return nil, err
		}
		_, err = io.Copy(out, tr)
		if cerr := out.Close(); err == nil {
			err = cerr
		}
		if err != nil {
			return nil, err
		}
		names = append(names, name)
	}
}
