//! `cron::Job::new("name", "/path", schedule)`, with its options chained onto it:
//! `Job::new("cleanup", "/internal/cleanup", Schedule::Cron("0 4 * * *")).title("Nightly cleanup")`.
//!
//! The schedule is `Schedule::Cron("…")`, a cron expression, or
//! `Schedule::Every("…")`, a duration string (`"30m"`, `"1h30m"`) that divides
//! the day evenly. The path is
//! requested of the service that declares the job, which is resolved during
//! metadata assembly. `.run_in_local(true)` has it scheduled locally too.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, Tags};
use crate::rs::litparse::parse_duration_ms;
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};

use super::{Sink, TAG_OPTION, read_tag};

const DECLARATION: &str = "`Job::new(\"cleanup\", \"/cleanup\", Schedule::Cron(\"0 4 * * *\"))`";

pub(super) fn run_cron_jobs(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::cron::Job", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "cron jobs must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let [name_arg, path_arg, schedule_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "Job::new takes the job's name, the path it requests and its schedule, \
                     as in {DECLARATION}"
                ),
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "cron job name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        let Some(path) = string_lit(path_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("a cron job's path must be a string literal, as in {DECLARATION}"),
                path_arg.span(),
            );
            continue;
        };
        if !path.starts_with('/') {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("a cron job's path must start with `/`: \"/{path}\""),
                path_arg.span(),
            );
            continue;
        }
        let schedule = match cron_schedule(schedule_arg) {
            Ok(schedule) => schedule,
            Err((message, span)) => {
                sink.err(ErrorCode::InvalidCronSchedule, message, span);
                continue;
            }
        };

        // The options: each a method Encore knows, set once, from a literal,
        // and the tags.
        let mut title = None;
        let mut run_in_local = None;
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            let error = if let Some(read) = read_tag(option, &mut tags) {
                read.err()
            } else {
                match (option.method.as_str(), option.args.as_slice()) {
                    ("title", _) if title.is_some() => {
                        Some("`title` is set more than once".to_string())
                    }
                    ("title", [text]) => match string_lit(text) {
                        Some(text) => {
                            title = Some(text);
                            None
                        }
                        None => Some("the title must be a string literal".to_string()),
                    },
                    ("title", _) => Some("`title` takes the job's title".to_string()),
                    ("run_in_local", _) if run_in_local.is_some() => {
                        Some("`run_in_local` is set more than once".to_string())
                    }
                    (
                        "run_in_local",
                        [
                            syn::Expr::Lit(syn::ExprLit {
                                lit: syn::Lit::Bool(local),
                                ..
                            }),
                        ],
                    ) => {
                        run_in_local = Some(local.value);
                        None
                    }
                    ("run_in_local", _) => {
                        Some("`run_in_local` takes `true` or `false`".to_string())
                    }
                    (method, _) => Some(format!(
                        "`{method}` is not a cron job option: a cron job declaration is \
                         `Job::new(…)`, optionally followed by `.title(…)`, \
                         `.run_in_local(…)`, and {TAG_OPTION}"
                    )),
                }
            };
            if let Some(message) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
                valid = false;
            }
        }
        if !valid {
            continue;
        }

        sink.push(
            ResourceKind::CronJob,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::CronJob(ir::CronJob {
                tags,
                name,
                title,
                path,
                // Resolved during metadata assembly, where the file path is known.
                service_name: None,
                schedule,
                run_in: ir::CronRunIn {
                    local: run_in_local,
                },
            }),
        );
    }
}

/// Reads a job's schedule: `Schedule::Cron("…")` or `Schedule::Every("…")`,
/// by any path to the variant. An error is its message and where it points.
fn cron_schedule(expr: &syn::Expr) -> Result<ir::CronJobSchedule, (String, proc_macro2::Span)> {
    let not_a_schedule = || {
        (
            "a cron job's schedule must be `Schedule::Cron(\"…\")` or `Schedule::Every(\"…\")`, \
             written out where the job is declared"
                .to_string(),
            expr.span(),
        )
    };
    let syn::Expr::Call(call) = expr else {
        return Err(not_a_schedule());
    };
    let syn::Expr::Path(func) = call.func.as_ref() else {
        return Err(not_a_schedule());
    };
    let mut segments = func.path.segments.iter().rev();
    let variant = segments
        .next()
        .ok_or_else(not_a_schedule)?
        .ident
        .to_string();
    if !matches!(variant.as_str(), "Cron" | "Every")
        || segments
            .next()
            .is_some_and(|enum_| enum_.ident != "Schedule")
    {
        return Err(not_a_schedule());
    }
    let [value_arg] = call.args.iter().collect::<Vec<_>>()[..] else {
        return Err(not_a_schedule());
    };
    let Some(value) = string_lit(value_arg) else {
        return Err((
            format!("`Schedule::{variant}` takes a string literal"),
            value_arg.span(),
        ));
    };

    if variant == "Cron" {
        if let Err(msg) = crate::cron::check_expression(&value) {
            return Err((msg, value_arg.span()));
        }
        return Ok(ir::CronJobSchedule::Cron { expr: value });
    }

    let Some(ms) = parse_duration_ms(&value) else {
        return Err((
            "`Schedule::Every` takes a duration string such as \"10m\" or \"1h30m\"".to_string(),
            value_arg.span(),
        ));
    };
    // A job is scheduled to the minute.
    if ms == 0 || ms % 60_000 != 0 {
        return Err((
            "`Schedule::Every` must be a positive multiple of a minute".to_string(),
            value_arg.span(),
        ));
    }
    let minutes = ms / 60_000;
    if minutes > 24 * 60 {
        return Err((
            "`Schedule::Every` must be at most 24 hours".to_string(),
            value_arg.span(),
        ));
    }
    // That it divides the day evenly is the same in every language: see
    // `validate_cron_jobs`.
    Ok(ir::CronJobSchedule::Every {
        minutes: minutes as u32,
    })
}
