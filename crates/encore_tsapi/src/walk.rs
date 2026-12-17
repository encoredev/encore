//! One module's declarations, as syntax: its exported `api()` endpoints
//! (`api.raw()`, `api.streamIn()` and the like among them), and
//! for a service's `index.ts`, its `export default new Service(…)`.
//!
//! Walks its own oxc parse: endpoints live in initializer expressions, which
//! the semantic layer's item trees deliberately drop. Each module reduces to
//! plain [`Found`] records — decoded options, lowered type expressions (via
//! [`encore_tstypes::lower_type`]) and ranges — resolved later against the
//! semantic layer.

use std::collections::{BTreeMap, HashMap};

use encore_litparser::{Either, LitParser};
use encore_litparser_derive::LitParser;
use encore_tstypes::{DocComments, TypeExpr, lower_type};
use oxc_allocator::Allocator;
use oxc_ast::ast;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

/// The package declaring the framework's API.
pub const API_PACKAGE: &str = "@encore.dev/framework";

/// What one module declares.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub endpoints: Vec<FoundEndpoint>,
    /// `export default new Service(…)`, if the module has one.
    pub service: Option<FoundService>,
    /// Problems found in the syntax: (range, message).
    pub problems: Vec<((u32, u32), String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FoundEndpoint {
    /// The binding's name: the endpoint's.
    pub name: String,
    /// The binding's range: its name.
    pub range: (u32, u32),
    pub exported: bool,
    pub doc: Option<String>,
    pub raw: bool,
    /// Which way its messages go, for `api.streamIn(…)` and its like.
    pub stream: Option<StreamKind>,
    pub options: EndpointOptions,
    /// `api<Req, Resp>(…)`'s type arguments.
    pub type_args: Vec<TypeExpr>,
    /// The handler's parameters' annotations, in order.
    pub params: Vec<Option<TypeExpr>>,
    /// Whether the handler is written out there, so that its parameters and
    /// return are known.
    pub inline: bool,
    /// The handler's return annotation.
    pub returns: Option<TypeExpr>,
}

/// Which way a stream's messages go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    /// `api.streamIn`: from the client.
    In,
    /// `api.streamOut`: to the client.
    Out,
    /// `api.streamInOut`: both.
    InOut,
}

impl StreamKind {
    /// The function declaring one, as it is called.
    pub fn function(self) -> &'static str {
        match self {
            StreamKind::In => "api.streamIn",
            StreamKind::Out => "api.streamOut",
            StreamKind::InOut => "api.streamInOut",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FoundService {
    /// `new Service("name", …)`'s name, v1's form.
    pub name: Option<String>,
    pub range: (u32, u32),
}

/// An `api()` options object. A stream's are the same, but for what
/// `lower_endpoint` refuses it.
#[derive(Debug, Default, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct EndpointOptions {
    pub method: Option<Either<String, Vec<String>>>,
    pub path: Option<String>,
    pub expose: Option<bool>,
    pub tags: BTreeMap<String, String>,
    pub sensitive: Option<bool>,
    /// v1's: refused, with a reason.
    pub auth: Option<bool>,
    /// The most bytes a request's body may hold; `null` for no limit.
    pub bodyLimit: Option<encore_litparser::Nullable<u64>>,
}

#[derive(Default, LitParser)]
#[allow(non_snake_case)]
struct RawEndpointOptions<'a> {
    method: Option<Either<String, Vec<String>>>,
    path: Option<String>,
    expose: Option<bool>,
    tags: Option<&'a ast::Expression<'a>>,
    sensitive: Option<bool>,
    auth: Option<bool>,
    bodyLimit: Option<encore_litparser::Nullable<u64>>,
}

fn parse_tags_expr(tags: Option<&ast::Expression<'_>>) -> Result<BTreeMap<String, String>, String> {
    const WRITTEN_OUT: &str = "tags must be written out as an object literal of string \
                               literals, as in `tags: { data: \"pci\" }`";
    let Some(tags) = tags else {
        return Ok(BTreeMap::new());
    };
    let ast::Expression::ObjectExpression(object) = tags.without_parentheses() else {
        return Err(WRITTEN_OUT.into());
    };
    let mut out = BTreeMap::new();
    for property in &object.properties {
        let ast::ObjectPropertyKind::ObjectProperty(kv) = property else {
            return Err(WRITTEN_OUT.into());
        };
        let key = match &kv.key {
            _ if kv.computed || kv.method || kv.kind != ast::PropertyKind::Init => None,
            ast::PropertyKey::StaticIdentifier(ident) => Some(ident.name.to_string()),
            ast::PropertyKey::StringLiteral(lit) => Some(lit.value.to_string()),
            _ => None,
        };
        let Some(key) = key else {
            return Err(WRITTEN_OUT.into());
        };
        let value = match kv.value.without_parentheses() {
            ast::Expression::StringLiteral(lit) => lit.value.to_string(),
            ast::Expression::TemplateLiteral(tpl)
                if tpl.expressions.is_empty()
                    && tpl.quasis.first().is_some_and(|q| q.value.cooked.is_some()) =>
            {
                tpl.quasis[0].value.cooked.as_ref().unwrap().to_string()
            }
            _ => return Err(WRITTEN_OUT.into()),
        };
        if out.insert(key.clone(), value).is_some() {
            return Err(format!("tag \"{key}\" is written twice"));
        }
    }
    Ok(out)
}

/// Walks one module's text.
pub fn walk(text: &str) -> Found {
    // Every declaration requires a named import from API_PACKAGE. Import
    // strings can spell it with escapes, so let oxc decode those.
    if !text.contains(API_PACKAGE) && !text.contains('\\') {
        return Found::default();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::ts()).parse();
    let program = &parsed.program;
    let docs = DocComments::build(text, program);
    let tracked = Tracked::collect(program);
    let mut found = Found::default();
    if tracked.names.is_empty() {
        return found;
    }

    for stmt in &program.body {
        let (decl, exported) = match stmt {
            ast::Statement::ExportNamedDeclaration(exp) => match &exp.declaration {
                Some(decl) => (decl, true),
                None => continue,
            },
            ast::Statement::ExportDefaultDeclaration(exp) => {
                if let ast::ExportDefaultDeclarationKind::NewExpression(new) = &exp.declaration {
                    inspect_new(new, &tracked, &mut found);
                }
                continue;
            }
            other => match other.as_declaration() {
                Some(decl) => (decl, false),
                None => continue,
            },
        };
        let ast::Declaration::VariableDeclaration(vars) = decl else {
            continue;
        };
        for var in &vars.declarations {
            let ast::BindingPattern::BindingIdentifier(id) = &var.id else {
                continue;
            };
            let Some(ast::Expression::CallExpression(call)) = &var.init else {
                continue;
            };
            let doc = docs
                .preceding(var.span.start)
                .or_else(|| docs.preceding(stmt.span().start));
            inspect_call(
                id.name.as_str(),
                (id.span.start, id.span.end),
                exported,
                doc,
                call,
                &tracked,
                &docs,
                &mut found,
            );
        }
    }
    found
}

/// The local names of what the walk tracks from `@encore.dev/framework`.
struct Tracked {
    /// local name → imported name (`api`, `Service`).
    names: HashMap<String, &'static str>,
}

impl Tracked {
    fn collect(program: &ast::Program) -> Self {
        const TRACKED: [&str; 2] = ["api", "Service"];
        let mut names = HashMap::new();
        for stmt in &program.body {
            let ast::Statement::ImportDeclaration(imp) = stmt else {
                continue;
            };
            if imp.source.value.as_str() != API_PACKAGE {
                continue;
            }
            let Some(specifiers) = &imp.specifiers else {
                continue;
            };
            for spec in specifiers {
                let ast::ImportDeclarationSpecifier::ImportSpecifier(s) = spec else {
                    continue;
                };
                let imported = match &s.imported {
                    ast::ModuleExportName::IdentifierName(id) => id.name.as_str(),
                    ast::ModuleExportName::IdentifierReference(id) => id.name.as_str(),
                    ast::ModuleExportName::StringLiteral(lit) => lit.value.as_str(),
                };
                if let Some(name) = TRACKED.iter().find(|t| **t == imported) {
                    names.insert(s.local.name.as_str().to_string(), *name);
                }
            }
        }
        Tracked { names }
    }

    /// What a callee is: `api` or `api.raw` (by its member), if tracked.
    fn callee<'x>(&self, expr: &'x ast::Expression) -> Option<(&'static str, Option<&'x str>)> {
        match expr {
            ast::Expression::Identifier(id) => self.names.get(id.name.as_str()).map(|n| (*n, None)),
            ast::Expression::StaticMemberExpression(member) => {
                let ast::Expression::Identifier(obj) = &member.object else {
                    return None;
                };
                self.names
                    .get(obj.name.as_str())
                    .map(|n| (*n, Some(member.property.name.as_str())))
            }
            _ => None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn inspect_call(
    name: &str,
    range: (u32, u32),
    exported: bool,
    doc: Option<String>,
    call: &ast::CallExpression,
    tracked: &Tracked,
    docs: &DocComments,
    found: &mut Found,
) {
    let Some((callee, member)) = tracked.callee(&call.callee) else {
        return;
    };
    let (raw, stream) = match (callee, member) {
        ("api", None) => (false, None),
        ("api", Some("raw")) => (true, None),
        ("api", Some("streamIn")) => (false, Some(StreamKind::In)),
        ("api", Some("streamOut")) => (false, Some(StreamKind::Out)),
        ("api", Some("streamInOut")) => (false, Some(StreamKind::InOut)),
        ("api", Some(other)) => {
            found.problems.push((
                range,
                format!(
                    "`api.{other}` is not supported; use `api(…)`, `api.raw(…)`, \
                     `api.streamIn(…)`, `api.streamOut(…)` or `api.streamInOut(…)` \
                     (static assets are not yet supported)"
                ),
            ));
            return;
        }
        _ => return,
    };
    let Some(first) = call.arguments.first().and_then(|a| a.as_expression()) else {
        found.problems.push((
            range,
            "`api(…)` expects an options object as its first argument".into(),
        ));
        return;
    };
    let raw_options = match RawEndpointOptions::parse_lit(first) {
        Ok(options) => options,
        Err(err) => {
            found
                .problems
                .push((range, format!("invalid api(…) options: {err}")));
            return;
        }
    };
    let tags = match parse_tags_expr(raw_options.tags) {
        Ok(tags) => tags,
        Err(err) => {
            found
                .problems
                .push((range, format!("invalid api(…) options: {err}")));
            return;
        }
    };
    let options = EndpointOptions {
        method: raw_options.method,
        path: raw_options.path,
        expose: raw_options.expose,
        tags,
        sensitive: raw_options.sensitive,
        auth: raw_options.auth,
        bodyLimit: raw_options.bodyLimit,
    };

    let type_args = call
        .type_arguments
        .as_ref()
        .map(|args| args.params.iter().map(|t| lower_type(t, docs)).collect())
        .unwrap_or_default();
    let (params, returns, inline) = match call.arguments.get(1).and_then(|a| a.as_expression()) {
        Some(ast::Expression::ArrowFunctionExpression(f)) => (
            f.params
                .items
                .iter()
                .map(|p| {
                    p.type_annotation
                        .as_deref()
                        .map(|a| lower_type(&a.type_annotation, docs))
                })
                .collect(),
            f.return_type
                .as_ref()
                .map(|a| lower_type(&a.type_annotation, docs)),
            true,
        ),
        Some(ast::Expression::FunctionExpression(f)) => (
            f.params
                .items
                .iter()
                .map(|p| {
                    p.type_annotation
                        .as_deref()
                        .map(|a| lower_type(&a.type_annotation, docs))
                })
                .collect(),
            f.return_type
                .as_ref()
                .map(|a| lower_type(&a.type_annotation, docs)),
            true,
        ),
        Some(_) => (Vec::new(), None, false),
        None => {
            found.problems.push((
                range,
                "`api(…)` expects a handler function as its second argument".into(),
            ));
            return;
        }
    };

    found.endpoints.push(FoundEndpoint {
        name: name.to_string(),
        range,
        exported,
        doc,
        raw,
        stream,
        options,
        type_args,
        params,
        inline,
        returns,
    });
}

fn inspect_new(new: &ast::NewExpression, tracked: &Tracked, found: &mut Found) {
    let ast::Expression::Identifier(callee) = &new.callee else {
        return;
    };
    if tracked.names.get(callee.name.as_str()) != Some(&"Service") {
        return;
    }
    let name = new
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .and_then(|e| match e {
            ast::Expression::StringLiteral(s) => Some(s.value.as_str().to_string()),
            _ => None,
        });
    found.service = Some(FoundService {
        name,
        range: (new.span().start, new.span().end),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_exported_endpoints_and_the_service() {
        let found = walk(
            r#"
import { api, Service } from "@encore.dev/framework";

/** Get returns a user. */
export const get = api({ expose: true, method: "GET", path: "/users/:id" },
  async (p: GetParams): Promise<User> => { return null as any; });

export const hook = api.raw({ path: "/hook" }, (req, resp) => {});

const hidden = api({}, async () => {});

export default new Service("users", { middlewares: [] });
"#,
        );
        let names: Vec<(&str, bool, bool)> = found
            .endpoints
            .iter()
            .map(|e| (e.name.as_str(), e.exported, e.raw))
            .collect();
        assert_eq!(
            names,
            [
                ("get", true, false),
                ("hook", true, true),
                ("hidden", false, false)
            ]
        );
        let get = &found.endpoints[0];
        assert_eq!(get.doc.as_deref(), Some("Get returns a user."));
        assert_eq!(get.options.path.as_deref(), Some("/users/:id"));
        assert!(get.params[0].is_some() && get.returns.is_some());
        assert_eq!(found.service.unwrap().name.as_deref(), Some("users"));
    }

    #[test]
    fn ignores_other_modules_api() {
        let found = walk("import { api } from \"./mine\";\nexport const x = api({}, () => {});\n");
        assert!(found.endpoints.is_empty());
    }

    #[test]
    fn reports_bad_options() {
        let found = walk(
            "import { api } from \"@encore.dev/framework\";\nexport const x = api({ nope: 1 }, () => {});\n",
        );
        assert!(found.problems[0].1.contains("invalid api(…) options"));
    }
}
