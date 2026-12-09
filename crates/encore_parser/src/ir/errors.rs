//! The Encore error-code registry.
//!
//! Every diagnostic Encore emits carries a stable [`ErrorCode`] (`ENC####`),
//! modelled on rustc's `E####` index: the code is a permanent identifier that
//! links to an extended explanation, both via `encore-parse explain ENC####`
//! (offline) and a documentation URL (rendered as an OSC-8 terminal hyperlink in
//! the `encore-parse` CLI's rustc-style diagnostic output).
//!
//! ## One registry, both languages
//!
//! Codes live here — in the language-agnostic `ir` layer — not in the TypeScript
//! or Go frontends, because the *identity* of an error ("duplicate resource") is
//! language-independent. The pieces that *do* vary by language are kept separate:
//!
//! - The diagnostic **message** is built at the emit site. One in a language
//!   frontend is per-language for free; one in the language-agnostic validation
//!   (a duplicate resource, say) words what it suggests for the file's language
//!   from its [`FileRole`](crate::queries::FileRole) — `reqctx.Named[T]` in Go,
//!   `reqctx.Field[T].named` in Python, `Field.named<T>` in TypeScript,
//!   `Field::named` in Rust.
//! - The **explanation** is split into a shared `common.md` plus an optional
//!   per-language section (`typescript.md`, `go.md`, `rust.md`, `python.md`), so
//!   the same code can show a TypeScript example to a TypeScript user and a Go
//!   example to a Go user. See `errors/README.md` for the section convention
//!   (`## Why this happens`, `## How to fix`, optional `## Workarounds`,
//!   optional `## Related`). When `common.md` ends with `## Related`,
//!   [`ErrorCode::explanation`] inserts the per-language section immediately
//!   before `## Related` so related links always stay at the bottom.
//!
//! Each code declares two language sets:
//!
//! - `applies` — the languages that can emit the code. This is metadata, surfaced
//!   in docs and asserted by tests; a code that only makes sense for one language
//!   simply lists one.
//! - `examples` — the languages for which a tailored explanation section exists
//!   on disk. A language in `applies` but not `examples` falls back to the shared
//!   `common.md` until someone writes its section — the incremental path for
//!   filling in docs.
//!
//! ## Numbering
//!
//! Codes are assigned sequentially, in the order they are added — like rustc's
//! `E####` index. The number carries no meaning beyond identity: it is *not* a
//! category, so there is nothing to predict up front and no band to overflow. The
//! title and explanation convey the meaning; the number is just a stable handle.
//!
//! A code, once assigned, is permanent. When a diagnostic is removed or merged
//! into another, its number is **retired, never reused**: its row stays, with
//! "(retired)" in its title and an explanation saying what replaced it, so old
//! references still resolve to an explanation.
//!
//! ## Adding a code
//!
//! 1. Add a row to [`register_errors!`] at the end, with the next free `ENC####`
//!    (one past the current highest, including retired ones).
//! 2. Create `errors/ENC####/common.md`.
//! 3. For each language listed in `examples`, create `errors/ENC####/<lang>.md`
//!    (`typescript.md`, `go.md`, `rust.md`, `python.md`).
//!
//! The `error_codes` test asserts every code has the markdown files its row
//! promises, so a missing file is a test failure rather than a runtime surprise.

use serde::{Serialize, Serializer};

use super::Lang;

/// Maps a language variant to the file stem used for its explanation section.
/// Kept in lockstep with [`Lang`]; adding a language means adding an arm here.
macro_rules! lang_stem {
    (TypeScript) => {
        "typescript"
    };
    (Go) => {
        "go"
    };
    (Rust) => {
        "rust"
    };
    (Python) => {
        "python"
    };
}

/// Declares the full set of Encore error codes. See the module docs for the row
/// grammar (`applies` = where it can fire, `examples` = which tailored
/// explanation sections exist on disk).
macro_rules! register_errors {
    (
        $(
            $code:ident => $variant:ident,
                applies:  [ $($al:ident),* $(,)? ],
                examples: [ $($el:ident),* $(,)? ],
                $title:literal
        ),* $(,)?
    ) => {
        /// A stable Encore diagnostic code (`ENC####`). Attached to every
        /// [`Diagnostic`](crate::ir::Diagnostic); rendered into output and linked
        /// to an extended explanation. See the [module docs](self).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ErrorCode {
            $( #[doc = $title] $variant, )*
        }

        impl ErrorCode {
            /// Every registered code, in declaration order. Used by docs
            /// generation and the registry invariants test.
            pub const ALL: &'static [ErrorCode] = &[ $( ErrorCode::$variant, )* ];

            /// The stable wire identifier, e.g. `"ENC0005"`.
            pub const fn as_str(&self) -> &'static str {
                match self {
                    $( ErrorCode::$variant => stringify!($code), )*
                }
            }

            /// A short human-readable title.
            pub const fn title(&self) -> &'static str {
                match self {
                    $( ErrorCode::$variant => $title, )*
                }
            }

            /// The languages this code can be emitted for.
            pub const fn langs(&self) -> &'static [Lang] {
                match self {
                    $( ErrorCode::$variant => &[ $( Lang::$al, )* ], )*
                }
            }

            /// The canonical documentation URL, rendered as a terminal
            /// hyperlink in the CLI's diagnostic output.
            pub fn url(&self) -> String {
                format!("https://encore.dev/docs/errors/{}", self.as_str())
            }

            /// The language-agnostic explanation body (the `common.md` file),
            /// embedded into the binary at compile time.
            pub const fn common_explanation(&self) -> &'static str {
                match self {
                    $(
                        ErrorCode::$variant =>
                            include_str!(concat!("errors/", stringify!($code), "/common.md")),
                    )*
                }
            }

            /// The tailored explanation section for `lang`, if this code has one.
            pub const fn lang_explanation(&self, lang: Lang) -> Option<&'static str> {
                match self {
                    $(
                        ErrorCode::$variant => match lang {
                            $(
                                Lang::$el => Some(include_str!(concat!(
                                    "errors/", stringify!($code), "/", lang_stem!($el), ".md"
                                ))),
                            )*
                            #[allow(unreachable_patterns)]
                            _ => None,
                        },
                    )*
                }
            }

            /// Look a code up by its `ENC####` string. The inverse of
            /// [`as_str`](Self::as_str); used by `encore-parse explain`.
            pub fn from_code(s: &str) -> Option<ErrorCode> {
                ErrorCode::ALL.iter().copied().find(|c| c.as_str() == s)
            }

            /// The full explanation for `lang`: the shared body with the
            /// language-specific section inserted before `## Related` (when
            /// present) or appended at the end.
            pub fn explanation(&self, lang: Lang) -> String {
                let common = self.common_explanation();
                match self.lang_explanation(lang) {
                    Some(extra) => insert_lang_section(common, extra),
                    None => common.to_string(),
                }
            }
        }
    };
}

/// Split `common` at its top-level `## Related` heading (ignoring headings
/// inside fenced code blocks), returning `(before, Some(related_section))`
/// when present or `(common, None)` otherwise.
pub fn split_related_section(common: &str) -> (&str, Option<&str>) {
    let mut in_fence = false;
    let mut offset = 0;
    for line in common.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence
            && (line == "## Related\n" || line == "## Related\r\n" || line == "## Related")
        {
            return (&common[..offset], Some(&common[offset..]));
        }
        offset += line.len();
    }
    (common, None)
}

fn insert_lang_section(common: &str, extra: &str) -> String {
    match split_related_section(common) {
        (before, Some(related)) => format!(
            "{}\n\n{}\n\n{}",
            before.trim_end(),
            extra.trim(),
            related.trim_start()
        ),
        (_, None) => format!("{}\n\n{}", common.trim_end(), extra.trim_start()),
    }
}

register_errors! {
    ENC0001 => SyntaxError,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "syntax error",

    ENC0002 => InvalidConfig,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid resource configuration",

    ENC0003 => InvalidConstructorArguments,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid constructor arguments",

    ENC0004 => InvalidResourceBinding,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid resource binding",

    ENC0005 => DuplicateResource,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "duplicate resource",

    ENC0006 => InvalidResourceName,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid resource name",

    ENC0007 => InvalidCronSchedule,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid cron schedule",

    ENC0008 => InvalidFieldValue,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid field value",

    ENC0009 => DuplicateService,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate service",

    ENC0010 => InvalidService,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid service definition",

    ENC0011 => MissingMigrationsDir,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "migrations directory not found",

    ENC0012 => InvalidApiSpec,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid API specification",

    ENC0013 => MissingApiSpecFile,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "API spec file not found",

    ENC0014 => DuplicateEndpoint,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate endpoint name",

    ENC0015 => ConflictingRoutes,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "conflicting endpoint routes",

    ENC0016 => UnknownDependency,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "unknown dependency",

    ENC0017 => InvalidFrontend,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid frontend definition",

    ENC0018 => DuplicateFrontend,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate frontend",

    ENC0019 => FrontendInfraResource,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "infrastructure resource declared in a frontend",

    ENC0020 => OverlappingRoots,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "overlapping service, frontend, or gateway roots",

    ENC0021 => ClientGenFailed,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "client generation failed",

    ENC0022 => UnknownGateway,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "unknown gateway",

    ENC0025 => InvalidGateway,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid gateway definition",

    ENC0026 => DuplicateGateway,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate gateway",

    ENC0027 => GatewayInfraResource,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "infrastructure resource declared in a gateway",

    ENC0028 => DefaultGateway,
        applies:  [Go, TypeScript],
        examples: [Go, TypeScript],
        "endpoint exposed without a named gateway",

    ENC0029 => ConflictingGatewayRoutes,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "conflicting gateway routes",

    ENC0031 => SecretOutsideService,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "secret declared outside a service",

    ENC0032 => UnknownTopic,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "subscription on an unknown topic",

    ENC0034 => InvalidResourceUsage,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid use of an infrastructure resource",

    ENC0035 => ResourceUsedOutsideService,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "infrastructure resource used outside a service",

    ENC0036 => UnknownNamedResource,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "reference to an unknown resource",

    ENC0037 => InvalidResourceRef,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid resource reference",

    ENC0038 => InvalidServiceRef,
        applies:  [TypeScript, Go, Python, Rust],
        examples: [TypeScript, Go, Python, Rust],
        "invalid reference to a service, frontend, or gateway",

    ENC0039 => ConfigOutsideService,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "config declared outside a service",

    ENC0040 => UnsupportedConfigType,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "unsupported config type",

    ENC0041 => GatewayNameTaken,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "gateway name conflicts with a service",

    ENC0042 => GatewayServiceInbound,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "gateway service declares endpoints or cron jobs",

    ENC0043 => ReservedRoute,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "endpoint uses reserved /__encore path",

    ENC0044 => InvalidSensitiveMark,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid sensitive annotation in API spec",

    ENC0045 => InvalidEndpoint,
        applies:  [Go, TypeScript],
        examples: [Go, TypeScript],
        "invalid API endpoint",

    ENC0046 => CommonJsRequire,
        applies:  [TypeScript],
        examples: [],
        "Encore SDK loaded with require()",

    ENC0047 => DeprecatedConfig,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "deprecated configuration",

    ENC0048 => InvalidDotEnv,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid .env file syntax",

    ENC0049 => UndefinedDotEnvName,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "undefined variable in .env file",

    ENC0050 => FrontendNameTaken,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "frontend name conflicts with a service or gateway",

    ENC0051 => InvalidPubSubFilter,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid subscription filter",

    ENC0052 => UnknownWorker,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "subscription references an unknown worker",

    ENC0053 => MissingMainProcess,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "cron job or main-process subscription in a worker-only service",

    // Retired: no diagnostic reports it. It stays registered so that
    // `encore explain ENC0054` still explains a diagnostic an older Encore
    // reported.
    ENC0054 => ExperimentalFeature,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "experimental feature not enabled (retired)",

    ENC0055 => DuplicateApiName,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate API entry name",

    ENC0056 => InvalidBucketLifecycle,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid bucket lifecycle or retention config",

    ENC0057 => InvalidDomain,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid domain definition",

    ENC0058 => DuplicateDomain,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate domain name",

    ENC0059 => InvalidTags,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "invalid tags",

    ENC0060 => InvalidPolicy,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid policy",

    ENC0061 => PolicyViolation,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "policy violation",

    ENC0062 => ReservedDotEnvName,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "reserved variable name in .env file",

    ENC0063 => UnknownDotEnvSecret,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "unknown secret referenced in .env file",

    ENC0064 => InvalidSuite,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid system test suite definition",

    ENC0065 => DuplicateSuite,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "duplicate system test suite name",

    ENC0066 => SuiteInfraResource,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [TypeScript, Go, Rust, Python],
        "infrastructure resource declared in a system test suite",

    ENC0067 => UnknownFrontend,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "unknown frontend in gateway CORS (no longer reported)",

    ENC0068 => InvalidExposeRule,
        applies:  [TypeScript, Go, Rust, Python],
        examples: [],
        "invalid expose rule",
}

/// Serializes as the `ENC####` string (e.g. `"ENC0005"`) rather than the variant
/// name, so diagnostics carry the stable, user-facing code on the wire.
impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

// SAFETY: `ErrorCode` is a `Copy` fieldless enum. `maybe_update` overwrites
// `*old` and reports change via `PartialEq` — the standard `Update` shape, here
// hand-written rather than derived to keep `ir` free of a salsa-derive dependency
// on the enum (it is otherwise a plain data type).
unsafe impl salsa::Update for ErrorCode {
    unsafe fn maybe_update(old: *mut Self, new: Self) -> bool {
        let old = unsafe { &mut *old };
        if *old == new {
            false
        } else {
            *old = new;
            true
        }
    }
}
