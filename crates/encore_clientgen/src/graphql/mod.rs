//! GraphQL client generation: a schema model built from the SDL document,
//! and one backend per target language. Clients are schema-first: one typed
//! method per `Query`/`Mutation` root field, with generated operation
//! documents selecting every field reachable without recursion.

mod go;
mod model;
mod python;
mod rust;
pub(crate) mod ts;

pub(crate) use model::Model;

use crate::{Context, Error, GeneratedFile, GraphqlLibrary, Lang};

/// A per-language GraphQL client emitter.
pub(crate) trait Backend {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error>;
}

/// The backend for a (language, library) pair.
pub(crate) fn backend(lang: Lang, lib: GraphqlLibrary) -> Result<Box<dyn Backend>, Error> {
    match (lang, lib) {
        (Lang::Go, GraphqlLibrary::PlainHttp) => Ok(Box::new(go::Generator)),
        (Lang::TypeScript, GraphqlLibrary::PlainHttp) => Ok(Box::new(ts::Generator)),
        (Lang::Rust, GraphqlLibrary::PlainHttp) => Ok(Box::new(rust::Generator)),
        (Lang::Python, GraphqlLibrary::PlainHttp) => Ok(Box::new(python::Generator)),
    }
}
