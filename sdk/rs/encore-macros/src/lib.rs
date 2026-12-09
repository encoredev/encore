//! Procedural macros for the Encore Rust SDK. Import and use them through the
//! `encore` crate, which re-exports and documents them.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Expr, ExprLit, ItemFn, Lit, MetaNameValue, ReturnType, Token};

/// The arguments of `#[encore::test]`: those of `#[tokio::test]` that choose
/// the runtime.
struct TestArgs {
    multi_thread: bool,
    worker_threads: Option<usize>,
    /// `fixture = PATH`, or `fixture = none`.
    fixture: Option<syn::Path>,
}

impl Parse for TestArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut args = TestArgs {
            multi_thread: false,
            worker_threads: None,
            fixture: None,
        };
        let mut flavor = None;
        for arg in Punctuated::<MetaNameValue, Token![,]>::parse_terminated(input)? {
            if arg.path.is_ident("fixture") {
                let Expr::Path(path) = &arg.value else {
                    return Err(syn::Error::new_spanned(
                        &arg.value,
                        "`fixture` must be a fixture path or `none`",
                    ));
                };
                args.fixture = Some(path.path.clone());
                continue;
            }
            let lit = match &arg.value {
                Expr::Lit(ExprLit { lit, .. }) => lit,
                other => {
                    return Err(syn::Error::new_spanned(other, "expected a literal"));
                }
            };
            if arg.path.is_ident("flavor") {
                let Lit::Str(value) = lit else {
                    return Err(syn::Error::new_spanned(
                        lit,
                        "`flavor` must be a string literal",
                    ));
                };
                args.multi_thread = match value.value().as_str() {
                    "current_thread" => false,
                    "multi_thread" => true,
                    _ => {
                        return Err(syn::Error::new_spanned(
                            value,
                            "`flavor` must be \"current_thread\" (default) or \"multi_thread\"",
                        ));
                    }
                };
                flavor = Some(value.span());
            } else if arg.path.is_ident("worker_threads") {
                let Lit::Int(value) = lit else {
                    return Err(syn::Error::new_spanned(
                        lit,
                        "`worker_threads` must be an integer",
                    ));
                };
                args.worker_threads = Some(value.base10_parse()?);
            } else {
                return Err(syn::Error::new_spanned(
                    &arg.path,
                    "unknown argument: expected `flavor`, `worker_threads`, or `fixture`",
                ));
            }
        }
        if args.worker_threads.is_some() && !args.multi_thread {
            return Err(syn::Error::new(
                flavor.unwrap_or_else(Span::call_site),
                "`worker_threads` requires `flavor = \"multi_thread\"`",
            ));
        }
        Ok(args)
    }
}

/// See `encore::test`.
#[proc_macro_attribute]
pub fn test(args: TokenStream, item: TokenStream) -> TokenStream {
    let args = syn::parse_macro_input!(args as TestArgs);
    let function = syn::parse_macro_input!(item as ItemFn);
    expand_test(args, function)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_test(args: TestArgs, function: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    let ItemFn {
        attrs,
        vis,
        sig,
        block,
    } = function;
    if !sig.inputs.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.inputs,
            "test functions cannot take arguments",
        ));
    }
    if !sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            "test functions cannot be generic",
        ));
    }
    let name = &sig.ident;
    let output = &sig.output;
    let returns = match output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, ty) => quote!(#ty),
    };
    let info = quote! {
        ::encore::testing::__private::TestInfo {
            module: ::core::module_path!(),
            name: ::core::stringify!(#name),
            file: ::core::file!(),
            line: ::core::line!(),
        }
    };

    let fixture = match &args.fixture {
        None => quote!(::encore::testing::__private::FixtureArg::Module),
        Some(path) if path.is_ident("none") => {
            quote!(::encore::testing::__private::FixtureArg::None)
        }
        Some(path) => quote!(::encore::testing::__private::FixtureArg::Named(&#path)),
    };

    // Whether what the test returned is a failure, said here where its
    // type is known: an `Err` is one.
    let failed = quote! {
        |result| {
            #[allow(unused_imports)]
            use ::encore::testing::__private::{FailedIfErr as _, NeverFailed as _};
            (&::encore::testing::__private::Probe(result)).failed()
        }
    };

    let body = if sig.asyncness.is_some() {
        let multi_thread = args.multi_thread;
        let worker_threads = match args.worker_threads {
            Some(n) => quote!(::core::option::Option::Some(#n)),
            None => quote!(::core::option::Option::None),
        };
        quote! {
            ::encore::testing::__private::run::<#returns, _>(
                #info,
                ::encore::testing::__private::RuntimeConfig {
                    multi_thread: #multi_thread,
                    worker_threads: #worker_threads,
                },
                #fixture,
                #failed,
                async move #block,
            )
        }
    } else {
        if args.multi_thread {
            return Err(syn::Error::new_spanned(
                sig.fn_token,
                "`flavor` is only supported on `async fn` tests",
            ));
        }
        quote! {
            ::encore::testing::__private::run_sync::<#returns, _>(
                #info,
                #fixture,
                #failed,
                move || #block,
            )
        }
    };

    Ok(quote! {
        #[::core::prelude::v1::test]
        #(#attrs)*
        #vis fn #name() #output {
            #body
        }
    })
}

/// See `encore::pubsub::register`.
#[proc_macro_attribute]
pub fn register(args: TokenStream, item: TokenStream) -> TokenStream {
    if !args.is_empty() {
        return syn::Error::new(Span::call_site(), "`register` takes no arguments")
            .into_compile_error()
            .into();
    }
    let item = syn::parse_macro_input!(item as syn::ItemStatic);
    expand_subscription(item)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_subscription(mut item: syn::ItemStatic) -> syn::Result<proc_macro2::TokenStream> {
    // The declaration: `Subscription::new(topic, name, handler)`, with its
    // options chained on.
    let mut expr = item.expr.as_mut();
    while let Expr::MethodCall(call) = expr {
        expr = call.receiver.as_mut();
    }
    let declaration = match expr {
        Expr::Call(call) if call.args.len() == 3 => call,
        other => {
            return Err(syn::Error::new_spanned(
                other,
                "expected `Subscription::new(&TOPIC, \"name\", handler)`, optionally followed \
                 by builder options",
            ));
        }
    };
    // A handler given by name is boxed, as `Subscription::new` takes it.
    let handler = declaration.args.last_mut().expect("three arguments");
    if !matches!(handler, Expr::Closure(_)) {
        *handler = syn::parse_quote!(|message| ::std::boxed::Box::pin((#handler)(message)));
    }

    let name = &item.ident;
    Ok(quote! {
        #item

        const _: () = {
            #[::encore::pubsub::__private::linkme::distributed_slice(
                ::encore::pubsub::__private::SUBSCRIPTIONS
            )]
            #[linkme(crate = ::encore::pubsub::__private::linkme)]
            static REGISTER: &'static dyn ::encore::pubsub::__private::AnySubscription = &#name;
        };
    })
}

/// See `encore::Schema`.
#[proc_macro_derive(Schema, attributes(encore))]
pub fn derive_schema(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    validate_schema(&input)
        .err()
        .map_or_else(TokenStream::new, |err| err.into_compile_error().into())
}

fn validate_schema(input: &syn::DeriveInput) -> syn::Result<()> {
    fn field_only(attrs: &[syn::Attribute]) -> syn::Result<()> {
        if let Some(attr) = attrs.iter().find(|a| a.path().is_ident("encore")) {
            return Err(syn::Error::new_spanned(
                attr,
                "`#[encore(sensitive)]` can only be applied to fields",
            ));
        }
        Ok(())
    }

    fn check_fields(fields: &syn::Fields) -> syn::Result<()> {
        for field in fields {
            for attr in field.attrs.iter().filter(|a| a.path().is_ident("encore")) {
                let mark = attr.parse_args::<syn::Ident>()?;
                if mark != "sensitive" {
                    return Err(syn::Error::new_spanned(
                        mark,
                        "expected `encore(sensitive)`",
                    ));
                }
            }
        }
        Ok(())
    }

    field_only(&input.attrs)?;
    match &input.data {
        syn::Data::Struct(s) => check_fields(&s.fields),
        syn::Data::Enum(e) => {
            for v in &e.variants {
                field_only(&v.attrs)?;
                check_fields(&v.fields)?;
            }
            Ok(())
        }
        syn::Data::Union(u) => Err(syn::Error::new_spanned(
            u.union_token,
            "`Schema` can only be derived for structs or enums",
        )),
    }
}

/// See `encore::metrics::Labels`.
#[proc_macro_derive(Labels)]
pub fn derive_labels(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    expand_labels(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_labels(input: syn::DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    use syn::ext::IdentExt;

    let fields = match &input.data {
        syn::Data::Struct(syn::DataStruct {
            fields: syn::Fields::Named(fields),
            ..
        }) if !fields.named.is_empty() => &fields.named,
        _ => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "`Labels` can only be derived for a struct with at least one named field",
            ));
        }
    };
    let idents: Vec<&syn::Ident> = fields
        .iter()
        .map(|field| field.ident.as_ref().expect("named"))
        .collect();
    // A label is named as its field is written, without the `r#` of a raw one.
    let names = idents.iter().map(|ident| ident.unraw().to_string());
    // A `&'static str` is borrowed as it is, not copied.
    let values = fields.iter().zip(&idents).map(|(field, ident)| {
        if is_static_str(&field.ty) {
            quote! { ::encore::opentelemetry::Value::from(self.#ident) }
        } else {
            quote! { ::encore::metrics::LabelValue::label_value(&self.#ident) }
        }
    });

    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::encore::metrics::Labels for #name #type_generics #where_clause {
            fn attributes(&self) -> ::std::vec::Vec<::encore::opentelemetry::KeyValue> {
                ::std::vec![#(::encore::opentelemetry::KeyValue::new(#names, #values)),*]
            }
        }
    })
}

/// See `encore::config::ConfigType`.
#[proc_macro_derive(ConfigType, attributes(config))]
pub fn derive_config_type(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    expand_config_type(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// The keys `#[config(...)]` takes on a field. What they mean — and whether
/// they fit the field's type — is the parser's to check, which reads them to
/// build the config's schema.
const CONFIG_KEYS: &[&str] = &[
    "min",
    "max",
    "min_len",
    "max_len",
    "pattern",
    "min_items",
    "max_items",
    "secret",
];

fn expand_config_type(input: syn::DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let mut errors: Vec<syn::Error> = Vec::new();
    let misplaced = |attrs: &[syn::Attribute], errors: &mut Vec<syn::Error>| {
        for attr in attrs.iter().filter(|a| a.path().is_ident("config")) {
            errors.push(syn::Error::new_spanned(
                attr,
                "`#[config(...)]` can only be applied to fields",
            ));
        }
    };
    misplaced(&input.attrs, &mut errors);
    let fields: Vec<&syn::Field> = match &input.data {
        syn::Data::Struct(s) => s.fields.iter().collect(),
        syn::Data::Enum(e) => e
            .variants
            .iter()
            .flat_map(|v| {
                misplaced(&v.attrs, &mut errors);
                v.fields.iter()
            })
            .collect(),
        syn::Data::Union(u) => {
            return Err(syn::Error::new_spanned(
                u.union_token,
                "`ConfigType` can only be derived for structs or enums",
            ));
        }
    };
    for field in fields {
        for attr in field.attrs.iter().filter(|a| a.path().is_ident("config")) {
            let parsed =
                attr.parse_args_with(Punctuated::<MetaNameValue, Token![,]>::parse_terminated);
            match parsed {
                Ok(args) => {
                    for arg in args {
                        if !CONFIG_KEYS.iter().any(|k| arg.path.is_ident(k)) {
                            errors.push(syn::Error::new_spanned(
                                &arg.path,
                                format!(
                                    "unknown config attribute: expected one of {}",
                                    CONFIG_KEYS
                                        .iter()
                                        .map(|k| format!("`{k}`"))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ),
                            ));
                        }
                    }
                }
                Err(err) => errors.push(err),
            }
        }
    }
    if let Some(mut first) = errors.pop() {
        for err in errors {
            first.combine(err);
        }
        return Err(first);
    }

    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    // The trait's supertraits, stated for the type itself, so a generic type
    // is a config type exactly when its arguments make it one.
    let mut predicates: Vec<proc_macro2::TokenStream> = where_clause
        .map(|w| w.predicates.iter().map(|p| quote!(#p)).collect())
        .unwrap_or_default();
    predicates.push(quote! {
        #name #type_generics: ::encore::config::__private::DeserializeOwned
            + ::core::marker::Send
            + ::core::marker::Sync
            + 'static
    });
    Ok(quote! {
        impl #impl_generics ::encore::config::ConfigType for #name #type_generics
        where
            #(#predicates),*
        {
        }
    })
}

/// Whether `ty` is written `&'static str`.
fn is_static_str(ty: &syn::Type) -> bool {
    let syn::Type::Reference(r) = ty else {
        return false;
    };
    let syn::Type::Path(elem) = &*r.elem else {
        return false;
    };
    r.mutability.is_none()
        && r.lifetime.as_ref().is_some_and(|l| l.ident == "static")
        && elem.qself.is_none()
        && elem.path.is_ident("str")
}

#[cfg(test)]
mod config_type_tests {
    // Not a glob: this crate's own `test` would shadow the prelude's.
    use super::expand_config_type;
    use quote::quote;

    fn expand(input: proc_macro2::TokenStream) -> Result<String, String> {
        let input: syn::DeriveInput = syn::parse2(input).unwrap();
        expand_config_type(input)
            .map(|t| t.to_string())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn implements_the_trait_and_takes_the_known_keys() {
        let out = expand(quote! {
            struct Checkout<T> {
                #[config(min = 1, max = 500)]
                max_items: u32,
                #[config(min_len = 1, max_len = 8, pattern = "^[A-Z]+$")]
                code: String,
                #[config(min_items = 1, max_items = 3)]
                tags: Vec<T>,
                #[config(secret = "StripeKey")]
                key: ::encore::secrets::Secret,
            }
        })
        .unwrap();
        assert!(
            out.contains("impl < T > :: encore :: config :: ConfigType for Checkout < T >"),
            "{out}"
        );
        assert!(
            out.contains("Checkout < T > : :: encore :: config :: __private :: DeserializeOwned"),
            "{out}"
        );
    }

    #[test]
    fn refuses_unknown_keys_and_misplaced_attributes() {
        let err = expand(quote! {
            struct Checkout {
                #[config(minimum = 1)]
                max_items: u32,
            }
        })
        .unwrap_err();
        assert!(err.contains("unknown config attribute"), "{err}");

        let err = expand(quote! {
            #[config(min = 1)]
            enum Mode { Off, On }
        })
        .unwrap_err();
        assert!(err.contains("applied to fields"), "{err}");

        // Enum variants' fields take them.
        assert!(
            expand(quote! {
                enum Limit { Percent(#[config(max = 100)] u8), Off }
            })
            .is_ok()
        );
    }
}
