//! `cron.Job("name", path="/…", title=..., every="24h" | schedule="...")`,
//! and optionally `run_in={"local": True}`.
//!
//! `every` is a duration string (`"24h"`). The path is requested of the
//! service that declares the job, which is resolved during metadata assembly.

use ruff_python_ast::Expr;
use ruff_text_size::{Ranged, TextRange};

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::litparse::{Kwargs, parse_duration_ms};
use crate::py::parseutil::{TrackedCtors, string_lit};

use super::Sink;

pub(super) fn run_cron_jobs(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.cron.Job"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "cron jobs must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Job requires a job name",
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "cron job name must be a string literal",
                name_arg.range(),
            );
            continue;
        };

        let Some(cfg) = sink.options(
            &r,
            1,
            &["path", "title", "every", "schedule", "tags", "run_in"],
        ) else {
            continue;
        };
        let Some(tags) = sink.tags(cfg.get("tags")) else {
            continue;
        };
        let title = match cfg.optional("title") {
            None => None,
            Some(expr) => {
                let Some(title) = string_lit(expr) else {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "title must be a string literal or None",
                        expr.range(),
                    );
                    continue;
                };
                Some(title)
            }
        };
        let Some(path) = cron_path(sink, &cfg, r.call.range()) else {
            continue;
        };

        let Some(schedule) = cron_schedule(sink, &cfg, r.call.range()) else {
            continue;
        };
        let run_in = match cron_run_in(cfg.get("run_in")) {
            Ok(run_in) => run_in,
            Err((message, range)) => {
                sink.err(ErrorCode::InvalidConfig, message, range);
                continue;
            }
        };

        sink.push(
            ResourceKind::CronJob,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
            Resource::CronJob(ir::CronJob {
                tags,
                name,
                title,
                path,
                // Resolved during metadata assembly, where the file path is known.
                service_name: None,
                schedule,
                run_in,
            }),
        );
    }
}

/// Reads a job's `path`: a string literal starting with `/`. Emits a diagnostic
/// (and returns `None`) when it is missing or malformed.
fn cron_path(sink: &mut Sink, cfg: &Kwargs, call: TextRange) -> Option<String> {
    let Some(node) = cfg.get("path") else {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            "a cron job must set `path`, the path it requests of its service, \
             as in `path=\"/internal/cleanup\"`",
            call,
        );
        return None;
    };
    let Some(path) = string_lit(node) else {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            "a cron job's `path` must be a string literal",
            node.range(),
        );
        return None;
    };
    if !path.starts_with('/') {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            format!("a cron job's path must start with `/`: \"/{path}\""),
            node.range(),
        );
        return None;
    }
    Some(path)
}

/// Reads a job's `run_in`: a dict literal, `{"local": True}`, each value
/// `True` or `False`. Absent or `None`, the defaults. What is wrong, and
/// where, otherwise.
fn cron_run_in(value: Option<&Expr>) -> Result<ir::CronRunIn, (String, TextRange)> {
    const WRITTEN: &str = "`run_in` must be a dict literal, as in `run_in={\"local\": True}`";
    let mut fields: Vec<(String, &Expr, TextRange)> = Vec::new();
    match value {
        None | Some(Expr::NoneLiteral(_)) => return Ok(ir::CronRunIn::default()),
        Some(Expr::Dict(dict)) => {
            for item in &dict.items {
                // `**other` has no key.
                let Some(key_expr) = &item.key else {
                    return Err((WRITTEN.to_string(), item.value.range()));
                };
                let Some(key) = string_lit(key_expr) else {
                    return Err((WRITTEN.to_string(), key_expr.range()));
                };
                fields.push((key, &item.value, key_expr.range()));
            }
        }
        Some(other) => return Err((WRITTEN.to_string(), other.range())),
    }
    let mut run_in = ir::CronRunIn::default();
    for (key, value, range) in fields {
        let Expr::BooleanLiteral(flag) = value else {
            return Err((
                format!("`run_in`'s {key:?} must be `True` or `False`"),
                value.range(),
            ));
        };
        match key.as_str() {
            "local" if run_in.local.is_some() => {
                return Err(("`run_in` sets \"local\" twice".to_string(), range));
            }
            "local" => run_in.local = Some(flag.value),
            _ => {
                return Err((
                    format!("`run_in` has no {key:?}: it takes \"local\""),
                    range,
                ));
            }
        }
    }
    Ok(run_in)
}

/// Resolve the `every`/`schedule` pair into a [`ir::CronJobSchedule`], emitting a
/// diagnostic (and returning `None`) on a malformed or missing/duplicated schedule.
/// Mirrors the Rust `cron_schedule`.
fn cron_schedule(
    sink: &mut Sink,
    cfg: &Kwargs,
    call_range: TextRange,
) -> Option<ir::CronJobSchedule> {
    let every = cfg.optional("every");
    let schedule = cfg.optional("schedule");

    match (every, schedule) {
        (None, Some(schedule_node)) => {
            let Some(expr) = string_lit(schedule_node) else {
                sink.err(
                    ErrorCode::InvalidConfig,
                    "`schedule` must be a string literal",
                    schedule_node.range(),
                );
                return None;
            };
            if let Err(msg) = crate::cron::check_expression(&expr) {
                sink.err(ErrorCode::InvalidCronSchedule, &msg, schedule_node.range());
                return None;
            }
            Some(ir::CronJobSchedule::Cron { expr })
        }
        (Some(every_node), None) => {
            let Some(ms) = string_lit(every_node)
                .as_deref()
                .and_then(parse_duration_ms)
            else {
                sink.err(
                    ErrorCode::InvalidCronSchedule,
                    "`every` must be a duration string such as \"10m\" or \"24h\"",
                    every_node.range(),
                );
                return None;
            };
            if ms == 0 || ms % 60_000 != 0 {
                sink.err(
                    ErrorCode::InvalidCronSchedule,
                    "`every` must be a positive multiple of 60 seconds",
                    every_node.range(),
                );
                return None;
            }
            let minutes = ms / 60_000;
            if minutes > 24 * 60 {
                sink.err(
                    ErrorCode::InvalidCronSchedule,
                    "`every` must be at most 24 hours",
                    every_node.range(),
                );
                return None;
            }
            Some(ir::CronJobSchedule::Every {
                minutes: minutes as u32,
            })
        }
        (None, None) => {
            sink.err(
                ErrorCode::InvalidCronSchedule,
                "expected either `every` or `schedule` to be set",
                call_range,
            );
            None
        }
        (Some(_), Some(_)) => {
            sink.err(
                ErrorCode::InvalidCronSchedule,
                "expected either `every` or `schedule` to be set, not both",
                call_range,
            );
            None
        }
    }
}
