//! OpenAPI client generation: a spec model parsed from the canonical JSON
//! document, and one backend per target language. All backends are written
//! from scratch over the language's standard HTTP stack.

mod go;
mod model;
mod python;
mod rust;
pub(crate) mod ts;

pub(crate) use model::Model;

use crate::{Context, Error, GeneratedFile, Lang, OpenApiLibrary};

/// A per-language OpenAPI client emitter.
pub(crate) trait Backend {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error>;
}

/// The backend for a (language, library) pair.
pub(crate) fn backend(lang: Lang, lib: OpenApiLibrary) -> Result<Box<dyn Backend>, Error> {
    match (lang, lib) {
        (Lang::Go, OpenApiLibrary::PlainHttp) => Ok(Box::new(go::Generator)),
        (Lang::TypeScript, OpenApiLibrary::PlainHttp) => Ok(Box::new(ts::Generator)),
        (Lang::Rust, OpenApiLibrary::PlainHttp) => Ok(Box::new(rust::Generator)),
        (Lang::Python, OpenApiLibrary::PlainHttp) => Ok(Box::new(python::Generator)),
    }
}
