//! The conformance apps: one app per language for each spec under
//! `tests/conformance`, each held to the spec's one expected output, so that
//! every language's SDK behaves the same.

use encore_smoke_tests::conformance;

conformance!(basics, [go, ts, py, rs], secrets: ["greeter.Greeting" = "Hello"]);
conformance!(gateway, [go, ts, py, rs]);
conformance!(storage, [go, ts, py, rs]);
conformance!(pubsub, [go, ts, py, rs]);
conformance!(config, [go, ts, py, rs], secrets: ["configs.ApiKey" = "s3cret"]);
// From a directory named as a user's home directory often is, with a space and
// a letter beyond ASCII in it, as are Encore's state and the app's copy.
conformance!(layout, [go, ts, py, rs], under: "Jane Doé");
