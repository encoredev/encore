package api

import (
	"encoding"
	"encoding/json/v2"
	"fmt"
	"reflect"
	"slices"
	"strings"
	"unicode"
)

// location is where a request or response field travels.
type location int

const (
	// locUntagged is a field without a location tag: in the query string
	// for GET, HEAD and DELETE, else in the JSON body.
	locUntagged location = iota
	locPath
	locQuery
	locHeader
	locCookie
	// locStatus is a response field tagged encore:"httpstatus": the
	// response's status code.
	locStatus
)

func (l location) String() string {
	switch l {
	case locPath:
		return "path parameter"
	case locQuery:
		return "query parameter"
	case locHeader:
		return "header"
	case locCookie:
		return "cookie"
	case locStatus:
		return "status code"
	default:
		return "body field"
	}
}

// requestTags are the location tags a request field may carry; a response
// field may carry only "header".
var requestTags = []string{"path", "query", "header", "cookie"}

var tagLocations = map[string]location{
	"path":   locPath,
	"query":  locQuery,
	"header": locHeader,
	"cookie": locCookie,
}

// field is a field of a request or response, found as encoding/json/v2
// finds it.
type field struct {
	goName string
	// jsonName is the key encoding/json/v2 gives the field.
	jsonName string
	// jsonSkipped is whether a `json:"-"` tag keeps the field out of the
	// JSON, as for a field that travels elsewhere.
	jsonSkipped bool
	index       []int
	typ         reflect.Type
	tag         reflect.StructTag
	loc         location
	// name is the name its location tag gives, or for an untagged field the
	// snake_case query parameter name it takes in the query string.
	name string
}

// fields returns the fields of struct type t as encoding/json/v2 finds
// them (its makeStructFields), each placed by the location tags of tags it
// carries: exported fields named by their JSON tag or Go name; the fields of
// embedded structs without a JSON name, and of fields tagged `embed`,
// promoted into their parent; and of several fields of one JSON name the
// shallowest, or the one with a JSON tag naming it among the shallowest, or
// none when that is a tie. A `json:"-"` tag drops an untagged field; a
// location name of "-" drops any. A type that encodes itself (its own JSON
// or text methods) keeps only its location-tagged fields: the rest are its
// methods' business.
//
// These are the rules the parser describes (crates/encore_goapi), applied to
// the type the program runs with. What encoding/json/v2 refuses in a type
// it reports itself, when the type is first encoded.
func fields(t reflect.Type, tags []string) ([]field, error) {
	type candidate struct {
		f       field
		hasName bool
	}
	hasLocation := func(tag reflect.StructTag) bool {
		if isStatus(tag) {
			return true
		}
		for _, k := range tags {
			if _, ok := tag.Lookup(k); ok {
				return true
			}
		}
		return false
	}
	selfEncoded := encodesItself(t)

	type entry struct {
		typ           reflect.Type
		index         []int
		visitChildren bool
	}
	var candidates []candidate
	var skipped []field
	seen := map[reflect.Type]bool{t: true}
	queue := []entry{{typ: t, visitChildren: true}}
	for i := 0; i < len(queue) && len(queue[i].index) < 32; i++ {
		cur := queue[i]
		for j := range cur.typ.NumField() {
			sf := cur.typ.Field(j)
			json := parseJSONTag(sf.Tag)
			index := append(append([]int(nil), cur.index...), j)
			if json.skip {
				if sf.IsExported() && hasLocation(sf.Tag) {
					skipped = append(skipped, field{
						goName: sf.Name, jsonName: sf.Name, jsonSkipped: true,
						index: index, typ: sf.Type, tag: sf.Tag,
					})
				}
				continue
			}
			if !sf.IsExported() && !sf.Anonymous {
				continue
			}
			target := sf.Type
			if target.Kind() == reflect.Pointer && target.Name() == "" {
				target = target.Elem()
			}
			embed := json.embed
			if sf.Anonymous && json.name == "" && target.Kind() == reflect.Struct {
				embed = true
			}
			if embed {
				if target.Kind() == reflect.Struct && !encodesItself(target) {
					if cur.visitChildren {
						queue = append(queue, entry{typ: target, index: index, visitChildren: !seen[target]})
					}
					seen[target] = true
				}
				// A map or jsontext.Value takes the members no field does:
				// it is not a field of its own.
				continue
			}
			if !sf.IsExported() {
				continue
			}
			name := sf.Name
			if json.name != "" {
				name = json.name
			}
			candidates = append(candidates, candidate{
				f: field{
					goName:   sf.Name,
					jsonName: name,
					index:    index,
					typ:      sf.Type,
					tag:      sf.Tag,
				},
				hasName: json.name != "",
			})
		}
	}

	// Of the candidates sharing a JSON name, the dominant one, if any.
	byName := map[string][]int{}
	for i, c := range candidates {
		byName[c.f.jsonName] = append(byName[c.f.jsonName], i)
	}
	keep := make([]bool, len(candidates))
	for _, idx := range byName {
		slices.SortStableFunc(idx, func(a, b int) int {
			x, y := candidates[a], candidates[b]
			if d := len(x.f.index) - len(y.f.index); d != 0 {
				return d
			}
			switch {
			case x.hasName && !y.hasName:
				return -1
			case !x.hasName && y.hasName:
				return 1
			}
			return 0
		})
		first := candidates[idx[0]]
		if len(idx) == 1 || len(first.f.index) != len(candidates[idx[1]].f.index) || first.hasName != candidates[idx[1]].hasName {
			keep[idx[0]] = true
		}
	}
	var kept []field
	for i, c := range candidates {
		if keep[i] {
			kept = append(kept, c.f)
		}
	}
	// Depth-first, as encoding/json/v2 encodes them.
	slices.SortFunc(kept, func(a, b field) int { return slices.Compare(a.index, b.index) })
	kept = append(kept, skipped...)

	var out []field
	for _, f := range kept {
		if isStatus(f.tag) {
			if !slices.Contains(tags, "header") || slices.Contains(tags, "path") {
				return nil, fmt.Errorf("the field %s is tagged encore:\"httpstatus\", which only a response field may be", f.goName)
			}
			f.loc = locStatus
			out = append(out, f)
			continue
		}
		var given []string
		for _, k := range tags {
			if _, ok := f.tag.Lookup(k); ok {
				given = append(given, k)
			}
		}
		switch len(given) {
		case 0:
			// json:"-" kept the field only for a location tag it lacks; a
			// type that encodes itself writes its untagged fields itself.
			if f.jsonSkipped || selfEncoded {
				continue
			}
			f.loc = locUntagged
			f.name = snakeCase(f.goName)
		case 1:
			v, _ := f.tag.Lookup(given[0])
			name, _, _ := strings.Cut(v, ",")
			if name == "-" {
				continue
			}
			if name == "" {
				return nil, fmt.Errorf("the field %s is tagged %q with no name", f.goName, given[0])
			}
			f.loc, f.name = tagLocations[given[0]], name
		default:
			return nil, fmt.Errorf("the field %s is tagged both %q and %q; a field travels in one place", f.goName, given[0], given[1])
		}
		out = append(out, f)
	}
	return out, nil
}

// jsonTag is what of a field's `json` tag decides where it is: the name it
// gives, empty for none; whether it is "-", which drops the field; and
// whether it has the embed option.
type jsonTag struct {
	name  string
	skip  bool
	embed bool
}

func parseJSONTag(tag reflect.StructTag) jsonTag {
	v, ok := tag.Lookup("json")
	if !ok {
		return jsonTag{}
	}
	if v == "-" {
		return jsonTag{skip: true}
	}
	name, opts, _ := strings.Cut(v, ",")
	out := jsonTag{name: name}
	for opt := range strings.SplitSeq(opts, ",") {
		if opt == "embed" {
			out.embed = true
		}
	}
	return out
}

var (
	jsonMarshalerType    = reflect.TypeFor[json.Marshaler]()
	jsonMarshalerToType  = reflect.TypeFor[json.MarshalerTo]()
	jsonUnmarshalerType  = reflect.TypeFor[json.Unmarshaler]()
	jsonUnmarshalerFrom  = reflect.TypeFor[json.UnmarshalerFrom]()
	textMarshalerType    = reflect.TypeFor[encoding.TextMarshaler]()
	textAppenderType     = reflect.TypeFor[encoding.TextAppender]()
	textUnmarshalerType  = reflect.TypeFor[encoding.TextUnmarshaler]()
	jsonMethodInterfaces = []reflect.Type{jsonMarshalerType, jsonMarshalerToType, jsonUnmarshalerType, jsonUnmarshalerFrom}
	textMethodInterfaces = []reflect.Type{textMarshalerType, textAppenderType, textUnmarshalerType}
)

// implementsAny reports whether t or *t implements any of ifaces, as
// encoding/json/v2 checks an addressable value.
func implementsAny(t reflect.Type, ifaces []reflect.Type) bool {
	for _, i := range ifaces {
		if t.Implements(i) || (t.Kind() != reflect.Pointer && reflect.PointerTo(t).Implements(i)) {
			return true
		}
	}
	return false
}

// encodesItself reports whether encoding/json/v2 encodes t with its own
// methods: JSON or text ones.
func encodesItself(t reflect.Type) bool {
	return implementsAny(t, jsonMethodInterfaces) || implementsAny(t, textMethodInterfaces)
}

// snakeCase is a Go identifier in snake_case, acronyms kept together:
// UserID is user_id, HTTPServer is http_server. The name an untagged field
// takes in a query string.
func snakeCase(s string) string {
	runes := []rune(s)
	var b strings.Builder
	b.Grow(len(s) + 4)
	for i, c := range runes {
		if !unicode.IsUpper(c) {
			b.WriteRune(c)
			continue
		}
		prevLower := i > 0 && (unicode.IsLower(runes[i-1]) || isASCIIDigit(runes[i-1]))
		prevUpper := i > 0 && unicode.IsUpper(runes[i-1])
		nextLower := i+1 < len(runes) && unicode.IsLower(runes[i+1])
		if prevLower || (prevUpper && nextLower) {
			b.WriteByte('_')
		}
		b.WriteRune(unicode.ToLower(c))
	}
	return b.String()
}

func isASCIIDigit(r rune) bool { return r >= '0' && r <= '9' }

// fieldByIndex is the field of v, a struct, at index, allocating the
// embedded struct pointers on the way.
func fieldByIndex(v reflect.Value, index []int) (reflect.Value, error) {
	for i, x := range index {
		if i > 0 && v.Kind() == reflect.Pointer {
			if v.IsNil() {
				if !v.CanSet() {
					return reflect.Value{}, fmt.Errorf("cannot set an embedded pointer to the unexported struct %s", v.Type().Elem())
				}
				v.Set(reflect.New(v.Type().Elem()))
			}
			v = v.Elem()
		}
		v = v.Field(x)
	}
	return v, nil
}

// fieldByIndexRead is the field of v, a struct, at index, and false when an
// embedded struct pointer on the way is nil.
func fieldByIndexRead(v reflect.Value, index []int) (reflect.Value, bool) {
	for i, x := range index {
		if i > 0 && v.Kind() == reflect.Pointer {
			if v.IsNil() {
				return reflect.Value{}, false
			}
			v = v.Elem()
		}
		v = v.Field(x)
	}
	return v, true
}

// isStatus reports whether a field's tag marks it the response's status
// code: encore:"httpstatus".
func isStatus(tag reflect.StructTag) bool {
	v, ok := tag.Lookup("encore")
	if !ok {
		return false
	}
	for opt := range strings.SplitSeq(v, ",") {
		if opt == "httpstatus" {
			return true
		}
	}
	return false
}

// checkHeaderName refuses Encore's own headers, X-Encore-…, which its
// gateways and runtimes set and read.
func checkHeaderName(f field) error {
	if strings.HasPrefix(strings.ToLower(f.name), "x-encore-") {
		return fmt.Errorf("the field %s is the header %q, but headers named X-Encore-… are Encore's own", f.goName, f.name)
	}
	return nil
}
