package typescrub

import (
	"bytes"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"strconv"
	"strings"
	"testing"

	qt "github.com/frankban/quicktest"
	"github.com/rogpeppe/go-internal/txtar"
	"github.com/rs/zerolog"

	"encore.dev/appruntime/exported/scrub"
	"encr.dev/v2/app"
	"encr.dev/v2/internals/schema"
	"encr.dev/v2/internals/testutil"
	"encr.dev/v2/parser"
)

func TestScrub(t *testing.T) {
	c := qt.New(t)
	reqType := testParse(c, `
-- svc/svc.go --
package svc
import (
	"context"
	"encore.dev/types/option"
)

type Params struct {
	Foo string SCRUB

	NestedScrub struct {
		Inner string SCRUB
	} SCRUB

	Nested struct {
		Inner string SCRUB
	}

	List []string SCRUB
	ListInner []struct { Inner string SCRUB }

	RecurseScrub *Params SCRUB
	// Ideally this should yield nested scrubs but we don't support that yet.
	Recurse *Params

	Gen      Generic[string]
	GenScrub Generic[string] SCRUB
	GenInner Generic[Bar]
	Multi    NestedGeneric[string, Bar]

	Option option.Option[Generic[string]]
	OptionScrub option.Option[Generic[string]] SCRUB

	MapOne map[Generic[Bar]]NestedGeneric[string, Bar]
	MapTwo GenericMap[Bar, NestedGeneric[string, Bar]]

	JsonKey string `+"`"+`json:"json_key" encore:"sensitive"`+"`"+`
	Header string `+"`"+`header:"X-Header" encore:"sensitive"`+"`"+`
}

type Generic[T any] struct {
	Foo T
	FooScrub T SCRUB
}

type NestedGeneric[A any, B any] struct {
	One NestedGenericTwo[B, string]
	Two B
}

type NestedGenericTwo[A any, B any] struct {
	Alpha A
	Beta B
}

type GenericMap[K comparable, V any] struct {
	Foo map[K]V
}

type Bar struct {
	Scrub string SCRUB
}

//encore:api public
func Foo(ctx context.Context, p *Params) error { return nil }
`)[0]

	cmp := NewComputer(zerolog.New(os.Stdout))
	res := cmp.Compute(reqType, 0)

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}
	fCase := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name), CaseSensitive: true}
	}
	mapKey := scrub.PathEntry{Kind: scrub.MapKey}
	mapVal := scrub.PathEntry{Kind: scrub.MapValue}

	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{
		{f("Foo")},
		{f("NestedScrub")},
		{f("Nested"), f("Inner")},
		{f("List")},
		{f("ListInner"), f("Inner")},
		{f("RecurseScrub")},
		{f("Gen"), f("FooScrub")},
		{f("GenScrub")},
		{f("GenInner"), f("FooScrub")},
		{f("GenInner"), f("Foo"), f("Scrub")},
		{f("Multi"), f("One"), f("Alpha"), f("Scrub")},
		{f("Multi"), f("Two"), f("Scrub")},

		{f("Option"), f("FooScrub")},
		{f("OptionScrub")},

		{f("MapOne"), mapKey, f("FooScrub")},
		{f("MapOne"), mapKey, f("Foo"), f("Scrub")},
		{f("MapOne"), mapVal, f("One"), f("Alpha"), f("Scrub")},
		{f("MapOne"), mapVal, f("Two"), f("Scrub")},
		{f("MapTwo"), f("Foo"), mapKey, f("Scrub")},
		{f("MapTwo"), f("Foo"), mapVal, f("One"), f("Alpha"), f("Scrub")},
		{f("MapTwo"), f("Foo"), mapVal, f("Two"), f("Scrub")},
		{fCase("json_key")},
		{f("Header")},
	})

	c.Assert(res.Headers, qt.DeepEquals, []string{"X-Header"})
}

func TestScrubAuthHandler(t *testing.T) {
	c := qt.New(t)
	reqType := testParse(c, `
-- svc/svc.go --
package svc
import "context"

type Params struct {
	Header string `+"`"+`header:"Foo"`+"`"+`
	Lower string `+"`"+`header:"x-api-key"`+"`"+`
	Query string `+"`"+`query:"query"`+"`"+`
	Cookie string `+"`"+`cookie:"session"`+"`"+`
	Other string
}

//encore:api public
func Foo(ctx context.Context, p *Params) error { return nil }
`)[0]

	cmp := NewComputer(zerolog.New(os.Stdout))
	res := cmp.Compute(reqType, AuthHandler)

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}

	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{
		{f("Header")},
		{f("Lower")},
		{f("Query")},
		{f("Cookie")},
		{f("Other")},
	})

	// Header names are canonicalized, as the runtime matches them against an http.Header.
	c.Assert(res.Headers, qt.DeepEquals, []string{"Foo", "X-Api-Key"})
	c.Assert(res.Cookies, qt.DeepEquals, []string{"session"})
}

func TestScrubEmbedded(t *testing.T) {
	c := qt.New(t)
	reqType := testParse(c, `
-- svc/svc.go --
package svc
import "context"

type Params struct {
	Secrets
	*Token SCRUB
	Named `+"`"+`json:"named"`+"`"+`
	Secret SCRUB
	Labels
	// Invalid tags on embedded fields were never reported, so they still aren't.
	Extra `+"`"+`encore:sensitive`+"`"+`
	Name string
}

type Secret string

type Labels map[string]Named

type Extra struct {
	Note string
}

type Secrets struct {
	Password string SCRUB
}

type Token struct {
	Value string
}

type Named struct {
	Key string SCRUB
}

//encore:api public
func Foo(ctx context.Context, p *Params) error { return nil }
`)[0]

	cmp := NewComputer(zerolog.New(os.Stdout))
	res := cmp.Compute(reqType, 0)

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}
	fCase := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name), CaseSensitive: true}
	}

	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{
		{f("Password")},
		{f("Value")},
		{fCase("named"), f("Key")},
		{f("Secret")},
		{f("Labels"), {Kind: scrub.MapValue}, f("Key")},
	})
}

func TestScrubOmittedFields(t *testing.T) {
	c := qt.New(t)
	reqType := testParse(c, `
-- svc/svc.go --
package svc
import "context"

type Params struct {
	Hidden `+"`"+`json:"-"`+"`"+`
	Internal string `+"`"+`json:"-" encore:"sensitive"`+"`"+`
	Token    string `+"`"+`header:"X-Token" json:"-" encore:"sensitive"`+"`"+`
	Name     string
}

type Hidden struct {
	Name string SCRUB
}

//encore:api public
func Foo(ctx context.Context, p *Params) error { return nil }
`)[0]

	cmp := NewComputer(zerolog.New(os.Stdout))
	res := cmp.Compute(reqType, 0)

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}

	// The default encoders leave json:"-" fields out, but a custom MarshalJSON
	// can still emit them, and then these paths are what redacts them.
	// Also redacting the visible Name is the lesser problem.
	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{
		{f("Internal")},
		{f("Token")},
		{f("Name")},
	})
	c.Assert(res.Headers, qt.DeepEquals, []string{"X-Token"})
}

func TestScrubAuthHandlerToken(t *testing.T) {
	c := qt.New(t)
	cmp := NewComputer(zerolog.New(os.Stdout))
	res := cmp.Compute(schema.BuiltinType{Kind: schema.String}, AuthHandler)

	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{{}})
	c.Assert(string(scrub.JSON([]byte(`"tok_live_abc"`), res.Payload, []byte(`"[REDACTED]"`))), qt.Equals, `"[REDACTED]"`)
}

func TestScrubRecursive(t *testing.T) {
	c := qt.New(t)
	reqTypes := testParse(c, `
-- svc/svc.go --
package svc
import "context"

type User struct {
	Password string SCRUB
	Friends  []Friend
}

type Friend struct {
	Since string
	User  *User
}

type Both struct {
	U *User
	F *Friend
}

//encore:api public
func A(ctx context.Context, p *User) error { return nil }

//encore:api public
func B(ctx context.Context, p *Friend) error { return nil }

//encore:api public
func C(ctx context.Context, p *Both) error { return nil }
`)

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}

	// Computing User first must not leave an incomplete result for Friend
	// behind for later types to use.
	cmp := NewComputer(zerolog.New(os.Stdout))
	c.Assert(cmp.Compute(reqTypes[0], 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("Password")},
	})
	c.Assert(cmp.Compute(reqTypes[1], 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("User"), f("Password")},
	})
	c.Assert(cmp.Compute(reqTypes[2], 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("U"), f("Password")},
		{f("F"), f("User"), f("Password")},
	})
}

func TestScrubRecursiveGeneric(t *testing.T) {
	c := qt.New(t)
	reqType := testParse(c, `
-- svc/svc.go --
package svc
import "context"

type Node[T any] struct {
	Value  T
	Secret string SCRUB
	Next   *Node[T]
}

type Bar struct {
	Scrub string SCRUB
}

//encore:api public
func Foo(ctx context.Context, p *Node[Bar]) error { return nil }
`)[0]

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}

	cmp := NewComputer(zerolog.New(os.Stdout))
	c.Assert(cmp.Compute(reqType, 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("Secret")},
		{f("Value"), f("Scrub")},
	})
}

// Types that all refer to each other must not make the computation blow up.
// They have nothing to scrub, since the number of paths through them would
// grow exponentially, and it's the walk this test is about.
func TestScrubRecursiveDense(t *testing.T) {
	c := qt.New(t)
	const n = 8
	var code strings.Builder
	code.WriteString("-- svc/svc.go --\npackage svc\nimport \"context\"\n")
	for i := range n {
		fmt.Fprintf(&code, "type T%d struct {\n", i)
		for j := range n {
			if j != i {
				fmt.Fprintf(&code, "\tF%d *T%d\n", j, j)
			}
		}
		code.WriteString("}\n")
	}
	code.WriteString("//encore:api public\nfunc Foo(ctx context.Context, p *T0) error { return nil }\n")
	reqType := testParse(c, code.String())[0]

	var log bytes.Buffer
	cmp := NewComputer(zerolog.New(&log))
	cmp.Compute(reqType, 0)
	c.Assert(log.String(), qt.Not(qt.Contains), "exceeding max steps")
}

// testParse parses the given txtar code and returns the request schema.Types
// of the endpoints in the first service.
func testParse(c *qt.C, code string) []schema.Type {
	c.Helper()
	code = strings.ReplaceAll(code, "SCRUB", "`encore:\"sensitive\"`")
	ar := txtar.Parse([]byte(code))

	tc := testutil.NewContext(c, false, ar)
	tc.FailTestOnErrors()

	// Create a go.mod file if it doesn't already exist.
	modPath := tc.MainModuleDir.Join("go.mod").ToIO()
	if _, err := os.Stat(modPath); err != nil {
		if !errors.Is(err, fs.ErrNotExist) {
			c.Fatal(err)
		}
		modContents := "module example.com\nrequire encore.dev v1.52.0"
		err := os.WriteFile(modPath, []byte(modContents), 0644)
		c.Assert(err, qt.IsNil)
	}

	tc.GoModTidy()
	tc.GoModDownload()

	p := parser.NewParser(tc.Context)
	parserResult := p.Parse()
	appDesc := app.ValidateAndDescribe(tc.Context, parserResult)

	svc := appDesc.Services[0]
	fw, ok := svc.Framework.Get()
	if !ok {
		c.Fatal("service has no framework")
	}
	var reqTypes []schema.Type
	for _, ep := range fw.Endpoints {
		if ep.Request == nil {
			c.Fatalf("endpoint %s has no request type", ep.Name)
		}
		reqTypes = append(reqTypes, ep.Request)
	}
	return reqTypes
}
