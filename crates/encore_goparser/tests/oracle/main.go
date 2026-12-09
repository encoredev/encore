package main

import (
	"encoding/json/jsontext"
	"encoding/json/v2"
	"flag"
	"fmt"
	"go/ast"
	"go/parser"
	"go/scanner"
	"go/token"
	"io"
	"os"
	"reflect"
	"sort"
	"strings"
)

type position struct {
	Filename string `json:"filename"`
	Offset   int    `json:"offset"`
	Line     int    `json:"line"`
	Column   int    `json:"column"`
}

type scanError struct {
	Position position `json:"position"`
	Message  string   `json:"message"`
}

type scannedToken struct {
	Position position `json:"position"`
	Token    string   `json:"token"`
	Literal  string   `json:"literal"`
}

type scanOutput struct {
	Tokens []scannedToken `json:"tokens"`
	Errors []scanError    `json:"errors"`
}

type parseError struct {
	Position position `json:"position"`
	Message  string   `json:"message"`
}

type parseOutput struct {
	AST    any          `json:"ast"`
	Errors []parseError `json:"errors"`
}

func main() {
	if len(os.Args) < 2 {
		fatalf("usage: oracle <scanner|parser> [flags]")
	}

	cmd := os.Args[1]
	args := os.Args[2:]
	switch cmd {
	case "scanner":
		runScanner(args)
	case "parser":
		runParser(args)
	default:
		fatalf("unknown oracle command %q", cmd)
	}
}

func runScanner(args []string) {
	fs := flag.NewFlagSet("scanner", flag.ExitOnError)
	filename := fs.String("filename", "input.go", "input filename")
	modeBits := fs.Uint("mode", 0, "scanner mode bits")
	_ = fs.Parse(args)

	src, err := io.ReadAll(os.Stdin)
	if err != nil {
		fatalf("read stdin: %v", err)
	}

	fset := token.NewFileSet()
	file := fset.AddFile(*filename, -1, len(src))
	errors := make([]scanError, 0)
	var s scanner.Scanner
	s.Init(file, src, func(pos token.Position, msg string) {
		errors = append(errors, scanError{Position: convertPosition(pos), Message: msg})
	}, scanner.Mode(*modeBits))

	tokens := make([]scannedToken, 0)
	for {
		pos, tok, lit := s.Scan()
		tokens = append(tokens, scannedToken{
			Position: convertPosition(fset.Position(pos)),
			Token:    tok.String(),
			Literal:  lit,
		})
		if tok == token.EOF {
			break
		}
	}

	writeJSON(scanOutput{Tokens: tokens, Errors: errors})
}

func runParser(args []string) {
	fs := flag.NewFlagSet("parser", flag.ExitOnError)
	kind := fs.String("kind", "file", "file or expr")
	filename := fs.String("filename", "input.go", "input filename")
	modeBits := fs.Uint("mode", 0, "parser mode bits")
	_ = fs.Parse(args)

	src, err := io.ReadAll(os.Stdin)
	if err != nil {
		fatalf("read stdin: %v", err)
	}

	fset := token.NewFileSet()
	mode := parser.Mode(*modeBits)
	var astValue any
	var parseErr error
	switch *kind {
	case "file":
		var file *ast.File
		file, parseErr = parser.ParseFile(fset, *filename, src, mode)
		if file != nil {
			astValue = normalize(fset, reflect.ValueOf(file))
		}
	case "expr":
		var expr ast.Expr
		expr, parseErr = parser.ParseExprFrom(fset, *filename, src, mode)
		if expr != nil {
			astValue = normalize(fset, reflect.ValueOf(expr))
		}
	default:
		fatalf("unknown parser kind %q", *kind)
	}

	writeJSON(parseOutput{AST: astValue, Errors: convertErrors(parseErr)})
}

func convertErrors(err error) []parseError {
	if err == nil {
		return []parseError{}
	}
	out := make([]parseError, 0)
	if list, ok := err.(scanner.ErrorList); ok {
		sort.Sort(list)
		for _, e := range list {
			out = append(out, parseError{Position: convertPosition(e.Pos), Message: e.Msg})
		}
		return out
	}
	return []parseError{{Message: err.Error()}}
}

var (
	tokenPosType = reflect.TypeOf(token.NoPos)
	tokenTokType = reflect.TypeOf(token.ILLEGAL)
)

func normalize(fset *token.FileSet, v reflect.Value) any {
	if !v.IsValid() {
		return nil
	}
	if v.Type() == tokenPosType {
		return convertPosition(fset.Position(v.Interface().(token.Pos)))
	}
	if v.Type() == tokenTokType {
		return v.Interface().(token.Token).String()
	}

	switch v.Kind() {
	case reflect.Interface, reflect.Pointer:
		if v.IsNil() {
			return nil
		}
		return normalize(fset, v.Elem())
	case reflect.Bool:
		return v.Bool()
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return v.Int()
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64, reflect.Uintptr:
		return v.Uint()
	case reflect.Float32, reflect.Float64:
		return v.Float()
	case reflect.String:
		return v.String()
	case reflect.Slice, reflect.Array:
		if v.Kind() == reflect.Slice && v.IsNil() {
			return nil
		}
		items := make([]any, 0, v.Len())
		for i := 0; i < v.Len(); i++ {
			items = append(items, normalize(fset, v.Index(i)))
		}
		return items
	case reflect.Map:
		if v.IsNil() {
			return nil
		}
		keys := v.MapKeys()
		sort.Slice(keys, func(i, j int) bool {
			return fmt.Sprint(keys[i].Interface()) < fmt.Sprint(keys[j].Interface())
		})
		out := make(map[string]any, len(keys))
		for _, key := range keys {
			out[fmt.Sprint(key.Interface())] = normalize(fset, v.MapIndex(key))
		}
		return out
	case reflect.Struct:
		return normalizeStruct(fset, v)
	default:
		if v.CanInterface() {
			return fmt.Sprint(v.Interface())
		}
		return nil
	}
}

func normalizeStruct(fset *token.FileSet, v reflect.Value) any {
	t := v.Type()
	out := make(map[string]any)
	if isAstType(t) {
		out["node"] = "*" + t.PkgPath() + "." + t.Name()
		if v.CanAddr() {
			if n, ok := v.Addr().Interface().(ast.Node); ok {
				out["Pos"] = convertPosition(fset.Position(n.Pos()))
				out["End"] = convertPosition(fset.Position(n.End()))
			}
		}
	}
	for i := 0; i < v.NumField(); i++ {
		field := t.Field(i)
		if field.PkgPath != "" || skipField(t, field.Name) {
			continue
		}
		out[field.Name] = normalize(fset, v.Field(i))
	}
	return out
}

func isAstType(t reflect.Type) bool {
	if t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	return t.PkgPath() == "go/ast"
}

func skipField(t reflect.Type, name string) bool {
	if t.PkgPath() != "go/ast" {
		return false
	}
	switch name {
	case "Obj", "Scope", "Unresolved":
		return true
	default:
		return false
	}
}

func convertPosition(pos token.Position) position {
	return position{
		Filename: pos.Filename,
		Offset:   pos.Offset,
		Line:     pos.Line,
		Column:   pos.Column,
	}
}

func writeJSON(v any) {
	// Sorted keys, as encoding/json v1 wrote them, keep the output readable
	// when diffed by hand; the test compares it as a value either way.
	if err := json.MarshalWrite(os.Stdout, v, json.Deterministic(true), jsontext.WithIndent("  ")); err != nil {
		fatalf("encode json: %v", err)
	}
}

func fatalf(format string, args ...any) {
	msg := fmt.Sprintf(format, args...)
	if !strings.HasSuffix(msg, "\n") {
		msg += "\n"
	}
	_, _ = os.Stderr.WriteString(msg)
	os.Exit(2)
}
