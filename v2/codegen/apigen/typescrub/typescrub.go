// Package typescrub computes scrub paths for schema types.
package typescrub

import (
	"go/ast"
	"maps"
	"math"
	"net/http"
	"slices"
	"strconv"

	"github.com/rs/zerolog"

	"encore.dev/appruntime/exported/scrub"
	"encr.dev/v2/internals/pkginfo"
	"encr.dev/v2/internals/schema"
)

// New constructs a new Computer.
func NewComputer(log zerolog.Logger) *Computer {
	return &Computer{
		log:       log.With().Str("component", "typescrub").Logger(),
		declCache: make(map[declCacheKey]declResult),
	}
}

// Computer computes scrub paths for types, caching the computation.
// It can safely be reused across multiple types.
// It is not safe for concurrent use.
type Computer struct {
	log zerolog.Logger

	// declCache caches the scrub paths for encountered declarations
	declCache map[declCacheKey]declResult
}

type Desc struct {
	Payload []scrub.Path

	// Headers are the names of headers whose values should be redacted entirely.
	Headers []string

	// Cookies are the names of cookies whose values should be redacted.
	Cookies []string
}

type ParseMode int

const (
	// AuthHandler specifies that the type is an auth handler.
	AuthHandler ParseMode = 1 << iota
	// DisableScrubbing specifies that scrubbing should be disabled.
	// Used for local development.
	DisableScrubbing
)

// Compute computes the scrub paths for the given typ.
// It is not safe for concurrent use.
func (c *Computer) Compute(typ schema.Type, mode ParseMode) Desc {
	if typ == nil || (mode&DisableScrubbing) != 0 {
		return Desc{}
	}

	// The param of an auth handler that takes a token is the token itself.
	if mode&AuthHandler != 0 && typ.Family() == schema.Builtin {
		return Desc{Payload: []scrub.Path{{}}}
	}

	p := &typeParser{
		c:          c,
		mode:       mode,
		recursedTo: math.MaxInt,
		partial:    make(map[declCacheKey]partialResult),
	}
	res := p.typ(typ)

	// Did we exceed the steps?
	if p.steps > maxSteps {
		c.log.Error().Msg("typescrub.Compute aborted due to exceeding max steps")
	}

	return Desc{
		Payload: res.scrub,
		Headers: res.headers,
		Cookies: res.cookies,
	}
}

const maxSteps = 10000

type typeParser struct {
	c    *Computer
	mode ParseMode

	// steps is a fail-safe to catch any potential infinite loops.
	steps int

	// stack holds the declarations being computed, outermost first.
	stack []declCacheKey

	// recursedTo is the lowest stack index that a recursive type
	// has referred back to, within the declaration being computed.
	recursedTo int

	// partial holds the results of declarations that referred back to a
	// declaration further up the stack. Those results are cut short where
	// they did so, depending on where they were reached from, so they can't
	// go in the Computer's cache. They're kept until that outer declaration
	// is done, so each declaration is computed once.
	partial map[declCacheKey]partialResult
}

type partialResult struct {
	res        declResult
	recursedTo int
}

type declCacheKey struct {
	qn   pkginfo.QualifiedName
	mode ParseMode
}

func (p *typeParser) decl(d *schema.TypeDecl) declResult {
	key := declCacheKey{d.Info.QualifiedName(), p.mode}
	if res, ok := p.c.declCache[key]; ok {
		return res
	}
	if idx := slices.Index(p.stack, key); idx >= 0 {
		// Scrub paths can't describe recursive types, so stop here.
		p.recursedTo = min(p.recursedTo, idx)
		return declResult{}
	}
	if pr, ok := p.partial[key]; ok {
		p.recursedTo = min(p.recursedTo, pr.recursedTo)
		return pr.res
	}

	idx := len(p.stack)
	p.stack = append(p.stack, key)
	outer := p.recursedTo
	p.recursedTo = idx
	res := p.typ(d.Type)
	p.stack = p.stack[:idx]

	if p.recursedTo >= idx {
		// The result doesn't depend on where the declaration was reached from.
		p.c.declCache[key] = res
		maps.DeleteFunc(p.partial, func(_ declCacheKey, pr partialResult) bool {
			return pr.recursedTo >= idx
		})
	} else {
		// Partial results that depended on this declaration being
		// in progress now depend on what it referred back to.
		for k, pr := range p.partial {
			if pr.recursedTo >= idx {
				pr.recursedTo = p.recursedTo
				p.partial[k] = pr
			}
		}
		p.partial[key] = partialResult{res: res, recursedTo: p.recursedTo}
	}
	p.recursedTo = min(outer, p.recursedTo)
	return res
}

type declResult struct {
	scrub      []scrub.Path
	typeParams []typeParamPath
	headers    []string
	cookies    []string
}

func (p *typeParser) typ(typ schema.Type) declResult {
	if typ == nil {
		return declResult{}
	}
	p.steps++
	if p.steps > maxSteps {
		return declResult{}
	}

	switch t := typ.(type) {
	case schema.NamedType:
		decl := p.decl(t.Decl())
		out := declResult{
			// Clone the paths since we're modifying them.
			scrub: slices.Clone(decl.scrub),

			// Copy the headers and cookies directly since they never get modified,
			// since we only care about the top-level type's headers and cookies.
			headers: decl.headers,
			cookies: decl.cookies,
		}

		for i, arg := range t.TypeArgs {
			argRes := p.typ(arg)
			if len(argRes.scrub) == 0 && len(argRes.typeParams) == 0 {
				// Nothing to do
				continue
			}

			// For every type parameter, find the places
			// where it's used and copy it to the combined result.
			for _, declParam := range decl.typeParams {
				if declParam.paramIdx == i {
					for _, s := range argRes.scrub {
						path := append(slices.Clone(declParam.p), s...)
						out.scrub = append(out.scrub, path)
					}
					for _, s := range argRes.typeParams {
						path := append(slices.Clone(declParam.p), s.p...)
						out.typeParams = append(out.typeParams, typeParamPath{
							p:        path,
							paramIdx: s.paramIdx,
						})
					}
				}
			}

		}
		return out

	case schema.PointerType:
		return p.typ(t.Elem)

	case schema.OptionType:
		return p.typ(t.Value)

	case schema.ListType:
		return p.typ(t.Elem)

	case schema.MapType:
		key := p.typ(t.Key)
		val := p.typ(t.Value)

		combined := declResult{
			scrub:      make([]scrub.Path, 0, len(key.scrub)+len(val.scrub)),
			typeParams: make([]typeParamPath, 0, len(key.typeParams)+len(val.typeParams)),
		}
		for i, res := range [...]declResult{key, val} {
			kind := scrub.MapKey
			if i == 1 {
				kind = scrub.MapValue
			}
			for _, e := range res.scrub {
				path := append(scrub.Path{{Kind: kind}}, e...)
				combined.scrub = append(combined.scrub, path)
			}
			for _, e := range res.typeParams {
				path := append(scrub.Path{{Kind: kind}}, e.p...)
				combined.typeParams = append(combined.typeParams, typeParamPath{p: path, paramIdx: e.paramIdx})
			}
		}
		return combined

	case schema.StructType:
		var out declResult
		for _, f := range slices.Concat(t.Fields, t.EmbeddedFields) {
			sensitive, fieldName, caseSensitive := isSensitive(f)

			// For Auth Handlers everything is sensitive.
			if (p.mode & AuthHandler) != 0 {
				sensitive = true
			}

			// The JSON encoders leave out fields tagged json:"-", so they have
			// nothing in the payload to scrub. A header or cookie field still does.
			omitted := false
			if jsonTag, err := f.Tag.Get("json"); err == nil && jsonTag.Name == "-" && len(jsonTag.Options) == 0 {
				omitted = true
			}

			// Without a JSON name, the fields of an embedded struct are
			// promoted into this object, and any other embedded type is
			// encoded under its type name.
			if f.IsAnonymous() && !caseSensitive {
				if omitted {
					continue
				}
				typ := f.Type
				if ptr, ok := typ.(schema.PointerType); ok {
					typ = ptr.Elem
				}
				if named, ok := typ.(schema.NamedType); ok && named.Decl().Type.Family() == schema.Struct {
					// If the embedded field is sensitive, so are all the promoted fields.
					mode := p.mode
					if sensitive {
						p.mode |= AuthHandler
					}
					res := p.typ(f.Type)
					p.mode = mode
					out.scrub = append(out.scrub, res.scrub...)
					out.typeParams = append(out.typeParams, res.typeParams...)
					continue
				}

				// The type name, without pointer, type arguments or package.
				expr := f.AST.Type
				if star, ok := expr.(*ast.StarExpr); ok {
					expr = star.X
				}
				switch e := expr.(type) {
				case *ast.IndexExpr:
					expr = e.X
				case *ast.IndexListExpr:
					expr = e.X
				}
				if sel, ok := expr.(*ast.SelectorExpr); ok {
					expr = sel.Sel
				}
				if id, ok := expr.(*ast.Ident); ok {
					fieldName = strconv.Quote(id.Name)
				}
			}

			if sensitive {
				// If the field is sensitive add it directly.
				if !omitted {
					out.scrub = append(out.scrub, scrub.Path{{Kind: scrub.ObjectField, FieldName: fieldName, CaseSensitive: caseSensitive}})
				}

				// If this is a header field, add it to the headers to scrub.
				if headerName, ok := isHeader(f); ok {
					out.headers = append(out.headers, headerName)
				}

				// If this is a cookie field, add it to the cookies to scrub.
				if cookieName, ok := isCookie(f); ok {
					out.cookies = append(out.cookies, cookieName)
				}
			} else if !omitted {
				// Otherwise check the type and see if there's anything to scrub within it.
				fieldRes := p.typ(f.Type)
				for _, e := range fieldRes.scrub {
					path := append(scrub.Path{{Kind: scrub.ObjectField, FieldName: fieldName, CaseSensitive: caseSensitive}}, e...)
					out.scrub = append(out.scrub, path)
				}
				for _, e := range fieldRes.typeParams {
					path := append(scrub.Path{{Kind: scrub.ObjectField, FieldName: fieldName, CaseSensitive: caseSensitive}}, e.p...)
					out.typeParams = append(out.typeParams, typeParamPath{p: path, paramIdx: e.paramIdx})
				}
			}
		}
		return out

	case schema.BuiltinType:
		// Nothing to do
		return declResult{}

	case schema.TypeParamRefType:
		return declResult{typeParams: []typeParamPath{{
			paramIdx: t.Index,
		}}}

	default:
		p.c.log.Warn().Msgf("got unexpected schema.Type %T in typescrub, skipping", t)
		return declResult{}
	}
}

func isSensitive(f schema.StructField) (sensitive bool, fieldName string, caseSensitive bool) {
	fieldName = f.Name.GetOrElse("")

	// Check for json tag override of field name
	if jsonTag, err := f.Tag.Get("json"); err == nil && jsonTag.Name != "" && jsonTag.Name != "-" {
		fieldName = jsonTag.Name
		caseSensitive = true
	}

	fieldName = strconv.Quote(fieldName) // the scrub package wants exact byte matches

	if encoreTag, err := f.Tag.Get("encore"); err == nil {
		sensitive = encoreTag.Name == "sensitive" || slices.Contains(encoreTag.Options, "sensitive")
	}
	return sensitive, fieldName, caseSensitive
}

// isHeader reports whether f is a header field, and if so its header name.
// The name is canonicalized since the runtime looks it up in an http.Header.
func isHeader(f schema.StructField) (headerName string, ok bool) {
	if headerTag, err := f.Tag.Get("header"); err == nil {
		name := headerTag.Name
		if name == "" {
			name = f.Name.GetOrElse("")
		}
		return http.CanonicalHeaderKey(name), true
	}
	return "", false
}

func isCookie(f schema.StructField) (cookieName string, ok bool) {
	if cookieTag, err := f.Tag.Get("cookie"); err == nil {
		name := cookieTag.Name
		if name == "" {
			name = f.Name.GetOrElse("")
		}
		return name, true
	}
	return "", false
}

type typeParamPath struct {
	p        scrub.Path
	paramIdx int
}
