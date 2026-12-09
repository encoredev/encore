//! Derive macros for the typed Go AST (`encore_goparser::goast`).
//!
//! Two derives, mirroring the swc machinery the TypeScript frontend relies on:
//!
//! * [`macro@EqIgnorePos`] — structural equality that ignores source positions
//!   (and comments), the analogue of swc's `EqIgnoreSpan`. It is the equality
//!   behind the salsa "structure" firewall: a whitespace- or comment-only edit
//!   leaves the tree equal, so the expensive resolver backdates.
//! * [`macro@Visit`] — a path-aware pre-order visitor (the analogue of swc's
//!   `VisitAstPath`). The generated traversal pushes a `(node, edge)` frame as it
//!   descends into each field, so a visitor can ask about its ancestors
//!   (`path.contains_kind(..)`, `path.parent()`).
//!
//! Both emit `crate::visit::*` paths and are only meant to be used inside
//! `encore_goparser`, where the traits, the `NodeRef` enum, and the leaf/container
//! impls live (see `encore_goparser::visit`).

use proc_macro::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, Type};

/// Derive [`crate::visit::EqIgnorePos`]: compare every field with
/// `eq_ignore_pos`. The leaf impls (`Pos`, comments → always equal; scalars →
/// `==`) and the container impls (`Box`/`Option`/`Vec` forward) live in
/// `encore_goparser::visit`, so the generated code is a uniform per-field AND
/// with no per-type special-casing.
#[proc_macro_derive(EqIgnorePos)]
pub fn derive_eq_ignore_pos(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    let name = &input.ident;

    let body = match &input.data {
        Data::Struct(s) => {
            // Comment fields are skipped entirely (not just compared as
            // always-equal): a doc going from absent to present must not count as
            // a structural change.
            let fields = named_fields(&s.fields);
            let cmps = fields.iter().filter(|f| !is_comment(&f.ty)).map(|f| {
                let ident = &f.ident;
                quote! { && crate::visit::EqIgnorePos::eq_ignore_pos(&self.#ident, &other.#ident) }
            });
            quote! { true #(#cmps)* }
        }
        Data::Enum(e) => {
            let arms = e.variants.iter().map(|v| {
                let vid = &v.ident;
                quote! {
                    (Self::#vid(a), Self::#vid(b)) =>
                        crate::visit::EqIgnorePos::eq_ignore_pos(a, b),
                }
            });
            quote! {
                match (self, other) {
                    #(#arms)*
                    _ => false,
                }
            }
        }
        Data::Union(_) => panic!("EqIgnorePos cannot be derived for unions"),
    };

    quote! {
        impl crate::visit::EqIgnorePos for #name {
            fn eq_ignore_pos(&self, other: &Self) -> bool {
                #body
            }
        }
    }
    .into()
}

/// Derive [`crate::visit::VisitWith`]: a path-aware pre-order walk.
///
/// For a struct (an addressable node), the generated `visit_with` calls
/// `visitor.visit(NodeRef::<Self>(self), path)` and, unless the visitor returns
/// `SkipChildren`, recurses into every field — pushing a `(self, edge)` frame
/// first. `Vec<_>` fields recurse element-by-element with an `Index` edge;
/// every other field uses a `Field` edge (leaf/`Option`/`Box` impls in
/// `encore_goparser::visit` make non-node fields no-ops). For a dispatch enum
/// (`Expr`/`Stmt`/`Decl`/`Spec`) the walk just forwards to the inner node, which
/// is the one that calls `visitor.visit`.
#[proc_macro_derive(Visit)]
pub fn derive_visit(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    let name = &input.ident;

    let body = match &input.data {
        Data::Struct(s) => {
            // Comments are not part of the walked tree (they get no NodeId and
            // never affect structure), so comment fields are skipped.
            let fields = named_fields(&s.fields);
            let recurse = fields.iter().filter(|f| !is_comment(&f.ty)).map(|f| {
                let ident = f.ident.as_ref().unwrap();
                let field_lit = syn::LitStr::new(&ident.to_string(), ident.span());
                if is_vec(&f.ty) {
                    quote! {
                        for (__i, __item) in self.#ident.iter().enumerate() {
                            path.push(crate::visit::Frame {
                                node: __nr,
                                edge: crate::visit::Edge::Index(#field_lit, __i),
                            });
                            crate::visit::VisitWith::visit_with(__item, v, path);
                            path.pop();
                        }
                    }
                } else {
                    quote! {
                        path.push(crate::visit::Frame {
                            node: __nr,
                            edge: crate::visit::Edge::Field(#field_lit),
                        });
                        crate::visit::VisitWith::visit_with(&self.#ident, v, path);
                        path.pop();
                    }
                }
            });
            quote! {
                let __nr = crate::visit::NodeRef::#name(self);
                if let crate::visit::VisitControl::Continue = v.visit(__nr, path) {
                    #(#recurse)*
                }
            }
        }
        Data::Enum(e) => {
            let arms = e.variants.iter().map(|variant| {
                let vid = &variant.ident;
                quote! {
                    Self::#vid(__inner) =>
                        crate::visit::VisitWith::visit_with(__inner, v, path),
                }
            });
            quote! {
                match self {
                    #(#arms)*
                }
            }
        }
        Data::Union(_) => panic!("Visit cannot be derived for unions"),
    };

    quote! {
        impl crate::visit::VisitWith for #name {
            fn visit_with<'__ast, V: crate::visit::Visit>(
                &'__ast self,
                v: &mut V,
                path: &mut crate::visit::AstNodePath<'__ast>,
            ) {
                #body
            }
        }
    }
    .into()
}

/// The named fields of a struct (or struct-like) declaration.
fn named_fields(fields: &Fields) -> Vec<&syn::Field> {
    match fields {
        Fields::Named(named) => named.named.iter().collect(),
        Fields::Unit => Vec::new(),
        Fields::Unnamed(_) => panic!("derive only supports named-field structs"),
    }
}

/// Whether a field type is a `Vec<_>` (the only container the walk has to handle
/// specially, since its elements need `Index` edges).
fn is_vec(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Vec"))
}

/// Whether a field holds comment nodes (`Comment`/`CommentGroup`, possibly inside
/// `Option`/`Vec`/`Box`). Comments are deliberately excluded from both the
/// structural equality and the visit walk — they carry no structure and get no
/// `NodeId`, so an edited or added comment must not look like a tree change.
fn is_comment(ty: &Type) -> bool {
    let Type::Path(p) = ty else { return false };
    let Some(seg) = p.path.segments.last() else {
        return false;
    };
    match seg.ident.to_string().as_str() {
        "Comment" | "CommentGroup" => true,
        "Option" | "Vec" | "Box" => match &seg.arguments {
            syn::PathArguments::AngleBracketed(args) => match args.args.first() {
                Some(syn::GenericArgument::Type(inner)) => is_comment(inner),
                _ => false,
            },
            _ => false,
        },
        _ => false,
    }
}
