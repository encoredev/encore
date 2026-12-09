//! A broken app: `encore check` refuses it, saying what is wrong and where,
//! in Encore's words rather than a compiler's, the same in every language.
//! Agents fix an app from this output, so it is held to the letter.

use encore_smoke_tests::expect_test::expect;
use encore_smoke_tests::smoketest;
use encore_smoke_tests::util::TestCommand;

smoketest!(go, "conformance/basics/go", |app, cmd| {
    app.edit(
        "basics/main.go",
        r#"var files = objects.NewBucket("files", objects.BucketConfig{})"#,
        "var files = objects.NewBucket(\"files\", objects.BucketConfig{})\n\
         var again = objects.NewBucket(\"files\", objects.BucketConfig{})",
    );
    expect![[r#"
        error[ENC0005]: bucket "files" is already defined; declare it once, and bind it elsewhere with `objects.Named("files")`
          --> basics/main.go:31:31
           |
        30 | var files = objects.NewBucket("files", objects.BucketConfig{})
           |                               ------- previously defined here
        31 | var again = objects.NewBucket("files", objects.BucketConfig{})
           |                               ^^^^^^^
        For more information about this error, try `encore explain ENC0005`.
        ==> stopped
        run failed: the application has 1 error(s)
        check: the app failed to start (see the output above)
    "#]]
    .assert_eq(&refused(cmd));
});

smoketest!(ts, "conformance/basics/ts", |app, cmd| {
    app.edit(
        "basics/index.ts",
        r#"const files = new Bucket("files");"#,
        "const files = new Bucket(\"files\");\nexport const again = new Bucket(\"files\");",
    );
    expect![[r#"
        error[ENC0005]: bucket "files" is already defined; declare it once, and bind it elsewhere with `Bucket.named("files")`
          --> basics/index.ts:15:33
           |
        14 | const files = new Bucket("files");
           |                          ------- previously defined here
        15 | export const again = new Bucket("files");
           |                                 ^^^^^^^
        For more information about this error, try `encore explain ENC0005`.
        ==> stopped
        run failed: the application has 1 error(s)
        check: the app failed to start (see the output above)
    "#]]
    .assert_eq(&refused(cmd));
});

smoketest!(py, "conformance/basics/py", |app, cmd| {
    app.edit(
        "basics/main.py",
        r#"files = objects.Bucket("files")"#,
        "files = objects.Bucket(\"files\")\nagain = objects.Bucket(\"files\")",
    );
    expect![[r#"
        error[ENC0005]: bucket "files" is already defined; declare it once, and bind it elsewhere with `Bucket.named("files")`
          --> basics/main.py:19:24
           |
        18 | files = objects.Bucket("files")
           |                        ------- previously defined here
        19 | again = objects.Bucket("files")
           |                        ^^^^^^^
        For more information about this error, try `encore explain ENC0005`.
        ==> stopped
        run failed: the application has 1 error(s)
        check: the app failed to start (see the output above)
    "#]]
    .assert_eq(&refused(cmd));
});

smoketest!(rs, "conformance/basics/rs", |app, cmd| {
    app.edit(
        "basics/src/main.rs",
        r#"static FILES: Bucket = Bucket::new("files");"#,
        "static FILES: Bucket = Bucket::new(\"files\");\n\
         static AGAIN: Bucket = Bucket::new(\"files\");",
    );
    expect![[r#"
        error[ENC0005]: bucket "files" is already defined; declare it once, and bind it elsewhere with `Bucket::named("files")`
          --> basics/src/main.rs:26:36
           |
        25 | static FILES: Bucket = Bucket::new("files");
           |                                    ------- previously defined here
        26 | static AGAIN: Bucket = Bucket::new("files");
           |                                    ^^^^^^^
        For more information about this error, try `encore explain ENC0005`.
        ==> stopped
        run failed: the application has 1 error(s)
        check: the app failed to start (see the output above)
    "#]]
    .assert_eq(&refused(cmd));
});

/// What `encore check` says when it refuses the app, without its progress
/// and the warnings about where the copy finds the SDK. A path is written as
/// the OS writes one, so Windows' `\` reads as `/` here.
fn refused(mut cmd: TestCommand) -> String {
    let (_, stderr) = cmd.arg("check").failure();
    stderr
        .lines()
        .filter(|l| !l.starts_with("check: waiting") && !l.starts_with("warning: skipping"))
        .map(|l| match l.strip_prefix("  --> ") {
            Some(path) if cfg!(windows) => format!("  --> {}\n", path.replace('\\', "/")),
            _ => format!("{l}\n"),
        })
        .collect()
}
