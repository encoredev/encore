/// Declares a test that runs `encore` against a copy of a fixture app.
///
/// `$fixture` is the app's directory under the repository's `tests/`, such as
/// `"py/fastapi-hello-world"`. The body is given the
/// [`App`](crate::util::App), with its daemon started, and an `encore`
/// [`TestCommand`](crate::util::TestCommand) that runs in the app's
/// directory. When the body returns, the app's daemon and databases are
/// stopped, and its directory removed unless the test failed.
///
/// ```ignore
/// smoketest!(boots, "py/fastapi-hello-world", |_app, mut cmd| {
///     cmd.arg("check");
///     cmd.stdout();
/// });
/// ```
///
/// With `under: "<name>"`, the test's directory is named for it too: see
/// [`setup_under`](crate::util::setup_under).
///
/// ```ignore
/// smoketest!(boots, "py/fastapi-hello-world", under: "Jane Doé", |_app, mut cmd| {
///     cmd.arg("check");
///     cmd.stdout();
/// });
/// ```
#[macro_export]
macro_rules! smoketest {
    ($name:ident, $fixture:expr, $fun:expr) => {
        $crate::smoketest!(@under $name, $fixture, None, $fun);
    };
    ($name:ident, $fixture:expr, under: $under:literal, $fun:expr) => {
        $crate::smoketest!(@under $name, $fixture, Some($under), $fun);
    };
    (@under $name:ident, $fixture:expr, $under:expr, $fun:expr) => {
        #[test]
        fn $name() {
            let Some((app, cmd)) =
                $crate::util::setup_under(stringify!($name), $fixture, $under)
            else {
                return;
            };
            let fun: fn($crate::util::App, $crate::util::TestCommand) = $fun;
            fun(app, cmd);
        }
    };
}

/// Declares a test that runs `encore check` on a fixture app with its
/// `check.txt`, and compares the output with its `check.expected`, which
/// `UPDATE_EXPECT=1` writes from it instead.
///
/// ```ignore
/// check!(py_fastapi_hello_world, "py/fastapi-hello-world");
/// ```
#[macro_export]
macro_rules! check {
    ($name:ident, $fixture:literal) => {
        $crate::smoketest!($name, $fixture, |_app, mut cmd| {
            let got = cmd.check(concat!("tests/", $fixture, "/check.txt"));
            $crate::expect_test::expect_file![$crate::util::repo_root().join(concat!(
                "tests/",
                $fixture,
                "/check.expected"
            ))]
            .assert_eq(&got);
        });
    };
}

/// Declares a test that compares what the parser makes of a fixture app,
/// `encore debug meta` [summarized](crate::expect::metadata), with its
/// `meta.expected`.
///
/// ```ignore
/// meta!(py_fastapi_hello_world, "py/fastapi-hello-world");
/// ```
#[macro_export]
macro_rules! meta {
    ($name:ident, $fixture:literal) => {
        $crate::smoketest!($name, $fixture, |_app, mut cmd| {
            let json = cmd.args(["debug", "meta", "--format", "json"]).stdout();
            $crate::expect_test::expect_file![$crate::util::repo_root().join(concat!(
                "tests/",
                $fixture,
                "/meta.expected"
            ))]
            .assert_eq(&$crate::expect::metadata(&json));
        });
    };
}

/// Declares, for each language, a test that runs `encore check` on that
/// language's app of a conformance spec, `tests/conformance/<spec>/<lang>`,
/// with the spec's `check.txt`, and compares the output with the spec's
/// `check.expected`: one expected output, which every language must give.
/// Secrets are set first, with `encore secret set`, as a developer sets them.
///
/// ```ignore
/// // basics::go, basics::ts, ...
/// conformance!(basics, [go, ts, py, rs], secrets: ["greeter.Greeting" = "Hello"]);
/// ```
///
/// With `under: "<name>"`, each test's directory is named for it too: see
/// [`setup_under`](crate::util::setup_under).
///
/// Update one language's test, then run the rest against what it wrote:
/// updating them all at once keeps whichever finished last.
#[macro_export]
macro_rules! conformance {
    (@under) => { None };
    (@under $under:literal) => { Some($under) };
    ($spec:ident, [$($lang:ident),+ $(,)?]
        $(, secrets: [$($secret:literal = $value:literal),* $(,)?])?
        $(, under: $under:literal)?) => {
        mod $spec {
            const SECRETS: &[(&str, &str)] = &[$($(($secret, $value)),*)?];
            const UNDER: Option<&str> = $crate::conformance!(@under $($under)?);

            $(
                #[test]
                fn $lang() {
                    let (spec, lang) = (stringify!($spec), stringify!($lang));
                    let Some((app, mut cmd)) = $crate::util::setup_under(
                        &format!("{spec}-{lang}"),
                        &format!("conformance/{spec}/{lang}"),
                        UNDER,
                    ) else {
                        return;
                    };
                    for (name, value) in SECRETS {
                        app.command().args(["secret", "set", name]).stdin(*value).stdout();
                    }
                    let got = cmd.check(&format!("tests/conformance/{spec}/check.txt"));
                    $crate::expect_test::expect_file![$crate::util::repo_root()
                        .join(format!("tests/conformance/{spec}/check.expected"))]
                    .assert_eq(&got);
                }
            )+
        }
    };
}
