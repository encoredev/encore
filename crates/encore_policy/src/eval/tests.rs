use std::collections::BTreeMap;

use encore_lib::policypb::{self, Access, Operation, resource};

use super::*;
use crate::declare::Effect;

fn domain(id: &str, tags: &[(&str, &str)]) -> policypb::Domain {
    let mut ancestry = vec![String::new()];
    let mut at = String::new();
    for part in id.split('/').filter(|p| !p.is_empty()) {
        at = if at.is_empty() {
            part.to_string()
        } else {
            format!("{at}/{part}")
        };
        ancestry.push(at.clone());
    }
    let tags: BTreeMap<String, String> = tags
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    policypb::Domain {
        id: id.to_string(),
        name: id.rsplit('/').next().unwrap_or("").to_string(),
        parent: (!id.is_empty()).then(|| ancestry[ancestry.len() - 2].clone()),
        depth: (ancestry.len() - 1) as u32,
        ancestry,
        effective_tags: tags.clone(),
        tags,
        ..Default::default()
    }
}

fn service(name: &str, d: &policypb::Domain) -> policypb::Service {
    policypb::Service {
        name: name.to_string(),
        domain: Some(d.clone()),
        serves_traffic: true,
        ..Default::default()
    }
}

fn database(name: &str, d: &policypb::Domain, tags: &[(&str, &str)]) -> policypb::Resource {
    let tags: BTreeMap<String, String> = tags
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    policypb::Resource {
        id: format!("postgres_database:{name}"),
        kind: resource::Kind::PostgresDatabase as i32,
        name: name.to_string(),
        domain: Some(d.clone()),
        effective_tags: tags.clone(),
        tags,
        details: Some(resource::Details::PostgresDatabase(
            resource::PostgresDatabase {},
        )),
        ..Default::default()
    }
}

fn topic(name: &str, d: &policypb::Domain) -> policypb::Resource {
    policypb::Resource {
        id: format!("pubsub_topic:{name}"),
        kind: resource::Kind::PubsubTopic as i32,
        name: name.to_string(),
        domain: Some(d.clone()),
        details: Some(resource::Details::PubsubTopic(
            resource::PubSubTopic::default(),
        )),
        ..Default::default()
    }
}

fn link(
    s: &policypb::Service,
    r: &policypb::Resource,
    ops: &[Operation],
    access: Access,
) -> policypb::ResourceLink {
    policypb::ResourceLink {
        service: Some(s.clone()),
        resource: Some(r.clone()),
        operations: ops.iter().map(|o| *o as i32).collect(),
        access: access as i32,
        ..Default::default()
    }
}

/// An app: billing/payments holds a PCI ledger; reports, in no domain,
/// reads it and writes it; vault, in payments, writes it. Checkout publishes
/// to a topic that the archiver, which reads the ledger, subscribes to.
fn app() -> policypb::App {
    let root = domain("", &[]);
    let billing = domain("billing", &[]);
    let payments = domain("billing/payments", &[("data", "pci")]);
    let reports = service("reports", &root);
    let vault = service("vault", &payments);
    let checkout = service("checkout", &billing);
    let archiver = service("archiver", &billing);
    let ledger = database("ledger", &payments, &[("data", "pci")]);
    let orders = topic("orders", &billing);
    let subscription = policypb::Resource {
        id: "pubsub_subscription:orders.archive".into(),
        kind: resource::Kind::PubsubSubscription as i32,
        name: "archive".into(),
        domain: Some(billing.clone()),
        ..Default::default()
    };
    policypb::App {
        domains: [
            (String::new(), root.clone()),
            ("billing".into(), billing.clone()),
            ("billing/payments".into(), payments.clone()),
        ]
        .into(),
        services: [&reports, &vault, &checkout, &archiver]
            .into_iter()
            .map(|s| (s.name.clone(), s.clone()))
            .collect(),
        resources: [&ledger, &orders, &subscription]
            .into_iter()
            .map(|r| (r.id.clone(), r.clone()))
            .collect(),
        resource_links: vec![
            link(
                &reports,
                &ledger,
                &[Operation::PostgresRead, Operation::PostgresWrite],
                Access::Write,
            ),
            link(&vault, &ledger, &[Operation::PostgresWrite], Access::Write),
            link(&archiver, &ledger, &[Operation::PostgresRead], Access::Read),
            link(
                &checkout,
                &orders,
                &[Operation::TopicPublish],
                Access::Write,
            ),
        ],
        subscription_links: vec![policypb::SubscriptionLink {
            service: Some(archiver.clone()),
            subscription: Some(subscription),
            topic: Some(orders),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn policy(
    subjects: &[Subject],
    matches: Option<&str>,
    require: &str,
    message: Option<&str>,
) -> Policy {
    Policy {
        name: "test".into(),
        subjects: subjects.to_vec(),
        matches: matches.map(str::to_string),
        require: require.to_string(),
        effect: Effect::Deny,
        message: message.map(str::to_string),
        at: (0, 0),
        matches_at: None,
        require_at: (0, 0),
    }
}

fn run(policy: &Policy, domain: &str) -> Vec<(SubjectRef, String)> {
    let app = app();
    evaluate(&app, &[ScopedPolicy { policy, domain }])
        .into_iter()
        .map(|v| (v.subject, v.message))
        .collect()
}

fn link_services(app: &policypb::App, found: &[(SubjectRef, String)]) -> Vec<String> {
    found
        .iter()
        .map(|(s, _)| match s {
            SubjectRef::ResourceLink(i) => app.resource_links[*i]
                .service
                .as_ref()
                .unwrap()
                .name
                .clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn judges_the_subjects_it_matches() {
    let p = policy(
        &[Subject::ResourceLink],
        Some("self.resource.effective_tags.data == 'pci' && self.access >= Access.WRITE"),
        "within('billing/payments', self.service.domain)",
        Some(
            "{self.service.name} writes PCI data in {self.resource.id} ({self.access}: {self.operations})",
        ),
    );
    let found = run(&p, "");
    assert_eq!(link_services(&app(), &found), ["reports"]);
    assert_eq!(
        found[0].1,
        "reports writes PCI data in postgres_database:ledger (WRITE: POSTGRES_READ, POSTGRES_WRITE)"
    );
}

#[test]
fn compares_enums_by_name() {
    let p = policy(
        &[Subject::Resource],
        Some("self.kind == Resource.Kind.POSTGRES_DATABASE"),
        "false",
        Some("{self.name} is {self.kind}"),
    );
    let found = run(&p, "");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1, "ledger is POSTGRES_DATABASE");
}

#[test]
fn a_domain_s_policy_judges_what_is_in_it() {
    // Every link writing the ledger, but judged by billing/payments only
    // where an end of the link is in it: all of them, as the ledger is.
    let p = policy(
        &[Subject::ResourceLink],
        None,
        "self.access == Access.READ",
        None,
    );
    // Reports and vault write; the archiver only reads. Checkout's link to
    // the orders topic has no end in billing/payments.
    let links = run(&p, "billing/payments");
    assert_eq!(link_services(&app(), &links), ["reports", "vault"]);
    // Services: payments sees only vault, billing sees vault and its own.
    let s = policy(
        &[Subject::Service],
        None,
        "false",
        Some("{self.name} in {domain.id}"),
    );
    let names = |found: Vec<(SubjectRef, String)>| -> Vec<String> {
        found.into_iter().map(|(_, m)| m).collect()
    };
    assert_eq!(
        names(run(&s, "billing/payments")),
        ["vault in billing/payments"]
    );
    assert_eq!(
        names(run(&s, "billing")),
        [
            "archiver in billing",
            "checkout in billing",
            "vault in billing"
        ]
    );
    assert_eq!(run(&s, "").len(), 4);
}

#[test]
fn reaches_through_calls_and_published_topics() {
    // Checkout publishes to orders, which the archiver, a reader of the
    // ledger, subscribes to: checkout reaches the ledger.
    let p = policy(
        &[Subject::Service],
        None,
        "!reaches(self).exists(r, r.effective_tags.data == 'pci')",
        Some("{self.name} reaches PCI data"),
    );
    let found: Vec<String> = run(&p, "").into_iter().map(|(_, m)| m).collect();
    assert_eq!(
        found,
        [
            "archiver reaches PCI data",
            "checkout reaches PCI data",
            "reports reaches PCI data",
            "vault reaches PCI data"
        ]
    );
}

#[test]
fn reads_presence_durations_and_lists() {
    let mut app = app();
    let sub = app
        .resources
        .get_mut("pubsub_subscription:orders.archive")
        .unwrap();
    sub.details = Some(resource::Details::PubsubSubscription(
        resource::PubSubSubscription {
            topic: "pubsub_topic:orders".into(),
            service: "archiver".into(),
            message_retention: Some(prost_types::Duration {
                seconds: 7 * 24 * 3600,
                nanos: 0,
            }),
            max_attempts: 100,
            ..Default::default()
        },
    ));
    let p = policy(
        &[Subject::Resource],
        Some("has(self.pubsub_subscription)"),
        "self.pubsub_subscription.message_retention <= duration('72h')",
        Some("{self.name} keeps messages {self.pubsub_subscription.message_retention}"),
    );
    let found = evaluate(
        &app,
        &[ScopedPolicy {
            policy: &p,
            domain: "",
        }],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].message, "archive keeps messages 604800s");
}

#[test]
fn a_tag_a_subject_lacks_reads_as_empty() {
    // Only the ledger is tagged: every other resource reads `data` as "",
    // and `has()` still tells which have the tag.
    let p = |require: &str| policy(&[Subject::Resource], None, require, Some("{self.name}"));
    let names = |p: &Policy| -> Vec<String> { run(p, "").into_iter().map(|(_, m)| m).collect() };
    assert_eq!(names(&p("self.tags.data != 'pci'")), ["ledger"]);
    assert_eq!(
        names(&p("self.tags['data'] == 'pci'")),
        ["archive", "orders"]
    );
    assert_eq!(names(&p("!has(self.tags.data)")), ["ledger"]);
    assert_eq!(
        names(&p("self.tags.data == '' || has(self.tags.data)")),
        Vec::<String>::new()
    );
    // Not only at the top: inside a comprehension, and in a message.
    let q = policy(
        &[Subject::ResourceLink],
        Some("[self.resource].exists(r, r.effective_tags.data == 'pci')"),
        "false",
        Some("{self.resource.name} is [{self.service.tags.team}]"),
    );
    let found: Vec<String> = run(&q, "").into_iter().map(|(_, m)| m).collect();
    assert_eq!(found, ["ledger is []", "ledger is []", "ledger is []"]);
}

#[test]
fn fails_closed_when_it_cannot_decide() {
    // A service the app lacks: a map key that is not there is an error as
    // CEL runs it, for any map but tags.
    let p = policy(
        &[Subject::ResourceLink],
        None,
        "app.services['nope'].name == ''",
        None,
    );
    let found = run(&p, "");
    assert_eq!(found.len(), 4, "{found:#?}");
    assert!(found.iter().all(|(_, m)| m
        == "failed to evaluate policy: \"require\" accessed missing key `nope`; check for \
            it first with `has()` or `in`"));
}

#[test]
fn globs() {
    assert!(glob("billing/*", "billing/payments"));
    assert!(glob("*-db", "orders-db"));
    assert!(glob("a?c", "abc"));
    assert!(!glob("a?c", "abbc"));
    assert!(!glob("billing/*", "identity/users"));
    assert!(glob("*", ""));
}

/// What the checker lets an expression call, the evaluator provides.
#[test]
fn the_checker_s_functions_run() {
    let p = |require: &str| policy(&[Subject::Service], None, require, None);
    for require in [
        "size(self.name) >= 0",
        "self.name.contains('') && self.name.startsWith('') && self.name.endsWith('')",
        "self.name.matches('.*')",
        "int('1') == 1 && uint('1') == 1u && double('1') == 1.0 && string(1) == '1'",
        "bool('true') && bytes('a') == b'a'",
        "duration('1s') > duration('0s') && timestamp('2026-01-01T00:00:00Z') > timestamp('2025-01-01T00:00:00Z')",
        "dyn(1) == 1",
        "self.name.lowerAscii() == self.name.lowerAscii() && 'A'.upperAscii() == 'A'",
        "' a '.trim() == 'a' && 'ab'.replace('a', 'c') == 'cb' && 'abc'.substring(1) == 'bc'",
        "'abc'.charAt(0) == 'a' && 'abc'.indexOf('b') == 1 && 'abca'.lastIndexOf('a') == 3",
        "'a,b'.split(',').size() == 2 && ['a', 'b'].join(',') == 'a,b'",
        "within('', self.domain) && glob('*', self.name) && reaches(self).size() >= 0",
    ] {
        let policy = p(require);
        assert!(
            crate::check::check(require, &variables(&policy.subjects)).is_ok(),
            "the checker refuses {require}"
        );
        assert!(
            run(&policy, "").is_empty(),
            "{require}: {:#?}",
            run(&policy, "")
        );
    }
}

#[test]
fn names_every_subject() {
    let app = app();
    let ids: Vec<String> = all_subjects(&app)
        .iter()
        .map(|s| subject_id(&app, s))
        .collect();
    for id in [
        "domain:",
        "domain:billing/payments",
        "service:reports",
        "resource:postgres_database:ledger",
        "resource_link:reports->postgres_database:ledger",
        "subscription_link:archiver->pubsub_topic:orders",
    ] {
        assert!(ids.iter().any(|i| i == id), "{id} in {ids:#?}");
        let subject = find_subject(&app, id).expect(id);
        assert_eq!(subject_id(&app, &subject), id);
    }
    assert_eq!(find_subject(&app, "service:nope"), None);
}

#[test]
fn evaluates_one_expression() {
    let app = app();
    let got = eval_expression(
        &app,
        "self.access",
        Some("resource_link:reports->postgres_database:ledger"),
        "",
    )
    .unwrap();
    assert_eq!(got.value, serde_json::json!("WRITE"));
    assert_eq!(got.ty, "Access");
    let got = eval_expression(
        &app,
        "self.operations",
        Some("resource_link:vault->postgres_database:ledger"),
        "",
    )
    .unwrap();
    assert_eq!(got.value, serde_json::json!(["POSTGRES_WRITE"]));
    // A whole message, its enums by name.
    let got = eval_expression(&app, "self", Some("resource:postgres_database:ledger"), "").unwrap();
    assert_eq!(got.value["kind"], serde_json::json!("POSTGRES_DATABASE"));
    assert_eq!(got.value["tags"], serde_json::json!({"data": "pci"}));
    // Without a subject, `self` is no name; `domain` is the one asked for.
    let got = eval_expression(&app, "domain.id", None, "billing").unwrap();
    assert_eq!(got.value, serde_json::json!("billing"));
    let err = eval_expression(&app, "self.name", None, "").unwrap_err();
    assert!(err.contains("unknown name `self`"), "{err}");
    let err = eval_expression(&app, "self.nmae", Some("service:reports"), "").unwrap_err();
    assert!(err.contains("did you mean `name`"), "{err}");
    let err = eval_expression(&app, "true", Some("service:nope"), "").unwrap_err();
    assert!(err.contains("no subject \"service:nope\""), "{err}");
}

/// A reason, as the tests compare them: its side, path, value and source.
type Seen = (Side, String, String, Option<(EntityRef, String)>);

/// The reasons of the one violation `p` finds for `subject`.
fn reasons(p: &Policy, subject: &str) -> Vec<Seen> {
    let app = app();
    let violations = evaluate(
        &app,
        &[ScopedPolicy {
            policy: p,
            domain: "",
        }],
    );
    let found = violations
        .into_iter()
        .find(|v| subject_id(&app, &v.subject) == subject)
        .unwrap_or_else(|| panic!("no violation for {subject}"));
    found
        .reasons
        .into_iter()
        .map(|r| {
            (
                r.side,
                r.path,
                r.value,
                r.source.map(|s| (s.entity, s.field)),
            )
        })
        .collect()
}

#[test]
fn explains_why_a_subject_breaks_a_policy() {
    let p = policy(
        &[Subject::ResourceLink],
        Some("self.resource.effective_tags.data == 'pci' && self.access >= Access.WRITE"),
        "within('billing/payments', self.service.domain)",
        None,
    );
    let link = EntityRef::ResourceLink {
        service: "reports".into(),
        resource: "postgres_database:ledger".into(),
    };
    assert_eq!(
        reasons(&p, "resource_link:reports->postgres_database:ledger"),
        [
            (
                Side::Breaks,
                "self.service.domain".into(),
                "no domain".into(),
                Some((EntityRef::Service("reports".into()), "domain".into()))
            ),
            (
                Side::Applies,
                "self.resource.effective_tags.data".into(),
                "\"pci\"".into(),
                Some((
                    EntityRef::Resource("postgres_database:ledger".into()),
                    "effective_tags.data".into()
                ))
            ),
            (
                Side::Applies,
                "self.access".into(),
                "WRITE".into(),
                Some((link, "access".into()))
            ),
        ]
    );
}

#[test]
fn explains_the_elements_of_a_list_that_decided() {
    // Reports reads and writes: its write is what breaks "only reads".
    let p = policy(
        &[Subject::ResourceLink],
        None,
        "self.operations.all(op, op == Operation.POSTGRES_READ)",
        None,
    );
    assert_eq!(
        reasons(&p, "resource_link:reports->postgres_database:ledger"),
        [(
            Side::Breaks,
            "self.operations[1]".into(),
            "POSTGRES_WRITE".into(),
            Some((
                EntityRef::ResourceLink {
                    service: "reports".into(),
                    resource: "postgres_database:ledger".into()
                },
                "operations.1".into()
            ))
        )]
    );
}

#[test]
fn explains_presence_and_tags() {
    let p = policy(
        &[Subject::Service],
        None,
        "has(self.tags.team) || self.effective_tags.data == 'pci'",
        None,
    );
    assert_eq!(
        reasons(&p, "service:reports"),
        [
            (
                Side::Breaks,
                "self.tags.team".into(),
                "not set".into(),
                Some((EntityRef::Service("reports".into()), "tags.team".into()))
            ),
            (
                Side::Breaks,
                "self.effective_tags.data".into(),
                "no \"data\" tag".into(),
                Some((
                    EntityRef::Service("reports".into()),
                    "effective_tags.data".into()
                ))
            ),
        ]
    );
}

/// The violation `p` finds for `subject`: its message, and each reason's
/// side with the text its span covers.
fn written(p: &Policy, subject: &str) -> (String, Vec<(Side, String)>) {
    let app = app();
    let violations = evaluate(
        &app,
        &[ScopedPolicy {
            policy: p,
            domain: "",
        }],
    );
    let found = violations
        .into_iter()
        .find(|v| subject_id(&app, &v.subject) == subject)
        .unwrap_or_else(|| panic!("no violation for {subject}"));
    let spans = found
        .reasons
        .iter()
        .map(|r| {
            let source = match r.side {
                Side::Breaks => p.require.as_str(),
                Side::Applies => p.matches.as_deref().unwrap_or_default(),
            };
            let (start, end) = r.span.expect("a span");
            let text: String = source
                .chars()
                .skip(start as usize)
                .take((end - start) as usize)
                .collect();
            (r.side, text)
        })
        .collect();
    (found.message, spans)
}

#[test]
fn a_reason_points_at_what_reads_it() {
    let p = policy(
        &[Subject::ResourceLink],
        Some("self.resource.effective_tags['data'] == 'pci' && self . access >= Access.WRITE"),
        "within('billing/payments', self.service.domain) || self.operations.all(op, op == Operation.POSTGRES_READ)",
        None,
    );
    assert_eq!(
        written(&p, "resource_link:reports->postgres_database:ledger"),
        (
            "reports using database ledger".to_string(),
            vec![
                (Side::Breaks, "self.service.domain".to_string()),
                (Side::Breaks, "op".to_string()),
                (
                    Side::Applies,
                    "self.resource.effective_tags['data']".to_string()
                ),
                (Side::Applies, "self . access".to_string()),
            ]
        )
    );
}

#[test]
fn a_message_names_the_subject_in_words() {
    let p = policy(&[Subject::Service], None, "false", None);
    assert_eq!(written(&p, "service:reports").0, "service reports");
    let p = policy(&[Subject::Domain], None, "false", None);
    assert_eq!(written(&p, "domain:").0, "the app");
    let p = policy(&[Subject::Resource], None, "false", None);
    assert_eq!(
        written(&p, "resource:postgres_database:ledger").0,
        "database ledger"
    );
}

#[test]
fn a_resource_is_labelled_by_its_kind() {
    let root = domain("", &[]);
    let mut events = database("events", &root, &[]);
    assert_eq!(resource_label(&events), "database events");
    events.id = "clickhouse_database:events".into();
    events.kind = resource::Kind::ClickhouseDatabase as i32;
    events.details = Some(resource::Details::ClickhouseDatabase(
        resource::ClickHouseDatabase {},
    ));
    assert_eq!(resource_label(&events), "ClickHouse database events");
}

#[test]
fn endpoint_policies_read_tags_and_effective_tags() {
    let mut a = app();
    let vault = a.services["vault"].clone();
    a.endpoints.push(policypb::Endpoint {
        service: Some(vault),
        name: "Export".into(),
        protocol: policypb::endpoint::Protocol::Framework as i32,
        methods: vec!["GET".into()],
        path: "/export".into(),
        gateways: vec!["api".into()],
        tags: BTreeMap::from([("access".into(), "admin".into())]),
        effective_tags: BTreeMap::from([
            ("data".into(), "pci".into()),
            ("access".into(), "admin".into()),
        ]),
        ..Default::default()
    });
    let p = policy(
        &[Subject::Endpoint],
        Some("self.effective_tags.data == 'pci' && self.tags.access == 'admin'"),
        "size(self.gateways) == 0",
        None,
    );
    let vs = evaluate(
        &a,
        &[ScopedPolicy {
            policy: &p,
            domain: "",
        }],
    );
    assert_eq!(vs.len(), 1);
    assert_eq!(subject_id(&a, &vs[0].subject), "endpoint:vault.Export");
}
