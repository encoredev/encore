use std::collections::{BTreeMap, HashSet};

use encore_lib::schemapb::{self, Schema, schema::Schema as Kind};
use encore_tstypes::items::{
    DeclKind, FieldName, ImportBinding, Keyword, Lit, ObjectShape, RefName, TypeExpr,
};
use encore_tstypes::{DocComments, Resolution, TsModule, TsWorkspace};
use oxc_allocator::Allocator;
use oxc_semantic::SemanticBuilder;

use crate::db::Db;
use crate::queries::{SourceFile, Workspace};
use crate::schema_redaction::{array, field, map, object, scalar};
use crate::ts::resources::pubsub_topic;

pub(super) fn schema(db: &dyn Db, ws: Workspace, file: SourceFile, bind: &str) -> Option<Schema> {
    let ws = ws.ts(db)?;
    let module = crate::ts_workspace::app_module(db, ws, file)?;
    let typ = message_types(db, file).get(bind)?.as_ref()?;
    let mut lowerer = Lowerer {
        db,
        ws,
        budget: 4096,
    };
    // The SDK rejects undefined at the root.
    Some(lowerer.lower(module, typ, 0)?.schema)
}

#[salsa::tracked(returns(ref))]
fn message_types(db: &dyn Db, file: SourceFile) -> BTreeMap<String, Option<TypeExpr>> {
    let text = file.text(db);
    let allocator = Allocator::default();
    let source_type = crate::ts::parse::source_type(file.path(db));
    let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
    if parsed.panicked || !parsed.diagnostics.is_empty() {
        return BTreeMap::new();
    }
    let program = &parsed.program;
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(program)
        .semantic;
    let docs = DocComments::build(text, program);
    pubsub_topic::message_types(program, &semantic, &docs)
}

/// Lower declared types without structural expansion erasing classes, Promise
/// wrappers, or unknown members.
struct Lowerer<'db> {
    db: &'db dyn Db,
    ws: TsWorkspace,
    budget: usize,
}

struct Lowered {
    schema: Schema,
    /// `undefined` is omitted from JSON objects and serialized as null in arrays.
    optional: bool,
}

impl<'db> Lowerer<'db> {
    fn lower(&mut self, module: TsModule<'db>, typ: &TypeExpr, depth: usize) -> Option<Lowered> {
        // Inline only bounded shapes.
        self.budget = self.budget.checked_sub(1)?;
        if depth > 64 {
            return None;
        }
        let schema = match typ {
            TypeExpr::Keyword(Keyword::String) => scalar(Kind::String(Default::default())),
            TypeExpr::Keyword(Keyword::Boolean) => scalar(Kind::Bool(schemapb::Bool {})),
            TypeExpr::Keyword(Keyword::Number) => scalar(Kind::Float(Default::default())),
            TypeExpr::Keyword(Keyword::Null) => scalar(Kind::Null(schemapb::Null {})),
            TypeExpr::Lit(lit) => literal(lit)?,
            TypeExpr::Array(elem) => self.array(module, elem, depth)?,
            TypeExpr::Object(obj) => self.object(module, obj, depth)?,
            TypeExpr::Ref { name, args } => return self.reference(module, name, args, depth),
            TypeExpr::Union(parts) => return self.union(module, parts, depth),
            _ => return None,
        };
        Some(Lowered {
            schema,
            optional: false,
        })
    }

    fn union(
        &mut self,
        module: TsModule<'db>,
        parts: &[TypeExpr],
        depth: usize,
    ) -> Option<Lowered> {
        let mut optional = false;
        let mut nullable = false;
        let mut members = Vec::new();
        for part in parts {
            match part {
                TypeExpr::Keyword(Keyword::Undefined) => optional = true,
                TypeExpr::Keyword(Keyword::Null) => nullable = true,
                _ => {
                    let lowered = self.lower(module, part, depth + 1)?;
                    optional |= lowered.optional;
                    members.push(lowered.schema);
                }
            }
        }
        let schema = match members.len() {
            0 if nullable => scalar(Kind::Null(schemapb::Null {})),
            0 => return None,
            1 => {
                let mut member = members.pop()?;
                member.nullable |= nullable;
                member
            }
            _ => {
                // Structured alternatives can require incompatible scrubbing.
                if members.iter().any(|member| {
                    matches!(
                        member.schema,
                        Some(Kind::Struct(_) | Kind::Array(_) | Kind::Map(_))
                    )
                }) {
                    return None;
                }
                let mut schema = scalar(Kind::AnyOf(schemapb::AnyOf { schemas: members }));
                schema.nullable = nullable;
                schema
            }
        };
        Some(Lowered { schema, optional })
    }

    fn object(&mut self, module: TsModule<'db>, obj: &ObjectShape, depth: usize) -> Option<Schema> {
        if obj.unmodeled_members {
            return None;
        }
        if !obj.index_sigs.is_empty() {
            let [index] = obj.index_sigs.as_slice() else {
                return None;
            };
            if !obj.fields.is_empty() || index.key != TypeExpr::Keyword(Keyword::String) {
                return None;
            }
            return self.map(module, &index.value, depth);
        }
        // `{}` admits any non-nullish value, not just JSON objects.
        if obj.fields.is_empty() {
            return None;
        }
        let mut seen = HashSet::new();
        let mut fields = Vec::new();
        for f in &obj.fields {
            let name = f.name.as_str();
            if matches!(f.name, FieldName::Num(_)) || name == "toJSON" || !seen.insert(name) {
                return None;
            }
            // A whole-value annotation does not make an unknown type describable.
            let Lowered {
                mut schema,
                optional,
            } = self.lower(module, &f.typ, depth + 1)?;
            schema.sensitive = f.sensitive;
            fields.push(field(name, schema, f.optional || optional));
        }
        Some(object(fields))
    }

    fn array(&mut self, module: TsModule<'db>, elem: &TypeExpr, depth: usize) -> Option<Schema> {
        let Lowered {
            mut schema,
            optional,
        } = self.lower(module, elem, depth + 1)?;
        schema.nullable |= optional;
        Some(array(schema))
    }

    fn map(&mut self, module: TsModule<'db>, value: &TypeExpr, depth: usize) -> Option<Schema> {
        Some(map(self.lower(module, value, depth + 1)?.schema))
    }

    fn reference(
        &mut self,
        module: TsModule<'db>,
        name: &RefName,
        args: &[TypeExpr],
        depth: usize,
    ) -> Option<Lowered> {
        let db = self.db;
        let schema = match encore_tstypes::resolve_type_name(db, self.ws, module, name.clone()) {
            Resolution::Def(def) => {
                let module = def.module(db);
                if !args.is_empty() || !encore_tstypes::parse(db, module).errors.is_empty() {
                    return None;
                }
                let decl = def.decl(db)?;
                if encore_tstypes::module_items(db, module)
                    .decls
                    .iter()
                    .any(|d| d.name == decl.name && d.key != decl.key)
                {
                    return None; // a merged or ambiguous declaration
                }
                match &decl.kind {
                    DeclKind::Interface {
                        type_params,
                        extends,
                        shape,
                    } if type_params.is_empty() && extends.is_empty() => {
                        self.object(module, shape, depth)
                    }
                    DeclKind::TypeAlias { type_params, expr } if type_params.is_empty() => {
                        return self.lower(module, expr, depth + 1);
                    }
                    _ => None,
                }
            }
            Resolution::Unresolved if name.qualifiers.is_empty() => {
                // An unresolved import is not a global builtin of the same name.
                if encore_tstypes::module_items(db, module)
                    .imports
                    .iter()
                    .any(|imp| {
                        imp.bindings.iter().any(|binding| match binding {
                            ImportBinding::Named { local, .. }
                            | ImportBinding::Default { local }
                            | ImportBinding::Namespace { local } => *local == name.name,
                        })
                    })
                {
                    return None;
                }
                match (name.name.as_ref(), args) {
                    ("Array" | "ReadonlyArray", [elem]) => self.array(module, elem, depth),
                    ("Record", [TypeExpr::Keyword(Keyword::String), value]) => {
                        self.map(module, value, depth)
                    }
                    _ => None,
                }
            }
            _ => None,
        }?;
        Some(Lowered {
            schema,
            optional: false,
        })
    }
}

fn literal(lit: &Lit) -> Option<Schema> {
    use schemapb::literal::Value;
    let value = match lit {
        Lit::Str(s) => Value::Str(s.to_string()),
        Lit::Bool(b) => Value::Boolean(*b),
        Lit::Num(n) if n.fract() == 0.0 && (i64::MIN as f64..i64::MAX as f64).contains(n) => {
            Value::Int(*n as i64)
        }
        Lit::Num(n) if n.is_finite() => Value::Float(*n),
        Lit::Num(_) => return None,
    };
    Some(scalar(Kind::Literal(schemapb::Literal {
        value: Some(value),
    })))
}

#[cfg(test)]
mod tests {
    use encore_runtimecfg::scrub;

    use super::*;
    use crate::schema_redaction::json_rules;
    use crate::{Database, FileInput, build_workspace};

    fn topic_schema(source: &str, bind: &str, extra: Vec<FileInput>) -> Option<Schema> {
        let mut files = vec![FileInput::typescript("/app/topic.ts", source)];
        files.extend(extra);
        let mut db = Database::new();
        let ws = build_workspace(&mut db, files);
        super::super::pubsub_schema(&db, ws, ws.files(&db)[0], bind)
    }

    #[test]
    fn pubsub_schema_resolves_a_native_source_path() {
        let path = std::path::Path::new("app").join("topic.ts");
        let src = r#"
            import { Topic } from "@encore.dev/sdk/pubsub";
            interface Message { id: string }
            export const topic = new Topic<Message>("events");
        "#;
        let mut db = Database::new();
        let ws = build_workspace(
            &mut db,
            vec![FileInput::typescript(path.to_str().unwrap(), src)],
        );
        assert_eq!(
            super::super::pubsub_schema(&db, ws, ws.files(&db)[0], "topic"),
            Some(object(vec![field(
                "id",
                scalar(Kind::String(Default::default())),
                false,
            )])),
        );
    }

    #[test]
    fn pubsub_redacts_jsdoc_on_interface_and_literal_properties() {
        let src = r#"
            import { Topic } from "@encore.dev/sdk/pubsub";
            interface Msg {
                /** A user credential.
                  * @sensitive trace only
                  */
                readonly password?: string;
                nested: { /** @sensitive */ "key.with.dots": number };
                /** @sensitive */ whole: { /** @sensitive */ child: string };
                /* @sensitive */ plainBlock: string;
                // @sensitive
                plainLine: string;
                /** @sensitiveValue */ otherTag: string;
                /** A mention of @sensitive in prose. */ prose: string;
            }
            export const topic = new Topic<Msg>("my-topic");
        "#;
        let schema = topic_schema(src, "topic", vec![]).unwrap();
        let string = scalar(Kind::String(Default::default()));
        let sensitive = |mut schema: Schema| {
            schema.sensitive = true;
            schema
        };
        assert_eq!(
            schema,
            object(vec![
                field("password", sensitive(string.clone()), true),
                field(
                    "nested",
                    object(vec![field(
                        "key.with.dots",
                        sensitive(scalar(Kind::Float(Default::default()))),
                        false,
                    )]),
                    false,
                ),
                field(
                    "whole",
                    sensitive(object(vec![field(
                        "child",
                        sensitive(string.clone()),
                        false
                    )])),
                    false,
                ),
                field("plainBlock", string.clone(), false),
                field("plainLine", string.clone(), false),
                field("otherTag", string.clone(), false),
                field("prose", string, false),
            ])
        );
        assert_eq!(
            json_rules(&schema).unwrap().paths,
            vec![
                scrub::fields(&["password"]),
                scrub::fields(&["nested", "key.with.dots"]),
                scrub::fields(&["whole"]),
            ]
        );
    }

    #[test]
    fn pubsub_resolves_imported_array_and_map_paths() {
        let src = r#"
            import * as pubsub from "@encore.dev/sdk/pubsub";
            import type { Msg as Wire } from "./message";
            export default new pubsub.OrderedTopic<Wire>("ordered-topic");
        "#;
        let msg = FileInput::typescript(
            "/app/message.ts",
            r#"
            export type Msg = {
                contacts: Record<string, ReadonlyArray<Person[]> | null>;
                others: { [slot: string]: Person };
            };
            interface Person {
                publicName: string;
                /** @sensitive */ email: string;
            }
        "#,
        );
        let schema = topic_schema(src, "default", vec![msg]).unwrap();
        let name = scalar(Kind::String(Default::default()));
        let email = Schema {
            sensitive: true,
            ..name.clone()
        };
        let person = object(vec![
            field("publicName", name, false),
            field("email", email, false),
        ]);
        let contacts = Schema {
            nullable: true,
            ..array(array(person.clone()))
        };
        assert_eq!(
            schema,
            object(vec![
                field("contacts", map(contacts), false),
                field("others", map(person), false)
            ])
        );
        assert_eq!(
            json_rules(&schema).unwrap().paths,
            vec![
                scrub::Path {
                    entries: vec![
                        scrub::field("contacts"),
                        scrub::map_value(),
                        scrub::field("email")
                    ]
                },
                scrub::Path {
                    entries: vec![
                        scrub::field("others"),
                        scrub::map_value(),
                        scrub::field("email")
                    ]
                },
            ]
        );
    }

    #[test]
    fn pubsub_known_unmarked_shapes_have_empty_rules() {
        let src = r#"
            import { Topic as T } from "@encore.dev/sdk/pubsub";
            export const topic = new T<{kind: "ready" | "waiting"; retries?: number}>("my-topic");
            export const missingType = new T("missing-type");
            const Topic = class {};
            export const unrelated = new Topic<{ notATopic: string }>();
        "#;
        let schema = topic_schema(src, "topic", vec![]).unwrap();
        assert!(json_rules(&schema).unwrap().paths.is_empty());
        assert_eq!(topic_schema(src, "missingType", vec![]), None);
        assert_eq!(topic_schema(src, "unrelated", vec![]), None);
    }

    #[test]
    fn pubsub_preserves_scalar_unions_and_json_undefined_semantics() {
        use schemapb::literal::Value;

        let src = r#"
            import { Topic } from "@encore.dev/sdk/pubsub";
            type Maybe = ("ready" | false | 1 | 1.5) | undefined;
            export const topic = new Topic<{
                /** @sensitive */ state: Maybe | null;
                states: Maybe[];
                flags: Record<string, boolean | undefined>;
                clear: null;
            } | undefined>("my-topic");
        "#;
        let schema = topic_schema(src, "topic", vec![]).unwrap();
        let maybe = Schema {
            nullable: true,
            ..scalar(Kind::AnyOf(schemapb::AnyOf {
                schemas: vec![
                    Value::Str("ready".into()),
                    Value::Boolean(false),
                    Value::Int(1),
                    Value::Float(1.5),
                ]
                .into_iter()
                .map(|value| scalar(Kind::Literal(schemapb::Literal { value: Some(value) })))
                .collect(),
            }))
        };
        assert_eq!(
            schema,
            object(vec![
                field(
                    "state",
                    Schema {
                        sensitive: true,
                        ..maybe.clone()
                    },
                    true
                ),
                field("states", array(maybe), false),
                field("flags", map(scalar(Kind::Bool(schemapb::Bool {}))), false),
                field("clear", scalar(Kind::Null(schemapb::Null {})), false),
            ])
        );
        assert_eq!(
            json_rules(&schema).unwrap().paths,
            vec![scrub::fields(&["state"])]
        );
    }

    #[test]
    fn pubsub_withholds_unresolved_or_ambiguous_shapes() {
        for (declarations, msg) in [
            ("", "{ /** @sensitive */ data: Missing }"),
            ("", "{ /** @sensitive */ data: { secret: unknown } }"),
            ("", "{ /** @sensitive */ data: { value: string } | string }"),
            (
                r#"import type { Array } from "./missing";"#,
                "Array<string>",
            ),
            ("", "Uint8Array"),
            ("", "Promise<{ name: string }>"),
            ("class Msg { name!: string }", "Msg"),
            ("", "{ data: string; toJSON(): number }"),
            ("interface Msg extends External { data: string }", "Msg"),
            (
                "interface Msg { name: string }; interface Msg { /** @sensitive */ key: string }",
                "Msg",
            ),
            ("interface Msg { next?: Msg }", "Msg"),
            ("", "{ first: string } | { second: string }"),
            (
                "declare const key: unique symbol;",
                "{ value: string; /** @sensitive */ [key]: number }",
            ),
        ] {
            let src = format!(
                r#"
                import {{ Topic }} from "@encore.dev/sdk/pubsub";
                {declarations}
                export const topic = new Topic<{msg}>("my-topic");
            "#
            );
            assert_eq!(
                topic_schema(&src, "topic", vec![]),
                None,
                "{declarations}\n{msg}"
            );
        }
    }
}
