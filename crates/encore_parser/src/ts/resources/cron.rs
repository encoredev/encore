#![allow(non_snake_case)]

//! `new CronJob("name", { path: "/…", every: "1h" | schedule: "…" })`, and
//! optionally `runIn: { local: true }`.
//!
//! The path is requested of the service that declares the job, which is
//! resolved during metadata assembly.

use encore_litparser::{Sp, Span, ast};
use encore_litparser_derive::LitParser;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{NamedClassResource, TrackedNames, iter_references};

use super::{EncError, Sink, ToEncErr, cont, written_tags};

#[derive(LitParser)]
struct DecodedCronJobConfig<'a> {
    path: Sp<String>,
    title: Option<String>,
    every: Option<Sp<std::time::Duration>>,
    schedule: Option<Sp<String>>,
    tags: Option<&'a ast::Expression<'a>>,
    runIn: Option<DecodedRunIn>,
}

/// `runIn`: the kinds of environment the job is scheduled in.
#[derive(LitParser)]
struct DecodedRunIn {
    local: Option<bool>,
}

pub(super) fn run_cron_jobs(sink: &mut Sink) {
    let names = TrackedNames::new(&[("@encore.dev/sdk/cron", "CronJob")]);
    for r in iter_references::<NamedClassResource<DecodedCronJobConfig>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        if !r.config.path.starts_with('/') {
            sink.err(r.config.path.span().enc_err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a cron job's path must start with `/`: \"/{}\"",
                    *r.config.path
                ),
            ));
            continue;
        }
        let schedule = cont!(sink, cron_schedule(&r.config, r.expr.span));
        let tags = cont!(sink, written_tags(r.config.tags));
        sink.push(
            ResourceKind::CronJob,
            r.resource_name.clone(),
            &r.bind_name,
            r.expr.span,
            Resource::CronJob(ir::CronJob {
                tags,
                name: r.resource_name.take(),
                title: r.config.title,
                path: r.config.path.take(),
                // Resolved during metadata assembly, where the file path is known.
                service_name: None,
                schedule,
                run_in: ir::CronRunIn {
                    local: r.config.runIn.as_ref().and_then(|run_in| run_in.local),
                },
            }),
        );
    }
}

fn cron_schedule(
    config: &DecodedCronJobConfig<'_>,
    def_span: Span,
) -> Result<ir::CronJobSchedule, EncError> {
    let err = |span: Span, msg: &str| span.enc_err(ErrorCode::InvalidCronSchedule, msg);
    match (&config.every, &config.schedule) {
        (None, Some(schedule)) => {
            if let Err(msg) = crate::cron::check_expression(schedule.as_str()) {
                return Err(err(schedule.span(), &msg));
            }
            Ok(ir::CronJobSchedule::Cron {
                expr: schedule.as_str().to_string(),
            })
        }
        (Some(every), None) => {
            let secs = every.as_secs();
            if every.subsec_nanos() != 0 || secs % 60 != 0 {
                return Err(err(
                    every.span(),
                    "`every` must be a multiple of 60 seconds",
                ));
            }
            let mins = secs / 60;
            if mins > (24 * 60) {
                return Err(err(every.span(), "`every` must be at most 24 hours"));
            }
            Ok(ir::CronJobSchedule::Every {
                minutes: mins as u32,
            })
        }
        (None, None) => Err(err(
            def_span,
            "expected either `every` or `schedule` to be set",
        )),
        (Some(_), Some(_)) => Err(err(
            def_span,
            "expected either `every` or `schedule` to be set, not both",
        )),
    }
}
