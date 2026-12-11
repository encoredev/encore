package metascrub

import (
	"bytes"
	"context"
	"fmt"
	"os"
	"strconv"
	"strings"
	"testing"

	qt "github.com/frankban/quicktest"
	"github.com/rogpeppe/go-internal/txtar"
	"github.com/rs/zerolog"

	"encore.dev/appruntime/exported/scrub"
	"encr.dev/cli/daemon/apps"
	"encr.dev/pkg/builder"
	meta "encr.dev/proto/encore/parser/meta/v1"
	schema "encr.dev/proto/encore/parser/schema/v1"
	"encr.dev/v2/v2builder"
)

func TestScrub(t *testing.T) {
	c := qt.New(t)
	md := testParse(c, `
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
	Cookie string `+"`"+`cookie:"session" encore:"sensitive"`+"`"+`
	PlainCookie string `+"`"+`cookie:"theme"`+"`"+`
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
`)

	cmp := New(md, zerolog.New(os.Stdout))
	rpc := md.Svcs[0].Rpcs[0]
	res := cmp.Compute(rpc.RequestSchema, 0)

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
		{f("Cookie")},
	})

	c.Assert(res.Headers, qt.DeepEquals, []string{"X-Header"})
	c.Assert(res.Cookies, qt.DeepEquals, []string{"session"})
}

func TestScrubAuthHandler(t *testing.T) {
	c := qt.New(t)
	md := testParse(c, `
-- svc/svc.go --
package svc
import "context"

type Params struct {
	Header string `+"`"+`header:"Foo"`+"`"+`
	Query string `+"`"+`query:"query"`+"`"+`
	Cookie string `+"`"+`cookie:"session"`+"`"+`
	Other string
}

//encore:api public
func Foo(ctx context.Context, p *Params) error { return nil }
`)

	cmp := New(md, zerolog.New(os.Stdout))
	rpc := md.Svcs[0].Rpcs[0]
	res := cmp.Compute(rpc.RequestSchema, AuthHandler)

	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}

	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{
		{f("Header")},
		{f("Query")},
		{f("Cookie")},
		{f("Other")},
	})

	c.Assert(res.Headers, qt.DeepEquals, []string{"Foo"})
	c.Assert(res.Cookies, qt.DeepEquals, []string{"session"})
}

func TestScrubAuthHandlerToken(t *testing.T) {
	c := qt.New(t)
	cmp := New(&meta.Data{}, zerolog.New(os.Stdout))
	res := cmp.Compute(&schema.Type{Typ: &schema.Type_Builtin{Builtin: schema.Builtin_STRING}}, AuthHandler)

	c.Assert(res.Payload, qt.DeepEquals, []scrub.Path{{}})
	c.Assert(string(scrub.JSON([]byte(`"tok_live_abc"`), res.Payload, []byte(`"[REDACTED]"`))), qt.Equals, `"[REDACTED]"`)
}

func TestScrubRecursive(t *testing.T) {
	c := qt.New(t)
	md := testParse(c, `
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

	req := func(name string) *schema.Type {
		for _, rpc := range md.Svcs[0].Rpcs {
			if rpc.Name == name {
				return rpc.RequestSchema
			}
		}
		c.Fatalf("rpc %s not found", name)
		return nil
	}
	f := func(name string) scrub.PathEntry {
		return scrub.PathEntry{Kind: scrub.ObjectField, FieldName: strconv.Quote(name)}
	}

	// Computing User first must not leave an incomplete result for Friend
	// behind for later types to use.
	cmp := New(md, zerolog.New(os.Stdout))
	c.Assert(cmp.Compute(req("A"), 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("Password")},
	})
	c.Assert(cmp.Compute(req("B"), 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("User"), f("Password")},
	})
	c.Assert(cmp.Compute(req("C"), 0).Payload, qt.DeepEquals, []scrub.Path{
		{f("U"), f("Password")},
		{f("F"), f("User"), f("Password")},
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
	md := testParse(c, code.String())

	var log bytes.Buffer
	cmp := New(md, zerolog.New(&log))
	cmp.Compute(md.Svcs[0].Rpcs[0].RequestSchema, 0)
	c.Assert(log.String(), qt.Not(qt.Contains), "exceeding max steps")
}

func testParse(c *qt.C, code string) *meta.Data {
	code = strings.ReplaceAll(code, "SCRUB", "`encore:\"sensitive\"`")
	ar := txtar.Parse([]byte(code))
	ar.Files = append(ar.Files, txtar.File{Name: "go.mod", Data: []byte("module test\n\nrequire (\n\tencore.dev v1.52.1\n)\n")})

	root := c.TempDir()
	err := txtar.Write(ar, root)
	c.Assert(err, qt.IsNil)

	bld := v2builder.New()
	ctx := context.Background()

	app := apps.NewInstance(root, "test", "")
	prepareResult, err := bld.Prepare(ctx, builder.PrepareParams{
		Build:      builder.DefaultBuildInfo(),
		App:        app,
		WorkingDir: ".",
	})
	c.Assert(err, qt.IsNil)
	res, err := bld.Parse(ctx, builder.ParseParams{
		Build:       builder.DefaultBuildInfo(),
		App:         app,
		Experiments: nil,
		WorkingDir:  ".",
		ParseTests:  false,
		Prepare:     prepareResult,
	})
	c.Assert(err, qt.IsNil)
	return res.Meta
}
