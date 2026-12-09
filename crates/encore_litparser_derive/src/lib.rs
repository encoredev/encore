//! `#[derive(LitParser)]`: generates an [`encore_litparser::LitParser`] impl
//! that decodes a TypeScript object literal into the struct, one property per
//! named field. The oxc port of the legacy `tsparser/litparser-derive`.
//!
//! Decoding rules (unchanged from the swc original):
//!   * the input must be an object literal; spread, shorthand, methods and
//!     accessors are rejected;
//!   * keys may be identifiers or string literals; each maps to the struct
//!     field of the same name, decoded via that field's `LitParser` impl;
//!   * a key set twice or not matching any field is an error;
//!   * `Option<T>` fields are optional, everything else is required.
//!
//! The `LitParser` trait carries the arena lifetime of the decoded expression.
//! A struct with no lifetime parameter gets `impl<'lit> LitParser<'lit>`; a
//! struct with exactly one lifetime parameter (for fields borrowing from the
//! AST, e.g. `&'a Expression<'a>`) has that lifetime used as the trait's.

extern crate proc_macro;

use quote::{format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Fields, GenericParam, parse_macro_input, parse_quote};

#[proc_macro_derive(LitParser)]
pub fn derive_lit_parser(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    let name = input.ident;

    // The trait lifetime: the struct's own lifetime parameter if it has one
    // (its fields borrow from the AST), otherwise a fresh `'lit`.
    let mut generics = input.generics.clone();
    let lt: syn::Lifetime = match generics.lifetimes().next() {
        Some(def) => def.lifetime.clone(),
        None => {
            generics
                .params
                .insert(0, GenericParam::Lifetime(parse_quote!('lit)));
            parse_quote!('lit)
        }
    };
    // Add a bound `T: LitParser<'lt>` to every type parameter T.
    for param in &mut generics.params {
        if let GenericParam::Type(type_param) = param {
            type_param
                .bounds
                .push(parse_quote!(::encore_litparser::LitParser<#lt>));
        }
    }
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();

    let input_ident = format_ident!("input");
    let impl_stream = generate_impl(&input.data, &input_ident);

    let expanded = quote! {
        #[allow(non_snake_case)]
        impl #impl_generics ::encore_litparser::LitParser<#lt> for #name #ty_generics #where_clause {
            fn parse_lit(#input_ident: &#lt ::encore_litparser::ast::Expression<#lt>) -> ::encore_litparser::ParseResult<Self> {
                #impl_stream
            }
        }
    };

    proc_macro::TokenStream::from(expanded)
}

// Generate an implementation to parse literals for a type.
fn generate_impl(data: &Data, input_ident: &syn::Ident) -> proc_macro2::TokenStream {
    let init_stream = fields_init(data);
    let match_stream = match_expr(data, input_ident);
    let return_stream = gen_return(data, input_ident);
    match *data {
        Data::Struct(ref data) => match data.fields {
            Fields::Named(_) => {
                quote! {
                    #init_stream
                    #match_stream
                    #return_stream
                }
            }
            Fields::Unnamed(_) => {
                unimplemented!()
            }
            Fields::Unit => {
                unimplemented!()
            }
        },
        Data::Enum(_) | Data::Union(_) => unimplemented!(),
    }
}

/// Turns a struct into a list of field initialization statements in the form:
///    let field_name: ::std::option::Option<field_type> = None;
fn fields_init(data: &Data) -> proc_macro2::TokenStream {
    match *data {
        Data::Struct(ref data) => match data.fields {
            Fields::Named(ref fields) => {
                let inits = fields.named.iter().map(|f| {
                    let name = &f.ident;
                    let typ = &f.ty;
                    quote_spanned! {f.span() =>
                        let mut #name: ::std::option::Option<#typ> = None;
                    }
                });
                quote! { #(#inits)* }
            }
            Fields::Unnamed(_) => {
                todo!()
            }
            Fields::Unit => {
                todo!()
            }
        },
        Data::Enum(_) | Data::Union(_) => unimplemented!(),
    }
}

fn match_expr(data: &Data, input_ident: &syn::Ident) -> proc_macro2::TokenStream {
    let lit_ident = format_ident!("lit");
    let prop_ident = format_ident!("prop");
    let kv_ident = format_ident!("kv");
    let field_case_stream = gen_field_match_cases(data, &prop_ident, &kv_ident);
    let match_prop_stream = match_prop(&prop_ident, &kv_ident, field_case_stream);
    quote! {
        match #input_ident {
            ::encore_litparser::ast::Expression::ObjectExpression(#lit_ident) => {
                for #prop_ident in &#lit_ident.properties {
                    #match_prop_stream
                }
            }
            _ => return Err(::encore_litparser::ParseError {
                span: ::encore_litparser::GetSpan::span(#input_ident),
                message: "expected object literal".to_string(),
            }),
        }
    }
}

// Generates an expression for matching a prop with the given prop expression.
fn match_prop(
    prop_ident: &syn::Ident,
    kv_ident: &syn::Ident,
    match_case_stream: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    quote! {
        match #prop_ident {
            ::encore_litparser::ast::ObjectPropertyKind::SpreadProperty(_) => {
                return Err(::encore_litparser::ParseError {
                    span: ::encore_litparser::GetSpan::span(#prop_ident),
                    message: "spread operator unsupported".to_string(),
                });
            }
            ::encore_litparser::ast::ObjectPropertyKind::ObjectProperty(#kv_ident) => {
                // Shorthand properties, methods and accessors are not plain
                // `key: value` data and are rejected, like the swc original.
                if #kv_ident.shorthand
                    || #kv_ident.method
                    || !matches!(#kv_ident.kind, ::encore_litparser::ast::PropertyKind::Init)
                {
                    return Err(::encore_litparser::ParseError {
                        span: ::encore_litparser::GetSpan::span(#prop_ident),
                        message: format!("property kind {:?} not supported", #kv_ident.kind),
                    });
                }
                match &#kv_ident.key {
                    ::encore_litparser::ast::PropertyKey::StaticIdentifier(ident) => match ident.name.as_str() {
                        #match_case_stream
                    },
                    ::encore_litparser::ast::PropertyKey::StringLiteral(str) => match str.value.as_str() {
                        #match_case_stream
                    }
                    _ => {
                        return Err(::encore_litparser::ParseError {
                            span: ::encore_litparser::GetSpan::span(&**#kv_ident),
                            message: "prop name kind not supported".to_string(),
                        });
                    }
                }
            }
        }
    }
}

// Generates an expression for the match cases for the fields.
fn gen_field_match_cases(
    data: &Data,
    prop_ident: &syn::Ident,
    kv_ident: &syn::Ident,
) -> proc_macro2::TokenStream {
    match *data {
        Data::Struct(ref data) => match data.fields {
            Fields::Named(ref fields) => {
                let match_cases = fields.named.iter().map(|f| {
                    let name = f.ident.as_ref().unwrap();
                    let match_literal = format!("{name}");
                    quote_spanned! {f.span() =>
                        #match_literal => {
                            if #name.is_some() {
                                return Err(::encore_litparser::ParseError {
                                    span: ::encore_litparser::GetSpan::span(#prop_ident),
                                    message: format!("field {} set twice", #match_literal),
                                });
                            }
                            let val = ::encore_litparser::LitParser::parse_lit(&#kv_ident.value)?;
                            #name = Some(val);
                        }
                    }
                });
                quote! {
                    #(#match_cases)*
                    _ => {
                        return Err(::encore_litparser::ParseError {
                            span: ::encore_litparser::GetSpan::span(#prop_ident),
                            message: "unexpected field".to_string(),
                        });
                    }
                }
            }
            Fields::Unnamed(_) => {
                todo!()
            }
            Fields::Unit => {
                todo!()
            }
        },
        Data::Enum(_) | Data::Union(_) => unimplemented!(),
    }
}

fn gen_return(data: &Data, input_ident: &syn::Ident) -> proc_macro2::TokenStream {
    match *data {
        Data::Struct(ref data) => match data.fields {
            Fields::Named(ref fields) => {
                let field_names = fields.named.iter().map(|f| {
                    let name = &f.ident;

                    if is_optional(&f.ty) {
                        quote_spanned! {f.span() =>
                            #name: #name.flatten()
                        }
                    } else {
                        quote_spanned! {f.span() =>
                            #name: #name.ok_or_else(|| ::encore_litparser::ParseError {
                                span: ::encore_litparser::GetSpan::span(#input_ident),
                                message: format!("field {} is required but is missing", stringify!(#name)),
                            })?
                        }
                    }
                });
                quote! {
                    Ok(Self {
                        #(#field_names),*
                    })
                }
            }
            Fields::Unnamed(_) => {
                todo!()
            }
            Fields::Unit => {
                todo!()
            }
        },
        Data::Enum(_) | Data::Union(_) => unimplemented!(),
    }
}

fn is_optional(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(syn::TypePath {
            qself: None,
            path: syn::Path { segments, .. },
        }) => {
            // Return true if the last path segment is "Option".
            segments.last().is_some_and(|seg| seg.ident == "Option")
        }
        _ => false,
    }
}
