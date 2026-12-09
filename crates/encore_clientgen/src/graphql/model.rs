//! The GraphQL operation model: a service's SDL schema paired with
//! client-authored `.graphql` documents containing named operations and
//! fragments (the `sqlc` / `genqlient` model).
//!
//! Each named `query`, `mutation`, or `subscription` operation is validated
//! against the schema and lowered into:
//! - typed input variables ([`ArgDef`]),
//! - a self-contained wire document (the operation plus any fragments it
//!   spreads, with `__typename` injected into polymorphic selections that use
//!   subtype fragments), and
//! - exact output types ([`OutputType`]) mirroring the operation's selection
//!   set, including aliases, `@include`/`@skip` nullability, nested selections,
//!   and discriminated unions/enums for inline fragments on interfaces and
//!   unions.

use std::collections::{BTreeSet, HashMap, HashSet};

use apollo_parser::cst::{self, CstNode};
use indexmap::IndexMap;

use crate::emit::{NamePool, pascal};
use crate::{Error, GraphQlDocument};

/// The parsed schema and compiled operations, restricted to what the
/// operations reference.
pub(crate) struct Model {
    /// The mount path, e.g. `/graphql`.
    pub path: String,
    /// Named `query` and `mutation` operations, in document order.
    pub operations: Vec<Operation>,
    /// Named `subscription` operations, in document order. Emitted only by
    /// transports with a WebSocket story (the gateway client).
    pub subscriptions: Vec<Operation>,
    /// Output structs and polymorphic types synthesized for operation
    /// selections, in emission order.
    pub output_types: Vec<OutputType>,
    /// Input object types reachable from operation variables, in schema order.
    pub input_types: Vec<InputObjectType>,
    /// Enums reachable from operation outputs or variables, in schema order.
    pub enums: Vec<EnumType>,
    /// Custom scalars reachable from operation outputs or variables, in schema order.
    pub custom_scalars: Vec<ScalarType>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    Query,
    Mutation,
    Subscription,
}

impl OpKind {
    pub fn keyword(self) -> &'static str {
        match self {
            OpKind::Query => "query",
            OpKind::Mutation => "mutation",
            OpKind::Subscription => "subscription",
        }
    }
}

/// One compiled GraphQL operation from a client `.graphql` document.
pub(crate) struct Operation {
    pub kind: OpKind,
    /// The operation's name, e.g. `GetUserProfile`.
    pub name: String,
    /// Optional doc comment extracted from `#` comment lines immediately above
    /// the operation.
    pub doc: Option<String>,
    /// Display path of the `.graphql` file defining this operation.
    #[allow(dead_code)]
    pub source_path: String,
    /// Declared variables of the operation (`$id: ID!`, `$first: Int = 10`).
    pub args: Vec<ArgDef>,
    /// Name of the synthesized root result type in [`Model::output_types`],
    /// e.g. `GetUserProfileResult`.
    pub result_type: String,
    /// The self-contained GraphQL document sent over the wire: this operation
    /// plus any fragment definitions it transitively spreads.
    pub document: String,
}

/// A variable declared on a GraphQL operation.
pub(crate) struct ArgDef {
    pub name: String,
    pub doc: Option<String>,
    pub ty: TypeRef,
    /// Whether the operation declares a default value for this variable.
    pub has_default: bool,
}

impl ArgDef {
    /// Whether a caller must always supply this variable.
    pub fn client_required(&self) -> bool {
        self.ty.required() && !self.has_default
    }
}

/// A synthesized output type representing one selection set.
pub(crate) struct OutputType {
    pub name: String,
    pub doc: Option<String>,
    pub shape: OutputShape,
}

pub(crate) enum OutputShape {
    /// A plain object/struct (operation root, object selection, or an
    /// interface/union selection with no subtype fragments).
    Object { fields: Vec<SelField> },
    /// A polymorphic selection on an interface or union that contains at least
    /// one subtype inline or named fragment (`... on User { ... }`).
    /// `__typename` is always selected on the wire for discrimination.
    Polymorphic {
        /// Base fields selected directly on the interface (excluding
        /// `__typename`, which every polymorphic type carries). Empty for unions.
        base_fields: Vec<SelField>,
        /// One concrete variant per concrete member/implementor in the schema.
        variants: Vec<VariantDef>,
    },
}

/// One concrete type branch of a [`OutputShape::Polymorphic`] selection.
pub(crate) struct VariantDef {
    /// The GraphQL concrete object type name, matching `__typename`.
    pub type_name: String,
    /// Generated struct name for this branch, e.g. `SearchCatalogSearchUser`.
    pub struct_name: String,
    /// Merged fields for this concrete type (base interface fields + matching
    /// subtype fragment fields), excluding `__typename`.
    pub fields: Vec<SelField>,
    /// Whether at least one subtype fragment matched this concrete type.
    #[allow(dead_code)]
    pub matched_fragment: bool,
}

/// One field selected inside an [`OutputType`].
pub(crate) struct SelField {
    /// The JSON response key (`alias` if present, otherwise GraphQL field name).
    pub name: String,
    pub doc: Option<String>,
    /// Resolved field type (made nullable if `@include` or `@skip` applies;
    /// composite named types reference another [`OutputType`] in the model).
    pub ty: TypeRef,
    /// Whether every selection of this field is guarded by `@include` or
    /// `@skip` and may therefore be omitted from the response JSON object.
    pub conditional: bool,
}

pub(crate) struct InputObjectType {
    pub name: String,
    pub doc: Option<String>,
    pub fields: Vec<InputField>,
}

pub(crate) struct InputField {
    pub name: String,
    pub doc: Option<String>,
    pub ty: TypeRef,
    pub has_default: bool,
    /// The field's type can reach its owner through input-object fields, so
    /// value-layout languages (Rust, Go) need pointer indirection.
    pub cyclic: bool,
}

impl InputField {
    /// Whether a client must always provide this field.
    pub fn client_required(&self) -> bool {
        self.ty.required() && !self.has_default
    }
}

pub(crate) struct EnumType {
    pub name: String,
    pub doc: Option<String>,
    pub values: Vec<EnumValueDef>,
}

pub(crate) struct EnumValueDef {
    pub name: String,
    pub doc: Option<String>,
}

pub(crate) struct ScalarType {
    pub name: String,
    pub doc: Option<String>,
}

/// A (possibly wrapped) reference to a named type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TypeRef {
    Named(String),
    List(Box<TypeRef>),
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    /// The innermost named type.
    pub fn named(&self) -> &str {
        match self {
            TypeRef::Named(n) => n,
            TypeRef::List(inner) | TypeRef::NonNull(inner) => inner.named(),
        }
    }

    /// Whether the outermost wrapper is `NonNull`.
    pub fn required(&self) -> bool {
        matches!(self, TypeRef::NonNull(_))
    }

    /// The type with the outermost `NonNull` stripped.
    pub fn nullable_outer(&self) -> &TypeRef {
        match self {
            TypeRef::NonNull(inner) => inner,
            other => other,
        }
    }

    /// Replaces the innermost named type with `new_name`, preserving list and
    /// non-null wrappers.
    pub fn replace_named(&self, new_name: String) -> TypeRef {
        match self {
            TypeRef::Named(_) => TypeRef::Named(new_name),
            TypeRef::List(inner) => TypeRef::List(Box::new(inner.replace_named(new_name))),
            TypeRef::NonNull(inner) => TypeRef::NonNull(Box::new(inner.replace_named(new_name))),
        }
    }
}

/// The kind of a named type, resolved against the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamedKind {
    /// A synthesized output object or polymorphic type.
    Composite,
    Enum,
    InputObject,
    /// `Int`, `Float`, `String`, `Boolean`, `ID`.
    BuiltinScalar(BuiltinScalar),
    /// A schema-declared scalar; serialized as arbitrary JSON.
    CustomScalar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuiltinScalar {
    /// 32-bit per the GraphQL spec.
    Int,
    Float,
    String,
    Boolean,
    Id,
}

impl Model {
    /// Resolves what kind of type a name refers to.
    pub fn named_kind(&self, name: &str) -> NamedKind {
        match name {
            "Int" => return NamedKind::BuiltinScalar(BuiltinScalar::Int),
            "Float" => return NamedKind::BuiltinScalar(BuiltinScalar::Float),
            "String" => return NamedKind::BuiltinScalar(BuiltinScalar::String),
            "Boolean" => return NamedKind::BuiltinScalar(BuiltinScalar::Boolean),
            "ID" => return NamedKind::BuiltinScalar(BuiltinScalar::Id),
            _ => {}
        }
        if self.output_types.iter().any(|t| t.name == name) {
            NamedKind::Composite
        } else if self.enums.iter().any(|t| t.name == name) {
            NamedKind::Enum
        } else if self.input_types.iter().any(|t| t.name == name) {
            NamedKind::InputObject
        } else {
            NamedKind::CustomScalar
        }
    }

    #[cfg(test)]
    pub fn output_type(&self, name: &str) -> Option<&OutputType> {
        self.output_types.iter().find(|t| t.name == name)
    }

    /// Parses `sdl` and compiles all operations/fragments in `documents`
    /// against it. `documents` may be empty (producing a client with only the
    /// raw `execute` escape hatch).
    pub fn parse(sdl: &str, path: &str, documents: &[GraphQlDocument<'_>]) -> Result<Self, Error> {
        let tree = apollo_parser::Parser::new(sdl).parse();
        if let Some(err) = tree.errors().next() {
            return Err(Error::InvalidGraphQl(format!(
                "invalid SDL: {}",
                err.message()
            )));
        }
        let schema = collect_schema(&tree.document())?;
        if !schema.objects.contains_key(&schema.query) {
            return Err(Error::InvalidGraphQl(format!(
                "schema has no {} type",
                schema.query,
            )));
        }

        // Parse every client `.graphql` document and index fragments + operations.
        let mut parsed_trees = Vec::with_capacity(documents.len());
        for doc in documents {
            let parsed = apollo_parser::Parser::new(doc.source).parse();
            if let Some(err) = parsed.errors().next() {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: invalid GraphQL document: {}",
                    doc.path,
                    err.message()
                )));
            }
            parsed_trees.push((doc.path, doc.source, parsed));
        }

        let mut fragments: IndexMap<String, ParsedFragment> = IndexMap::new();
        let mut parsed_ops: Vec<ParsedOp> = Vec::new();
        let mut op_names: HashMap<String, String> = HashMap::new();

        for (doc_idx, (doc_path, source, tree)) in parsed_trees.iter().enumerate() {
            for def in tree.document().definitions() {
                match def {
                    cst::Definition::FragmentDefinition(frag) => {
                        let Some(name) = frag
                            .fragment_name()
                            .and_then(|n| n.name())
                            .map(|n| n.text().to_string())
                        else {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: fragment definition is missing a name"
                            )));
                        };
                        let Some(type_cond) = frag
                            .type_condition()
                            .and_then(|tc| tc.named_type())
                            .and_then(|nt| nt.name())
                            .map(|n| n.text().to_string())
                        else {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: fragment {name:?} is missing a type condition"
                            )));
                        };
                        if !schema.is_composite(&type_cond) {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: fragment {name:?} targets unknown or non-composite type {type_cond:?}"
                            )));
                        }
                        if let Some(prev) = fragments.get(&name) {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: duplicate fragment {name:?} (already defined in {})",
                                prev.path
                            )));
                        }
                        let Some(sel_set) = frag.selection_set() else {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: fragment {name:?} has no selection set"
                            )));
                        };
                        let range = frag.syntax().text_range();
                        let start: usize = range.start().into();
                        let end: usize = range.end().into();
                        fragments.insert(
                            name,
                            ParsedFragment {
                                path: (*doc_path).to_string(),
                                doc_idx,
                                type_condition: type_cond,
                                directives: frag.directives(),
                                selection_set: sel_set,
                                start,
                                end,
                                raw: source[start..end].to_string(),
                            },
                        );
                    }
                    cst::Definition::OperationDefinition(op) => {
                        let Some(name) = op.name().map(|n| n.text().to_string()) else {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: GraphQL operations must be named (e.g. `query GetUser {{ ... }}`)"
                            )));
                        };
                        if let Some(prev) = op_names.insert(name.clone(), (*doc_path).to_string()) {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: duplicate operation {name:?} (already defined in {prev})"
                            )));
                        }
                        let kind = match op.operation_type() {
                            Some(t) if t.mutation_token().is_some() => OpKind::Mutation,
                            Some(t) if t.subscription_token().is_some() => OpKind::Subscription,
                            _ => OpKind::Query,
                        };
                        let Some(sel_set) = op.selection_set() else {
                            return Err(Error::InvalidGraphQl(format!(
                                "{doc_path}: operation {name:?} has no selection set"
                            )));
                        };
                        let args = parse_variable_defs(&op, &schema, doc_path, &name)?;
                        let range = op.syntax().text_range();
                        let start: usize = range.start().into();
                        let end: usize = range.end().into();
                        let doc = leading_comment(source, start);
                        parsed_ops.push(ParsedOp {
                            kind,
                            name,
                            doc,
                            path: (*doc_path).to_string(),
                            doc_idx,
                            args,
                            directives: op.directives(),
                            selection_set: sel_set,
                            start,
                            end,
                            raw: source[start..end].to_string(),
                        });
                    }
                    _ => {
                        return Err(Error::InvalidGraphQl(format!(
                            "{doc_path}: GraphQL query documents may only contain named operations and fragments"
                        )));
                    }
                }
            }
        }

        check_fragment_cycles(&fragments)?;

        let mut compiler = Compiler::new(&schema, &fragments);
        let mut operations = Vec::new();
        let mut subscriptions = Vec::new();

        for op in &parsed_ops {
            let compiled = compiler.compile_op(op)?;
            match compiled.kind {
                OpKind::Query | OpKind::Mutation => operations.push(compiled),
                OpKind::Subscription => subscriptions.push(compiled),
            }
        }

        Ok(compiler.finish(path, operations, subscriptions))
    }
}

// --- Schema collection -------------------------------------------------------

struct Schema {
    query: String,
    mutation: String,
    subscription: String,
    objects: IndexMap<String, RawComposite>,
    interfaces: IndexMap<String, RawComposite>,
    unions: IndexMap<String, RawUnion>,
    enums: IndexMap<String, EnumType>,
    inputs: IndexMap<String, RawInput>,
    scalars: IndexMap<String, ScalarType>,
}

struct RawComposite {
    doc: Option<String>,
    implements: Vec<String>,
    fields: IndexMap<String, RawField>,
}

struct RawField {
    name: String,
    doc: Option<String>,
    ty: TypeRef,
    args: IndexMap<String, RawFieldArg>,
}

struct RawFieldArg {
    #[allow(dead_code)]
    name: String,
    ty: TypeRef,
    has_default: bool,
}

struct RawUnion {
    #[allow(dead_code)]
    doc: Option<String>,
    members: Vec<String>,
}

struct RawInput {
    doc: Option<String>,
    fields: Vec<InputField>,
}

impl Schema {
    fn composite(&self, name: &str) -> Option<&RawComposite> {
        self.objects.get(name).or_else(|| self.interfaces.get(name))
    }

    fn is_composite(&self, name: &str) -> bool {
        self.objects.contains_key(name)
            || self.interfaces.contains_key(name)
            || self.unions.contains_key(name)
    }

    fn is_input_type(&self, name: &str) -> bool {
        matches!(name, "Int" | "Float" | "String" | "Boolean" | "ID")
            || self.enums.contains_key(name)
            || self.inputs.contains_key(name)
            || self.scalars.contains_key(name)
            || !self.is_composite(name)
    }

    /// Returns all concrete object types that `type_name` can resolve to at
    /// runtime, in schema order.
    fn possible_types(&self, type_name: &str) -> Vec<String> {
        if self.objects.contains_key(type_name) {
            return vec![type_name.to_string()];
        }
        if let Some(u) = self.unions.get(type_name) {
            return u.members.clone();
        }
        if self.interfaces.contains_key(type_name) {
            return self
                .objects
                .iter()
                .filter(|(_, obj)| self.object_implements(obj, type_name))
                .map(|(n, _)| n.clone())
                .collect();
        }
        Vec::new()
    }

    fn object_implements(&self, obj: &RawComposite, iface: &str) -> bool {
        let mut stack: Vec<&str> = obj.implements.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        while let Some(cur) = stack.pop() {
            if cur == iface {
                return true;
            }
            if seen.insert(cur)
                && let Some(def) = self.interfaces.get(cur)
            {
                for parent in &def.implements {
                    stack.push(parent.as_str());
                }
            }
        }
        false
    }

    /// Whether concrete object type `concrete` satisfies type condition `cond`.
    fn concrete_matches(&self, concrete: &str, cond: &str) -> bool {
        if concrete == cond {
            return true;
        }
        if let Some(u) = self.unions.get(cond) {
            return u.members.iter().any(|m| m == concrete);
        }
        if let Some(obj) = self.objects.get(concrete) {
            return self.object_implements(obj, cond);
        }
        false
    }

    /// Whether `parent` and `cond` share at least one possible concrete type.
    fn types_overlap(&self, parent: &str, cond: &str) -> bool {
        let p = self.possible_types(parent);
        p.iter().any(|c| self.concrete_matches(c, cond))
    }

    /// Whether every possible concrete type of `parent` satisfies `cond`
    /// (so a fragment on `cond` applies unconditionally to `parent`).
    fn parent_always_matches(&self, parent: &str, cond: &str) -> bool {
        if parent == cond {
            return true;
        }
        let p = self.possible_types(parent);
        !p.is_empty() && p.iter().all(|c| self.concrete_matches(c, cond))
    }
}

fn collect_schema(doc: &cst::Document) -> Result<Schema, Error> {
    let mut schema = Schema {
        query: "Query".to_string(),
        mutation: "Mutation".to_string(),
        subscription: "Subscription".to_string(),
        objects: IndexMap::new(),
        interfaces: IndexMap::new(),
        unions: IndexMap::new(),
        enums: IndexMap::new(),
        inputs: IndexMap::new(),
        scalars: IndexMap::new(),
    };

    for def in doc.definitions() {
        match def {
            cst::Definition::SchemaDefinition(s) => {
                apply_root_ops(s.root_operation_type_definitions(), &mut schema);
            }
            cst::Definition::SchemaExtension(s) => {
                apply_root_ops(s.root_operation_type_definitions(), &mut schema);
            }
            cst::Definition::ObjectTypeDefinition(o) => {
                let Some(name) = o.name() else { continue };
                let entry = schema
                    .objects
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawComposite {
                        doc: None,
                        implements: Vec::new(),
                        fields: IndexMap::new(),
                    });
                if entry.doc.is_none() {
                    entry.doc = description(o.description());
                }
                entry
                    .implements
                    .extend(implements_list(o.implements_interfaces()));
                entry.fields.extend(raw_fields(o.fields_definition()));
            }
            cst::Definition::ObjectTypeExtension(o) => {
                let Some(name) = o.name() else { continue };
                let entry = schema
                    .objects
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawComposite {
                        doc: None,
                        implements: Vec::new(),
                        fields: IndexMap::new(),
                    });
                entry
                    .implements
                    .extend(implements_list(o.implements_interfaces()));
                entry.fields.extend(raw_fields(o.fields_definition()));
            }
            cst::Definition::InterfaceTypeDefinition(i) => {
                let Some(name) = i.name() else { continue };
                let entry = schema
                    .interfaces
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawComposite {
                        doc: None,
                        implements: Vec::new(),
                        fields: IndexMap::new(),
                    });
                if entry.doc.is_none() {
                    entry.doc = description(i.description());
                }
                entry
                    .implements
                    .extend(implements_list(i.implements_interfaces()));
                entry.fields.extend(raw_fields(i.fields_definition()));
            }
            cst::Definition::InterfaceTypeExtension(i) => {
                let Some(name) = i.name() else { continue };
                let entry = schema
                    .interfaces
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawComposite {
                        doc: None,
                        implements: Vec::new(),
                        fields: IndexMap::new(),
                    });
                entry
                    .implements
                    .extend(implements_list(i.implements_interfaces()));
                entry.fields.extend(raw_fields(i.fields_definition()));
            }
            cst::Definition::UnionTypeDefinition(u) => {
                let Some(name) = u.name() else { continue };
                let entry = schema
                    .unions
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawUnion {
                        doc: None,
                        members: Vec::new(),
                    });
                if entry.doc.is_none() {
                    entry.doc = description(u.description());
                }
                for m in union_members(u.union_member_types()) {
                    if !entry.members.contains(&m) {
                        entry.members.push(m);
                    }
                }
            }
            cst::Definition::UnionTypeExtension(u) => {
                let Some(name) = u.name() else { continue };
                let entry = schema
                    .unions
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawUnion {
                        doc: None,
                        members: Vec::new(),
                    });
                for m in union_members(u.union_member_types()) {
                    if !entry.members.contains(&m) {
                        entry.members.push(m);
                    }
                }
            }
            cst::Definition::EnumTypeDefinition(e) => {
                let Some(name) = e.name() else { continue };
                let values = enum_values(e.enum_values_definition());
                let entry = schema
                    .enums
                    .entry(name.text().to_string())
                    .or_insert_with(|| EnumType {
                        name: name.text().to_string(),
                        doc: None,
                        values: Vec::new(),
                    });
                if entry.doc.is_none() {
                    entry.doc = description(e.description());
                }
                entry.values.extend(values);
            }
            cst::Definition::EnumTypeExtension(e) => {
                let Some(name) = e.name() else { continue };
                let entry = schema
                    .enums
                    .entry(name.text().to_string())
                    .or_insert_with(|| EnumType {
                        name: name.text().to_string(),
                        doc: None,
                        values: Vec::new(),
                    });
                entry.values.extend(enum_values(e.enum_values_definition()));
            }
            cst::Definition::InputObjectTypeDefinition(i) => {
                let Some(name) = i.name() else { continue };
                let fields = input_fields(i.input_fields_definition());
                let entry = schema
                    .inputs
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawInput {
                        doc: None,
                        fields: Vec::new(),
                    });
                if entry.doc.is_none() {
                    entry.doc = description(i.description());
                }
                entry.fields.extend(fields);
            }
            cst::Definition::InputObjectTypeExtension(i) => {
                let Some(name) = i.name() else { continue };
                let entry = schema
                    .inputs
                    .entry(name.text().to_string())
                    .or_insert_with(|| RawInput {
                        doc: None,
                        fields: Vec::new(),
                    });
                entry
                    .fields
                    .extend(input_fields(i.input_fields_definition()));
            }
            cst::Definition::ScalarTypeDefinition(s) => {
                let Some(name) = s.name() else { continue };
                schema.scalars.insert(
                    name.text().to_string(),
                    ScalarType {
                        name: name.text().to_string(),
                        doc: description(s.description()),
                    },
                );
            }
            _ => {}
        }
    }
    Ok(schema)
}

fn apply_root_ops(
    defs: impl Iterator<Item = cst::RootOperationTypeDefinition>,
    schema: &mut Schema,
) {
    for root in defs {
        let Some(name) = root.named_type().and_then(|t| t.name()) else {
            continue;
        };
        let Some(op) = root.operation_type() else {
            continue;
        };
        if op.query_token().is_some() {
            schema.query = name.text().to_string();
        } else if op.mutation_token().is_some() {
            schema.mutation = name.text().to_string();
        } else if op.subscription_token().is_some() {
            schema.subscription = name.text().to_string();
        }
    }
}

fn implements_list(imp: Option<cst::ImplementsInterfaces>) -> Vec<String> {
    imp.into_iter()
        .flat_map(|i| i.named_types())
        .filter_map(|nt| nt.name().map(|n| n.text().to_string()))
        .collect()
}

fn union_members(members: Option<cst::UnionMemberTypes>) -> Vec<String> {
    members
        .into_iter()
        .flat_map(|m| m.named_types())
        .filter_map(|nt| nt.name().map(|n| n.text().to_string()))
        .collect()
}

fn enum_values(defs: Option<cst::EnumValuesDefinition>) -> Vec<EnumValueDef> {
    defs.into_iter()
        .flat_map(|vs| vs.enum_value_definitions())
        .filter_map(|v| {
            Some(EnumValueDef {
                name: v.enum_value()?.text().to_string(),
                doc: description(v.description()),
            })
        })
        .collect()
}

fn input_fields(defs: Option<cst::InputFieldsDefinition>) -> Vec<InputField> {
    defs.into_iter()
        .flat_map(|fs| fs.input_value_definitions())
        .filter_map(|f| {
            Some(InputField {
                name: f.name()?.text().to_string(),
                doc: description(f.description()),
                ty: type_ref(&f.ty()?),
                has_default: f.default_value().is_some(),
                cyclic: false,
            })
        })
        .collect()
}

fn raw_fields(fields: Option<cst::FieldsDefinition>) -> IndexMap<String, RawField> {
    let mut out = IndexMap::new();
    for f in fields.into_iter().flat_map(|fs| fs.field_definitions()) {
        let (Some(name), Some(ty)) = (f.name(), f.ty()) else {
            continue;
        };
        let mut args = IndexMap::new();
        for a in f
            .arguments_definition()
            .into_iter()
            .flat_map(|ad| ad.input_value_definitions())
        {
            let (Some(aname), Some(aty)) = (a.name(), a.ty()) else {
                continue;
            };
            let aname = aname.text().to_string();
            args.insert(
                aname.clone(),
                RawFieldArg {
                    name: aname,
                    ty: type_ref(&aty),
                    has_default: a.default_value().is_some(),
                },
            );
        }
        let fname = name.text().to_string();
        out.insert(
            fname.clone(),
            RawField {
                name: fname,
                doc: description(f.description()),
                ty: type_ref(&ty),
                args,
            },
        );
    }
    out
}

fn type_ref(ty: &cst::Type) -> TypeRef {
    match ty {
        cst::Type::NamedType(n) => {
            TypeRef::Named(n.name().map(|n| n.text().to_string()).unwrap_or_default())
        }
        cst::Type::ListType(l) => TypeRef::List(Box::new(
            l.ty()
                .map(|t| type_ref(&t))
                .unwrap_or(TypeRef::Named(String::new())),
        )),
        cst::Type::NonNullType(nn) => {
            let inner = if let Some(n) = nn.named_type() {
                TypeRef::Named(n.name().map(|n| n.text().to_string()).unwrap_or_default())
            } else if let Some(l) = nn.list_type() {
                TypeRef::List(Box::new(
                    l.ty()
                        .map(|t| type_ref(&t))
                        .unwrap_or(TypeRef::Named(String::new())),
                ))
            } else {
                TypeRef::Named(String::new())
            };
            TypeRef::NonNull(Box::new(inner))
        }
    }
}

fn description(desc: Option<cst::Description>) -> Option<String> {
    let text: String = desc?.string_value().map(String::from)?;
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Extracts `#` comment lines immediately preceding byte offset `start` in
/// `source`, stopping at any blank or non-comment line.
fn leading_comment(source: &str, start: usize) -> Option<String> {
    let before = &source[..start];
    let mut lines = Vec::new();
    for line in before.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('#') {
            lines.push(rest.trim_start().to_string());
        } else if trimmed.is_empty() && lines.is_empty() {
            // Skip trailing whitespace on the line containing the operation keyword itself.
            continue;
        } else {
            break;
        }
    }
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    let doc = lines.join("\n").trim().to_string();
    (!doc.is_empty()).then_some(doc)
}

// --- Operation & fragment parsing -------------------------------------------

struct ParsedFragment {
    path: String,
    doc_idx: usize,
    type_condition: String,
    directives: Option<cst::Directives>,
    selection_set: cst::SelectionSet,
    start: usize,
    end: usize,
    raw: String,
}

struct VarDef {
    arg: ArgDef,
    has_non_null_default: bool,
}

struct VarEnv<'a> {
    declared: IndexMap<&'a str, &'a VarDef>,
    used: HashSet<String>,
    op_path: &'a str,
    op_name: &'a str,
}

struct ParsedOp {
    kind: OpKind,
    name: String,
    doc: Option<String>,
    path: String,
    doc_idx: usize,
    args: Vec<VarDef>,
    directives: Option<cst::Directives>,
    selection_set: cst::SelectionSet,
    start: usize,
    end: usize,
    raw: String,
}

fn parse_variable_defs(
    op: &cst::OperationDefinition,
    schema: &Schema,
    doc_path: &str,
    op_name: &str,
) -> Result<Vec<VarDef>, Error> {
    let mut vars = Vec::new();
    let mut seen = HashSet::new();
    for v in op
        .variable_definitions()
        .into_iter()
        .flat_map(|vd| vd.variable_definitions())
    {
        let Some(name) = v
            .variable()
            .and_then(|var| var.name())
            .map(|n| n.text().to_string())
        else {
            continue;
        };
        let Some(ty_node) = v.ty() else { continue };
        let ty = type_ref(&ty_node);
        let named = ty.named();
        if !schema.is_input_type(named) {
            return Err(Error::InvalidGraphQl(format!(
                "{doc_path}: operation {op_name:?} variable ${name} has non-input type {named:?}"
            )));
        }
        if !seen.insert(name.clone()) {
            return Err(Error::InvalidGraphQl(format!(
                "{doc_path}: operation {op_name:?} declares variable ${name} more than once"
            )));
        }
        let default = v.default_value();
        let has_default = default.is_some();
        let has_non_null_default = default
            .and_then(|dv| dv.value())
            .is_some_and(|val| !matches!(val, cst::Value::NullValue(_)));
        vars.push(VarDef {
            arg: ArgDef {
                name,
                doc: None,
                ty,
                has_default,
            },
            has_non_null_default,
        });
    }
    Ok(vars)
}

fn check_fragment_cycles(fragments: &IndexMap<String, ParsedFragment>) -> Result<(), Error> {
    fn visit(
        name: &str,
        fragments: &IndexMap<String, ParsedFragment>,
        visiting: &mut Vec<String>,
        visited: &mut HashSet<String>,
    ) -> Result<(), Error> {
        if visited.contains(name) {
            return Ok(());
        }
        if visiting.iter().any(|n| n == name) {
            let cycle = visiting.join(" -> ");
            return Err(Error::InvalidGraphQl(format!(
                "cyclic GraphQL fragment spread: {cycle} -> {name}"
            )));
        }
        let Some(frag) = fragments.get(name) else {
            return Ok(());
        };
        visiting.push(name.to_string());
        for spread in collect_spreads(&frag.selection_set) {
            visit(&spread, fragments, visiting, visited)?;
        }
        visiting.pop();
        visited.insert(name.to_string());
        Ok(())
    }

    let mut visited = HashSet::new();
    let mut visiting = Vec::new();
    for name in fragments.keys() {
        visit(name, fragments, &mut visiting, &mut visited)?;
    }
    Ok(())
}

fn collect_spreads(set: &cst::SelectionSet) -> Vec<String> {
    let mut out = Vec::new();
    for sel in set.selections() {
        match sel {
            cst::Selection::Field(f) => {
                if let Some(sub) = f.selection_set() {
                    out.extend(collect_spreads(&sub));
                }
            }
            cst::Selection::InlineFragment(f) => {
                if let Some(sub) = f.selection_set() {
                    out.extend(collect_spreads(&sub));
                }
            }
            cst::Selection::FragmentSpread(s) => {
                if let Some(name) = s.fragment_name().and_then(|n| n.name()) {
                    out.push(name.text().to_string());
                }
            }
        }
    }
    out
}

// --- Operation lowering & validation ----------------------------------------

struct Compiler<'a> {
    schema: &'a Schema,
    fragments: &'a IndexMap<String, ParsedFragment>,
    /// Reserves all schema enum/input names + synthesized output type names so
    /// no two generated types collide.
    type_pool: NamePool,
    output_types: Vec<OutputType>,
    /// Selection-set `{` byte offsets (relative to document `doc_idx`) where
    /// `__typename` must be injected into the wire document.
    typename_injections: HashMap<usize, BTreeSet<usize>>,
}

/// One field collected during selection-set flattening before child lowering.
struct PendingField {
    key: String,
    graphql_name: String,
    doc: Option<String>,
    /// Base GraphQL type (innermost named type is still the schema type name).
    ty: TypeRef,
    /// Whether every selection of this field was guarded by `@include` / `@skip`.
    conditional: bool,
    /// Sub-selection sets to merge when `ty` is composite, paired with the
    /// document index each selection set came from.
    sub_selections: Vec<(usize, cst::SelectionSet)>,
}

/// One subtype fragment (inline or spread) targeting a strict subtype of an
/// interface or union.
struct SubtypeBranch {
    type_condition: String,
    conditional: bool,
    doc_idx: usize,
    selection_set: cst::SelectionSet,
}

impl<'a> Compiler<'a> {
    fn new(schema: &'a Schema, fragments: &'a IndexMap<String, ParsedFragment>) -> Self {
        let mut type_pool = NamePool::new();
        for name in schema.enums.keys().chain(schema.inputs.keys()) {
            type_pool.reserve(name.clone());
        }
        Compiler {
            schema,
            fragments,
            type_pool,
            output_types: Vec::new(),
            typename_injections: HashMap::new(),
        }
    }

    fn compile_op(&mut self, op: &ParsedOp) -> Result<Operation, Error> {
        let root_type_name = match op.kind {
            OpKind::Query => &self.schema.query,
            OpKind::Mutation => &self.schema.mutation,
            OpKind::Subscription => &self.schema.subscription,
        };
        if !self.schema.objects.contains_key(root_type_name) {
            return Err(Error::InvalidGraphQl(format!(
                "{}: operation {:?} is a {}, but the schema defines no {} type",
                op.path,
                op.name,
                op.kind.keyword(),
                root_type_name,
            )));
        }
        let mut vars = VarEnv {
            declared: op.args.iter().map(|v| (v.arg.name.as_str(), v)).collect(),
            used: HashSet::new(),
            op_path: &op.path,
            op_name: &op.name,
        };
        validate_directive_vars(op.directives.clone(), self.schema, &mut vars)?;
        let mut used_fragments: Vec<String> = Vec::new();
        let result_type_name = self
            .type_pool
            .unique(&format!("{}Result", pascal(&op.name)));
        let prefix = pascal(&op.name);

        let shape = self.lower_selection_sets(
            root_type_name,
            &[(op.doc_idx, op.selection_set.clone())],
            &prefix,
            &mut vars,
            &mut used_fragments,
        )?;
        for v in &op.args {
            if !vars.used.contains(&v.arg.name) {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} declares unused variable ${}",
                    op.path, op.name, v.arg.name
                )));
            }
        }
        if op.kind == OpKind::Subscription {
            let root_count = match &shape {
                OutputShape::Object { fields } => {
                    fields.iter().filter(|f| !f.name.starts_with("__")).count()
                }
                OutputShape::Polymorphic { .. } => 0,
            };
            if root_count != 1 {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: subscription {:?} must select exactly one root field (found {root_count})",
                    op.path, op.name
                )));
            }
        }
        self.output_types.push(OutputType {
            name: result_type_name.clone(),
            doc: op.doc.clone(),
            shape,
        });

        let document = self.build_wire_document(op, &used_fragments);
        Ok(Operation {
            kind: op.kind,
            name: op.name.clone(),
            doc: op.doc.clone(),
            source_path: op.path.clone(),
            args: op
                .args
                .iter()
                .map(|v| ArgDef {
                    name: v.arg.name.clone(),
                    doc: v.arg.doc.clone(),
                    ty: v.arg.ty.clone(),
                    has_default: v.arg.has_default,
                })
                .collect(),
            result_type: result_type_name,
            document,
        })
    }

    fn lower_selection_sets(
        &mut self,
        parent_type: &str,
        sets: &[(usize, cst::SelectionSet)],
        prefix: &str,
        vars: &mut VarEnv<'_>,
        used_fragments: &mut Vec<String>,
    ) -> Result<OutputShape, Error> {
        let mut base_fields: IndexMap<String, PendingField> = IndexMap::new();
        let mut subtype_branches: Vec<SubtypeBranch> = Vec::new();

        for (doc_idx, set) in sets {
            self.collect_selections(
                parent_type,
                parent_type,
                *doc_idx,
                set,
                false,
                vars,
                used_fragments,
                &mut base_fields,
                &mut subtype_branches,
            )?;
        }

        if subtype_branches.is_empty() || self.schema.objects.contains_key(parent_type) {
            let fields = self.lower_pending_fields(base_fields, prefix, vars, used_fragments)?;
            return Ok(OutputShape::Object { fields });
        }

        // Polymorphic selection on an interface or union with at least one
        // subtype fragment: ensure `__typename` is requested on the wire and
        // not aliased to another field.
        if let Some(conflict) = base_fields
            .get("__typename")
            .filter(|f| f.graphql_name != "__typename")
        {
            return Err(Error::InvalidGraphQl(format!(
                "{}: operation {:?} cannot alias field {:?} as \"__typename\" on polymorphic selection {parent_type:?}",
                vars.op_path, vars.op_name, conflict.graphql_name
            )));
        }
        for (doc_idx, set) in sets {
            if !selection_set_has_direct_typename(set) {
                self.mark_inject_typename(*doc_idx, set);
            }
        }

        // Lower base interface fields (excluding `__typename`, which every
        // polymorphic type already carries).
        let mut base_without_typename = IndexMap::new();
        for (k, v) in &base_fields {
            if v.graphql_name == "__typename" && k == "__typename" {
                continue;
            }
            base_without_typename.insert(
                k.clone(),
                PendingField {
                    key: v.key.clone(),
                    graphql_name: v.graphql_name.clone(),
                    doc: v.doc.clone(),
                    ty: v.ty.clone(),
                    conditional: v.conditional,
                    sub_selections: v.sub_selections.clone(),
                },
            );
        }
        let lowered_base =
            self.lower_pending_fields(base_without_typename, prefix, vars, used_fragments)?;

        // Build one concrete variant for every possible concrete object type in
        // the schema.
        let possible = self.schema.possible_types(parent_type);
        let mut variants = Vec::with_capacity(possible.len());
        for concrete in possible {
            let mut merged: IndexMap<String, PendingField> = IndexMap::new();
            for (k, v) in &base_fields {
                if v.graphql_name == "__typename" && k == "__typename" {
                    continue;
                }
                merged.insert(
                    k.clone(),
                    PendingField {
                        key: v.key.clone(),
                        graphql_name: v.graphql_name.clone(),
                        doc: v.doc.clone(),
                        ty: v.ty.clone(),
                        conditional: v.conditional,
                        sub_selections: v.sub_selections.clone(),
                    },
                );
            }
            let mut matched = false;
            let mut dummy_branches = Vec::new();
            for branch in &subtype_branches {
                if self
                    .schema
                    .concrete_matches(&concrete, &branch.type_condition)
                {
                    matched = true;
                    self.collect_selections(
                        &concrete,
                        &branch.type_condition,
                        branch.doc_idx,
                        &branch.selection_set,
                        branch.conditional,
                        vars,
                        used_fragments,
                        &mut merged,
                        &mut dummy_branches,
                    )?;
                }
            }
            if let Some(conflict) = merged
                .get("__typename")
                .filter(|f| f.graphql_name != "__typename")
            {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} cannot alias field {:?} as \"__typename\" on polymorphic selection {parent_type:?}",
                    vars.op_path, vars.op_name, conflict.graphql_name
                )));
            }
            // Drop any redundant `__typename` added inside a fragment.
            merged.retain(|k, v| !(k == "__typename" && v.graphql_name == "__typename"));
            let variant_struct = self
                .type_pool
                .unique(&format!("{prefix}{}", pascal(&concrete)));
            let fields =
                self.lower_pending_fields(merged, &variant_struct, vars, used_fragments)?;
            variants.push(VariantDef {
                type_name: concrete,
                struct_name: variant_struct,
                fields,
                matched_fragment: matched,
            });
        }

        Ok(OutputShape::Polymorphic {
            base_fields: lowered_base,
            variants,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_selections(
        &mut self,
        runtime_type: &str,
        scope_type: &str,
        doc_idx: usize,
        set: &cst::SelectionSet,
        conditional: bool,
        vars: &mut VarEnv<'_>,
        used_fragments: &mut Vec<String>,
        fields: &mut IndexMap<String, PendingField>,
        subtype_branches: &mut Vec<SubtypeBranch>,
    ) -> Result<(), Error> {
        for sel in set.selections() {
            match sel {
                cst::Selection::Field(field) => {
                    self.collect_field(scope_type, doc_idx, &field, conditional, vars, fields)?;
                }
                cst::Selection::InlineFragment(frag) => {
                    let frag_cond = conditional || has_conditional_directive(frag.directives());
                    validate_directive_vars(frag.directives(), self.schema, vars)?;
                    let Some(sub) = frag.selection_set() else {
                        continue;
                    };
                    let type_cond = frag
                        .type_condition()
                        .and_then(|tc| tc.named_type())
                        .and_then(|nt| nt.name())
                        .map(|n| n.text().to_string());
                    match type_cond {
                        None => {
                            self.collect_selections(
                                runtime_type,
                                scope_type,
                                doc_idx,
                                &sub,
                                frag_cond,
                                vars,
                                used_fragments,
                                fields,
                                subtype_branches,
                            )?;
                        }
                        Some(cond) => {
                            if !self.schema.is_composite(&cond) {
                                return Err(Error::InvalidGraphQl(format!(
                                    "{}: operation {:?} inline fragment targets unknown type {cond:?}",
                                    vars.op_path, vars.op_name
                                )));
                            }
                            if !self.schema.types_overlap(scope_type, &cond) {
                                return Err(Error::InvalidGraphQl(format!(
                                    "{}: operation {:?} inline fragment on {cond:?} cannot match {scope_type:?}",
                                    vars.op_path, vars.op_name
                                )));
                            }
                            if self.schema.parent_always_matches(runtime_type, &cond) {
                                self.collect_selections(
                                    runtime_type,
                                    &cond,
                                    doc_idx,
                                    &sub,
                                    frag_cond,
                                    vars,
                                    used_fragments,
                                    fields,
                                    subtype_branches,
                                )?;
                            } else if self.schema.types_overlap(runtime_type, &cond) {
                                subtype_branches.push(SubtypeBranch {
                                    type_condition: cond,
                                    conditional: frag_cond,
                                    doc_idx,
                                    selection_set: sub,
                                });
                            } else {
                                self.validate_unreachable_selection_set(
                                    &cond,
                                    doc_idx,
                                    &sub,
                                    vars,
                                    used_fragments,
                                )?;
                            }
                        }
                    }
                }
                cst::Selection::FragmentSpread(spread) => {
                    let spread_cond = conditional || has_conditional_directive(spread.directives());
                    validate_directive_vars(spread.directives(), self.schema, vars)?;
                    let Some(name) = spread
                        .fragment_name()
                        .and_then(|n| n.name())
                        .map(|n| n.text().to_string())
                    else {
                        continue;
                    };
                    let Some(frag) = self.fragments.get(&name) else {
                        return Err(Error::InvalidGraphQl(format!(
                            "{}: operation {:?} spreads unknown fragment {name:?}",
                            vars.op_path, vars.op_name
                        )));
                    };
                    validate_directive_vars(frag.directives.clone(), self.schema, vars)?;
                    if !self.schema.types_overlap(scope_type, &frag.type_condition) {
                        return Err(Error::InvalidGraphQl(format!(
                            "{}: operation {:?} spreads fragment {name:?} (on {:?}) on incompatible type {scope_type:?}",
                            vars.op_path, vars.op_name, frag.type_condition
                        )));
                    }
                    if !used_fragments.contains(&name) {
                        used_fragments.push(name.clone());
                    }
                    if self
                        .schema
                        .parent_always_matches(runtime_type, &frag.type_condition)
                    {
                        self.collect_selections(
                            runtime_type,
                            &frag.type_condition,
                            frag.doc_idx,
                            &frag.selection_set,
                            spread_cond,
                            vars,
                            used_fragments,
                            fields,
                            subtype_branches,
                        )?;
                    } else if self
                        .schema
                        .types_overlap(runtime_type, &frag.type_condition)
                    {
                        subtype_branches.push(SubtypeBranch {
                            type_condition: frag.type_condition.clone(),
                            conditional: spread_cond,
                            doc_idx: frag.doc_idx,
                            selection_set: frag.selection_set.clone(),
                        });
                    } else {
                        self.validate_unreachable_selection_set(
                            &frag.type_condition,
                            frag.doc_idx,
                            &frag.selection_set,
                            vars,
                            used_fragments,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Validates a selection set that is valid within its enclosing fragment
    /// scope (e.g. `... on Post` inside `... on Node`) but cannot match the
    /// known concrete runtime type (e.g. `User`). Records variable and fragment
    /// usage without adding fields or allocating output types.
    fn validate_unreachable_selection_set(
        &mut self,
        scope_type: &str,
        doc_idx: usize,
        set: &cst::SelectionSet,
        vars: &mut VarEnv<'_>,
        used_fragments: &mut Vec<String>,
    ) -> Result<(), Error> {
        let mut discard_fields = IndexMap::new();
        let mut discard_branches = Vec::new();
        self.collect_selections(
            scope_type,
            scope_type,
            doc_idx,
            set,
            false,
            vars,
            used_fragments,
            &mut discard_fields,
            &mut discard_branches,
        )?;
        for (_, pf) in discard_fields {
            let target = pf.ty.named();
            if self.schema.is_composite(target) {
                for (sub_doc, sub_set) in &pf.sub_selections {
                    self.validate_unreachable_selection_set(
                        target,
                        *sub_doc,
                        sub_set,
                        vars,
                        used_fragments,
                    )?;
                }
            }
        }
        for branch in discard_branches {
            self.validate_unreachable_selection_set(
                &branch.type_condition,
                branch.doc_idx,
                &branch.selection_set,
                vars,
                used_fragments,
            )?;
        }
        Ok(())
    }

    fn collect_field(
        &self,
        parent_type: &str,
        doc_idx: usize,
        field: &cst::Field,
        conditional: bool,
        vars: &mut VarEnv<'_>,
        out: &mut IndexMap<String, PendingField>,
    ) -> Result<(), Error> {
        let Some(fname) = field.name().map(|n| n.text().to_string()) else {
            return Ok(());
        };
        let key = field
            .alias()
            .and_then(|a| a.name())
            .map(|n| n.text().to_string())
            .unwrap_or_else(|| fname.clone());
        let field_cond = conditional || has_conditional_directive(field.directives());
        validate_directive_vars(field.directives(), self.schema, vars)?;

        let (raw_ty, field_doc) = if fname == "__typename" {
            if field.selection_set().is_some() {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} field \"__typename\" must not have a selection set",
                    vars.op_path, vars.op_name
                )));
            }
            (
                TypeRef::NonNull(Box::new(TypeRef::Named("String".to_string()))),
                None,
            )
        } else {
            let Some(composite) = self.schema.composite(parent_type) else {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} cannot select field {fname:?} directly on union {parent_type:?}; use an inline fragment `... on MemberType {{ {fname} }}`",
                    vars.op_path, vars.op_name
                )));
            };
            let Some(schema_field) = composite.fields.get(&fname) else {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} selects unknown field {fname:?} on type {parent_type:?}",
                    vars.op_path, vars.op_name
                )));
            };
            validate_field_args(
                field.arguments(),
                schema_field,
                self.schema,
                vars,
                parent_type,
            )?;
            let is_comp = self.schema.is_composite(schema_field.ty.named());
            if is_comp && field.selection_set().is_none() {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} field {fname:?} returns composite type {:?} and must have a selection set",
                    vars.op_path,
                    vars.op_name,
                    schema_field.ty.named()
                )));
            }
            if !is_comp && field.selection_set().is_some() {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} field {fname:?} returns leaf type {:?} and must not have a selection set",
                    vars.op_path,
                    vars.op_name,
                    schema_field.ty.named()
                )));
            }
            (schema_field.ty.clone(), schema_field.doc.clone())
        };

        let ty = if field_cond {
            raw_ty.nullable_outer().clone()
        } else {
            raw_ty
        };

        if let Some(existing) = out.get_mut(&key) {
            if existing.graphql_name != fname {
                return Err(Error::InvalidGraphQl(format!(
                    "{}: operation {:?} has conflicting selections for key {key:?} ({:?} vs {fname:?})",
                    vars.op_path, vars.op_name, existing.graphql_name
                )));
            }
            // A non-null unconditional occurrence guarantees the response key
            // and value even when another occurrence is conditional.
            existing.conditional = existing.conditional && field_cond;
            if !field_cond && ty.required() {
                existing.ty = ty;
            }
            if let Some(sub) = field.selection_set() {
                existing.sub_selections.push((doc_idx, sub));
            }
        } else {
            let mut sub_selections = Vec::new();
            if let Some(sub) = field.selection_set() {
                sub_selections.push((doc_idx, sub));
            }
            out.insert(
                key.clone(),
                PendingField {
                    key,
                    graphql_name: fname,
                    doc: field_doc,
                    ty,
                    conditional: field_cond,
                    sub_selections,
                },
            );
        }
        Ok(())
    }

    fn lower_pending_fields(
        &mut self,
        pending: IndexMap<String, PendingField>,
        prefix: &str,
        vars: &mut VarEnv<'_>,
        used_fragments: &mut Vec<String>,
    ) -> Result<Vec<SelField>, Error> {
        let mut fields = Vec::with_capacity(pending.len());
        for (_, pf) in pending {
            let target = pf.ty.named();
            let resolved_ty = if self.schema.is_composite(target) {
                let child_name = self
                    .type_pool
                    .unique(&format!("{prefix}{}", pascal(&pf.key)));
                let shape = self.lower_selection_sets(
                    target,
                    &pf.sub_selections,
                    &child_name,
                    vars,
                    used_fragments,
                )?;
                self.output_types.push(OutputType {
                    name: child_name.clone(),
                    doc: self.schema.composite(target).and_then(|c| c.doc.clone()),
                    shape,
                });
                pf.ty.replace_named(child_name)
            } else {
                pf.ty
            };
            fields.push(SelField {
                name: pf.key,
                doc: pf.doc,
                ty: resolved_ty,
                conditional: pf.conditional,
            });
        }
        Ok(fields)
    }

    fn mark_inject_typename(&mut self, doc_idx: usize, set: &cst::SelectionSet) {
        if let Some(lcurly) = set.l_curly_token() {
            let pos: usize = lcurly.text_range().end().into();
            self.typename_injections
                .entry(doc_idx)
                .or_default()
                .insert(pos);
        }
    }

    fn patch_snippet(&self, doc_idx: usize, start: usize, end: usize, raw: &str) -> String {
        let Some(positions) = self.typename_injections.get(&doc_idx) else {
            return raw.trim().to_string();
        };
        let relevant: Vec<usize> = positions.range(start..=end).map(|p| p - start).collect();
        if relevant.is_empty() {
            return raw.trim().to_string();
        }
        let mut out = raw.to_string();
        for offset in relevant.into_iter().rev() {
            out.insert_str(offset, " __typename");
        }
        out.trim().to_string()
    }

    fn build_wire_document(&self, op: &ParsedOp, used_fragments: &[String]) -> String {
        let mut parts = vec![self.patch_snippet(op.doc_idx, op.start, op.end, &op.raw)];
        // Include transitive fragments in stable order.
        let mut expanded: Vec<String> = Vec::new();
        let mut queue: Vec<String> = used_fragments.to_vec();
        while let Some(name) = queue.pop() {
            if expanded.contains(&name) {
                continue;
            }
            expanded.push(name.clone());
            if let Some(frag) = self.fragments.get(&name) {
                for next in collect_spreads(&frag.selection_set) {
                    if !expanded.contains(&next) {
                        queue.push(next);
                    }
                }
            }
        }
        for name in self.fragments.keys() {
            if expanded.contains(name) {
                let frag = &self.fragments[name];
                parts.push(self.patch_snippet(frag.doc_idx, frag.start, frag.end, &frag.raw));
            }
        }
        parts.join("\n\n")
    }

    fn finish(
        self,
        path: &str,
        operations: Vec<Operation>,
        subscriptions: Vec<Operation>,
    ) -> Model {
        let schema = self.schema;
        let all_ops: Vec<&Operation> = operations.iter().chain(&subscriptions).collect();

        // Reachable input objects: transitive closure over operation variable types.
        let mut reach_in: Vec<String> = Vec::new();
        let mut queue: Vec<String> = all_ops
            .iter()
            .flat_map(|op| op.args.iter().map(|a| a.ty.named().to_string()))
            .filter(|n| schema.inputs.contains_key(n))
            .collect();
        while let Some(name) = queue.pop() {
            if reach_in.contains(&name) {
                continue;
            }
            reach_in.push(name.clone());
            for f in &schema.inputs[&name].fields {
                let target = f.ty.named().to_string();
                if schema.inputs.contains_key(&target) {
                    queue.push(target);
                }
            }
        }

        // Leaf type references (enums + custom scalars) from all operation
        // variables, reachable input objects, and all output type fields.
        let mut leaf_refs: HashSet<String> = HashSet::new();
        for op in &all_ops {
            for a in &op.args {
                leaf_refs.insert(a.ty.named().to_string());
            }
        }
        for name in &reach_in {
            for f in &schema.inputs[name].fields {
                leaf_refs.insert(f.ty.named().to_string());
            }
        }
        for out in &self.output_types {
            match &out.shape {
                OutputShape::Object { fields } => {
                    for f in fields {
                        leaf_refs.insert(f.ty.named().to_string());
                    }
                }
                OutputShape::Polymorphic {
                    base_fields,
                    variants,
                } => {
                    for f in base_fields {
                        leaf_refs.insert(f.ty.named().to_string());
                    }
                    for v in variants {
                        for f in &v.fields {
                            leaf_refs.insert(f.ty.named().to_string());
                        }
                    }
                }
            }
        }

        let mut input_types: Vec<InputObjectType> = schema
            .inputs
            .iter()
            .filter(|(n, _)| reach_in.contains(n))
            .map(|(n, i)| InputObjectType {
                name: n.clone(),
                doc: i.doc.clone(),
                fields: i
                    .fields
                    .iter()
                    .map(|f| InputField {
                        name: f.name.clone(),
                        doc: f.doc.clone(),
                        ty: f.ty.clone(),
                        has_default: f.has_default,
                        cyclic: false,
                    })
                    .collect(),
            })
            .collect();
        mark_input_cycles(&mut input_types);

        let enums: Vec<EnumType> = schema
            .enums
            .values()
            .filter(|e| leaf_refs.contains(&e.name))
            .map(|e| EnumType {
                name: e.name.clone(),
                doc: e.doc.clone(),
                values: e
                    .values
                    .iter()
                    .map(|v| EnumValueDef {
                        name: v.name.clone(),
                        doc: v.doc.clone(),
                    })
                    .collect(),
            })
            .collect();

        let custom_scalars: Vec<ScalarType> = schema
            .scalars
            .values()
            .filter(|s| leaf_refs.contains(&s.name))
            .map(|s| ScalarType {
                name: s.name.clone(),
                doc: s.doc.clone(),
            })
            .collect();

        Model {
            path: path.to_string(),
            operations,
            subscriptions,
            output_types: self.output_types,
            input_types,
            enums,
            custom_scalars,
        }
    }
}

fn selection_set_has_direct_typename(set: &cst::SelectionSet) -> bool {
    set.selections().any(|sel| match sel {
        cst::Selection::Field(f) => {
            f.alias().is_none()
                && f.name().is_some_and(|n| n.text() == "__typename")
                && !has_conditional_directive(f.directives())
        }
        _ => false,
    })
}

fn has_conditional_directive(directives: Option<cst::Directives>) -> bool {
    directives
        .into_iter()
        .flat_map(|d| d.directives())
        .any(|d| {
            d.name()
                .is_some_and(|n| matches!(n.text().as_ref(), "include" | "skip"))
        })
}

fn validate_directive_vars(
    directives: Option<cst::Directives>,
    schema: &Schema,
    vars: &mut VarEnv<'_>,
) -> Result<(), Error> {
    let bool_non_null = TypeRef::NonNull(Box::new(TypeRef::Named("Boolean".to_string())));
    for dir in directives.into_iter().flat_map(|d| d.directives()) {
        let dir_name = dir.name().map(|n| n.text().to_string());
        let is_cond = matches!(dir_name.as_deref(), Some("include" | "skip"));
        for arg in dir.arguments().into_iter().flat_map(|a| a.arguments()) {
            let arg_name = arg.name().map(|n| n.text().to_string());
            let expected = (is_cond && arg_name.as_deref() == Some("if")).then_some(&bool_non_null);
            if let Some(val) = arg.value() {
                validate_value_vars(&val, expected, false, schema, vars)?;
            }
        }
    }
    Ok(())
}

fn validate_field_args(
    args: Option<cst::Arguments>,
    schema_field: &RawField,
    schema: &Schema,
    vars: &mut VarEnv<'_>,
    parent_type: &str,
) -> Result<(), Error> {
    let mut provided = HashSet::new();
    for arg in args.into_iter().flat_map(|a| a.arguments()) {
        let Some(name) = arg.name().map(|n| n.text().to_string()) else {
            continue;
        };
        let Some(arg_def) = schema_field.args.get(&name) else {
            return Err(Error::InvalidGraphQl(format!(
                "{}: operation {:?} passes unknown argument {name:?} to {parent_type}.{}",
                vars.op_path, vars.op_name, schema_field.name
            )));
        };
        if !provided.insert(name.clone()) {
            return Err(Error::InvalidGraphQl(format!(
                "{}: operation {:?} passes duplicate argument {name:?} to {parent_type}.{}",
                vars.op_path, vars.op_name, schema_field.name
            )));
        }
        if let Some(val) = arg.value() {
            validate_value_vars(&val, Some(&arg_def.ty), arg_def.has_default, schema, vars)?;
        }
    }
    for (arg_name, arg_def) in &schema_field.args {
        if arg_def.ty.required() && !arg_def.has_default && !provided.contains(arg_name) {
            return Err(Error::InvalidGraphQl(format!(
                "{}: operation {:?} omits required argument {arg_name:?} on {parent_type}.{}",
                vars.op_path, vars.op_name, schema_field.name
            )));
        }
    }
    Ok(())
}

fn format_type_ref(ty: &TypeRef) -> String {
    match ty {
        TypeRef::Named(n) => n.clone(),
        TypeRef::List(inner) => format!("[{}]", format_type_ref(inner)),
        TypeRef::NonNull(inner) => format!("{}!", format_type_ref(inner)),
    }
}

fn is_type_subtype(sub: &TypeRef, sup: &TypeRef) -> bool {
    match (sub, sup) {
        (TypeRef::NonNull(a), TypeRef::NonNull(b)) => is_type_subtype(a, b),
        (TypeRef::NonNull(a), b) => is_type_subtype(a, b),
        (_, TypeRef::NonNull(_)) => false,
        (TypeRef::List(a), TypeRef::List(b)) => is_type_subtype(a, b),
        (TypeRef::Named(a), TypeRef::Named(b)) => a == b,
        _ => false,
    }
}

fn is_variable_usage_allowed(
    var_def: &VarDef,
    location_ty: &TypeRef,
    location_has_default: bool,
) -> bool {
    if let TypeRef::NonNull(loc_inner) = location_ty
        && !var_def.arg.ty.required()
    {
        if !var_def.has_non_null_default && !location_has_default {
            return false;
        }
        return is_type_subtype(&var_def.arg.ty, loc_inner);
    }
    is_type_subtype(&var_def.arg.ty, location_ty)
}

fn validate_value_vars(
    val: &cst::Value,
    expected_ty: Option<&TypeRef>,
    location_has_default: bool,
    schema: &Schema,
    vars: &mut VarEnv<'_>,
) -> Result<(), Error> {
    match val {
        cst::Value::Variable(v) => {
            if let Some(name) = v.name() {
                let text = name.text();
                let Some(var_def) = vars.declared.get(text.as_ref()).copied() else {
                    return Err(Error::InvalidGraphQl(format!(
                        "{}: operation {:?} references undeclared variable ${text}",
                        vars.op_path, vars.op_name
                    )));
                };
                vars.used.insert(text.to_string());
                if let Some(loc_ty) = expected_ty
                    && !is_variable_usage_allowed(var_def, loc_ty, location_has_default)
                {
                    return Err(Error::InvalidGraphQl(format!(
                        "{}: operation {:?} uses variable ${text} of type {} in position expecting {}",
                        vars.op_path,
                        vars.op_name,
                        format_type_ref(&var_def.arg.ty),
                        format_type_ref(loc_ty),
                    )));
                }
            }
        }
        cst::Value::ListValue(l) => {
            let elem_ty = expected_ty.and_then(|t| match t.nullable_outer() {
                TypeRef::List(inner) => Some(inner.as_ref()),
                _ => None,
            });
            for item in l.values() {
                validate_value_vars(&item, elem_ty, false, schema, vars)?;
            }
        }
        cst::Value::ObjectValue(o) => {
            let input_obj = expected_ty.and_then(|t| match t.nullable_outer() {
                TypeRef::Named(name) => schema.inputs.get(name),
                _ => None,
            });
            for f in o.object_fields() {
                let field_def = f.name().and_then(|n| {
                    input_obj.and_then(|i| i.fields.iter().find(|df| df.name == n.text().as_ref()))
                });
                if let Some(fv) = f.value() {
                    validate_value_vars(
                        &fv,
                        field_def.map(|d| &d.ty),
                        field_def.is_some_and(|d| d.has_default),
                        schema,
                        vars,
                    )?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Marks input fields whose target type can reach their owning input type
/// (direct self-recursion or mutual cycle).
fn mark_input_cycles(inputs: &mut [InputObjectType]) {
    let edges: IndexMap<&str, Vec<&str>> = inputs
        .iter()
        .map(|i| {
            let targets = i
                .fields
                .iter()
                .filter_map(|f| {
                    let n = f.ty.named();
                    inputs.iter().any(|o| o.name == n).then_some(n)
                })
                .collect();
            (i.name.as_str(), targets)
        })
        .collect();

    let can_reach = |start: &str, goal: &str| -> bool {
        let mut seen = HashSet::new();
        let mut stack = vec![start];
        while let Some(cur) = stack.pop() {
            if cur == goal {
                return true;
            }
            if !seen.insert(cur) {
                continue;
            }
            if let Some(next) = edges.get(cur) {
                stack.extend(next.iter().copied());
            }
        }
        false
    };

    let marks: Vec<Vec<bool>> = inputs
        .iter()
        .map(|i| {
            i.fields
                .iter()
                .map(|f| {
                    let target = f.ty.named();
                    edges.contains_key(target) && can_reach(target, &i.name)
                })
                .collect()
        })
        .collect();

    for (input, row) in inputs.iter_mut().zip(marks) {
        for (field, cyclic) in input.fields.iter_mut().zip(row) {
            field.cyclic = cyclic;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SDL: &str = r#"
        scalar DateTime

        enum Role { ADMIN MEMBER }

        input UserFilter {
          text: String
          role: Role
          limit: Int = 25
          and: [UserFilter!]
          not: UserFilter
        }

        interface Node {
          id: ID!
        }

        type User implements Node {
          id: ID!
          name: String!
          email: String
          role: Role!
          joinedAt: DateTime!
          manager: User
          posts: [Post!]!
          avatar(size: Int!): String
        }

        type Post implements Node {
          id: ID!
          title: String!
          body: String!
          author: User!
          publishedAt: DateTime
        }

        union SearchResult = User | Post

        type Query {
          me: User!
          user(id: ID!): User
          users(filter: UserFilter, first: Int = 10): [User!]!
          node(id: ID!): Node
          search(q: String!): [SearchResult!]!
        }

        type Mutation {
          setRole(userId: ID!, role: Role!): User!
        }
    "#;

    fn doc<'a>(source: &'a str) -> GraphQlDocument<'a> {
        GraphQlDocument {
            path: "queries.graphql",
            source,
        }
    }

    #[test]
    fn empty_documents_yield_execute_only_model() {
        let model = Model::parse(TEST_SDL, "/graphql", &[]).unwrap();
        assert!(model.operations.is_empty());
        assert!(model.output_types.is_empty());
        assert!(model.input_types.is_empty());
        assert!(model.enums.is_empty());
    }

    #[test]
    fn compiles_nested_recursive_field_args_and_fragments() {
        let q = doc(r#"
            fragment UserBrief on User {
              id
              name
            }

            # Fetches a user profile with avatar and manager.
            query GetUserProfile($id: ID!, $avatarSize: Int!) {
              user(id: $id) {
                ...UserBrief
                email
                avatar(size: $avatarSize)
                manager {
                  ...UserBrief
                }
              }
            }
        "#);
        let model = Model::parse(TEST_SDL, "/graphql", &[q]).unwrap();
        assert_eq!(model.operations.len(), 1);
        let op = &model.operations[0];
        assert_eq!(op.name, "GetUserProfile");
        assert_eq!(
            op.doc.as_deref(),
            Some("Fetches a user profile with avatar and manager.")
        );
        assert_eq!(op.result_type, "GetUserProfileResult");
        assert!(op.document.contains("fragment UserBrief on User"));

        let user_ty = model.output_type("GetUserProfileUser").unwrap();
        let OutputShape::Object { fields } = &user_ty.shape else {
            panic!("expected object");
        };
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["id", "name", "email", "avatar", "manager"]);
    }

    #[test]
    fn polymorphic_union_and_interface_inject_typename() {
        let q = doc(r#"
            query SearchCatalog($q: String!) {
              search(q: $q) {
                ... on User { id name }
                ... on Post { id title }
              }
            }
        "#);
        let model = Model::parse(TEST_SDL, "/graphql", &[q]).unwrap();
        let op = &model.operations[0];
        assert!(
            op.document.contains("__typename"),
            "expected __typename injection: {}",
            op.document
        );
        let search_ty = model.output_type("SearchCatalogSearch").unwrap();
        let OutputShape::Polymorphic {
            base_fields,
            variants,
        } = &search_ty.shape
        else {
            panic!("expected polymorphic");
        };
        assert!(base_fields.is_empty());
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].type_name, "User");
        assert_eq!(variants[1].type_name, "Post");
    }

    #[test]
    fn directives_make_non_null_fields_nullable() {
        let q = doc(r#"
            query GetMe($withName: Boolean!) {
              me {
                id
                name @include(if: $withName)
              }
            }
        "#);
        let model = Model::parse(TEST_SDL, "/graphql", &[q]).unwrap();
        let me = model.output_type("GetMeMe").unwrap();
        let OutputShape::Object { fields } = &me.shape else {
            panic!("expected object");
        };
        assert!(fields[0].ty.required());
        assert!(!fields[0].conditional);
        assert!(!fields[1].ty.required());
        assert!(fields[1].conditional);
    }

    #[test]
    fn cyclic_input_fields_are_marked() {
        let q = doc(r#"
            query ListUsers($filter: UserFilter, $first: Int = 10) {
              users(filter: $filter, first: $first) {
                id
              }
            }
        "#);
        let model = Model::parse(TEST_SDL, "/graphql", &[q]).unwrap();
        assert_eq!(model.operations[0].args.len(), 2);
        assert!(!model.operations[0].args[1].client_required());
        let filter = model
            .input_types
            .iter()
            .find(|i| i.name == "UserFilter")
            .unwrap();
        let cyclic: Vec<&str> = filter
            .fields
            .iter()
            .filter(|f| f.cyclic)
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(cyclic, ["and", "not"]);
    }

    #[test]
    fn rejects_invalid_operations() {
        // Anonymous operation
        assert!(Model::parse(TEST_SDL, "/graphql", &[doc("{ me { id } }")]).is_err());
        // Unknown field
        assert!(Model::parse(TEST_SDL, "/graphql", &[doc("query Bad { me { nope } }")]).is_err());
        // Missing required field arg
        assert!(Model::parse(TEST_SDL, "/graphql", &[doc("query Bad { me { avatar } }")]).is_err());
        // Undeclared variable
        assert!(
            Model::parse(
                TEST_SDL,
                "/graphql",
                &[doc("query Bad { user(id: $missing) { id } }")]
            )
            .is_err()
        );
        // Field directly on union
        assert!(
            Model::parse(
                TEST_SDL,
                "/graphql",
                &[doc("query Bad { search(q: \"x\") { id } }")]
            )
            .is_err()
        );
        // Fragment cycle
        assert!(
            Model::parse(
                TEST_SDL,
                "/graphql",
                &[doc("fragment A on User { ...B } fragment B on User { ...A } query Q { me { ...A } }")]
            )
            .is_err()
        );
        // Unused variable (NoUnusedVariables)
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc("query Unused($unused: String) { me { id } }")],
        )
        .err()
        .expect("expected unused variable error");
        assert!(err.to_string().contains("unused variable"), "{err}");
        // Variable in incompatible position (VariablesInAllowedPosition)
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc("query BadType($id: String!) { user(id: $id) { id } }")],
        )
        .err()
        .expect("expected incompatible variable type error");
        assert!(err.to_string().contains("expecting ID!"), "{err}");
        // Nullable variable without default in non-null position
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc("query NullableId($id: ID) { user(id: $id) { id } }")],
        )
        .err()
        .expect("expected nullable variable error");
        assert!(err.to_string().contains("expecting ID!"), "{err}");
        // Nullable variable WITH non-null default IS allowed in non-null position
        assert!(
            Model::parse(
                TEST_SDL,
                "/graphql",
                &[doc(
                    "query DefaultId($id: ID = \"1\") { user(id: $id) { id } }"
                )]
            )
            .is_ok()
        );
        // Wrong variable type for @include(if: Boolean!)
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc(
                "query BadDir($flag: String!) { me { id name @include(if: $flag) } }",
            )],
        )
        .err()
        .expect("expected directive variable type error");
        assert!(err.to_string().contains("expecting Boolean!"), "{err}");
        // Aliasing another field as __typename on a polymorphic selection
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc(
                "query BadAlias { search(q: \"x\") { ... on User { __typename: id } } }",
            )],
        )
        .err()
        .expect("expected __typename alias error");
        assert!(err.to_string().contains("cannot alias field"), "{err}");
        // Subscription with multiple root fields
        let sub_sdl = format!("{TEST_SDL}\ntype Subscription {{ a: String! b: String! }}");
        let err = Model::parse(
            &sub_sdl,
            "/graphql",
            &[doc("subscription TwoRoots { a b }")],
        )
        .err()
        .expect("expected single-root subscription error");
        assert!(err.to_string().contains("exactly one root field"), "{err}");
        // Inline fragment targeting a supertype must validate against the fragment's
        // type condition (Node), not the concrete parent (User).
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc("query BadInlineSuper { me { ... on Node { name } } }")],
        )
        .err()
        .expect("expected unknown field on Node error");
        assert!(err.to_string().contains("on type \"Node\""), "{err}");
        // Named fragment targeting a supertype must also validate against its type condition.
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc(
                "fragment BadNode on Node { name } query BadSpreadSuper { me { ...BadNode } }",
            )],
        )
        .err()
        .expect("expected unknown field on Node error");
        assert!(err.to_string().contains("on type \"Node\""), "{err}");
        // Invalid field inside an unreachable sibling fragment nested under a supertype
        // fragment is still rejected.
        let err = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc(
                "query BadNested { me { ... on Node { id ... on Post { bogus } } } }",
            )],
        )
        .err()
        .expect("expected unknown field on Post error");
        assert!(err.to_string().contains("on type \"Post\""), "{err}");
    }

    #[test]
    fn supertype_fragment_allows_nested_concrete_and_ignores_unreachable_siblings() {
        let model = Model::parse(
            TEST_SDL,
            "/graphql",
            &[doc(
                "query SuperNested { me { ... on Node { id ... on User { name } ... on Post { title } } } }",
            )],
        )
        .expect("valid nested supertype fragment");
        let me_ty = model
            .output_types
            .iter()
            .find(|t| t.name == "SuperNestedMe")
            .expect("SuperNestedMe type");
        let OutputShape::Object { fields } = &me_ty.shape else {
            panic!("expected Object shape");
        };
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["id", "name"]);
    }

    #[test]
    fn unconditional_duplicate_selection_keeps_non_null_type() {
        for query in [
            "query Dup1($f: Boolean!) { me { id id @include(if: $f) } }",
            "query Dup2($f: Boolean!) { me { id @include(if: $f) id } }",
        ] {
            let model = Model::parse(TEST_SDL, "/graphql", &[doc(query)]).unwrap();
            let me_ty = model
                .output_types
                .iter()
                .find(|t| t.name.ends_with("Me"))
                .unwrap();
            let OutputShape::Object { fields } = &me_ty.shape else {
                panic!("expected Object shape");
            };
            assert_eq!(fields.len(), 1);
            assert!(
                !fields[0].conditional,
                "expected non-conditional for {query}"
            );
            assert!(fields[0].ty.required(), "expected non-null for {query}");
        }
    }
}
