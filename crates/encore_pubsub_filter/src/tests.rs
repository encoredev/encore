use std::collections::HashMap;

use cel::common::ast::{CallExpr, Expr as Cel, LiteralValue};
use cel::common::types::CelString;
use cel::parser::Expression;
use serde_json::{Value, json};

use crate::{Condition, Expr, Filter, Test};

fn parse(source: &str) -> Filter {
    Filter::parse(source).unwrap_or_else(|err| panic!("{source}: {err}"))
}

fn error(source: &str) -> String {
    match Filter::parse(source) {
        Ok(filter) => panic!("{source} parsed: {:?}", filter.expr()),
        Err(err) => err.to_string(),
    }
}

fn test(attribute: &str, condition: Condition, negated: bool) -> Expr {
    Expr::Test(Test {
        attribute: attribute.into(),
        condition,
        negated,
    })
}

fn is(values: &[&str]) -> Condition {
    Condition::In(values.iter().map(|v| v.to_string()).collect())
}

#[test]
fn a_filter_reads_as_its_tests_with_negations_pushed_down() {
    assert_eq!(
        parse(r#"attrs.region == "eu""#).expr(),
        &test("region", is(&["eu"]), false)
    );
    assert_eq!(
        parse(r#"attrs["iana.org-x"] != 'v'"#).expr(),
        &test("iana.org-x", is(&["v"]), true)
    );
    assert_eq!(
        parse(r#"!(attrs.a in ["x", "y", "x"] || "b" in attrs)"#).expr(),
        &Expr::AllOf(vec![
            test("a", is(&["x", "y"]), true),
            test("b", Condition::Present, true),
        ])
    );
    assert_eq!(
        parse(r#"attrs.a == "x" && (attrs.b == "y" && attrs.c.startsWith("z"))"#).expr(),
        &Expr::AllOf(vec![
            test("a", is(&["x"]), false),
            test("b", is(&["y"]), false),
            test("c", Condition::HasPrefix("z".into()), false),
        ])
    );
    assert_eq!(
        parse(r#"!!(attrs.a == "x") || !(!(!has(attrs.b)))"#).expr(),
        &Expr::AnyOf(vec![
            test("a", is(&["x"]), false),
            test("b", Condition::Present, true),
        ])
    );
    // A value can be written first, and in single quotes.
    assert_eq!(
        parse(r#"'eu' == attrs.region"#).expr(),
        &test("region", is(&["eu"]), false)
    );
    // `!` binds tighter than `==`, but a method call tighter still.
    assert_eq!(
        parse(r#"!attrs.k.startsWith("p")"#).expr(),
        &test("k", Condition::HasPrefix("p".into()), true)
    );
}

#[test]
fn a_filter_shows_as_cel() {
    let shown = |s: &str| parse(s).expr().to_string();
    assert_eq!(
        shown(r#"attrs.region in ["eu", "us"] && !attrs.kind.startsWith("test-")"#),
        r#"attrs.region in ["eu", "us"] && !attrs.kind.startsWith("test-")"#
    );
    assert_eq!(
        shown(r#"!(attrs["a.b"] in ["x", "y"]) || !("c.d" in attrs) && has(attrs.e)"#),
        r#"!(attrs["a.b"] in ["x", "y"]) || (!("c.d" in attrs) && has(attrs.e))"#
    );
    // A name CEL reserves is not written after `attrs.`.
    assert_eq!(shown(r#"attrs["in"] != "x""#), r#"attrs["in"] != "x""#);
    assert_eq!(shown(r#""as" in attrs"#), r#""as" in attrs"#);
}

#[test]
fn a_filter_written_in_expr_is_shown_in_cel() {
    let err = error(r#"attrs.region in ["eu", "us"] and not (attrs.kind startsWith "test-")"#);
    assert!(
        err.contains(
            r#"not in expr: write `attrs.region in ["eu", "us"] && !attrs.kind.startsWith("test-")`"#
        ),
        "{err}"
    );
    let err = error(r#""k" not in attrs or attrs.j not in ["a", "b"]"#);
    assert!(
        err.contains(r#"write `!has(attrs.k) || !(attrs.j in ["a", "b"])`"#),
        "{err}"
    );
}

#[test]
fn and_binds_tighter_than_or() {
    assert_eq!(
        parse(r#"attrs.a == "x" || attrs.b == "y" && attrs.c == "z""#).expr(),
        &Expr::AnyOf(vec![
            test("a", is(&["x"]), false),
            Expr::AllOf(vec![
                test("b", is(&["y"]), false),
                test("c", is(&["z"]), false),
            ]),
        ])
    );
}

#[test]
fn gcp_takes_the_tree_with_parentheses_where_and_and_or_mix() {
    let gcp = |s: &str| parse(s).gcp();
    assert_eq!(
        gcp(r#"attrs.region == "eu""#),
        r#"attributes.region = "eu""#
    );
    assert_eq!(
        gcp(r#"attrs.region != "eu""#),
        r#"attributes.region != "eu""#
    );
    assert_eq!(gcp(r#"has(attrs.region)"#), "attributes:region");
    assert_eq!(gcp(r#"!("a.b" in attrs)"#), r#"NOT attributes:"a.b""#);
    assert_eq!(
        gcp(r#"!attrs.k.startsWith("p")"#),
        r#"NOT hasPrefix(attributes.k, "p")"#
    );
    assert_eq!(
        gcp(r#"attrs.k in ["a", "b"] && !(attrs.j in ["c", "d"])"#),
        r#"(attributes.k = "a" OR attributes.k = "b") AND attributes.j != "c" AND attributes.j != "d""#
    );
    assert_eq!(
        gcp(r#"!(attrs.k in ["a", "b"]) || (attrs.j == "c" && attrs.m == "d")"#),
        r#"(attributes.k != "a" AND attributes.k != "b") OR (attributes.j = "c" AND attributes.m = "d")"#
    );
}

#[test]
fn sns_takes_each_alternative_as_a_policy_of_its_own() {
    let sns = |s: &str| parse(s).sns().unwrap();

    let p = sns(r#"attrs.region in ["eu", "us"] && attrs.kind != "test""#);
    assert_eq!(
        p.policy,
        json!({
            "region": ["eu", "us"],
            "kind": [{"anything-but": ["test"]}, {"exists": false}],
        })
    );
    assert_eq!((p.combinations, p.keys), (4, 2));

    // Where it must also be present, a negated test needs no `exists`.
    let p = sns(r#"has(attrs.kind) && !attrs.kind.startsWith("test-")"#);
    assert_eq!(
        p.policy,
        json!({ "kind": [{"anything-but": {"prefix": "test-"}}] })
    );
    assert_eq!(p.combinations, 1);

    let p = sns(r#"(attrs.a == "x" || attrs.b == "y") && !has(attrs.c)"#);
    assert_eq!(
        p.policy,
        json!({ "$or": [
            { "a": ["x"], "c": [{"exists": false}] },
            { "b": ["y"], "c": [{"exists": false}] },
        ]})
    );
    assert_eq!((p.combinations, p.keys), (2, 3));

    // A negated test of an attribute that must be absent holds.
    let p = sns(r#"!has(attrs.k) && attrs.k != "v""#);
    assert_eq!(p.policy, json!({ "k": [{"exists": false}] }));
}

#[test]
fn a_filter_that_does_not_parse_says_where() {
    let cases = [
        ("", "the filter is empty"),
        (
            r#"attrs.a = "x""#,
            "the filter does not parse: Syntax error: token recognition error at: '= ', at column 9",
        ),
        (
            r#"attrs.a == "x"#,
            "the filter does not parse: Syntax error: token recognition error at: '\"x', at column 12",
        ),
        (r#"attrs.a == 42"#, "write a number in quotes"),
        (r#"attrs.a == true"#, "write `true` or `false` in quotes"),
        (r#"attrs.a == b"x""#, "not bytes"),
        (r#"attrs.a > "x""#, "a filter cannot order values"),
        (r#"attrs.a == "x\"y""#, "cannot contain `\"`"),
        (r#"attrs.a == 'x"y'"#, "cannot contain `\"`"),
        (r#"attrs.a == "x\\y""#, "cannot contain `\\`"),
        (r#"attrs.a == "x\ny""#, "cannot contain a control character"),
        (
            r#"!attrs.a == "x""#,
            "`!` negates a condition, not a value: write `!(attrs.a == \"x\")`, or \
             `attrs.a != \"x\"`, at column 1",
        ),
        (r#"attrs.a == attrs.b"#, "cannot compare two attributes"),
        (r#"attrs.a.endsWith("x")"#, "`endsWith` is not supported"),
        (r#"attrs.a.matches("x")"#, "`matches` is not supported"),
        (r#"size(attrs.a) == "1""#, "a filter cannot call `size`"),
        (
            r#"attrs.a.lowerAscii() == "x""#,
            "a filter cannot call `lowerAscii`",
        ),
        (r#"attrs.a in []"#, "the list is empty"),
        (r#"attrs.a in "x""#, "expected a list of strings"),
        (r#"attrs.a == """#, "cannot compare with an empty string"),
        (r#"attrs.a"#, "an attribute is a string, not a condition"),
        (r#"attrs.a.b == "x""#, "which has no fields"),
        (
            r#"attrs == "x""#,
            "or with `has(attrs.region)`, at column 1",
        ),
        (r#"region == "x""#, "unknown name `region`"),
        (
            r#"attrs && has(attrs.a)"#,
            "`attrs` is tested by one of its attributes",
        ),
        (
            r#"msg.a == "x""#,
            "reads the message's attributes as `attrs`, at column 1",
        ),
        (r#"has(msg.a)"#, "unknown name `msg`"),
        (r#"true"#, "`true` and `false` are not"),
        (
            r#"has(attrs.a) ? attrs.a == "x" : true"#,
            "a filter cannot choose with `?:`",
        ),
        (r#"attrs.exists(k, k == "a")"#, "cannot use macros"),
        (r#"not(has(attrs.a))"#, "negate a condition with `!`"),
        (r#"attrs[1] == "x""#, "an attribute's name in quotes"),
        (r#"1 in attrs"#, "names it in quotes"),
        (r#"attrs["a b"] == "x""#, "has a ` `"),
        (r#"attrs[".a"] == "x""#, "do not start or end with `.`"),
        (r#"attrs["AWS.x"] == "x""#, "Amazon SNS reserves"),
        (r#"attrs.google == "x""#, "GCP Pub/Sub reserves"),
        (r#"has(attrs.encore_traceparent)"#, "Encore reserves"),
        (
            r#"attrs.prefix == "x""#,
            "Amazon SNS's filter policies have it as a keyword",
        ),
        (
            "has(attrs.a) &&\n  attrs.é == \"x\"",
            "token recognition error at: 'é', at column 25",
        ),
    ];
    for (source, expected) in cases {
        let err = error(source);
        assert!(err.contains(expected), "{source}: {err}");
    }
}

#[test]
fn sns_cannot_test_an_attribute_twice_where_both_must_hold() {
    let err = error(r#"attrs.k.startsWith("a") && attrs.k != "ab""#);
    assert!(err.contains("cannot test one attribute twice"), "{err}");
    // In any alternative of the expansion.
    let err = error(r#"(attrs.k == "a" || attrs.j == "b") && (attrs.k == "c" || attrs.m == "d")"#);
    assert!(
        err.contains("`attrs.k == \"a\"` and `attrs.k == \"c\"`"),
        "{err}"
    );
    // A test that never holds is an error.
    let err = error(r#"has(attrs.k) && !has(attrs.k)"#);
    assert!(err.contains("never do"), "{err}");
    let err = error(r#"!has(attrs.k) && attrs.k == "v""#);
    assert!(err.contains("never do"), "{err}");
}

#[test]
fn a_filter_fits_both_providers_limits() {
    // GCP: 256 bytes, as it takes the filter.
    let values: Vec<String> = (0..8).map(|i| format!("\"eu-west-{i}\"")).collect();
    let err = error(&format!("attrs.region in [{}]", values.join(", ")));
    assert!(err.contains("too long for GCP Pub/Sub"), "{err}");
    // SNS: five attributes.
    let err = error(
        r#"attrs.a == "x" && attrs.b == "x" && attrs.c == "x" && attrs.d == "x" && attrs.e == "x" && attrs.f == "x""#,
    );
    assert!(err.contains("tests 6 attributes"), "{err}");
    // SNS: 150 combinations; a negated test counts two. GCP's length limit
    // stops most filters first, so SNS's count is checked on its own.
    let negated = r#"attrs.a != "x" && attrs.b != "x" && attrs.c != "x" && attrs.d != "x""#;
    assert_eq!(parse(negated).sns().unwrap().combinations, 16);
    let sns = |s: &str| crate::sns::render(&crate::parse::parse(s).unwrap());
    let list = |n: usize| {
        let v: Vec<String> = (0..n).map(|i| format!("\"{i}\"")).collect();
        v.join(", ")
    };
    let exactly = format!(
        "attrs.a in [{}] && attrs.b in [{}] && attrs.c != \"x\"",
        list(15),
        list(5)
    );
    assert_eq!(sns(&exactly).unwrap().combinations, 150);
    let over = format!(
        "(attrs.a in [{}] || attrs.d == \"x\") && attrs.b in [{}] && attrs.c != \"x\"",
        list(15),
        list(5)
    );
    assert_eq!(sns(&over).unwrap().combinations, 160);
    // An expansion past the limit stops before it is made.
    let huge = ["a", "b", "c", "d"]
        .map(|k| format!("(attrs.{k} == \"0\" || attrs.{k} == \"1\" || attrs.{k} == \"2\" || attrs.{k} == \"3\")"))
        .join(" && ");
    let err = sns(&huge).unwrap_err().to_string();
    assert!(err.contains("more than 150 combinations"), "{err}");
}

/// The attribute maps the property tests try: each of `a`, `b` and `c`
/// absent or one of three values, beside the trace context every message
/// Encore publishes has.
fn messages() -> Vec<HashMap<String, String>> {
    let options = [None, Some("x"), Some("y"), Some("xy")];
    let mut out = Vec::new();
    for a in options {
        for b in options {
            for c in options {
                let mut attrs = HashMap::from([("encore_traceparent".into(), "00-x".into())]);
                for (k, v) in [("a", a), ("b", b), ("c", c)] {
                    if let Some(v) = v {
                        attrs.insert(k.to_string(), v.to_string());
                    }
                }
                out.push(attrs);
            }
        }
    }
    out
}

/// A small xorshift generator: the property tests are deterministic.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.next(items.len())]
    }
}

/// A random filter, as written.
fn random_source(rng: &mut Rng, depth: u32) -> String {
    let attr = |rng: &mut Rng| {
        let name = rng.pick(&["a", "b", "c"]);
        if rng.next(4) == 0 {
            format!("attrs[\"{name}\"]")
        } else {
            format!("attrs.{name}")
        }
    };
    let value = |rng: &mut Rng| {
        let v = rng.pick(&["x", "y", "xy"]);
        if rng.next(4) == 0 {
            format!("'{v}'")
        } else {
            format!("\"{v}\"")
        }
    };
    if depth == 0 || rng.next(3) == 0 {
        return match rng.next(9) {
            0 => format!("{} == {}", attr(rng), value(rng)),
            1 => format!("{} != {}", attr(rng), value(rng)),
            2 => format!("{} == {}", value(rng), attr(rng)),
            3 => format!("{} in [{}, {}]", attr(rng), value(rng), value(rng)),
            4 => format!("!({} in [{}, {}])", attr(rng), value(rng), value(rng)),
            5 => format!("{}.startsWith({})", attr(rng), value(rng)),
            6 => format!("has(attrs.{})", rng.pick(&["a", "b", "c"])),
            7 => format!("\"{}\" in attrs", rng.pick(&["a", "b", "c"])),
            _ => format!("!has(attrs.{})", rng.pick(&["a", "b", "c"])),
        };
    }
    let l = random_source(rng, depth - 1);
    let r = random_source(rng, depth - 1);
    match rng.next(4) {
        0 => format!("!({l})"),
        1 => format!("{l} && {r}"),
        2 => format!("({l}) && ({r})"),
        _ => format!("({l}) || ({r})"),
    }
}

/// Whether a message with `attrs` matches an SNS filter policy, as SNS's
/// documentation says it does.
fn sns_matches(policy: &Value, attrs: &HashMap<String, String>) -> bool {
    let policy = policy.as_object().expect("an object");
    policy.iter().all(|(key, matchers)| {
        if key == "$or" {
            return matchers
                .as_array()
                .expect("alternatives")
                .iter()
                .any(|alt| sns_matches(alt, attrs));
        }
        let value = attrs.get(key).map(String::as_str);
        matchers
            .as_array()
            .expect("matchers")
            .iter()
            .any(|m| match m {
                Value::String(s) => value == Some(s),
                Value::Object(o) => {
                    if let Some(Value::Bool(exists)) = o.get("exists") {
                        // `"exists": false` needs the message to have some
                        // attribute.
                        return value.is_some() == *exists && !attrs.is_empty();
                    }
                    if let Some(Value::String(p)) = o.get("prefix") {
                        return value.is_some_and(|v| v.starts_with(p.as_str()));
                    }
                    match (o.get("anything-but"), value) {
                        (_, None) => false,
                        (Some(Value::Array(vs)), Some(v)) => !vs.iter().any(|x| x == v),
                        (Some(Value::Object(p)), Some(v)) => {
                            !v.starts_with(p["prefix"].as_str().expect("a prefix"))
                        }
                        _ => panic!("unexpected matcher {m}"),
                    }
                }
                _ => panic!("unexpected matcher {m}"),
            })
    })
}

/// Whether a message with `attrs` matches a GCP filter, as GCP's
/// documentation says it does. It rejects `AND` and `OR` mixed without
/// parentheses, as GCP does.
fn gcp_matches(filter: &str, attrs: &HashMap<String, String>) -> bool {
    struct P<'a> {
        s: &'a str,
        attrs: &'a HashMap<String, String>,
    }
    impl P<'_> {
        fn eat(&mut self, t: &str) -> bool {
            self.s = self.s.trim_start();
            if let Some(rest) = self.s.strip_prefix(t) {
                self.s = rest;
                true
            } else {
                false
            }
        }
        fn expr(&mut self) -> bool {
            let mut v = self.unary();
            let mut op = None;
            loop {
                let this = if self.eat("AND ") {
                    "AND"
                } else if self.eat("OR ") {
                    "OR"
                } else {
                    return v;
                };
                assert!(
                    op.is_none() || op == Some(this),
                    "mixed AND and OR: {}",
                    self.s
                );
                op = Some(this);
                let r = self.unary();
                v = if this == "AND" { v && r } else { v || r };
            }
        }
        fn unary(&mut self) -> bool {
            if self.eat("NOT ") {
                return !self.unary();
            }
            if self.eat("(") {
                let v = self.expr();
                assert!(self.eat(")"));
                return v;
            }
            if self.eat("hasPrefix(attributes.") {
                let key = self.key();
                assert!(self.eat(", "));
                let p = self.string();
                assert!(self.eat(")"));
                return self.attrs.get(&key).is_some_and(|v| v.starts_with(&p));
            }
            if self.eat("attributes:") {
                let key = self.key();
                return self.attrs.contains_key(&key);
            }
            assert!(self.eat("attributes."), "at {}", self.s);
            let key = self.key();
            let eq = if self.eat("= ") {
                true
            } else {
                assert!(self.eat("!= "));
                false
            };
            let v = self.string();
            (self.attrs.get(&key) == Some(&v)) == eq
        }
        fn key(&mut self) -> String {
            if self.s.starts_with('"') {
                return self.string();
            }
            let end = self
                .s
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(self.s.len());
            let (k, rest) = self.s.split_at(end);
            self.s = rest;
            k.to_string()
        }
        fn string(&mut self) -> String {
            assert!(self.eat("\""));
            let end = self.s.find('"').expect("closed");
            let v = self.s[..end].to_string();
            self.s = &self.s[end + 1..];
            v
        }
    }
    let mut p = P { s: filter, attrs };
    let v = p.expr();
    assert!(p.s.trim().is_empty(), "left over: {}", p.s);
    v
}

#[test]
fn every_rendering_means_what_the_filter_does() {
    let messages = messages();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut checked = 0;
    for _ in 0..3000 {
        let source = random_source(&mut rng, 3);
        let Ok(filter) = Filter::parse(&source) else {
            continue;
        };
        checked += 1;
        // It reads back as itself.
        let shown = filter.expr().to_string();
        assert_eq!(
            Filter::parse(&shown).map(|f| f.expr().clone()).as_ref(),
            Ok(filter.expr()),
            "{source} shown as {shown}"
        );
        let gcp = filter.gcp();
        let sns = filter.sns().unwrap().policy;
        let program = cel_program(&source);
        for attrs in &messages {
            let expected = filter.matches(|k| attrs.get(k).map(String::as_str));
            assert_eq!(
                gcp_matches(&gcp, attrs),
                expected,
                "{source} as {gcp} on {attrs:?}"
            );
            assert_eq!(
                sns_matches(&sns, attrs),
                expected,
                "{source} as {sns} on {attrs:?}"
            );
            assert_eq!(
                cel_matches(&program, attrs),
                expected,
                "{source} in CEL on {attrs:?}"
            );
        }
    }
    assert!(checked > 1000, "only {checked} random filters parsed");
}

/// The function a read of an attribute is made: the attribute's value, or
/// the empty string, as a policy reads a tag. Its name is none a filter can
/// write.
const ATTR: &str = "@attr";

/// `source`, parsed by CEL, with each read of an attribute made a call of
/// [`ATTR`]: CEL fails reading a key a map lacks.
fn cel_program(source: &str) -> Expression {
    let mut expr = cel::parser::Parser::new()
        .parse(source)
        .unwrap_or_else(|e| panic!("CEL: {source}: {e}"));
    read_attrs(&mut expr);
    expr
}

fn read_attrs(e: &mut Expression) {
    let is_attrs = |e: &Expression| matches!(&e.expr, Cel::Ident(name) if name == "attrs");
    let key = match &mut e.expr {
        Cel::Select(select) if !select.test && is_attrs(&select.operand) => {
            Some(CelString::from(select.field.clone()))
        }
        Cel::Call(call)
            if call.func_name == cel::common::ast::operators::INDEX
                && call.target.is_none()
                && is_attrs(&call.args[0]) =>
        {
            match &call.args[1].expr {
                Cel::Literal(LiteralValue::String(key)) => Some(key.clone()),
                _ => None,
            }
        }
        Cel::Call(call) => {
            if let Some(target) = &mut call.target {
                read_attrs(target);
            }
            call.args.iter_mut().for_each(read_attrs);
            None
        }
        Cel::List(list) => {
            list.elements.iter_mut().for_each(read_attrs);
            None
        }
        _ => None,
    };
    if let Some(key) = key {
        e.expr = Cel::Call(CallExpr {
            func_name: ATTR.to_string(),
            target: None,
            args: vec![
                Expression {
                    id: 0,
                    expr: Cel::Ident("attrs".into()),
                },
                Expression {
                    id: 0,
                    expr: Cel::Literal(LiteralValue::String(key)),
                },
            ],
        });
    }
}

/// What CEL makes of a filter on a message with `attrs`.
fn cel_matches(program: &Expression, attrs: &HashMap<String, String>) -> bool {
    let mut ctx = cel::Context::default();
    ctx.add_variable_from_value("attrs", attrs.clone());
    ctx.add_function(ATTR, |attrs: cel::Value, key: cel::Value| -> cel::Value {
        let (cel::Value::Map(map), cel::Value::String(key)) = (attrs, key) else {
            panic!("an attribute read of a map, by a string");
        };
        let key = cel::objects::Key::String(key);
        map.map
            .get(&key)
            .cloned()
            .unwrap_or_else(|| cel::Value::String(String::new().into()))
    })
    .expect("no standard function");
    match ctx.resolve(program) {
        Ok(cel::Value::Bool(b)) => b,
        other => panic!("CEL gave {other:?}"),
    }
}

#[test]
fn a_negated_test_holds_without_its_attribute() {
    let filter = parse(r#"attrs.kind != "test" && !attrs.region.startsWith("us-")"#);
    assert!(filter.matches(|_| None));
    assert!(filter.matches(|k| (k == "kind").then_some("prod")));
    assert!(!filter.matches(|k| (k == "region").then_some("us-east-1")));
}
