//! Marked wire schemas for the JSON branch of Go Pub/Sub's message codec,
//! which encodes with `encoding/json/v2` and its default options.

use encore_goapi::schema::struct_fields;
use encore_gotypes::items::DeclSyntax;
use encore_gotypes::{
    Basic, Def, FileOrigin, Ty, TyCtx, TyKind, lower_type_expr_in, method_index, package_scope,
    substitute,
};
use encore_lib::schemapb::{self, Schema, schema::Schema as S};

use super::{MAX_DEPTH, bound_type};
use crate::db::Db;
use crate::queries::{SourceFile, Workspace};
use crate::schema_redaction::{array, field, map, object, scalar};
use encore_goapi::tags::sensitive;

/// Bounds repeated expansions of shared subtrees in the inlined schema.
const MAX_EXPANSIONS: usize = 4096;

/// How many embedded structs deep embeds are checked.
const MAX_EMBEDDING_DEPTH: usize = 32;

pub(super) fn schema(db: &dyn Db, ws: Workspace, file: SourceFile, bind: &str) -> Option<Schema> {
    // Multiple declarations can use the blank identifier.
    if bind == "_" {
        return None;
    }
    let (ty, _) = bound_type(db, ws, file, bind)?;
    Lowerer {
        db,
        remaining: MAX_EXPANSIONS,
    }
    .lower(ty, 0)
}

struct Lowerer<'db> {
    db: &'db dyn Db,
    remaining: usize,
}

impl<'db> Lowerer<'db> {
    fn expand(&mut self) -> Option<()> {
        self.remaining = self.remaining.checked_sub(1)?;
        Some(())
    }

    /// Follow definitions without losing aliases' methods or crossing into
    /// dependency types. A method name alone is enough to withhold.
    fn shape(&mut self, mut ty: Ty<'db>) -> Option<Ty<'db>> {
        let db = self.db;
        for _ in 0..MAX_DEPTH {
            self.expand()?;
            let TyKind::Named { def, args } = ty.kind(db) else {
                return Some(ty);
            };
            if !matches!(def.file(db).origin(db), FileOrigin::App(_)) {
                return None;
            }
            if may_use_custom_codec(db, def) {
                return None;
            }
            let DeclSyntax::Type(decl) = &**def.syntax(db) else {
                return None;
            };
            if args.len() != decl.type_params.len()
                || args
                    .iter()
                    .any(|t| matches!(t.kind(db), TyKind::Invalid(_) | TyKind::Param { .. }))
            {
                return None;
            }
            let params: Vec<_> = decl.type_params.iter().map(|p| p.name.clone()).collect();
            let rhs = lower_type_expr_in(db, TyCtx::of(db, def), &params, &decl.rhs);
            ty = substitute(db, rhs, &args);
        }
        None
    }

    /// Even a JSON-ignored embed can promote a custom marshaler. `path`
    /// holds the structs embedding `ty`: one embedding itself is refused.
    fn check_embeds(&mut self, ty: Ty<'db>, path: &mut Vec<Ty<'db>>) -> Option<()> {
        if path.len() >= MAX_EMBEDDING_DEPTH || path.contains(&ty) {
            return None;
        }
        let TyKind::Struct(fields) = ty.kind(self.db) else {
            return None;
        };
        path.push(ty);
        for f in fields.into_iter().filter(|f| f.embedded) {
            if f.name.is_empty() {
                return None;
            }
            let inner = match f.ty.kind(self.db) {
                TyKind::Pointer(inner) => inner,
                _ => f.ty,
            };
            let shape = self.shape(inner)?;
            match shape.kind(self.db) {
                TyKind::Struct(_) => self.check_embeds(shape, path)?,
                // Named pointer types can hide the embed's struct kind from
                // the shared field resolver; interfaces can promote methods.
                TyKind::Pointer(_)
                | TyKind::Interface(_)
                | TyKind::Invalid(_)
                | TyKind::Param { .. }
                | TyKind::Basic(Basic::Any | Basic::Error) => return None,
                _ => {}
            }
        }
        path.pop();
        Some(())
    }

    fn lower(&mut self, ty: Ty<'db>, depth: u32) -> Option<Schema> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let ty = self.shape(ty)?;
        let next = depth + 1;
        Some(match ty.kind(self.db) {
            TyKind::Basic(basic) => scalar(basic_kind(basic)?),
            TyKind::Pointer(inner) => nullable(self.lower(inner, next)?),
            TyKind::Array {
                len: Some(len),
                elem,
            } => Schema {
                schema: Some(S::Array(Box::new(schemapb::Array {
                    items: Some(Box::new(self.lower(elem, next)?)),
                    length: Some(len),
                }))),
                ..Default::default()
            },
            // A nil slice is `[]` and a nil map `{}`, never `null`.
            TyKind::Slice(inner) => {
                let elem = self.shape(inner)?;
                // The SDK sends []byte directly; encoding/json/v2 can encode
                // other byte slices as base64 rather than arrays.
                if matches!(elem.kind(self.db), TyKind::Basic(Basic::Uint8)) {
                    return None;
                }
                array(self.lower(inner, next)?)
            }
            TyKind::Map { key, value } => {
                let key = self.shape(key)?;
                if !matches!(key.kind(self.db), TyKind::Basic(Basic::String)) {
                    return None;
                }
                map(self.lower(value, next)?)
            }
            TyKind::Struct(_) => {
                self.check_embeds(ty, &mut Vec::new())?;
                let found = struct_fields(self.db, ty, |_| false);
                // What encoding/json/v2 refuses fails every publish; the
                // members of an embedded fallback, or of a sensitive embedded
                // struct, can't be marked one by one.
                if !found.problems.is_empty()
                    || found.fallback.is_some()
                    || found.embedded.iter().any(|e| sensitive(e.tag.as_deref()))
                {
                    return None;
                }
                let mut wire_fields = Vec::with_capacity(found.fields.len());
                for f in found.fields {
                    let mut value = match f.json.string {
                        true => self.stringified(f.ty, next)?,
                        false => self.lower(f.ty, next)?,
                    };
                    value.sensitive = sensitive(f.tag.as_deref());
                    let optional = f.via_pointer
                        || f.json.omit_zero
                        || (f.json.omit_empty && can_be_empty(&value));
                    let src_name = (f.go_name != f.json_name).then_some(f.go_name);
                    let mut wire_field = field(f.json_name, value, optional);
                    wire_field.src_name = src_name;
                    wire_fields.push(wire_field);
                }
                object(wire_fields)
            }
            // Dynamic, unresolved and unsupported kinds have no proven wire shape.
            _ => return None,
        })
    }

    /// A number `,string` puts inside a JSON string, through any pointers;
    /// `None` for anything else, which encoding/json/v2 refuses the option on.
    fn stringified(&mut self, ty: Ty<'db>, depth: u32) -> Option<Schema> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let ty = self.shape(ty)?;
        match ty.kind(self.db) {
            TyKind::Pointer(inner) => Some(nullable(self.stringified(inner, depth + 1)?)),
            TyKind::Basic(basic) => {
                let mut kind = basic_kind(basic)?;
                match &mut kind {
                    S::Int(int) => int.stringified = true,
                    S::Float(float) => float.stringified = true,
                    _ => return None,
                }
                Some(scalar(kind))
            }
            _ => None,
        }
    }
}

fn nullable(mut schema: Schema) -> Schema {
    schema.nullable = true;
    schema
}

// encoding/json/v2's omitempty omits a value encoded as `null`, `""`, `{}`
// or `[]`: never a number or bool, an object with a member always there, or
// a nonempty fixed array.
fn can_be_empty(schema: &Schema) -> bool {
    schema.nullable
        || match &schema.schema {
            Some(S::String(_) | S::Map(_)) => true,
            Some(S::Struct(object)) => object.fields.iter().all(|f| f.optional),
            Some(S::Array(array)) => array.length.is_none_or(|len| len == 0),
            _ => false,
        }
}

fn basic_kind(basic: Basic) -> Option<S> {
    use schemapb::{float::FloatWidth, int::IntWidth};
    let float = |width| {
        S::Float(schemapb::Float {
            width: width as i32,
            stringified: false,
        })
    };
    let int = |width, unsigned| {
        S::Int(schemapb::Int {
            width: width as i32,
            unsigned,
            stringified: false,
        })
    };
    Some(match basic {
        Basic::Bool => S::Bool(schemapb::Bool {}),
        Basic::String => S::String(schemapb::String::default()),
        Basic::Float32 => float(FloatWidth::Width32),
        Basic::Float64 => float(FloatWidth::Width64),
        Basic::Int8 => int(IntWidth::Width8, false),
        Basic::Int16 => int(IntWidth::Width16, false),
        Basic::Int32 => int(IntWidth::Width32, false),
        Basic::Int | Basic::Int64 => int(IntWidth::Width64, false),
        Basic::Uint8 => int(IntWidth::Width8, true),
        Basic::Uint16 => int(IntWidth::Width16, true),
        Basic::Uint32 => int(IntWidth::Width32, true),
        Basic::Uint | Basic::Uint64 | Basic::Uintptr => int(IntWidth::Width64, true),
        _ => return None,
    })
}

#[salsa::tracked]
fn may_use_custom_codec<'db>(db: &'db dyn Db, def: Def<'db>) -> bool {
    let pkg = def.package(db);
    method_index(db, pkg).iter().any(|(receiver, methods)| {
        if !methods.iter().any(|m| {
            matches!(
                m.key(db).name.as_ref(),
                "MarshalJSON" | "MarshalJSONTo" | "MarshalText" | "ProtoReflect"
            )
        }) {
            return false;
        }
        // An alias receiver can attach a method to a different type name.
        receiver == &def.key(db).name
            || package_scope(db, pkg).get(receiver).is_some_and(
                |alias| matches!(&**alias.syntax(db), DeclSyntax::Type(decl) if decl.is_alias),
            )
    })
}

#[cfg(test)]
mod tests {
    use encore_lib::runtimepb::ScrubPath;
    use encore_runtimecfg::scrub::{field, fields, map_value};

    use super::*;
    use crate::Database;
    use crate::go_workspace::GoMirror;
    use crate::queries::FileRole;
    use crate::schema_redaction::json_rules;

    fn topic_schema(declarations: &str, message: &str) -> Option<Schema> {
        let mut db = Database::new();
        let module = SourceFile::new(
            &db,
            "/app/go.mod".into(),
            "module example.com/app\n\ngo 1.22\n".into(),
            FileRole::GoMod,
            0,
        );
        let file = SourceFile::new(
            &db,
            "/app/events/events.go".into(),
            format!(
                "package events\nimport \"sdk.encore.dev/v2/pubsub\"\n\n{declarations}\n\n\
                 var Topic = pubsub.NewTopic[{message}](\"events\", pubsub.TopicConfig{{}})\n"
            ),
            FileRole::Go,
            1,
        );
        let inputs = vec![module, file];
        let mirror = GoMirror::new(&mut db, &inputs, Default::default());
        let ws = Workspace::new(&db, inputs, Some(mirror.ws));
        super::super::pubsub_schema(&db, ws, file, "Topic")
    }

    fn rules(declarations: &str, message: &str) -> Option<Vec<ScrubPath>> {
        Some(json_rules(&topic_schema(declarations, message)?)?.paths)
    }

    #[test]
    fn schema_preserves_wire_types_and_whole_value_marks() {
        let declarations = r#"
            type Key string
            type Embedded struct { Count uint16 }
            type Entry struct {
                Active bool
                Token string `json:"wire_token,omitempty" encore:"sensitive"`
            }
            type Event struct {
                *Embedded
                Rows map[Key][][2]*Entry `json:"rows" encore:"sensitive"`
                Rating *float32
                Offset int32 `json:",omitzero"`
                Total int `json:",omitempty"`
                Quoted *int64 `json:",string"`
            }
        "#;
        let root = topic_schema(declarations, "*Event").unwrap();
        assert!(root.nullable);
        assert!(!root.sensitive);
        let Some(S::Struct(event)) = &root.schema else {
            panic!("expected an object, got {root:?}");
        };
        let get = |name| event.fields.iter().find(|f| f.name == name).unwrap();
        let count = get("Count");
        assert!(count.optional);
        assert_eq!(
            count.schema.as_ref().unwrap().schema,
            Some(S::Int(schemapb::Int {
                width: schemapb::int::IntWidth::Width16 as i32,
                unsigned: true,
                stringified: false,
            }))
        );
        let rating = get("Rating");
        assert!(!rating.optional);
        let rating = rating.schema.as_ref().unwrap();
        assert!(rating.nullable);
        assert_eq!(
            rating.schema,
            Some(S::Float(schemapb::Float {
                width: schemapb::float::FloatWidth::Width32 as i32,
                stringified: false,
            }))
        );
        assert!(get("Offset").optional);
        // omitempty never omits a number, which is never an empty JSON value.
        assert!(!get("Total").optional);
        let quoted = get("Quoted").schema.as_ref().unwrap();
        assert!(quoted.nullable);
        assert_eq!(
            quoted.schema,
            Some(S::Int(schemapb::Int {
                width: schemapb::int::IntWidth::Width64 as i32,
                unsigned: false,
                stringified: true,
            }))
        );

        let rows = get("rows");
        assert_eq!(rows.src_name.as_deref(), Some("Rows"));
        // A nil map or slice is `{}` or `[]`, never `null`.
        let rows = rows.schema.as_ref().unwrap();
        assert!(rows.sensitive && !rows.nullable);
        let Some(S::Map(map)) = &rows.schema else {
            panic!("expected a map, got {rows:?}");
        };
        assert!(matches!(
            map.key.as_ref().unwrap().schema,
            Some(S::String(_))
        ));
        let slice = map.value.as_ref().unwrap();
        assert!(!slice.nullable && !slice.sensitive);
        let Some(S::Array(slice)) = &slice.schema else {
            panic!("expected a slice, got {slice:?}");
        };
        assert_eq!(slice.length, None);
        let fixed = slice.items.as_ref().unwrap();
        assert!(!fixed.nullable);
        let Some(S::Array(fixed)) = &fixed.schema else {
            panic!("expected a fixed array, got {fixed:?}");
        };
        assert_eq!(fixed.length, Some(2));
        let entry = fixed.items.as_ref().unwrap();
        assert!(entry.nullable && !entry.sensitive);
        let Some(S::Struct(entry)) = &entry.schema else {
            panic!("expected an object, got {entry:?}");
        };
        let [active, token] = &entry.fields[..] else {
            panic!("expected both entry fields, got {entry:?}");
        };
        assert_eq!(active.name, "Active");
        let active = active.schema.as_ref().unwrap();
        assert!(!active.sensitive && matches!(active.schema, Some(S::Bool(_))));
        assert_eq!(token.name, "wire_token");
        assert!(token.optional);
        let token = token.schema.as_ref().unwrap();
        assert!(token.sensitive && matches!(token.schema, Some(S::String(_))));
        assert_eq!(json_rules(&root).unwrap().paths, vec![fields(&["rows"])]);
    }

    #[test]
    fn paths_use_json_names_and_traverse_containers() {
        let declarations = r#"
            type Key string
            type Item struct {
                Token string `json:"wire_token,omitempty" encore:"sensitive"`
                hidden string `encore:"sensitive"`
                Ignored any `json:"-" encore:"sensitive"`
            }
            type Event[T any] struct {
                Rows map[Key][][2]*T `json:"rows"`
                Entire Item `json:"private" encore:"sensitive"`
                DefaultName string `json:",omitempty" encore:"sensitive"`
                Superscript string `json:"²" encore:"sensitive"`
            }
            type Alias = Event[Item]
        "#;
        assert_eq!(
            rules(declarations, "*Alias"),
            Some(vec![
                ScrubPath {
                    entries: vec![field("rows"), map_value(), field("wire_token")],
                },
                fields(&["private"]),
                fields(&["DefaultName"]),
                fields(&["²"]),
            ])
        );
    }

    #[test]
    fn paths_follow_embedding_and_json_dominance() {
        let declarations = r#"
            type first struct {
                Secret string `json:"wire" encore:"sensitive"`
                Shadowed string `encore:"sensitive"`
                Conflict string `encore:"sensitive"`
                Winner string
            }
            type Second struct {
                Conflict string
                Renamed string `json:"Winner" encore:"sensitive"`
            }
            type Named struct { Token string `encore:"sensitive"` }
            type Event struct {
                *first
                Second
                Named `json:"nested"`
                Shadowed string
            }
        "#;
        // In the order fields are encoded: depth-first.
        assert_eq!(
            rules(declarations, "Event"),
            Some(vec![
                fields(&["wire"]),
                fields(&["Winner"]),
                fields(&["nested", "Token"]),
            ])
        );

        // A struct embedded twice at one depth promotes its fields twice,
        // which conflict and are dropped.
        let declarations = r#"
            type Fields struct { Secret string `encore:"sensitive"` }
            type A struct{ Fields }
            type B struct{ Fields }
            type Event struct{ A; B }
        "#;
        assert_eq!(rules(declarations, "Event"), Some(vec![]));
    }

    #[test]
    fn no_marks_is_distinct_from_unknown_shape() {
        assert_eq!(
            rules("type Event struct { Value string }", "Event"),
            Some(vec![])
        );
        for (declarations, message) in [
            ("", "Missing"),
            ("", "[]byte"),
            ("type Payload = []byte", "Payload"),
            ("type Event struct { Value any }", "Event"),
            (
                r#"type Event struct { Value any `encore:"sensitive"` }"#,
                "Event",
            ),
            (
                r#"type Event struct { Value map[string][]struct{ Next any } `encore:"sensitive"` }"#,
                "Event",
            ),
            ("type Event struct { Value Missing }", "Event"),
            ("type Event struct { *Missing }", "Event"),
            ("type Event struct { Next *Event }", "Event"),
            ("type Event map[int]string", "Event"),
            // What encoding/json/v2 refuses to encode.
            (
                r#"type Event struct { Value string `json:",string"` }"#,
                "Event",
            ),
            (
                r#"type Event struct { Value []int `json:",string"` }"#,
                "Event",
            ),
            (r#"type Event struct { Value string `json:"-,"` }"#, "Event"),
            (
                r#"type Event struct { A string `json:"x"`; B string `json:"x"` }"#,
                "Event",
            ),
            ("type Event struct { value string }", "Event"),
            ("type Key string; type Event struct { Key }", "Event"),
            // An embedded fallback's members are not known.
            (
                r#"type Extra map[string]string; type Event struct { Value string; Extra `json:",embed"` }"#,
                "Event",
            ),
            (
                "type Secret string; func (*Secret) MarshalText() ([]byte, error) { return nil, nil };\n\
                 type Alias = Secret; type Event struct { Value Alias }",
                "Event",
            ),
            (
                "type Event struct { Value string }; type Alias = Event;\n\
                 func (*Alias) MarshalJSON() ([]byte, error) { return nil, nil }",
                "*Event",
            ),
            (
                "type Custom struct{}; func (*Custom) MarshalJSON() ([]byte, error) { return nil, nil };\n\
                 type Event struct { *Custom `json:\"-\"`; Value string }",
                "*Event",
            ),
            (
                "type Event struct { Value string }; func (*Event) ProtoReflect() Missing { panic(\"\") }",
                "*Event",
            ),
            (
                "type Fields struct { Secret string `encore:\"sensitive\"` };\n\
                 type Event struct { Fields `encore:\"sensitive\"` }",
                "Event",
            ),
            ("type Event struct { *Event; Value string }", "Event"),
        ] {
            assert_eq!(
                topic_schema(declarations, message),
                None,
                "{declarations}: {message}"
            );
        }
    }
}
