package main

// The `gen` mode: writing a service's `encore.gen.cue`.
//
// The file has two jobs, and the first is the one that is easy to miss:
//
//  1. It declares `#Meta` with the `@tag()` bindings the evaluator's environment
//     is passed through. A tag no file declares is an error — `no tag for
//     "APIBaseURL"` — so without this file, evaluation does not merely lack
//     metadata, it fails outright.
//  2. It declares `#Config`, mirroring the Go type given to `config.Load[T]()`, so
//     the CUE tooling can check a config file against the type it will be
//     unmarshalled into and a developer gets completion while writing one.
//
// The caller describes the type; this maps it onto a CUE AST and formats it. The
// mapping is small, but the *formatting* is not — `cue/format` aligns a run of
// fields by rules of its own, and guessing at them would produce a file that
// reads subtly wrong to anyone who has seen CUE before.

import (
	"encoding/json/v2"
	"fmt"
	"os"
	"strings"

	"cuelang.org/go/cue/ast"
	"cuelang.org/go/cue/format"
	"cuelang.org/go/cue/token"
)

// GenRequest is the `gen` mode's input.
type GenRequest struct {
	Services []GenService `json:"services"`
}

// GenService is one service's config type.
type GenService struct {
	Name string `json:"name"`
	// Package is the Go package clause the generated file declares.
	Package string `json:"package"`
	// Config is the type passed to `config.Load[T]()`, already resolved.
	Config *TypeDesc `json:"config"`
	// Defs are the named types used more than once, which are emitted as
	// `#Name` definitions and referenced rather than inlined.
	Defs []NamedDef `json:"defs,omitempty"`
}

// NamedDef is a named type emitted as its own definition.
type NamedDef struct {
	// Name is the CUE definition's name, without the leading `#`.
	Name string    `json:"name"`
	Doc  string    `json:"doc,omitempty"`
	Type *TypeDesc `json:"type"`
}

// TypeDesc is a type, described in terms neither language owns.
//
// A tagged union: exactly one of the shapes is meaningful for a given `kind`.
// Deliberately not CUE's own AST and not Go's schema — the caller has neither, and
// a shared vocabulary of six shapes is less to keep in step than either.
type TypeDesc struct {
	// Kind is one of: builtin, struct, list, map, ref.
	Kind string `json:"kind"`

	// Builtin is the CUE type name for kind=builtin, e.g. `string`, `uint16`,
	// `bytes`. Passed through rather than re-derived: the caller decided that a
	// UUID travels as a string, and two places deciding it would be two places to
	// disagree.
	Builtin string `json:"builtin,omitempty"`

	// Fields, for kind=struct.
	Fields []FieldDesc `json:"fields,omitempty"`

	// Elem, for kind=list.
	Elem *TypeDesc `json:"elem,omitempty"`

	// Key and Value, for kind=map.
	Key   *TypeDesc `json:"key,omitempty"`
	Value *TypeDesc `json:"value,omitempty"`

	// Ref is the name of a definition, for kind=ref.
	Ref string `json:"ref,omitempty"`
}

// FieldDesc is one field of a struct.
type FieldDesc struct {
	// Name is the field's name as the config file writes it.
	Name string    `json:"name"`
	Doc  string    `json:"doc,omitempty"`
	Type *TypeDesc `json:"type"`
	// Optional marks a field a config file need not set.
	Optional bool `json:"optional,omitempty"`
}

// GenResponse is the `gen` mode's output.
type GenResponse struct {
	// Files maps a service name to the contents of its `encore.gen.cue`.
	Files  map[string]string `json:"files"`
	Errors []ServiceError    `json:"errors,omitempty"`
}

func runGen(input []byte) error {
	var req GenRequest
	if err := json.Unmarshal(input, &req); err != nil {
		return fmt.Errorf("could not parse the request: %w", err)
	}

	resp := GenResponse{Files: make(map[string]string, len(req.Services))}
	for _, svc := range req.Services {
		file, err := generateService(svc)
		if err != nil {
			resp.Errors = append(resp.Errors, ServiceError{
				Service: svc.Name,
				Message: err.Error(),
			})
			continue
		}
		resp.Files[svc.Name] = file
	}

	out, err := json.Marshal(resp)
	if err != nil {
		return fmt.Errorf("could not encode the response: %w", err)
	}
	_, err = os.Stdout.Write(out)
	return err
}

// generateService renders one service's `encore.gen.cue`.
func generateService(svc GenService) (string, error) {
	if svc.Config == nil {
		return "", fmt.Errorf("no config type given")
	}

	f := &ast.File{}
	addComment(f, headerComment)
	f.Decls = append(f.Decls, &ast.Package{Name: ast.NewIdent(svc.Package)})

	// #Meta, whose tags are what make evaluation possible.
	meta := metaDecl()
	addComment(meta, metaComment)
	f.Decls = append(f.Decls, meta)

	// #Config, mirroring the Go type.
	configType, err := toCue(svc.Config)
	if err != nil {
		return "", err
	}
	config := &ast.Field{
		Label: ast.NewIdent("#Config"),
		Value: configType,
	}
	addComment(config, configComment)
	f.Decls = append(f.Decls, config)

	// Inlined immediately, so a config file writes the fields at the top level
	// rather than under `#Config`.
	f.Decls = append(f.Decls, &ast.EmbedDecl{Expr: ast.NewIdent("#Config")})

	// The definitions for types used more than once.
	for _, def := range svc.Defs {
		value, err := toCue(def.Type)
		if err != nil {
			return "", err
		}
		field := &ast.Field{
			Label: ast.NewIdent("#" + def.Name),
			Value: value,
		}
		if def.Doc != "" {
			addComment(field, def.Doc)
		}
		f.Decls = append(f.Decls, field)
	}

	out, err := format.Node(f, format.Simplify())
	if err != nil {
		return "", fmt.Errorf("could not format the generated CUE: %w", err)
	}
	return string(out), nil
}

// toCue maps a described type onto a CUE expression.
func toCue(t *TypeDesc) (ast.Expr, error) {
	if t == nil {
		return nil, fmt.Errorf("missing type")
	}
	switch t.Kind {
	case "builtin":
		if t.Builtin == "" {
			return nil, fmt.Errorf("builtin type with no name")
		}
		// `time.Time` arrives as a qualified name.
		if pkg, name, ok := strings.Cut(t.Builtin, "."); ok {
			return ast.NewSel(ast.NewIdent(pkg), name), nil
		}
		return ast.NewIdent(t.Builtin), nil

	case "struct":
		fields := make([]any, 0, len(t.Fields))
		for _, field := range t.Fields {
			value, err := toCue(field.Type)
			if err != nil {
				return nil, err
			}
			f := &ast.Field{
				Label: ast.NewIdent(field.Name),
				Value: value,
			}
			if field.Optional {
				// A position rather than a flag: CUE's AST marks optionality by
				// where the `?` sits, and any valid position means present.
				f.Optional = token.NoSpace.Pos()
			}
			if field.Doc != "" {
				addComment(f, field.Doc)
				// A field carrying a comment *above* it starts a new section, so it
				// is separated from the run before it by a blank line — and so the
				// formatter aligns it with its own neighbours rather than with
				// fields it is visually apart from.
				if strings.Contains(field.Doc, "\n") {
					// The comment carries the position, not the field: the blank line
					// belongs before the comment, and a field's own position is where
					// its label starts — below it.
					for _, cg := range ast.Comments(f) {
						ast.SetRelPos(cg, token.NewSection)
					}
				}
			}
			fields = append(fields, f)
		}
		return ast.NewStruct(fields...), nil

	case "list":
		elem, err := toCue(t.Elem)
		if err != nil {
			return nil, err
		}
		return ast.NewList(&ast.Ellipsis{Type: elem}), nil

	case "map":
		key, err := toCue(t.Key)
		if err != nil {
			return nil, err
		}
		value, err := toCue(t.Value)
		if err != nil {
			return nil, err
		}
		// `[string]: int` — a pattern constraint rather than a named field.
		return ast.NewStruct(ast.NewList(key), value), nil

	case "ref":
		if t.Ref == "" {
			return nil, fmt.Errorf("reference with no name")
		}
		return ast.NewIdent("#" + t.Ref), nil

	default:
		return nil, fmt.Errorf("unknown type kind %q", t.Kind)
	}
}

// addComment attaches a doc comment to a node.
//
// A single-line comment on a field becomes a trailing one, which is how the
// legacy generator reads and what a developer scanning a struct expects;
// anything longer goes above it.
func addComment(node ast.Node, text string) {
	lines := strings.Split(strings.TrimRight(text, "\n"), "\n")
	comment := &ast.CommentGroup{}
	for _, line := range lines {
		// An empty line is `//`, not `// ` — a trailing space in generated output
		// is the kind of thing that shows up in every diff of the file forever.
		marker := "//"
		if line != "" {
			marker = "// "
		}
		comment.List = append(comment.List, &ast.Comment{Text: marker + line})
	}

	_, isField := node.(*ast.Field)
	if isField && len(lines) == 1 {
		comment.Line = true
		comment.Position = 4
	} else {
		comment.Doc = true
	}
	ast.AddComment(node, comment)
}

// metaDecl builds the `#Meta` block.
//
// Fixed text rather than derived: it describes the environment Encore injects,
// which is the same for every service of every application, and the `@tag()`
// names are a contract with `cueutil.Meta.ToTags`.
func metaDecl() *ast.Field {
	tag := func(name string) []*ast.Attribute {
		return []*ast.Attribute{{Text: "@tag(" + name + ")"}}
	}
	field := func(name string, value ast.Expr, tagName, doc string) *ast.Field {
		f := &ast.Field{Label: ast.NewIdent(name), Value: value, Attrs: tag(tagName)}
		addComment(f, doc)
		return f
	}
	oneOf := func(values ...string) ast.Expr {
		var expr ast.Expr
		for _, v := range values {
			lit := ast.NewString(v)
			if expr == nil {
				expr = lit
			} else {
				expr = ast.NewBinExpr(token.OR, expr, lit)
			}
		}
		return expr
	}

	environment := ast.NewStruct(
		field("Name", ast.NewIdent("string"), "EnvName", "The name of this environment"),
		field("Type", oneOf("production", "development", "ephemeral", "test"), "EnvType",
			"The type of environment that the application is running in"),
		field("Cloud", oneOf("aws", "azure", "gcp", "encore", "local"), "CloudType",
			"The cloud provider that the application is running in"),
	)

	return &ast.Field{
		Label: ast.NewIdent("#Meta"),
		Value: ast.NewStruct(
			field("APIBaseURL", ast.NewIdent("string"), "APIBaseURL",
				"The base URL which can be used to call the API of this running application."),
			&ast.Field{Label: ast.NewIdent("Environment"), Value: environment},
		),
	}
}

const headerComment = `Code generated by encore. DO NOT EDIT.

The contents of this file are generated from the structs used in
conjunction with Encore's ` + "`config.Load[T]()`" + ` function. This file
automatically be regenerated if the data types within the struct
are changed.

For more information about this file, see:
https://encore.dev/docs/develop/config`

const metaComment = `#Meta contains metadata about the running Encore application.
The values in this struct will be injected by Encore upon deployment and can be
referenced from other config values for example when configuring a callback URL:
   CallbackURL: "\(#Meta.APIBaseURL)/webhooks.Handle` + "`" + `"`

const configComment = `#Config is the top level configuration for the application and is generated
from the Go types you've passed into ` + "`config.Load[T]()`" + `. Encore uses a definition
of this struct which is closed, such that the CUE tooling can any typos of field names.
this definition is then immediately inlined, so any fields within it are expected
as fields at the package level.`
