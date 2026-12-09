//! Where the fields of the policy model come from: for each part of the app
//! and each field of it, the code or config that decides its value. A
//! violation's reasons (see `encore_policy::eval::Reason`) name fields;
//! these are where to point for them.

use std::collections::HashMap;

use encore_lib::policypb;
use encore_policy::eval::{EntityRef, SubjectRef};

use crate::db::Db;
use crate::ir::{ServiceRefRecord, SourceRange, UsageRecord};
use crate::policy::{Model, location_range};
use crate::queries::Workspace;

/// One place a field's value comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub range: SourceRange,
    /// What is there: "reports writes ledger here", "sets tag `data` to
    /// \"pci\"".
    pub label: String,
    /// Whether it is a use in code (a call, a query), rather than a
    /// declaration: the more specific place to point at.
    pub site: bool,
}

/// Each field's origins, by the part of the app and the field.
#[derive(Debug, Default)]
pub struct Sources {
    map: HashMap<(EntityRef, String), Vec<Origin>>,
}

impl Sources {
    fn add(
        &mut self,
        entity: &EntityRef,
        field: &str,
        range: Option<SourceRange>,
        label: impl Into<String>,
        site: bool,
    ) {
        if let Some(range) = range {
            self.map
                .entry((entity.clone(), field.to_string()))
                .or_default()
                .push(Origin {
                    range,
                    label: label.into(),
                    site,
                });
        }
    }

    /// Where `field` of `entity` comes from: its own origins, else those of
    /// the nearest field it is in, else those of the whole part.
    pub fn lookup(&self, entity: &EntityRef, field: &str) -> &[Origin] {
        let mut field = field;
        loop {
            if let Some(origins) = self.map.get(&(entity.clone(), field.to_string())) {
                return origins;
            }
            if field.is_empty() {
                return &[];
            }
            field = field.rsplit_once('.').map_or("", |(head, _)| head);
        }
    }
}

/// One use of a resource by a service: where it is, and its operations, by
/// number.
type Use = (Option<SourceRange>, Vec<i32>);

/// The origins of `model`'s fields.
pub fn sources(
    db: &dyn Db,
    ws: Workspace,
    model: &Model,
    metadata: &crate::AppMetadata,
    usage_records: &[UsageRecord],
    service_refs: &[ServiceRefRecord],
) -> Sources {
    let app = &model.app;
    let anchor = |s: SubjectRef| model.anchors.get(&s).copied().flatten();
    let files = crate::queries::files_by_id(db, ws);
    // In a config file, the value of a key in it, rather than all of it.
    let config_value = |range: Option<SourceRange>, keys: &[&str]| {
        let range = range?;
        Some(narrow(db, files, range, keys).unwrap_or(range))
    };
    let mut out = Sources::default();

    // Where a tag of a part of the app comes from: its own declaration, or
    // the domain around it that sets it.
    let domain_range = |id: &str| anchor(SubjectRef::Domain(id.to_string()));
    let tags = |out: &mut Sources,
                entity: &EntityRef,
                own: &std::collections::BTreeMap<String, String>,
                own_range: Option<SourceRange>,
                effective: &std::collections::BTreeMap<String, String>,
                domain: Option<&policypb::Domain>| {
        let sets = |key: &str, value: &str| format!("sets tag `{key}` to {value:?}");
        for (key, value) in own {
            out.add(
                entity,
                &format!("tags.{key}"),
                config_value(own_range, &["tags", key]),
                sets(key, value),
                false,
            );
        }
        for (key, value) in effective {
            let field = format!("effective_tags.{key}");
            if own.contains_key(key) {
                out.add(
                    entity,
                    &field,
                    config_value(own_range, &["tags", key]),
                    sets(key, value),
                    false,
                );
                continue;
            }
            let ancestry = domain.map(|d| d.ancestry.clone()).unwrap_or_default();
            if let Some(from) = ancestry.iter().rev().find(|id| {
                app.domains
                    .get(*id)
                    .is_some_and(|d| d.tags.contains_key(key))
            }) {
                out.add(
                    entity,
                    &field,
                    config_value(domain_range(from), &["tags", key]),
                    format!("domain {from} {}", sets(key, value)),
                    false,
                );
            }
        }
    };
    let membership = |name: &str, domain: Option<&policypb::Domain>| match domain {
        Some(d) if !d.id.is_empty() => format!("{name} is in domain {}", d.id),
        _ => format!("{name} is in no domain"),
    };

    for (id, d) in &app.domains {
        let entity = EntityRef::Domain(id.clone());
        let range = domain_range(id);
        let label = if id.is_empty() {
            "the app is declared here".to_string()
        } else {
            format!("domain {id} is declared here")
        };
        out.add(&entity, "", config_value(range, &["name"]), label, false);
        tags(
            &mut out,
            &entity,
            &d.tags,
            range,
            &d.effective_tags,
            Some(d),
        );
    }
    for (name, s) in &app.services {
        let entity = EntityRef::Service(name.clone());
        let range = anchor(SubjectRef::Service(name.clone()));
        out.add(
            &entity,
            "",
            config_value(range, &["name"]),
            format!("service {name} is declared here"),
            false,
        );
        out.add(
            &entity,
            "domain",
            config_value(range, &["name"]),
            membership(name, s.domain.as_ref()),
            false,
        );
        tags(
            &mut out,
            &entity,
            &s.tags,
            range,
            &s.effective_tags,
            s.domain.as_ref(),
        );
    }
    for (name, f) in &app.frontends {
        let entity = EntityRef::Frontend(name.clone());
        let range = anchor(SubjectRef::Frontend(name.clone()));
        out.add(
            &entity,
            "",
            config_value(range, &["name"]),
            format!("frontend {name} is declared here"),
            false,
        );
        out.add(
            &entity,
            "domain",
            config_value(range, &["name"]),
            membership(name, f.domain.as_ref()),
            false,
        );
        tags(
            &mut out,
            &entity,
            &f.tags,
            range,
            &f.effective_tags,
            f.domain.as_ref(),
        );
    }
    for (name, g) in &app.gateways {
        let entity = EntityRef::Gateway(name.clone());
        let range = anchor(SubjectRef::Gateway(name.clone()));
        out.add(
            &entity,
            "",
            config_value(range, &["name"]),
            format!("gateway {name} is declared here"),
            false,
        );
        out.add(
            &entity,
            "domain",
            config_value(range, &["name"]),
            membership(name, g.domain.as_ref()),
            false,
        );
        tags(
            &mut out,
            &entity,
            &g.tags,
            range,
            &g.effective_tags,
            g.domain.as_ref(),
        );
    }
    for (id, r) in &app.resources {
        let entity = EntityRef::Resource(id.clone());
        let range = anchor(SubjectRef::Resource(id.clone()));
        let label = encore_policy::eval::resource_label(r);
        out.add(
            &entity,
            "",
            range,
            format!("{label} is declared here"),
            false,
        );
        out.add(
            &entity,
            "domain",
            range,
            membership(&label, r.domain.as_ref()),
            false,
        );
        tags(
            &mut out,
            &entity,
            &r.tags,
            range,
            &r.effective_tags,
            r.domain.as_ref(),
        );
    }
    for (i, e) in app.endpoints.iter().enumerate() {
        let service = e
            .service
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let entity = EntityRef::Endpoint {
            service,
            name: e.name.clone(),
        };
        let range = anchor(SubjectRef::Endpoint(i));
        out.add(
            &entity,
            "",
            range,
            format!("endpoint {} is declared here", e.name),
            false,
        );
    }

    // A link's uses, each with its operations: where each operation, and the
    // access they add up to, comes from.
    let mut uses: HashMap<(String, String), Vec<Use>> = HashMap::new();
    for record in usage_records {
        let Some(id) = crate::policy::resource_id(&record.resource, &record.service, metadata)
        else {
            continue;
        };
        let ops = record
            .operations
            .iter()
            .map(|o| crate::policy::operation(*o) as i32)
            .collect();
        uses.entry((record.service.clone(), id))
            .or_default()
            .push((location_range(db, ws, &record.location), ops));
    }
    for link in &app.resource_links {
        let (Some(service), Some(resource)) = (&link.service, &link.resource) else {
            continue;
        };
        let entity = EntityRef::ResourceLink {
            service: service.name.clone(),
            resource: resource.id.clone(),
        };
        let records = uses
            .get(&(service.name.clone(), resource.id.clone()))
            .cloned()
            .unwrap_or_default();
        let uses_it = format!("{} uses {} here", service.name, resource.name);
        for (i, (range, _)) in records.iter().enumerate() {
            out.add(&entity, "", *range, uses_it.clone(), true);
            out.add(&entity, "operations", *range, uses_it.clone(), true);
            out.add(
                &entity,
                &format!("locations.{i}"),
                *range,
                uses_it.clone(),
                true,
            );
        }
        for (range, ops) in &records {
            let access = ops
                .iter()
                .map(|o| crate::policy::access(*o))
                .max()
                .unwrap_or(policypb::Access::Unspecified);
            if access as i32 == link.access {
                let verb = match access {
                    policypb::Access::Admin => "administers",
                    policypb::Access::Write => "writes",
                    _ => "reads",
                };
                let label = format!("{} {verb} {} here", service.name, resource.name);
                out.add(&entity, "access", *range, label, true);
            }
        }
        for (index, op) in link.operations.iter().enumerate() {
            let name = policypb::Operation::try_from(*op)
                .map(|o| o.as_str_name().to_string())
                .unwrap_or_default();
            for (range, ops) in &records {
                if ops.contains(op) {
                    out.add(
                        &entity,
                        &format!("operations.{index}"),
                        *range,
                        format!("{name} on {} here", resource.name),
                        true,
                    );
                }
            }
        }
    }
    for link in &app.service_links {
        let (Some(caller), Some(callee)) = (&link.caller, &link.callee) else {
            continue;
        };
        let entity = EntityRef::ServiceLink {
            caller: caller.name.clone(),
            callee: callee.name.clone(),
        };
        for r in service_refs.iter().filter(|r| {
            r.kind == crate::ir::ComponentKind::Service
                && r.service == caller.name
                && r.target == callee.name
        }) {
            let range = location_range(db, ws, &r.location);
            let label = format!("{} calls {} here", caller.name, callee.name);
            out.add(&entity, "", range, label.clone(), true);
            out.add(&entity, "locations", range, label, true);
        }
    }
    for link in &app.subscription_links {
        let (Some(service), Some(sub), Some(topic)) =
            (&link.service, &link.subscription, &link.topic)
        else {
            continue;
        };
        let entity = EntityRef::SubscriptionLink {
            service: service.name.clone(),
            topic: topic.id.clone(),
        };
        let range = anchor(SubjectRef::Resource(sub.id.clone()));
        out.add(
            &entity,
            "",
            range,
            format!("{} subscribes to {} here", service.name, topic.name),
            true,
        );
    }
    for (i, link) in app.exposure_links.iter().enumerate() {
        let (Some(gateway), Some(endpoint)) = (&link.gateway, &link.endpoint) else {
            continue;
        };
        let entity = EntityRef::ExposureLink {
            gateway: gateway.name.clone(),
            service: endpoint
                .service
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            endpoint: endpoint.name.clone(),
        };
        let range = anchor(SubjectRef::ExposureLink(i));
        out.add(
            &entity,
            "",
            range,
            format!("exposed on gateway {} here", gateway.name),
            true,
        );
    }
    out
}

/// Where the value at `keys` (a key, then a key in its value, and so on) is
/// written in `range`, when that is a JSON object in a config file. `None`
/// for anything else, or a key it lacks.
pub(crate) fn narrow(
    db: &dyn Db,
    files: &std::collections::BTreeMap<u32, crate::queries::SourceFile>,
    range: SourceRange,
    keys: &[&str],
) -> Option<SourceRange> {
    let text = files.get(&range.file_id)?.text(db);
    let (mut lo, mut hi) = (range.lo, range.hi);
    for key in keys {
        let object = text.get(lo as usize..hi as usize)?;
        let (start, end) = crate::service::value_range(object, key)?;
        (lo, hi) = (lo + start, lo + end);
    }
    Some(SourceRange::new(range.file_id, lo, hi))
}
