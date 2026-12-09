//! The Go GraphQL backend: a package of plain structs, with a function per
//! named operation taking ctx, its input struct, and call options, plus a raw
//! `Execute` escape hatch — all sent through `sdk.encore.dev/v2/appruntime/clientrt`.
//!
//! Optional values (nullable fields, optional variables, and optional input
//! fields) are pointers; nullable lists stay slices (nil = null/omitted);
//! custom scalars are `jsontext.Value`. Polymorphic interface/union selections
//! with inline fragments emit a concrete wrapper struct with `Typename`, base
//! interface fields, per-variant pointer fields, and an `UnmarshalJSON` method.

use std::collections::{BTreeSet, HashMap};

use crate::emit::golang::{
    Aligned, CLIENTRT, CLIENTS, FUNCTIONS_DOC, RESERVED, STREAMCLIENT, comment_lines, finish,
    type_ident, write_client_shell, write_file_header, write_imports,
};
use crate::emit::{CodeWriter, NamePool, write_go_doc};
use crate::{Context, Error, GeneratedFile};

use super::model::{
    BuiltinScalar, InputField, Model, NamedKind, OpKind, Operation, OutputShape, SelField, TypeRef,
    VariantDef,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let g = Gen::new(model);
        let mut body = CodeWriter::new("\t");
        write_client_shell(&mut body, cx);
        body.line("// graphqlPath is the path the service mounts its GraphQL API on.");
        body.line(format!("const graphqlPath = {:?}", model.path));
        body.blank();
        g.execute_escape_hatch(&mut body);
        g.subscribe_escape_hatch(&mut body);
        let all_ops = model.operations.iter().chain(&model.subscriptions);
        for (op, names) in all_ops.zip(&g.ops) {
            g.operation(&mut body, op, names);
        }
        if !model.operations.is_empty() || !model.subscriptions.is_empty() {
            g.documents(&mut body, model);
        }
        g.output_types(&mut body, model);
        g.input_types(&mut body, model);
        g.enums(&mut body, model);

        let mut w = CodeWriter::new("\t");
        header(&mut w, model, cx);
        let mut imports: BTreeSet<&str> = [
            "context",
            "encoding/json/jsontext",
            CLIENTRT,
            CLIENTS,
            STREAMCLIENT,
        ]
        .into_iter()
        .collect();
        if g.has_polymorphic(model) {
            imports.insert("encoding/json");
        }
        write_imports(&mut w, &imports);
        w.raw(&body.finish());
        Ok(vec![GeneratedFile {
            path: cx.go_path(),
            contents: finish(w),
        }])
    }
}

fn header(w: &mut CodeWriter, model: &Model, cx: &Context<'_>) {
    let mut doc = FUNCTIONS_DOC.to_string();
    if !model.custom_scalars.is_empty() {
        let names: Vec<&str> = model
            .custom_scalars
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        doc.push_str(&format!(
            "\n\nCustom scalars ({}) are represented as jsontext.Value.",
            names.join(", ")
        ));
    }
    write_file_header(w, cx, "GraphQL", &doc);
    w.blank();
}

/// The names of one operation's generated artifacts.
struct OpNames {
    /// The package's function and the client's method, e.g. `GetUser`.
    func: String,
    /// The input struct, e.g. `GetUserInput`.
    input: String,
    /// The document constant, e.g. `queryGetUser`.
    doc_const: String,
}

struct Gen<'m> {
    model: &'m Model,
    /// Model type name → Go type name, collision-free within the package.
    type_names: HashMap<String, String>,
    /// Per-operation names, parallel to `model.operations`.
    ops: Vec<OpNames>,
    /// The package-namespace pool; enum constants still allocate from it.
    pool: std::cell::RefCell<NamePool>,
}

impl<'m> Gen<'m> {
    fn new(model: &'m Model) -> Self {
        let mut pool = NamePool::new();
        for name in RESERVED
            .iter()
            .chain(&["graphqlPath", "Execute", "Subscribe"])
        {
            pool.reserve(*name);
        }
        let mut type_names = HashMap::new();
        for ty in &model.output_types {
            type_names.insert(ty.name.clone(), pool.unique(&type_ident(&ty.name)));
            if let OutputShape::Polymorphic { variants, .. } = &ty.shape {
                for v in variants {
                    type_names.insert(
                        v.struct_name.clone(),
                        pool.unique(&type_ident(&v.struct_name)),
                    );
                }
            }
        }
        for name in model
            .input_types
            .iter()
            .map(|t| &t.name)
            .chain(model.enums.iter().map(|e| &e.name))
        {
            type_names.insert(name.clone(), pool.unique(&type_ident(name)));
        }
        let ops = model
            .operations
            .iter()
            .chain(&model.subscriptions)
            .map(|op| {
                let name = type_ident(&op.name);
                let func = if pool.is_taken(&name) {
                    pool.unique(&format!("{}{name}", type_ident(op.kind.keyword())))
                } else {
                    pool.unique(&name)
                };
                OpNames {
                    input: pool.unique(&format!("{func}Input")),
                    doc_const: pool.unique(&format!("{}{name}", op.kind.keyword())),
                    func,
                }
            })
            .collect();
        Gen {
            model,
            type_names,
            ops,
            pool: std::cell::RefCell::new(pool),
        }
    }

    fn has_polymorphic(&self, model: &Model) -> bool {
        model.output_types.iter().any(|ty| {
            matches!(
                ty.shape,
                OutputShape::Polymorphic { ref variants, .. } if !variants.is_empty()
            )
        })
    }

    fn type_name(&self, name: &str) -> String {
        self.type_names
            .get(name)
            .cloned()
            .unwrap_or_else(|| type_ident(name))
    }

    fn execute_escape_hatch(&self, w: &mut CodeWriter) {
        w.line("// Execute sends a raw GraphQL document and variables to the service,");
        w.line("// decoding the response data object into T.");
        w.open("func Execute[T any](ctx context.Context, query string, variables map[string]any, opts ...clients.CallOption) (T, error) {");
        w.line("return clientrt.GraphQLExecute[T](ctx, service, defaultClient.settings(), opts, graphqlPath, query, variables)");
        w.close("}");
        w.blank();

        w.line("// Execute sends a raw GraphQL document and variables using the client's");
        w.line("// settings, decoding the response data object into dest.");
        w.open("func (c *Client) Execute(ctx context.Context, query string, variables map[string]any, dest any, opts ...clients.CallOption) error {");
        w.line("return clientrt.GraphQLExecuteInto(ctx, service, c.settings(), opts, graphqlPath, query, variables, dest)");
        w.close("}");
        w.blank();
    }

    fn subscribe_escape_hatch(&self, w: &mut CodeWriter) {
        w.line("// Subscribe executes a raw GraphQL subscription over graphql-transport-ws,");
        w.line("// yielding each next message's decoded data object as T.");
        w.open("func Subscribe[T any](ctx context.Context, query string, variables map[string]any, opts ...clients.CallOption) (*streamclient.Receiver[T], error) {");
        w.line("return streamclient.GraphQLSubscribe[T](ctx, service, defaultClient.settings(), opts, graphqlPath, query, variables)");
        w.close("}");
        w.blank();

        w.line("// Subscribe executes a raw GraphQL subscription using the client's settings,");
        w.line("// yielding each next message's raw JSON data object.");
        w.open("func (c *Client) Subscribe(ctx context.Context, query string, variables map[string]any, opts ...clients.CallOption) (*streamclient.Receiver[jsontext.Value], error) {");
        w.line("return streamclient.GraphQLSubscribe[jsontext.Value](ctx, service, c.settings(), opts, graphqlPath, query, variables)");
        w.close("}");
        w.blank();
    }

    fn operation(&self, w: &mut CodeWriter, op: &Operation, names: &OpNames) {
        let OpNames {
            func,
            input,
            doc_const,
        } = names;
        let mut field_names = NamePool::new();
        // (field, wire name, Go type, required, checked)
        let fields: Vec<(String, &str, String, bool, bool)> = op
            .args
            .iter()
            .map(|arg| {
                let required = arg.client_required();
                let ty = if required {
                    self.go_type(&arg.ty)
                } else {
                    self.optional_type(&arg.ty)
                };
                let checked = required && is_nilable(&ty);
                (
                    field_names.unique(&type_ident(&arg.name)),
                    arg.name.as_str(),
                    ty,
                    required,
                    checked,
                )
            })
            .collect();
        let any_required = fields.iter().any(|f| f.3);

        w.line(format!("// {input} holds the variables of [{func}]."));
        if any_required {
            w.line("// Nil optional fields are left out of the call.");
        } else {
            w.line("// Nil fields are left out of the call; a nil one sets none.");
        }
        if fields.is_empty() {
            w.line(format!("type {input} struct{{}}"));
        } else {
            w.open(format!("type {input} struct {{"));
        }
        let mut block = Aligned::new();
        for (arg, (field, _, ty, required, _)) in op.args.iter().zip(&fields) {
            let mut doc = arg.doc.clone().unwrap_or_default();
            if *required {
                if !doc.is_empty() {
                    doc.push_str("\n\n");
                }
                doc.push_str("Required.");
            }
            if !doc.is_empty() {
                comment_lines(&mut block, &doc);
            }
            block.cells([field.clone(), ty.clone()]);
        }
        if !fields.is_empty() {
            block.emit(w);
            w.close("}");
        }
        w.blank();

        let result_ptr = format!("*{}", self.type_name(&op.result_type));
        let ret = if op.kind == OpKind::Subscription {
            format!("*streamclient.Receiver[{result_ptr}]")
        } else {
            result_ptr.clone()
        };
        let params = format!("ctx context.Context, in *{input}, opts ...clients.CallOption");
        let summary = format!("executes the {} {} operation", op.kind.keyword(), op.name);
        w.line(format!("// {func} {summary}."));
        if let Some(doc) = &op.doc {
            w.line("//");
            write_go_doc(w, doc);
        }
        w.open(format!("func {func}({params}) ({ret}, error) {{"));
        w.line(format!("return defaultClient.{func}(ctx, in, opts...)"));
        w.close("}");
        w.blank();

        w.line(format!("// {func} {summary}, with the client's settings."));
        w.open(format!(
            "func (c *Client) {func}({params}) ({ret}, error) {{"
        ));
        if let Some(first) = fields.iter().find(|f| f.3) {
            w.open("if in == nil {");
            w.line(format!(
                "return nil, clientrt.Required({func:?}, {:?}, opts...)",
                first.0
            ));
            w.close("}");
            for (field, _, _, _, checked) in &fields {
                if *checked {
                    w.open(format!("if in.{field} == nil {{"));
                    w.line(format!(
                        "return nil, clientrt.Required({func:?}, {field:?}, opts...)"
                    ));
                    w.close("}");
                }
            }
        } else if !fields.is_empty() {
            w.open("if in == nil {");
            w.line(format!("in = &{input}{{}}"));
            w.close("}");
        }
        let required: Vec<_> = fields.iter().filter(|f| f.3).collect();
        if required.is_empty() {
            w.line("vars := map[string]any{}");
        } else {
            w.open("vars := map[string]any{");
            let mut block = Aligned::new();
            for (field, wire, ..) in &required {
                block.cells([format!("{wire:?}:"), format!("in.{field},")]);
            }
            block.emit(w);
            w.close("}");
        }
        for (field, wire, _, required, _) in &fields {
            if !*required {
                w.open(format!("if in.{field} != nil {{"));
                w.line(format!("vars[{wire:?}] = in.{field}"));
                w.close("}");
            }
        }
        if op.kind == OpKind::Subscription {
            w.line(format!(
                "return streamclient.GraphQLSubscribe[{result_ptr}](ctx, service, c.settings(), opts, graphqlPath, {doc_const}, vars)"
            ));
        } else {
            w.line(format!(
                "return clientrt.GraphQLExecute[{result_ptr}](ctx, service, c.settings(), opts, graphqlPath, {doc_const}, vars)"
            ));
        }
        w.close("}");
        w.blank();
    }

    fn documents(&self, w: &mut CodeWriter, model: &Model) {
        w.line("// Operation documents.");
        for (op, names) in model
            .operations
            .iter()
            .chain(&model.subscriptions)
            .zip(&self.ops)
        {
            w.line(format!(
                "const {} = {}",
                names.doc_const,
                go_string_literal(&op.document)
            ));
        }
        w.blank();
    }

    fn output_types(&self, w: &mut CodeWriter, model: &Model) {
        for ty in &model.output_types {
            let name = self.type_name(&ty.name);
            match &ty.shape {
                OutputShape::Object { fields } => {
                    self.emit_struct(w, &name, ty.doc.as_deref(), fields);
                }
                OutputShape::Polymorphic {
                    base_fields,
                    variants,
                } => {
                    for v in variants {
                        let vname = self.type_name(&v.struct_name);
                        self.emit_variant_struct(w, &vname, v);
                    }
                    self.emit_polymorphic(w, &name, ty.doc.as_deref(), base_fields, variants);
                }
            }
        }
    }

    fn emit_struct(&self, w: &mut CodeWriter, name: &str, doc: Option<&str>, fields: &[SelField]) {
        match doc {
            Some(doc) => write_go_doc(w, &format!("{name} — {doc}")),
            None => w.line(format!("// {name} holds the selected GraphQL fields.")),
        }
        if fields.is_empty() {
            w.line(format!("type {name} struct{{}}"));
            w.blank();
            return;
        }
        w.open(format!("type {name} struct {{"));
        let mut block = Aligned::new();
        let mut field_pool = NamePool::new();
        for f in fields {
            if let Some(doc) = &f.doc {
                comment_lines(&mut block, doc);
            }
            let go_name = if f.name == "__typename" {
                field_pool.unique("Typename")
            } else {
                field_pool.unique(&type_ident(&f.name))
            };
            block.cells([go_name, self.go_type(&f.ty), format!("`json:{:?}`", f.name)]);
        }
        block.emit(w);
        w.close("}");
        w.blank();
    }

    fn emit_variant_struct(&self, w: &mut CodeWriter, name: &str, v: &VariantDef) {
        w.line(format!(
            "// {name} holds the fields selected for GraphQL type {}.",
            v.type_name
        ));
        if v.fields.is_empty() {
            w.line(format!("type {name} struct{{}}"));
            w.blank();
            return;
        }
        w.open(format!("type {name} struct {{"));
        let mut block = Aligned::new();
        let mut field_pool = NamePool::new();
        for f in &v.fields {
            if let Some(doc) = &f.doc {
                comment_lines(&mut block, doc);
            }
            let go_name = field_pool.unique(&type_ident(&f.name));
            block.cells([go_name, self.go_type(&f.ty), format!("`json:{:?}`", f.name)]);
        }
        block.emit(w);
        w.close("}");
        w.blank();
    }

    fn emit_polymorphic(
        &self,
        w: &mut CodeWriter,
        name: &str,
        doc: Option<&str>,
        base_fields: &[SelField],
        variants: &[VariantDef],
    ) {
        match doc {
            Some(doc) => write_go_doc(w, &format!("{name} — {doc}")),
            None => w.line(format!(
                "// {name} holds a polymorphic GraphQL selection; check Typename to pick the active variant."
            )),
        }
        let mut field_pool = NamePool::new();
        field_pool.reserve("Typename");
        let base_names: Vec<String> = base_fields
            .iter()
            .map(|f| field_pool.unique(&type_ident(&f.name)))
            .collect();
        let variant_fields: Vec<(String, String, &str)> = variants
            .iter()
            .map(|v| {
                let field_name = field_pool.unique(&type_ident(&v.type_name));
                let struct_name = self.type_name(&v.struct_name);
                (field_name, struct_name, v.type_name.as_str())
            })
            .collect();

        w.open(format!("type {name} struct {{"));
        let mut block = Aligned::new();
        block.cells([
            "Typename".to_string(),
            "string".to_string(),
            "`json:\"__typename\"`".to_string(),
        ]);
        for (f, go_name) in base_fields.iter().zip(&base_names) {
            if let Some(doc) = &f.doc {
                comment_lines(&mut block, doc);
            }
            block.cells([
                go_name.clone(),
                self.go_type(&f.ty),
                format!("`json:{:?}`", f.name),
            ]);
        }
        for (field_name, struct_name, _) in &variant_fields {
            block.cells([
                field_name.clone(),
                format!("*{struct_name}"),
                "`json:\"-\"`".to_string(),
            ]);
        }
        block.emit(w);
        w.close("}");
        w.blank();

        if variants.is_empty() {
            return;
        }
        w.open(format!(
            "func (x *{name}) UnmarshalJSON(data []byte) error {{"
        ));
        w.open("type base struct {");
        let mut bblock = Aligned::new();
        bblock.cells([
            "Typename".to_string(),
            "string".to_string(),
            "`json:\"__typename\"`".to_string(),
        ]);
        for (f, go_name) in base_fields.iter().zip(&base_names) {
            bblock.cells([
                go_name.clone(),
                self.go_type(&f.ty),
                format!("`json:{:?}`", f.name),
            ]);
        }
        bblock.emit(w);
        w.close("}");
        w.line("var b base");
        w.open("if err := json.Unmarshal(data, &b); err != nil {");
        w.line("return err");
        w.close("}");
        w.line("x.Typename = b.Typename");
        for go_name in &base_names {
            w.line(format!("x.{go_name} = b.{go_name}"));
        }
        w.open("switch b.Typename {");
        for (field_name, struct_name, wire_type) in &variant_fields {
            w.line(format!("case {wire_type:?}:"));
            w.with_indent(|w| {
                w.line(format!("var v {struct_name}"));
                w.open("if err := json.Unmarshal(data, &v); err != nil {");
                w.line("return err");
                w.close("}");
                w.line(format!("x.{field_name} = &v"));
            });
        }
        w.close("}");
        w.line("return nil");
        w.close("}");
        w.blank();
    }

    fn input_types(&self, w: &mut CodeWriter, model: &Model) {
        for ty in &model.input_types {
            let name = self.type_name(&ty.name);
            match ty.doc.as_deref() {
                Some(doc) => write_go_doc(w, &format!("{name} — {doc}")),
                None => w.line(format!(
                    "// {name} mirrors the {} GraphQL input type.",
                    ty.name
                )),
            }
            w.open(format!("type {name} struct {{"));
            let mut block = Aligned::new();
            for f in &ty.fields {
                if let Some(doc) = &f.doc {
                    comment_lines(&mut block, doc);
                }
                block.cells([
                    type_ident(&f.name),
                    self.input_field_type(f),
                    format!(
                        "`json:\"{}{}\"`",
                        f.name,
                        if f.client_required() { "" } else { ",omitzero" },
                    ),
                ]);
            }
            block.emit(w);
            w.close("}");
            w.blank();
        }
    }

    fn enums(&self, w: &mut CodeWriter, model: &Model) {
        for e in &model.enums {
            let name = self.type_name(&e.name);
            match e.doc.as_deref() {
                Some(doc) => write_go_doc(w, &format!("{name} — {doc}")),
                None => w.line(format!("// {name} mirrors the {} GraphQL enum.", e.name)),
            }
            w.line(format!("type {name} string"));
            w.blank();
            w.open("const (");
            let mut block = Aligned::new();
            for v in &e.values {
                if let Some(doc) = &v.doc {
                    comment_lines(&mut block, doc);
                }
                let const_name = self
                    .pool
                    .borrow_mut()
                    .unique(&format!("{name}{}", type_ident(&v.name)));
                block.cells([const_name, name.clone(), format!("= {:?}", v.name)]);
            }
            block.emit(w);
            w.close(")");
            w.blank();
        }
    }

    fn go_type(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::NonNull(inner) => self.go_base(inner),
            nullable => {
                let base = self.go_base(nullable);
                if base.starts_with("[]") || base == "jsontext.Value" {
                    base
                } else {
                    format!("*{base}")
                }
            }
        }
    }

    fn go_base(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::Named(name) => match self.kind_of(name) {
                NamedKind::BuiltinScalar(BuiltinScalar::Int) => "int".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Float) => "float64".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::String)
                | NamedKind::BuiltinScalar(BuiltinScalar::Id) => "string".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Boolean) => "bool".to_string(),
                NamedKind::CustomScalar => "jsontext.Value".to_string(),
                NamedKind::Composite | NamedKind::Enum | NamedKind::InputObject => {
                    self.type_name(name)
                }
            },
            TypeRef::List(inner) => format!("[]{}", self.go_type(inner)),
            TypeRef::NonNull(inner) => self.go_base(inner),
        }
    }

    fn optional_type(&self, ty: &TypeRef) -> String {
        let base = self.go_base(ty.nullable_outer());
        if base.starts_with("[]") || base == "jsontext.Value" {
            base
        } else {
            format!("*{base}")
        }
    }

    fn input_field_type(&self, f: &InputField) -> String {
        if f.client_required() {
            let base = self.go_type(&f.ty);
            if f.cyclic && !base.starts_with("[]") && !base.starts_with('*') {
                format!("*{base}")
            } else {
                base
            }
        } else {
            self.optional_type(&f.ty)
        }
    }

    fn kind_of(&self, name: &str) -> NamedKind {
        self.model.named_kind(name)
    }
}

fn is_nilable(ty: &str) -> bool {
    ty.starts_with('*') || ty.starts_with("[]") || ty == "jsontext.Value"
}

fn go_string_literal(s: &str) -> String {
    if !s.contains('`') && !s.contains('\r') {
        format!("`{s}`")
    } else {
        format!("{s:?}")
    }
}
