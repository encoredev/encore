//! `cron.NewJob("name", cron.JobConfig{ Path: "/…", Schedule: … | Every: … })`,
//! and optionally `RunIn: cron.RunIn{Local: true}`.
//!
//! The path is requested of the service that declares the job, which is
//! resolved during metadata assembly.

use encore_goparser::flat::ExprId;

use crate::go::ids::Spanned;

use crate::go::litparse::{ConfigLit, cron_seconds};
use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind};

use super::{Sink, config_tags};

pub(super) fn run_cron_jobs(sink: &mut Sink) {
    let funcs: &[&str] = &["NewJob"];
    let entries = [("sdk.encore.dev/v2/cron", funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "cron jobs must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let [name_arg, cfg_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "cron.NewJob requires a job name and a config object",
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "cron job name must be a string literal",
                name_arg,
            );
            continue;
        };

        let Some(cfg) = sink.config_literal(
            *cfg_arg,
            "cron.JobConfig",
            &["Title", "Path", "Every", "Schedule", "Tags", "RunIn"],
        ) else {
            continue;
        };
        let title = match cfg.string("Title") {
            Ok(title) => title,
            Err(node) => {
                sink.err(
                    ErrorCode::InvalidFieldValue,
                    "Title must be a string literal",
                    &node,
                );
                continue;
            }
        };
        let Some(path) = cron_path(sink, &cfg, &r.call) else {
            continue;
        };

        let Some(schedule) = cron_schedule(sink, &cfg, &r.call) else {
            continue;
        };
        let tags = config_tags(sink, Some(&cfg));
        let Some(run_in) = cron_run_in(sink, &cfg) else {
            continue;
        };

        sink.push(
            ResourceKind::CronJob,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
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

/// Reads a job's `Path`: a string literal starting with `/`. Emits a diagnostic
/// (and returns `None`) when it is missing or malformed.
fn cron_path(sink: &mut Sink, cfg: &ConfigLit, call: &dyn Spanned) -> Option<String> {
    let Some(node) = cfg.get("Path") else {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            "a cron job must set `Path`, the path it requests of its service, \
             as in `Path: \"/internal/cleanup\"`",
            call,
        );
        return None;
    };
    let Some(path) = string_lit(sink.file, node) else {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            "a cron job's `Path` must be a string literal",
            &node,
        );
        return None;
    };
    if !path.starts_with('/') {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            format!("a cron job's path must start with `/`: \"/{path}\""),
            &node,
        );
        return None;
    }
    Some(path)
}

/// Reads a job's `RunIn`: a `cron.RunIn{…}` literal whose fields are
/// `true` or `false`. Emits a diagnostic (and returns `None`) when it is
/// something else.
fn cron_run_in(sink: &mut Sink, cfg: &ConfigLit) -> Option<ir::CronRunIn> {
    let Some(node) = cfg.get("RunIn") else {
        return Some(ir::CronRunIn::default());
    };
    let Some(mut run_in) = ConfigLit::from_expr(sink.file, node) else {
        sink.err(
            ErrorCode::InvalidConfig,
            "a cron job's `RunIn` must be a literal, as in `RunIn: cron.RunIn{Local: true}`",
            &node,
        );
        return None;
    };
    if let Some(extra) = run_in.name_unkeyed(&["Local"]).first() {
        sink.err(ErrorCode::InvalidConfig, "cron.RunIn has 1 field", extra);
        return None;
    }
    let local = match run_in.get("Local") {
        None => None,
        Some(node) => match run_in.bool("Local") {
            Some(local) => Some(local),
            None => {
                sink.err(
                    ErrorCode::InvalidConfig,
                    "`RunIn.Local` must be `true` or `false`",
                    &node,
                );
                return None;
            }
        },
    };
    Some(ir::CronRunIn { local })
}

/// Resolve the `Every`/`Schedule` pair into a [`ir::CronJobSchedule`], emitting a
/// diagnostic (and returning `None`) on a malformed or missing/duplicated
/// schedule. Mirrors the TypeScript `cron_schedule`, but reads Go values.
fn cron_schedule(
    sink: &mut Sink,
    cfg: &ConfigLit,
    call: &dyn Spanned,
) -> Option<ir::CronJobSchedule> {
    let every = cfg.get("Every");
    let schedule = cfg.get("Schedule");

    match (every, schedule) {
        (None, Some(schedule_node)) => {
            let expr = sink_string_or_err(sink, schedule_node)?;
            if let Err(msg) = crate::cron::check_expression(&expr) {
                sink.err(ErrorCode::InvalidCronSchedule, &msg, &schedule_node);
                return None;
            }
            Some(ir::CronJobSchedule::Cron { expr })
        }
        (Some(every_node), None) => {
            let Some(secs) = cron_seconds(sink.file, every_node, sink.resolver) else {
                sink.err(
                    ErrorCode::InvalidCronSchedule,
                    "`Every` must be a constant duration such as `10 * cron.Minute`",
                    &every_node,
                );
                return None;
            };
            if secs < 0 || secs % 60 != 0 {
                sink.err(
                    ErrorCode::InvalidCronSchedule,
                    "`Every` must be a positive multiple of 60 seconds",
                    &every_node,
                );
                return None;
            }
            let minutes = secs / 60;
            if minutes > 24 * 60 {
                sink.err(
                    ErrorCode::InvalidCronSchedule,
                    "`Every` must be at most 24 hours",
                    &every_node,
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
                "expected either `Every` or `Schedule` to be set",
                call,
            );
            None
        }
        (Some(_), Some(_)) => {
            sink.err(
                ErrorCode::InvalidCronSchedule,
                "expected either `Every` or `Schedule` to be set, not both",
                call,
            );
            None
        }
    }
}

/// Decode a string-literal node, emitting an `InvalidConfig` diagnostic if it
/// isn't one.
fn sink_string_or_err(sink: &mut Sink, node: ExprId) -> Option<String> {
    match string_lit(sink.file, node) {
        Some(s) => Some(s),
        None => {
            sink.err(
                ErrorCode::InvalidConfig,
                "`Schedule` must be a string literal",
                &node,
            );
            None
        }
    }
}
