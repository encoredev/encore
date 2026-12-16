//! Go types as `encoding/json/v2` encodes them: one test per rule of the
//! schema lowering (see `schema.rs`), each against the declaration of a type
//! an endpoint returns, with stand-ins for the standard library packages
//! whose types have JSON or text methods.

use encore_gotypes::testing::{TestDatabase, TestWorkspace};

use crate::model::*;
use crate::{Analysis, ServiceKey, analyze};

/// Stand-ins for the packages whose types the rules single out, with the
/// methods that matter.
fn with_deps(ws: TestWorkspace) -> TestWorkspace {
    ws.dep(
        "time",
        "time",
        &[(
            "time.go",
            "package time\n\ntype Time struct{ wall uint64 }\n\nfunc (t Time) MarshalJSON() ([]byte, error) { return nil, nil }\nfunc (t *Time) UnmarshalJSON(b []byte) error { return nil }\nfunc (t Time) MarshalText() ([]byte, error) { return nil, nil }\nfunc (t *Time) UnmarshalText(b []byte) error { return nil }\n\ntype Duration int64\n\nfunc (d Duration) String() string { return \"\" }\n",
        )],
    )
    .dep(
        "encoding/json",
        "json",
        &[(
            "json.go",
            "package json\n\ntype RawMessage []byte\n\nfunc (m RawMessage) MarshalJSON() ([]byte, error) { return m, nil }\nfunc (m *RawMessage) UnmarshalJSON(b []byte) error { return nil }\n",
        )],
    )
    .dep(
        "encoding/json/jsontext",
        "jsontext",
        &[(
            "jsontext.go",
            "package jsontext\n\ntype Value []byte\n\nfunc (v Value) MarshalJSON() ([]byte, error) { return v, nil }\nfunc (v *Value) UnmarshalJSON(b []byte) error { return nil }\n",
        )],
    )
    .dep(
        "github.com/google/uuid",
        "uuid",
        &[(
            "uuid.go",
            "package uuid\n\ntype UUID [16]byte\n\nfunc (u UUID) MarshalText() ([]byte, error) { return nil, nil }\nfunc (u *UUID) UnmarshalText(b []byte) error { return nil }\n",
        )],
    )
    .dep(
        "net/http",
        "http",
        &[(
            "http.go",
            "package http\n\nimport \"time\"\n\ntype Cookie struct {\n\tName string\n\tValue string\n\tPath string\n\tExpires time.Time\n\tMaxAge int\n\tSecure bool\n\tHttpOnly bool\n}\n\ntype ResponseWriter interface{ Write([]byte) (int, error) }\n\ntype Request struct{ Method string }\n",
        )],
    )
    .dep(
        "net/netip",
        "netip",
        &[(
            "netip.go",
            "package netip\n\ntype Addr struct{ hi, lo uint64 }\n\nfunc (a Addr) AppendText(b []byte) ([]byte, error) { return b, nil }\nfunc (a Addr) MarshalText() ([]byte, error) { return nil, nil }\nfunc (a *Addr) UnmarshalText(b []byte) error { return nil }\n",
        )],
    )
}

const IMPORTS: &str = "package users\n\nimport (\n\t\"context\"\n\t\"encoding/json\"\n\t\"encoding/json/jsontext\"\n\t\"net/http\"\n\t\"net/netip\"\n\t\"time\"\n\n\t\"framework.encore.dev/v2/api\"\n\t\"github.com/google/uuid\"\n)\n\nvar (\n\t_ = json.RawMessage(nil)\n\t_ jsontext.Value\n\t_ http.Cookie\n\t_ netip.Addr\n\t_ time.Time\n\t_ uuid.UUID\n)\n\ntype Service struct{}\n";

/// Analyzes the service `users` whose `users.go` holds `body` after the
/// imports.
fn run(body: &str) -> Analysis {
    let db = TestDatabase::new();
    let src = format!("{IMPORTS}{body}");
    let ws = with_deps(TestWorkspace::new().file("users/users.go", &src));
    let (ws, _) = ws.build(&db);
    let key = ServiceKey::new(&db, "users".to_string(), "/app/users".to_string());
    analyze(&db, ws, key).clone()
}

/// The members of the struct type `name`, declared by `types`, which an
/// endpoint returns; there must be no diagnostics.
fn members(types: &str, name: &str) -> (Vec<StructField>, Option<Box<Schema>>) {
    let a = run(&format!(
        "{types}\nvar API = api.Service[*Service]{{\n\tRoutes: api.Routes[*Service]{{\n\t\t\"/users.Get\": {{Handle: api.NoReq((*Service).Get)}},\n\t}},\n}}\nfunc (s *Service) Get(ctx context.Context) (*{name}, error) {{ return nil, nil }}\n"
    ));
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let decl = a
        .api
        .types
        .iter()
        .find(|t| t.ty.name == name)
        .unwrap_or_else(|| panic!("no declaration of {name}: {:#?}", a.api.types));
    match &decl.schema.kind {
        SchemaKind::Struct { fields, additional } => (fields.clone(), additional.clone()),
        other => panic!("{name} is not a struct: {other:#?}"),
    }
}

/// The member named `name`.
fn member<'a>(fields: &'a [StructField], name: &str) -> &'a StructField {
    fields
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no member {name:?}: {fields:#?}"))
}

/// The schema of a single field `F` of type `ty` (with `tag`, if any).
fn field(ty: &str, tag: &str) -> StructField {
    let (fields, _) = members(&format!("type T struct {{\n\tF {ty} {tag}\n}}\n"), "T");
    member(&fields, "F").clone()
}

/// The diagnostics of an endpoint returning `*T`, declared by `types`.
fn errors(types: &str) -> Vec<String> {
    run(&format!(
        "{types}\nvar API = api.Service[*Service]{{\n\tRoutes: api.Routes[*Service]{{\n\t\t\"/users.Get\": {{Handle: api.NoReq((*Service).Get)}},\n\t}},\n}}\nfunc (s *Service) Get(ctx context.Context) (*T, error) {{ return nil, nil }}\n"
    ))
    .diagnostics
    .into_iter()
    .map(|d| d.message)
    .collect()
}

fn assert_error(types: &str, wanted: &str) {
    let errs = errors(types);
    assert!(
        errs.iter().any(|e| e.contains(wanted)),
        "{types}\nwanted {wanted:?}, got {errs:#?}"
    );
}

fn int(bits: u8, unsigned: bool) -> SchemaKind {
    SchemaKind::Int {
        bits,
        unsigned,
        stringified: false,
    }
}

fn string() -> SchemaKind {
    SchemaKind::String(StringFormat::Plain)
}

// ---- default representations ------------------------------------------------

#[test]
fn basic_kinds_are_themselves() {
    for (ty, kind) in [
        ("bool", SchemaKind::Bool),
        ("string", string()),
        ("int", int(64, false)),
        ("int8", int(8, false)),
        ("int16", int(16, false)),
        ("int32", int(32, false)),
        ("rune", int(32, false)),
        ("int64", int(64, false)),
        ("uint", int(64, true)),
        ("uint8", int(8, true)),
        ("byte", int(8, true)),
        ("uint16", int(16, true)),
        ("uint32", int(32, true)),
        ("uint64", int(64, true)),
        ("uintptr", int(64, true)),
        (
            "float32",
            SchemaKind::Float {
                bits: 32,
                stringified: false,
            },
        ),
        (
            "float64",
            SchemaKind::Float {
                bits: 64,
                stringified: false,
            },
        ),
    ] {
        let f = field(ty, "");
        assert_eq!(f.schema.kind, kind, "{ty}");
        assert!(!f.schema.nullable && !f.optional, "{ty}");
    }
}

#[test]
fn bytes_are_base64_and_a_byte_array_has_a_length() {
    assert_eq!(
        field("[]byte", "").schema.kind,
        SchemaKind::Bytes { len: None }
    );
    assert_eq!(
        field("[16]byte", "").schema.kind,
        SchemaKind::Bytes { len: Some(16) }
    );
    // A type of byte is still a byte.
    let (fields, _) = members("type B byte\n\ntype T struct{ F []B }\n", "T");
    assert_eq!(
        member(&fields, "F").schema.kind,
        SchemaKind::Bytes { len: None }
    );
    // But not one with methods of its own: then each is itself.
    let (fields, _) = members(
        "type B byte\n\nfunc (b B) MarshalText() ([]byte, error) { return nil, nil }\n\ntype T struct{ F []B }\n",
        "T",
    );
    assert_eq!(
        member(&fields, "F").schema.kind,
        SchemaKind::array(Schema::new(string()))
    );
}

#[test]
fn slices_and_arrays_are_arrays_and_never_null() {
    let f = field("[]string", "");
    assert_eq!(f.schema.kind, SchemaKind::array(Schema::new(string())));
    // A nil slice encodes as [] in v2.
    assert!(!f.schema.nullable);
    assert_eq!(
        field("[3]int", "").schema.kind,
        SchemaKind::Array {
            items: Box::new(Schema::new(int(64, false))),
            len: Some(3),
        }
    );
    assert_eq!(
        field("[][]bool", "").schema.kind,
        SchemaKind::array(Schema::new(SchemaKind::array(Schema::new(
            SchemaKind::Bool
        ))))
    );
}

#[test]
fn maps_are_objects_keyed_by_strings_numbers_or_text() {
    for (ty, key) in [
        ("map[string]int", string()),
        ("map[int64]int", int(64, false)),
        ("map[uint8]int", int(8, true)),
        (
            "map[float64]int",
            SchemaKind::Float {
                bits: 64,
                stringified: false,
            },
        ),
        ("map[netip.Addr]int", string()),
    ] {
        let f = field(ty, "");
        let SchemaKind::Map { key: k, value } = &f.schema.kind else {
            panic!("{ty}: {:#?}", f.schema)
        };
        assert_eq!(k.kind, key, "{ty}");
        assert_eq!(value.kind, int(64, false), "{ty}");
        // A nil map encodes as {} in v2.
        assert!(!f.schema.nullable, "{ty}");
    }
    for ty in ["map[bool]int", "map[[2]int]int", "map[struct{ A int }]int"] {
        assert_error(
            &format!("type T struct{{ F {ty} }}\n"),
            "a map's keys must be strings, numbers or types with MarshalText",
        );
    }
}

#[test]
fn pointers_and_interfaces_may_be_null() {
    let f = field("*int", "");
    assert_eq!(f.schema.kind, int(64, false));
    assert!(f.schema.nullable);
    // A pointer is written as null when nil, so the member is still there.
    assert!(!f.optional);
    let f = field("**string", "");
    assert_eq!(f.schema.kind, string());
    assert!(f.schema.nullable);
    assert_eq!(field("any", "").schema.kind, SchemaKind::Any);
    assert_eq!(field("interface{ M() }", "").schema.kind, SchemaKind::Any);
}

#[test]
fn well_known_types() {
    assert_eq!(
        field("time.Time", "").schema.kind,
        SchemaKind::String(StringFormat::DateTime)
    );
    let f = field("*time.Time", "");
    assert_eq!(f.schema.kind, SchemaKind::String(StringFormat::DateTime));
    assert!(f.schema.nullable);
    assert_eq!(
        field("uuid.UUID", "").schema.kind,
        SchemaKind::String(StringFormat::Uuid)
    );
    assert_eq!(field("json.RawMessage", "").schema.kind, SchemaKind::Any);
    assert_eq!(field("jsontext.Value", "").schema.kind, SchemaKind::Any);
    assert_eq!(field("netip.Addr", "").schema.kind, string());
}

#[test]
fn a_duration_has_no_representation() {
    assert_error(
        "type T struct{ F time.Duration }\n",
        "a time.Duration has no JSON representation in encoding/json/v2",
    );
    // A type of its own, with no methods, is a number of nanoseconds.
    let (fields, _) = members("type D time.Duration\n\ntype T struct{ F D }\n", "T");
    assert!(
        matches!(&member(&fields, "F").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "D")
    );
}

#[test]
fn types_with_methods_are_what_their_methods_say() {
    let decls = r#"
type J struct{ x int }
func (J) MarshalJSON() ([]byte, error) { return nil, nil }

type JTo struct{ x int }
func (JTo) MarshalJSONTo(enc *jsontext.Encoder) error { return nil }

type Txt struct{ x int }
func (Txt) MarshalText() ([]byte, error) { return nil, nil }

type App struct{ x int }
func (App) AppendText(b []byte) ([]byte, error) { return b, nil }

type PtrTxt struct{ x int }
func (*PtrTxt) MarshalText() ([]byte, error) { return nil, nil }

type InOnly struct{ x int }
func (*InOnly) UnmarshalText(b []byte) error { return nil }

type JIn struct{ x int }
func (*JIn) UnmarshalJSON(b []byte) error { return nil }

type WrongSig struct{ X int }
func (WrongSig) MarshalJSON() string { return "" }

type T struct {
	J      J
	JTo    JTo
	Txt    Txt
	App    App
	PtrTxt PtrTxt
	InOnly InOnly
	JIn    JIn
	Wrong  WrongSig
}
"#;
    let (fields, _) = members(decls, "T");
    for (name, kind) in [
        ("J", SchemaKind::Any),
        ("JTo", SchemaKind::Any),
        ("Txt", string()),
        ("App", string()),
        ("PtrTxt", string()),
        ("InOnly", string()),
        ("JIn", SchemaKind::Any),
    ] {
        assert_eq!(member(&fields, name).schema.kind, kind, "{name}");
    }
    // A method of the name but not the signature is just a method.
    assert!(matches!(
        &member(&fields, "Wrong").schema.kind,
        SchemaKind::Ref { ty, .. } if ty.name == "WrongSig"
    ));
}

#[test]
fn named_types_and_aliases() {
    let (fields, _) = members(
        "type Status string\n\ntype Stamp = time.Time\n\ntype Inner struct{ A int }\n\ntype In = Inner\n\ntype T struct {\n\tS Status\n\tW Stamp\n\tI In\n}\n",
        "T",
    );
    assert!(
        matches!(&member(&fields, "S").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "Status")
    );
    // An alias is the type it stands for.
    assert_eq!(
        member(&fields, "W").schema.kind,
        SchemaKind::String(StringFormat::DateTime)
    );
    assert!(
        matches!(&member(&fields, "I").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "Inner")
    );
}

#[test]
fn what_json_cannot_hold_is_refused() {
    for (ty, wanted) in [
        ("complex128", "a complex number cannot be encoded as JSON"),
        ("chan int", "a channel cannot be encoded as JSON"),
        ("func()", "a function cannot be encoded as JSON"),
    ] {
        assert_error(&format!("type T struct{{ F {ty} }}\n"), wanted);
    }
}

// ---- struct fields -----------------------------------------------------------

#[test]
fn fields_are_named_by_their_tag_or_go_name() {
    let (fields, _) = members(
        "type T struct {\n\tID int `json:\"id\"`\n\tUserName string\n\tSkip string `json:\"-\"`\n\tquiet int\n\tOpt string `json:\",omitempty\"`\n}\n",
        "T",
    );
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    // The Go name keeps its case; unexported and `-` fields are left out.
    assert_eq!(names, ["id", "UserName", "Opt"]);
    assert_eq!(member(&fields, "id").field, "ID");
}

#[test]
fn only_omitzero_and_omitempty_make_a_member_optional() {
    let (fields, _) = members(
        "type T struct {\n\tA string `json:\"a,omitempty\"`\n\tB time.Time `json:\"b,omitzero\"`\n\tC *int `json:\"c\"`\n\tD int `json:\"d\"`\n\tE int `json:\"e\" encore:\"optional\"`\n}\n",
        "T",
    );
    assert!(member(&fields, "a").optional);
    assert!(member(&fields, "b").optional);
    let c = member(&fields, "c");
    assert!(!c.optional && c.schema.nullable);
    assert!(!member(&fields, "d").optional);
    // v1's encore:"optional" is not read: omitzero says it.
    assert!(!member(&fields, "e").optional);
}

#[test]
fn omitempty_leaves_out_only_what_encodes_as_empty() {
    let (fields, _) = members(
        r#"
type Name string

type AllOmitted struct {
	X string `json:"x,omitempty"`
}

type Kept struct {
	X string `json:"x"`
}

type T struct {
	Str string `json:"str,omitempty"`
	Named Name `json:"named,omitempty"`
	Ptr *int `json:"ptr,omitempty"`
	Any any `json:"any,omitempty"`
	Slice []int `json:"slice,omitempty"`
	Bytes []byte `json:"bytes,omitempty"`
	Map map[string]int `json:"map,omitempty"`
	Empty [0]int `json:"empty,omitempty"`
	Omitted AllOmitted `json:"omitted,omitempty"`
	Raw json.RawMessage `json:"raw,omitempty"`

	Int int `json:"int,omitempty"`
	Bool bool `json:"bool,omitempty"`
	Float float64 `json:"float,omitempty"`
	Time time.Time `json:"time,omitempty"`
	ID uuid.UUID `json:"id,omitempty"`
	Array [4]int `json:"array,omitempty"`
	Struct Kept `json:"struct,omitempty"`
}
"#,
        "T",
    );
    for name in [
        "str", "named", "ptr", "any", "slice", "bytes", "map", "empty", "omitted", "raw",
    ] {
        assert!(member(&fields, name).optional, "{name} may be left out");
    }
    for name in ["int", "bool", "float", "time", "id", "array", "struct"] {
        assert!(!member(&fields, name).optional, "{name} is always written");
    }
}

#[test]
fn fields_carry_their_doc_comments() {
    let (fields, _) = members(
        r#"
type Base struct {
	// Created is when it was made.
	Created time.Time `json:"created"`
}

type T struct {
	Base

	// ID identifies it.
	//
	// It never changes.
	ID int `json:"id"`
	Name string `json:"name"` // Name is what it is called.
	// X and Y are where it is.
	X, Y int
	/* Note is a block comment. */
	Note string `json:"note"`
	//lint:ignore U1000 a pragma is no documentation
	Plain string `json:"plain"`
	// Inline is an anonymous struct's.
	Inline struct {
		// Deep is not documented: an anonymous struct's fields are not
		// a declaration's.
		Deep int
	} `json:"inline"`
}
"#,
        "T",
    );
    let doc = |name: &str| member(&fields, name).doc.clone();
    assert_eq!(
        doc("id").as_deref(),
        Some("ID identifies it.\n\nIt never changes.")
    );
    // The comment ending the line, when there is none above.
    assert_eq!(doc("name").as_deref(), Some("Name is what it is called."));
    assert_eq!(doc("X").as_deref(), Some("X and Y are where it is."));
    assert_eq!(doc("Y").as_deref(), Some("X and Y are where it is."));
    assert_eq!(doc("note").as_deref(), Some("Note is a block comment."));
    assert_eq!(doc("plain"), None);
    assert_eq!(
        doc("inline").as_deref(),
        Some("Inline is an anonymous struct's.")
    );
    // A promoted field keeps the doc of the struct declaring it.
    assert_eq!(
        doc("created").as_deref(),
        Some("Created is when it was made.")
    );
    match &member(&fields, "inline").schema.kind {
        SchemaKind::Struct { fields, .. } => assert_eq!(member(fields, "Deep").doc, None),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_generic_types_fields_are_documented_through_an_alias_of_an_instantiation() {
    let a = run(r#"
type Page[T any] struct {
	// Items are this page's.
	Items []T `json:"items"`
}

type Users = Page[string]

var API = api.Service[*Service]{
	Routes: {
		"/users.Get": {Handle: api.NoReq((*Service).Get)},
	},
}
func (s *Service) Get(ctx context.Context) (*Users, error) { return nil, nil }
"#);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let page = a.api.types.iter().find(|t| t.ty.name == "Page").unwrap();
    let SchemaKind::Struct { fields, .. } = &page.schema.kind else {
        panic!("{page:#?}");
    };
    assert_eq!(
        member(fields, "items").doc.as_deref(),
        Some("Items are this page's.")
    );
}

#[test]
fn the_string_option_quotes_numbers() {
    let f = field("int64", "`json:\",string\"`");
    assert_eq!(
        f.schema.kind,
        SchemaKind::Int {
            bits: 64,
            unsigned: false,
            stringified: true,
        }
    );
    let f = field("*float64", "`json:\",string\"`");
    assert_eq!(
        f.schema.kind,
        SchemaKind::Float {
            bits: 64,
            stringified: true,
        }
    );
    assert!(f.schema.nullable);
    // Through a named type of a number.
    let (fields, _) = members(
        "type Count uint32\n\ntype T struct{ F Count `json:\",string\"` }\n",
        "T",
    );
    assert_eq!(
        member(&fields, "F").schema.kind,
        SchemaKind::Int {
            bits: 32,
            unsigned: true,
            stringified: true,
        }
    );
    for ty in ["string", "bool", "[]int", "time.Time"] {
        assert_error(
            &format!("type T struct{{ F {ty} `json:\",string\"` }}\n"),
            "string option applies only to a number",
        );
    }
}

#[test]
fn embedded_structs_are_promoted_depth_first() {
    let (fields, _) = members(
        "type Base struct {\n\tID string `json:\"id\"`\n\tOrg string\n}\n\ntype Audit struct{ By string }\n\ntype T struct {\n\tName string\n\tBase\n\t*Audit\n}\n",
        "T",
    );
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Name", "id", "Org", "By"]);
    // Out of a nil *Audit, By is left out.
    assert!(member(&fields, "By").optional);
    assert!(!member(&fields, "id").optional);
}

#[test]
fn an_embedded_struct_with_a_name_is_a_member() {
    let (fields, _) = members(
        "type Base struct{ ID string }\n\ntype T struct {\n\tBase `json:\"base\"`\n}\n",
        "T",
    );
    assert!(
        matches!(&member(&fields, "base").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "Base")
    );
}

#[test]
fn an_unexported_embedded_struct_still_promotes_its_fields() {
    let (fields, _) = members(
        "type base struct{ ID string }\n\ntype T struct {\n\tbase\n\tName string\n}\n",
        "T",
    );
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["ID", "Name"]);
}

#[test]
fn the_embed_option_promotes_a_named_field() {
    let (fields, _) = members(
        "type Base struct{ ID string }\n\ntype T struct {\n\tB Base `json:\",embed\"`\n\tName string\n}\n",
        "T",
    );
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["ID", "Name"]);
}

#[test]
fn an_embedded_fallback_takes_the_other_members() {
    let (_, additional) = members(
        "type T struct {\n\tName string\n\tRest map[string]int `json:\",embed\"`\n}\n",
        "T",
    );
    assert_eq!(additional.unwrap().kind, int(64, false));
    let (_, additional) = members(
        "type T struct {\n\tName string\n\tRest jsontext.Value `json:\",embed\"`\n}\n",
        "T",
    );
    assert_eq!(additional.unwrap().kind, SchemaKind::Any);
    // Promoted out of an embedded struct too.
    let (_, additional) = members(
        "type Base struct{ Rest map[string]string `json:\",embed\"` }\n\ntype T struct {\n\tBase\n\tName string\n}\n",
        "T",
    );
    assert_eq!(additional.unwrap().kind, string());
}

#[test]
fn the_dominant_field_wins_a_name() {
    // The shallowest wins.
    let (fields, _) = members(
        "type Base struct{ Name int }\n\ntype T struct {\n\tBase\n\tName string\n}\n",
        "T",
    );
    assert_eq!(fields.len(), 1);
    assert_eq!(member(&fields, "Name").schema.kind, string());
    // Two at one depth cancel, unless one is tagged with the name.
    let (fields, _) = members(
        "type A struct{ X int }\n\ntype B struct{ X string }\n\ntype T struct {\n\tA\n\tB\n\tY int\n}\n",
        "T",
    );
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Y"]);
    let (fields, _) = members(
        "type A struct{ X int `json:\"X\"` }\n\ntype B struct{ X string }\n\ntype T struct {\n\tA\n\tB\n}\n",
        "T",
    );
    assert_eq!(member(&fields, "X").schema.kind, int(64, false));
}

#[test]
fn what_v2_refuses_in_a_struct() {
    for (types, wanted) in [
        (
            "type T struct {\n\tA string `json:\"x\"`\n\tB string `json:\"x\"`\n}\n",
            "have the same JSON name \"x\"",
        ),
        (
            "type T struct{ a string `json:\"a\"` }\n",
            "the unexported field a has a json tag",
        ),
        ("type T struct{ a, b int }\n", "has no exported fields"),
        (
            "type T struct{ A string `json:\"a,omitEmpty\"` }\n",
            "should be written \"omitempty\"",
        ),
        (
            "type T struct{ A time.Time `json:\"a,format:RFC3339\"` }\n",
            "does not support the json tag's format:RFC3339",
        ),
        (
            "type T struct{ A string `json:\"a,\"` }\n",
            "ends with a comma",
        ),
        (
            "type T struct{ A string `json:\"a,case:loud\"` }\n",
            "case:loud is not ignore or strict",
        ),
        (
            "type S []int\n\ntype T struct{ S }\n",
            "the embedded field S is not a struct",
        ),
        (
            "type Base struct{ ID string }\n\ntype T struct{ Base `json:\",embed,omitempty\"` }\n",
            "takes no json tag options besides embed",
        ),
        (
            "type J struct{ ID string }\nfunc (J) MarshalJSON() ([]byte, error) { return nil, nil }\n\ntype T struct{ X J `json:\",embed\"` }\n",
            "has a type with JSON or text methods",
        ),
        (
            "type T struct {\n\tA map[string]int `json:\",embed\"`\n\tB map[string]int `json:\",embed\"`\n}\n",
            "cannot both act as catch-all fallbacks",
        ),
        (
            "type T struct{ A []int `json:\",embed\"` }\n",
            "must be a struct, a map with string keys or a jsontext.Value",
        ),
    ] {
        assert_error(types, wanted);
    }
}

#[test]
fn what_v2_accepts_in_a_struct() {
    // An unexported field may be tagged "-", and a struct of none but such
    // fields is then {}; so is an empty struct.
    for types in ["type T struct{ a int `json:\"-\"` }\n", "type T struct{}\n"] {
        assert!(errors(types).is_empty(), "{types}: {:#?}", errors(types));
    }
    // case: is about matching when decoding; options v2 doesn't know are
    // ignored.
    let (fields, _) = members(
        "type T struct{ A string `json:\"a,case:ignore,inline\"` }\n",
        "T",
    );
    assert_eq!(fields.len(), 1);
}

#[test]
fn a_struct_embedding_a_type_with_json_methods_encodes_as_that_type() {
    // J's MarshalJSON is promoted to T, which v2 then calls: T is whatever
    // it writes, not an object of J's fields.
    let a = run(
        "type J struct{ ID string }\nfunc (J) MarshalJSON() ([]byte, error) { return nil, nil }\n\ntype T struct {\n\tJ\n\tTag string `header:\"X-Tag\"`\n}\n\nvar API = api.Service[*Service]{Routes: {\"/users.Get\": {Handle: api.NoReq((*Service).Get)}}}\nfunc (s *Service) Get(ctx context.Context) (*T, error) { return nil, nil }\n",
    );
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let resp = a.api.endpoints[0].response.as_ref().unwrap();
    assert_eq!(resp.body.as_ref().unwrap().kind, SchemaKind::Any);
    // Its location-tagged fields still travel where they say.
    assert_eq!(resp.header[0].name, "X-Tag");
}

// ---- parameters ----------------------------------------------------------------

#[test]
fn parameters_may_be_text_types() {
    let a = run(r#"
type P struct {
	Since  time.Time   `query:"since"`
	Days   []time.Time `query:"day"`
	Trace  uuid.UUID   `header:"X-Trace"`
	Addr   netip.Addr  `path:"addr"`
}

var API = api.Service[*Service]{
	Routes: {
		"GET /ips/{addr}": {Handle: api.NoResp((*Service).Get)},
	},
}
func (s *Service) Get(ctx context.Context, p *P) error { return nil }
"#);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let req = &a.api.endpoints[0].request[0];
    assert_eq!(
        req.query[0].schema.kind,
        SchemaKind::String(StringFormat::DateTime)
    );
    assert_eq!(
        req.header[0].schema.kind,
        SchemaKind::String(StringFormat::Uuid)
    );
    assert_eq!(req.path[0].schema.kind, string());

    let a = run(
        "type P struct{ Raw json.RawMessage `query:\"raw\"` }\n\nvar API = api.Service[*Service]{Routes: {\"GET /users.Get\": {Handle: api.NoResp((*Service).Get)}}}\nfunc (s *Service) Get(ctx context.Context, p *P) error { return nil }\n",
    );
    assert!(
        a.diagnostics
            .iter()
            .any(|d| d.message.contains("is a query parameter, which must be")),
        "{:#?}",
        a.diagnostics
    );
}

#[test]
fn a_request_body_keeps_the_fallback() {
    let a = run(r#"
type P struct {
	ID   string            `path:"id"`
	Name string
	Rest map[string]string `json:",embed"`
}

var API = api.Service[*Service]{
	Routes: {
		"POST /x/{id}": {Handle: api.NoResp((*Service).Put)},
	},
}
func (s *Service) Put(ctx context.Context, p *P) error { return nil }
"#);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let body = a.api.endpoints[0].request[0].body.as_ref().unwrap();
    let SchemaKind::Struct { fields, additional } = &body.kind else {
        panic!("{body:#?}")
    };
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Name"]);
    assert_eq!(additional.as_ref().unwrap().kind, string());
}

#[test]
fn a_deletes_untagged_fields_are_query_parameters() {
    let ep = endpoint_of(
        r#"
type P struct {
	ID    string `path:"id"`
	Force bool
}

var API = api.Service[*Service]{
	Routes: {
		"DELETE /items/{id}": {Handle: api.NoResp((*Service).Delete)},
	},
}
func (s *Service) Delete(ctx context.Context, p *P) error { return nil }
"#,
    );
    let [req] = ep.request.as_slice() else {
        panic!("{:#?}", ep.request)
    };
    assert_eq!(req.methods, ["DELETE"]);
    let query: Vec<&str> = req.query.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(query, ["force"]);
    assert!(req.body.is_none(), "{:#?}", req.body);
}

// ---- generic and recursive types ---------------------------------------------

fn decl<'a>(api: &'a ServiceApi, name: &str) -> &'a TypeDecl {
    api.types
        .iter()
        .find(|t| t.ty.name == name)
        .unwrap_or_else(|| panic!("no declaration of {name}: {:#?}", api.types))
}

fn fields_of(s: &Schema) -> &[StructField] {
    match &s.kind {
        SchemaKind::Struct { fields, .. } => fields,
        other => panic!("not a struct: {other:#?}"),
    }
}

fn is_ref(s: &Schema, name: &str) -> bool {
    matches!(&s.kind, SchemaKind::Ref { ty, .. } if ty.name == name)
}

const GENERICS: &str = r#"
type User struct{ ID int64 `json:"id"` }

type Page[T any] struct {
	Items []T      `json:"items"`
	Next  *Page[T] `json:"next"`
}

type List[T any] struct {
	Val  T        `json:"val"`
	Rest *List[T] `json:"rest,omitempty"`
}

type Pair[K comparable, V any] struct {
	Key   K `json:"key"`
	Value V `json:"value"`
}

type Entry[V any] = Pair[string, V]

type Base[T any] struct {
	ID T `json:"id"`
}

type Count[T int | int64] struct {
	N T `json:"n,string"`
}

type Wrapped[T any] struct{ v T }

func (Wrapped[T]) MarshalJSON() ([]byte, error) { return nil, nil }

type Ping struct{ Pong *Pong `json:"pong"` }
type Pong struct{ Ping map[string]Ping `json:"ping"` }

type Tree struct {
	Children []Tree          `json:"children"`
	ByName   map[string]*Tree `json:"by_name"`
}

type T struct {
	Users   Page[User]       `json:"users"`
	Nested  Page[Page[int]]  `json:"nested"`
	Ints    List[int]        `json:"ints"`
	Entry   Entry[bool]      `json:"entry"`
	Counted Count[int64]     `json:"counted"`
	Wrapped Wrapped[int]     `json:"wrapped"`
	Base[int64]
	Ping    Ping             `json:"ping"`
	Tree    Tree             `json:"tree"`
}
"#;

fn generics() -> ServiceApi {
    let a = run(&format!(
        "{GENERICS}\nvar API = api.Service[*Service]{{Routes: {{\"GET /users.Get\": {{Handle: api.NoReq((*Service).Get)}}}}}}\nfunc (s *Service) Get(ctx context.Context) (*T, error) {{ return nil, nil }}\n"
    ));
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.api
}

#[test]
fn generic_types_are_declared_once_with_their_parameters() {
    let api = generics();
    let page = decl(&api, "Page");
    assert_eq!(page.type_params, ["T"]);
    let fields = fields_of(&page.schema);
    assert_eq!(
        member(fields, "items").schema.kind,
        SchemaKind::array(Schema::new(SchemaKind::TypeParam(0)))
    );
    let next = &member(fields, "next").schema;
    let SchemaKind::Ref { ty, args } = &next.kind else {
        panic!("{next:#?}")
    };
    assert_eq!(ty.name, "Page");
    assert_eq!(args[0].kind, SchemaKind::TypeParam(0));
    assert!(next.nullable);

    let t = fields_of(&decl(&api, "T").schema);
    let SchemaKind::Ref { args, .. } = &member(t, "users").schema.kind else {
        panic!()
    };
    assert!(is_ref(&args[0], "User"));
    // Page[Page[int]]: an argument that is itself an instantiation.
    let SchemaKind::Ref { args, .. } = &member(t, "nested").schema.kind else {
        panic!()
    };
    let SchemaKind::Ref { ty, args: inner } = &args[0].kind else {
        panic!("{args:#?}")
    };
    assert_eq!(ty.name, "Page");
    assert_eq!(inner[0].kind, int(64, false));
    assert_eq!(api.types.iter().filter(|t| t.ty.name == "Page").count(), 1);
}

#[test]
fn a_generic_alias_is_the_instantiation_it_stands_for() {
    let api = generics();
    let t = fields_of(&decl(&api, "T").schema);
    // Entry[bool] = Pair[string, bool].
    let SchemaKind::Ref { ty, args } = &member(t, "entry").schema.kind else {
        panic!("{t:#?}")
    };
    assert_eq!(ty.name, "Pair");
    assert_eq!(args[0].kind, string());
    assert_eq!(args[1].kind, SchemaKind::Bool);
    assert_eq!(decl(&api, "Pair").type_params, ["K", "V"]);
}

#[test]
fn an_embedded_generic_struct_promotes_its_instantiated_fields() {
    let api = generics();
    let t = fields_of(&decl(&api, "T").schema);
    assert_eq!(member(t, "id").schema.kind, int(64, false));
}

#[test]
fn a_type_parameter_may_be_stringified() {
    let api = generics();
    let count = fields_of(&decl(&api, "Count").schema);
    // What T is decides; the declaration can only say it is T.
    assert_eq!(member(count, "n").schema.kind, SchemaKind::TypeParam(0));
}

#[test]
fn a_generic_type_with_methods_is_what_they_say() {
    let api = generics();
    let t = fields_of(&decl(&api, "T").schema);
    assert_eq!(member(t, "wrapped").schema.kind, SchemaKind::Any);
}

#[test]
fn recursive_types_refer_to_themselves() {
    let api = generics();
    // Through a slice and a map of pointers.
    let tree = fields_of(&decl(&api, "Tree").schema);
    let SchemaKind::Array { items, .. } = &member(tree, "children").schema.kind else {
        panic!()
    };
    assert!(is_ref(items, "Tree"));
    let SchemaKind::Map { value, .. } = &member(tree, "by_name").schema.kind else {
        panic!()
    };
    assert!(is_ref(value, "Tree") && value.nullable);
    // Mutually, through a pointer and a map.
    let ping = fields_of(&decl(&api, "Ping").schema);
    assert!(is_ref(&member(ping, "pong").schema, "Pong"));
    let pong = fields_of(&decl(&api, "Pong").schema);
    let SchemaKind::Map { value, .. } = &member(pong, "ping").schema.kind else {
        panic!()
    };
    assert!(is_ref(value, "Ping"));
    // Generic and recursive.
    let list = fields_of(&decl(&api, "List").schema);
    let rest = member(list, "rest");
    assert!(rest.optional);
    assert!(
        matches!(&rest.schema.kind, SchemaKind::Ref { ty, args } if ty.name == "List" && args[0].kind == SchemaKind::TypeParam(0))
    );
}

#[test]
fn a_recursive_embedding_terminates() {
    // Go refuses a struct containing itself by value, but not through a
    // pointer: the walk must stop.
    let (fields, _) = members(
        "type Node struct {\n\t*Node\n\tName string\n}\n\ntype T struct{ Node }\n",
        "T",
    );
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Name"]);
}

// ---- status codes, cookies, body limits, wildcards, header names ----------

fn endpoint_of(body: &str) -> Endpoint {
    let a = run(body);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.api.endpoints[0].clone()
}

fn problems_of(body: &str) -> Vec<String> {
    run(body)
        .diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect()
}

fn assert_problem(body: &str, wanted: &str) {
    let errs = problems_of(body);
    assert!(
        errs.iter().any(|e| e.contains(wanted)),
        "wanted {wanted:?}, got {errs:#?}"
    );
}

#[test]
fn a_response_field_may_be_the_status_code() {
    let ep = endpoint_of(
        "type R struct {\n\tID     string `json:\"id\"`\n\tStatus int    `encore:\"httpstatus\"`\n}\n\nvar API = api.Service[*Service]{Routes: {\"/users.Make\": {Handle: api.NoReq((*Service).Make)}}}\nfunc (s *Service) Make(ctx context.Context) (*R, error) { return nil, nil }\n",
    );
    let resp = ep.response.unwrap();
    assert_eq!(resp.status.as_deref(), Some("Status"));
    // Not in the body.
    let body = resp.body.unwrap();
    let SchemaKind::Struct { fields, .. } = &body.kind else {
        panic!("{body:#?}")
    };
    assert_eq!(
        fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        ["id"]
    );
}

#[test]
fn what_a_status_code_field_may_not_be() {
    assert_problem(
        "type R struct{ Status string `encore:\"httpstatus\"` }\n\nvar API = api.Service[*Service]{Routes: {\"/users.Make\": {Handle: api.NoReq((*Service).Make)}}}\nfunc (s *Service) Make(ctx context.Context) (*R, error) { return nil, nil }\n",
        "must be an integer",
    );
    assert_problem(
        "type R struct {\n\tA int `encore:\"httpstatus\"`\n\tB int `encore:\"httpstatus\"`\n}\n\nvar API = api.Service[*Service]{Routes: {\"/users.Make\": {Handle: api.NoReq((*Service).Make)}}}\nfunc (s *Service) Make(ctx context.Context) (*R, error) { return nil, nil }\n",
        "both marked as the status code",
    );
    assert_problem(
        "type P struct{ Status int `encore:\"httpstatus\"` }\n\nvar API = api.Service[*Service]{Routes: {\"/users.Make\": {Handle: api.NoResp((*Service).Make)}}}\nfunc (s *Service) Make(ctx context.Context, p *P) error { return nil }\n",
        "only valid on response fields",
    );
}

#[test]
fn a_response_field_may_set_a_cookie() {
    let ep = endpoint_of(
        "type R struct {\n\tSession *http.Cookie `cookie:\"session\"`\n\tTheme   string       `cookie:\"theme\"`\n\tName    string       `json:\"name\"`\n}\n\nvar API = api.Service[*Service]{Routes: {\"/users.Login\": {Handle: api.NoReq((*Service).Login)}}}\nfunc (s *Service) Login(ctx context.Context) (*R, error) { return nil, nil }\n",
    );
    let resp = ep.response.unwrap();
    let names: Vec<&str> = resp.cookie.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["session", "theme"]);
    assert_eq!(resp.cookie[0].schema.kind, string());
}

#[test]
fn the_body_limit_is_2_mib_unless_the_route_says() {
    let get = |extra: &str| {
        endpoint_of(&format!(
            "type P struct{{ Name string }}\n\nvar API = api.Service[*Service]{{\n\tRoutes: {{\n\t\t\"/users.Put\": {{Handle: api.NoResp((*Service).Put){extra}}},\n\t}},\n}}\nfunc (s *Service) Put(ctx context.Context, p *P) error {{ return nil }}\n"
        ))
        .body_limit
    };
    assert_eq!(get(""), Some(2 << 20));
    assert_eq!(get(", BodyLimit: 4 * api.MiB"), Some(4 << 20));
    assert_eq!(get(", BodyLimit: 1000"), Some(1000));
    assert_eq!(get(", BodyLimit: 10 * api.KB"), Some(10_000));
    assert_eq!(get(", BodyLimit: api.NoBodyLimit"), None);
    assert_problem(
        "type P struct{ Name string }\n\nvar API = api.Service[*Service]{Routes: {\"/users.Put\": {Handle: api.NoResp((*Service).Put), BodyLimit: \"lots\"}}}\nfunc (s *Service) Put(ctx context.Context, p *P) error { return nil }\n",
        "`BodyLimit` must be an integer constant",
    );
}

#[test]
fn a_raw_routes_body_limit_is_2_mib_unless_its_tree_says() {
    let get = |service: &str, group: &str, route: &str| {
        endpoint_of(&format!(
            "var API = api.Service[*Service]{{{service}\n\tGroups: {{\n\t\t\"/g\": {{{group}\n\t\t\tRoutes: {{\n\t\t\t\t\"POST /hook\": {{Handle: api.Raw((*Service).Hook){route}}},\n\t\t\t}},\n\t\t}},\n\t}},\n}}\nfunc (s *Service) Hook(w http.ResponseWriter, r *http.Request) {{}}\n"
        ))
        .body_limit
    };
    assert_eq!(get("", "", ""), Some(2 << 20));
    assert_eq!(get("", "", ", BodyLimit: 64 * api.MiB"), Some(64 << 20));
    assert_eq!(get("", "", ", BodyLimit: 16"), Some(16));
    assert_eq!(get("", "", ", BodyLimit: api.NoBodyLimit"), None);
    assert_eq!(get("", "BodyLimit: api.KiB,", ""), Some(1 << 10));
    assert_eq!(get("BodyLimit: api.KiB,", "", ""), Some(1 << 10));
    assert_eq!(get("BodyLimit: api.NoBodyLimit,", "", ""), None);
    assert_eq!(
        get("BodyLimit: api.NoBodyLimit,", "", ", BodyLimit: api.MiB"),
        Some(1 << 20)
    );
}

#[test]
fn a_wildcard_takes_the_rest_of_the_path() {
    let ep = endpoint_of(
        "type P struct{ Rest string `path:\"rest\"` }\n\nvar API = api.Service[*Service]{Routes: {\"GET /files/*rest\": {Handle: api.NoResp((*Service).File)}}}\nfunc (s *Service) File(ctx context.Context, p *P) error { return nil }\n",
    );
    assert_eq!(ep.path.template(), "/files/{*rest}");
    assert_eq!(ep.request[0].path[0].name, "rest");
    assert_problem(
        "type P struct{ Rest int `path:\"rest\"` }\n\nvar API = api.Service[*Service]{Routes: {\"GET /files/{*rest}\": {Handle: api.NoResp((*Service).File)}}}\nfunc (s *Service) File(ctx context.Context, p *P) error { return nil }\n",
        "binds wildcard `{*rest}`",
    );
    assert_problem(
        "type P struct{ Rest string `path:\"rest\"` }\n\nvar API = api.Service[*Service]{Routes: {\"GET /files/{*rest}/x\": {Handle: api.NoResp((*Service).File)}}}\nfunc (s *Service) File(ctx context.Context, p *P) error { return nil }\n",
        "before its end",
    );
}

#[test]
fn x_encore_headers_are_encores_own() {
    assert_problem(
        "type P struct{ T string `header:\"X-Encore-Trace\"` }\n\nvar API = api.Service[*Service]{Routes: {\"/users.Put\": {Handle: api.NoResp((*Service).Put)}}}\nfunc (s *Service) Put(ctx context.Context, p *P) error { return nil }\n",
        "reserved by Encore",
    );
    assert_problem(
        "type R struct{ T string `header:\"x-encore-meta\"` }\n\nvar API = api.Service[*Service]{Routes: {\"/users.Get\": {Handle: api.NoReq((*Service).Get)}}}\nfunc (s *Service) Get(ctx context.Context) (*R, error) { return nil, nil }\n",
        "reserved by Encore",
    );
}
