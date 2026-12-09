// Command docgen writes the API reference of the Go SDK (sdk.encore.dev/v2)
// and the Go API Framework (framework.encore.dev/v2) as MDX pages, one per public
// package, for the docs site, which fetches them from docs/go/runtime/.
//
//	cd sdk/go && go run ./internal/docgen --out ../../docs/go/runtime
//
// `cargo xtask docs` runs it, with the other SDKs' generators. It reads the
// packages' source with go/doc, and renders doc comments with go/doc/comment,
// so it needs nothing outside the standard library.
//
// The pages follow the docs site's contract: frontmatter with only `title`
// (the import path) and `toc`, `##` per group and `###` per symbol with its
// source link (`<SymbolSource href=… />`) on the line after it, links
// between pages as /go/runtime/<slug>, and the slug the other SDKs give the same
// concept. MDX 3 compiles them, so prose has no raw `<`, `{` or `}`, and code
// is fenced: MDX has no indented code blocks.
//
// Packages under internal/ are left out, and so is the SDK's appruntime, which
// is for Encore's own use. Import paths are read from each module's go.mod,
// and slugs are from the path within the module, so neither changes with the
// module's major version.
package main

import (
	"bytes"
	"errors"
	"flag"
	"fmt"
	"go/ast"
	"go/build"
	"go/doc"
	"go/doc/comment"
	"go/parser"
	"go/printer"
	"go/token"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strings"
	"unicode"
)

// sourceURL is where a symbol's source links point: main, Encore v2's
// upstream, which the docs site fetches the pages from.
const sourceURL = "https://github.com/encoredev/encore/blob/main/"

// A module the reference documents.
type module struct {
	dir string // its directory, relative to the repository root
	// skip lists directories, relative to the module, left out with
	// everything under them.
	skip []string
	// slugs gives the pages whose slug is not their path's in the module
	// (storage/postgres is storage-postgres): those the other SDKs name for
	// the concept, so the docs' language control moves between them.
	slugs map[string]string
}

var modules = []module{
	{dir: "sdk/go", skip: []string{"appruntime"}, slugs: map[string]string{
		".":                          "encore-dev",
		"encoretest":                 "testing",
		"encoretest/system":          "testing-system",
		"encoretest/system/chromedp": "testing-system-chromedp",
	}},
	{dir: "sdk/go-api", slugs: map[string]string{
		"api": "framework",
	}},
}

func main() {
	out := flag.String("out", "", "the directory to write the pages to (docs/go/runtime)")
	flag.Parse()
	if *out == "" {
		fmt.Fprintln(os.Stderr, "docgen: --out is required")
		os.Exit(2)
	}
	if err := run(*out); err != nil {
		fmt.Fprintln(os.Stderr, "docgen:", err)
		os.Exit(1)
	}
}

func run(out string) error {
	root, err := repoRoot()
	if err != nil {
		return err
	}

	var pkgs []*pkgDoc
	for _, m := range modules {
		found, err := loadModule(root, m)
		if err != nil {
			return err
		}
		pkgs = append(pkgs, found...)
	}
	byPath := make(map[string]*pkgDoc, len(pkgs))
	for _, p := range pkgs {
		if other, ok := bySlug(pkgs, p.slug); ok && other != p {
			return fmt.Errorf("%s and %s would both be %s.mdx", p.importPath, other.importPath, p.slug)
		}
		byPath[p.importPath] = p
	}

	// Twice: a link's anchor is the one its heading takes on the page it
	// links to, numbered as the docs site numbers headings of the same text,
	// which only the rendered page says.
	for _, p := range pkgs {
		p.headings = symbolHeadings(p.doc)
		p.anchors = anchorsOf(render(p, byPath))
	}
	pages := make(map[string][]byte, len(pkgs))
	for _, p := range pkgs {
		pages[p.slug+".mdx"] = render(p, byPath)
	}
	return writePages(out, pages)
}

func bySlug(pkgs []*pkgDoc, slug string) (*pkgDoc, bool) {
	for _, p := range pkgs {
		if p.slug == slug {
			return p, true
		}
	}
	return nil, false
}

// repoRoot finds the repository root above the working directory.
// modulePath is the module path a go.mod declares.
func modulePath(goMod string) (string, error) {
	data, err := os.ReadFile(goMod)
	if err != nil {
		return "", err
	}
	for line := range strings.Lines(string(data)) {
		if rest, ok := strings.CutPrefix(strings.TrimSpace(line), "module "); ok {
			rest, _, _ = strings.Cut(rest, "//")
			return strings.Trim(strings.TrimSpace(rest), `"`), nil
		}
	}
	return "", fmt.Errorf("%s declares no module", goMod)
}

func repoRoot() (string, error) {
	dir, err := os.Getwd()
	if err != nil {
		return "", err
	}
	for {
		if _, err := os.Stat(filepath.Join(dir, "sdk", "go", "go.mod")); err == nil {
			return dir, nil
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return "", errors.New("run from within the repository: no sdk/go/go.mod above the working directory")
		}
		dir = parent
	}
}

// writePages replaces the .mdx pages in dir with pages, so a package that is
// gone loses its page.
func writePages(dir string, pages map[string][]byte) error {
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return err
	}
	for _, e := range entries {
		if strings.HasSuffix(e.Name(), ".mdx") {
			if _, ok := pages[e.Name()]; !ok {
				if err := os.Remove(filepath.Join(dir, e.Name())); err != nil {
					return err
				}
			}
		}
	}
	for name, content := range pages {
		if err := os.WriteFile(filepath.Join(dir, name), content, 0o644); err != nil {
			return err
		}
	}
	return nil
}

// A package to document.
type pkgDoc struct {
	importPath string
	slug       string
	dir        string // relative to the repository root, slash-separated
	fset       *token.FileSet
	doc        *doc.Package
	comments   []*ast.CommentGroup
	// headings maps a symbol (`Topic`, `Topic.Publish`) to the text of the
	// heading it is documented under, and anchors maps a symbol heading's
	// text to its anchor.
	headings map[string]string
	anchors  map[string]string
}

// symbolHeadings maps each symbol of a package to the heading it is
// documented under: its own, its group's for a constant or variable declared
// with others, or its type's for one declared with its type.
func symbolHeadings(d *doc.Package) map[string]string {
	h := make(map[string]string)
	for _, vs := range [][]*doc.Value{d.Consts, d.Vars} {
		for _, v := range vs {
			for _, n := range v.Names {
				h[n] = strings.Join(v.Names, ", ")
			}
		}
	}
	for _, f := range d.Funcs {
		h[f.Name] = f.Name
	}
	for _, t := range d.Types {
		h[t.Name] = t.Name
		for _, vs := range [][]*doc.Value{t.Consts, t.Vars} {
			for _, v := range vs {
				for _, n := range v.Names {
					h[n] = t.Name
				}
			}
		}
		for _, f := range t.Funcs {
			h[f.Name] = f.Name
		}
		for _, f := range t.Methods {
			h[t.Name+"."+f.Name] = t.Name + "." + f.Name
		}
	}
	return h
}

// anchorsOf maps the text of each symbol heading (`###` and `####`) of a page
// to the anchor the docs site gives it: github-slugger's, which numbers a
// heading whose anchor an earlier one took.
func anchorsOf(page []byte) map[string]string {
	anchors := make(map[string]string)
	seen := make(map[string]int)
	fence := ""
	for _, line := range strings.Split(string(page), "\n") {
		if fence != "" {
			if strings.HasPrefix(line, fence) && strings.Trim(line, "`") == "" {
				fence = ""
			}
			continue
		}
		if strings.HasPrefix(line, "```") {
			fence = line[:len(line)-len(strings.TrimLeft(line, "`"))]
			continue
		}
		level := len(line) - len(strings.TrimLeft(line, "#"))
		if level == 0 || level > 6 || !strings.HasPrefix(line[level:], " ") {
			continue
		}
		text := line[level+1:]
		base := slugify(text)
		anchor := base
		for {
			if _, taken := seen[anchor]; !taken {
				break
			}
			seen[base]++
			anchor = fmt.Sprintf("%s-%d", base, seen[base])
		}
		seen[anchor] = 0
		if _, ok := anchors[text]; !ok && (level == 3 || level == 4) {
			anchors[text] = anchor
		}
	}
	return anchors
}

func loadModule(root string, m module) ([]*pkgDoc, error) {
	modDir := filepath.Join(root, filepath.FromSlash(m.dir))
	modPath, err := modulePath(filepath.Join(modDir, "go.mod"))
	if err != nil {
		return nil, err
	}
	// One platform and no tags, so the pages are the same wherever they
	// are generated. The packages documented have no platform-specific API.
	ctx := build.Default
	ctx.GOOS, ctx.GOARCH, ctx.CgoEnabled = "linux", "amd64", true
	ctx.BuildTags = nil

	var pkgs []*pkgDoc
	err = filepath.WalkDir(modDir, func(p string, d fs.DirEntry, err error) error {
		if err != nil || !d.IsDir() {
			return err
		}
		rel, err := filepath.Rel(modDir, p)
		if err != nil {
			return err
		}
		rel = filepath.ToSlash(rel)
		name := d.Name()
		if rel != "." {
			if name == "internal" || name == "testdata" || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") ||
				slices.Contains(m.skip, rel) {
				return filepath.SkipDir
			}
			if _, err := os.Stat(filepath.Join(p, "go.mod")); err == nil {
				return filepath.SkipDir // another module
			}
		}
		importPath := modPath
		if rel != "." {
			importPath += "/" + rel
		}
		slug, ok := m.slugs[rel]
		if !ok {
			slug = strings.ReplaceAll(rel, "/", "-")
		}
		bp, err := ctx.ImportDir(p, 0)
		if err != nil {
			var noGo *build.NoGoError
			if errors.As(err, &noGo) {
				return nil
			}
			return fmt.Errorf("%s: %w", importPath, err)
		}
		if bp.Name == "main" {
			return nil
		}
		pkg, err := parsePackage(p, bp, importPath, slug)
		if err != nil {
			return fmt.Errorf("%s: %w", importPath, err)
		}
		pkg.dir = path.Join(m.dir, rel)
		pkgs = append(pkgs, pkg)
		return nil
	})
	return pkgs, err
}

func parsePackage(dir string, bp *build.Package, importPath, slug string) (*pkgDoc, error) {
	fset := token.NewFileSet()
	var files []*ast.File
	var comments []*ast.CommentGroup
	names := slices.Concat(bp.GoFiles, bp.CgoFiles, bp.TestGoFiles, bp.XTestGoFiles)
	sort.Strings(names)
	for _, name := range names {
		f, err := parser.ParseFile(fset, filepath.Join(dir, name), nil, parser.ParseComments)
		if err != nil {
			return nil, err
		}
		files = append(files, f)
		comments = append(comments, f.Comments...)
	}
	// Test files are only read for their examples.
	d, err := doc.NewFromFiles(fset, files, importPath)
	if err != nil {
		return nil, err
	}
	return &pkgDoc{importPath: importPath, slug: slug, fset: fset, doc: d, comments: comments}, nil
}

// --- rendering ---------------------------------------------------------------

type renderer struct {
	pkg    *pkgDoc
	byPath map[string]*pkgDoc
	buf    bytes.Buffer
}

func render(p *pkgDoc, byPath map[string]*pkgDoc) []byte {
	r := &renderer{pkg: p, byPath: byPath}
	d := p.doc
	fmt.Fprintf(&r.buf, "---\ntitle: %q\ntoc: true\n---\n\n", p.importPath)
	r.docComment(d.Doc, 2)
	r.examples(d.Examples)

	if len(d.Consts) > 0 {
		r.buf.WriteString("## Constants\n\n")
		for _, v := range d.Consts {
			r.value(v, 3)
		}
	}
	if len(d.Vars) > 0 {
		r.buf.WriteString("## Variables\n\n")
		for _, v := range d.Vars {
			r.value(v, 3)
		}
	}
	if len(d.Funcs) > 0 {
		r.buf.WriteString("## Functions\n\n")
		for _, f := range d.Funcs {
			r.fn(f, "", 3)
		}
	}
	if len(d.Types) > 0 {
		r.buf.WriteString("## Types\n\n")
		for _, t := range d.Types {
			r.typ(t)
		}
	}
	return append(bytes.TrimRight(r.buf.Bytes(), "\n"), '\n')
}

// heading writes a symbol's heading with its source link.
func (r *renderer) heading(level int, text string, pos token.Pos) {
	fmt.Fprintf(&r.buf, "%s %s", strings.Repeat("#", level), text)
	if url := r.sourceURL(pos); url != "" {
		fmt.Fprintf(&r.buf, "\n<SymbolSource href=%q />", url)
	}
	r.buf.WriteString("\n\n")
}

func (r *renderer) sourceURL(pos token.Pos) string {
	if !pos.IsValid() {
		return ""
	}
	p := r.pkg.fset.Position(pos)
	return fmt.Sprintf("%s%s/%s#L%d", sourceURL, r.pkg.dir, filepath.Base(p.Filename), p.Line)
}

func (r *renderer) value(v *doc.Value, level int) {
	if level > 0 {
		r.heading(level, strings.Join(v.Names, ", "), v.Decl.Pos())
	}
	r.code(v.Decl)
	r.docComment(v.Doc, 5)
}

func (r *renderer) fn(f *doc.Func, recv string, level int) {
	name := f.Name
	if recv != "" {
		name = recv + "." + f.Name
	}
	r.heading(level, name, f.Decl.Pos())
	r.code(f.Decl)
	r.docComment(f.Doc, 5)
	r.examples(f.Examples)
}

func (r *renderer) typ(t *doc.Type) {
	r.heading(3, t.Name, t.Decl.Pos())
	r.code(t.Decl)
	r.docComment(t.Doc, 5)
	r.examples(t.Examples)
	for _, v := range t.Consts {
		r.code(v.Decl)
		r.docComment(v.Doc, 5)
	}
	for _, v := range t.Vars {
		r.code(v.Decl)
		r.docComment(v.Doc, 5)
	}
	for _, f := range t.Funcs {
		r.fn(f, "", 4)
	}
	for _, f := range t.Methods {
		r.fn(f, t.Name, 4)
	}
}

// code writes a declaration, with the comments within it (a struct's
// fields'), as a Go code block.
func (r *renderer) code(node ast.Node) {
	var b bytes.Buffer
	cfg := printer.Config{Mode: printer.UseSpaces | printer.TabIndent, Tabwidth: 8}
	if err := cfg.Fprint(&b, r.pkg.fset, &printer.CommentedNode{Node: node, Comments: r.pkg.comments}); err != nil {
		panic(err) // the node was parsed from source
	}
	r.fence("go", b.String())
}

func (r *renderer) fence(lang, code string) {
	code = strings.TrimRight(code, "\n")
	fence := "```"
	for strings.Contains(code, fence) {
		fence += "`"
	}
	fmt.Fprintf(&r.buf, "%s%s\n%s\n%s\n\n", fence, lang, code, fence)
}

func (r *renderer) examples(exs []*doc.Example) {
	for _, ex := range exs {
		label := "Example"
		if ex.Suffix != "" {
			label += " (" + strings.ReplaceAll(ex.Suffix, "_", " ") + ")"
		}
		// Not a heading: an example's heading text would repeat on the page.
		fmt.Fprintf(&r.buf, "**%s**\n\n", label)
		r.docComment(ex.Doc, 5)
		var b bytes.Buffer
		cfg := printer.Config{Mode: printer.UseSpaces | printer.TabIndent, Tabwidth: 8}
		var node any = ex.Code
		if ex.Play != nil {
			node = ex.Play
		} else if block, ok := ex.Code.(*ast.BlockStmt); ok {
			node = &printer.CommentedNode{Node: block, Comments: ex.Comments}
		}
		if err := cfg.Fprint(&b, r.pkg.fset, node); err != nil {
			panic(err)
		}
		code := b.String()
		if ex.Play == nil {
			code = unindentBlock(code)
		}
		r.fence("go", code)
		if ex.Output != "" {
			r.buf.WriteString("Output:\n\n")
			r.fence("text", ex.Output)
		}
	}
}

// unindentBlock turns a printed `{ … }` block into its statements.
func unindentBlock(s string) string {
	s = strings.TrimSpace(s)
	s = strings.TrimPrefix(s, "{")
	s = strings.TrimSuffix(s, "}")
	lines := strings.Split(strings.Trim(s, "\n"), "\n")
	for i, l := range lines {
		lines[i] = strings.TrimPrefix(l, "\t")
	}
	return strings.Join(lines, "\n")
}

// docComment writes a doc comment as Markdown, its headings at headingLevel.
func (r *renderer) docComment(text string, headingLevel int) {
	if strings.TrimSpace(text) == "" {
		return
	}
	d := r.pkg.doc.Parser().Parse(text)
	pr := r.pkg.doc.Printer()
	pr.HeadingLevel = headingLevel
	// No `{#id}` after headings: MDX would read it as an expression.
	pr.HeadingID = func(*comment.Heading) string { return "" }
	pr.DocLinkURL = r.docLinkURL
	for _, block := range d.Content {
		if c, ok := block.(*comment.Code); ok {
			r.fence(codeLang(c.Text), c.Text)
			continue
		}
		md := pr.Markdown(&comment.Doc{Content: []comment.Block{block}, Links: d.Links})
		r.buf.WriteString(escapeProse(string(md)))
		r.buf.WriteString("\n")
	}
}

// codeLang guesses the language of a code block in a doc comment: Go unless
// it reads as a shell command or JSON.
func codeLang(code string) string {
	t := strings.TrimSpace(code)
	switch {
	case strings.HasPrefix(t, "$ ") || strings.HasPrefix(t, "encore ") || strings.HasPrefix(t, "go "):
		return "shell"
	case strings.HasPrefix(t, "{") || strings.HasPrefix(t, "["):
		return "json"
	}
	return "go"
}

// codeSpan is a `code` span in a doc comment, as go/doc/comment prints it:
// with its backticks, and the Markdown in it, escaped.
var codeSpan = regexp.MustCompile("\\\\`((?:[^`\\\\]|\\\\.)*?)\\\\`")

// markdownEscape is a character go/doc/comment escapes.
var markdownEscape = regexp.MustCompile(`\\([[:punct:]])`)

// escapeProse makes the Markdown go/doc/comment prints from prose safe for
// MDX, which reads `{` and `}` as an expression and `<` as JSX. It writes them
// as character references, which the docs site's own escaping of
// `Promise<T>`-style text leaves alone, as it would not a `\<`. The doc
// comments here write code in backticks, which go/doc/comment escapes; such a
// span is made code again.
func escapeProse(md string) string {
	var b strings.Builder
	last := 0
	for _, m := range codeSpan.FindAllStringSubmatchIndex(md, -1) {
		b.WriteString(escapeText(md[last:m[0]]))
		code := markdownEscape.ReplaceAllString(md[m[2]:m[3]], "$1")
		b.WriteString("`" + code + "`")
		last = m[1]
	}
	b.WriteString(escapeText(md[last:]))
	return b.String()
}

func escapeText(s string) string {
	s = strings.ReplaceAll(s, `\<`, "&lt;")
	s = strings.ReplaceAll(s, "<", "&lt;")
	s = strings.ReplaceAll(s, "{", "&#123;")
	s = strings.ReplaceAll(s, "}", "&#125;")
	return s
}

// docLinkURL resolves a doc link (`[Topic]`, `[sdk.encore.dev/v2/pubsub.Topic]`):
// to its page here when the package is documented, else to pkg.go.dev.
func (r *renderer) docLinkURL(link *comment.DocLink) string {
	importPath := link.ImportPath
	if importPath == "" {
		importPath = r.pkg.importPath
	}
	if p, ok := r.byPath[importPath]; ok {
		// A field's or an undocumented method's link goes to its type.
		anchor := ""
		if link.Name != "" {
			key := link.Name
			if link.Recv != "" {
				key = link.Recv + "." + link.Name
			}
			text, ok := p.headings[key]
			if !ok && link.Recv != "" {
				text, ok = p.headings[link.Recv]
			}
			if ok {
				anchor = p.anchors[text]
			}
		}
		url := "/go/runtime/" + p.slug
		if p == r.pkg {
			url = ""
		}
		if anchor != "" {
			url += "#" + anchor
		}
		return url
	}
	url := "https://pkg.go.dev/" + importPath
	if link.Name != "" {
		url += "#"
		if link.Recv != "" {
			url += link.Recv + "."
		}
		url += link.Name
	}
	return url
}

// slugify is the anchor the docs site gives a heading (github-slugger's):
// lowercase, with punctuation dropped and spaces made hyphens.
func slugify(s string) string {
	var b strings.Builder
	for _, r := range strings.ToLower(s) {
		switch {
		case r == ' ':
			b.WriteRune('-')
		case r == '-' || r == '_' || unicode.IsLetter(r) || unicode.IsDigit(r):
			b.WriteRune(r)
		}
	}
	return b.String()
}
