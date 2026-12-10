//! What an existing repository is written in, as `encore app init` reports it
//! to telemetry: which languages, and which of a known list of web frameworks.
//!
//! Only names from the lists below are ever reported, never a file's contents,
//! path or any other dependency, so what someone's code is called or uses
//! beyond them stays on their machine.
//!
//! Looks at the manifests in the directory and in the subdirectories down to
//! [`DEPTH`] levels below it, where a monorepo keeps its services. A best
//! effort: a manifest that cannot be read is passed over.

use std::collections::BTreeSet;
use std::path::Path;

/// How many directory levels below the root are looked at.
const DEPTH: usize = 2;

/// The most directories looked at, so a huge repository costs `init` nothing
/// anyone would notice.
const MAX_DIRS: usize = 200;

/// Directories that hold other people's code or build output, not the app's.
const SKIPPED: &[&str] = &[
    "node_modules",
    "vendor",
    "target",
    "dist",
    "build",
    "out",
    "venv",
    "__pycache__",
];

/// npm packages, and the framework each stands for.
const NPM: &[(&str, &str)] = &[
    ("express", "express"),
    ("fastify", "fastify"),
    ("hono", "hono"),
    ("@nestjs/core", "nestjs"),
    ("next", "nextjs"),
    ("koa", "koa"),
    ("elysia", "elysia"),
    ("@trpc/server", "trpc"),
    ("@remix-run/node", "remix"),
    ("@sveltejs/kit", "sveltekit"),
    ("nuxt", "nuxt"),
];

/// Go modules, by path prefix.
const GO: &[(&str, &str)] = &[
    ("github.com/gin-gonic/gin", "gin"),
    ("github.com/labstack/echo", "echo"),
    ("github.com/go-chi/chi", "chi"),
    ("github.com/gofiber/fiber", "fiber"),
    ("github.com/gorilla/mux", "gorilla"),
    ("connectrpc.com/connect", "connect"),
    ("google.golang.org/grpc", "grpc"),
];

/// Python distributions.
const PYTHON: &[(&str, &str)] = &[
    ("fastapi", "fastapi"),
    ("django", "django"),
    ("flask", "flask"),
    ("starlette", "starlette"),
    ("litestar", "litestar"),
];

/// Rust crates.
const RUST: &[(&str, &str)] = &[
    ("axum", "axum"),
    ("actix-web", "actix"),
    ("rocket", "rocket"),
    ("warp", "warp"),
    ("poem", "poem"),
    ("tonic", "tonic"),
];

/// The languages and frameworks found, each sorted and once.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Stack {
    pub langs: BTreeSet<&'static str>,
    pub frameworks: BTreeSet<&'static str>,
}

/// What `root` and the directories below it are written in.
pub(crate) fn detect(root: &Path) -> Stack {
    let mut stack = Stack::default();
    let mut queue = vec![(root.to_path_buf(), 0)];
    let mut seen = 0;
    while let Some((dir, depth)) = queue.pop() {
        seen += 1;
        if seen > MAX_DIRS {
            break;
        }
        look_at(&dir, &mut stack);
        if depth == DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Not through a link: it could lead anywhere, the root included.
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir && !name.starts_with('.') && !SKIPPED.contains(&name.as_ref()) {
                queue.push((entry.path(), depth + 1));
            }
        }
    }
    stack
}

/// Adds what the manifests directly in `dir` say.
fn look_at(dir: &Path, stack: &mut Stack) {
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();

    if let Some(text) = read("package.json") {
        let typescript = dir.join("tsconfig.json").exists();
        let deps = npm_dependencies(&text);
        let typescript = typescript || deps.contains("typescript");
        stack.langs.insert(if typescript {
            "typescript"
        } else {
            "javascript"
        });
        found(NPM, |name| deps.contains(name), stack);
    }
    if let Some(text) = read("go.mod") {
        stack.langs.insert("go");
        found(
            GO,
            |path| {
                text.split_whitespace()
                    .any(|word| word == path || word.starts_with(&format!("{path}/")))
            },
            stack,
        );
    }
    let python: String = ["pyproject.toml", "requirements.txt", "Pipfile", "setup.py"]
        .iter()
        .filter_map(|name| read(name))
        .collect::<Vec<_>>()
        .join("\n");
    if !python.is_empty() {
        stack.langs.insert("python");
        let words = words(&python);
        found(PYTHON, |name| words.contains(name), stack);
    }
    if let Some(text) = read("Cargo.toml") {
        stack.langs.insert("rust");
        let words = words(&text);
        found(RUST, |name| words.contains(name), stack);
    }
}

/// Adds the frameworks in `known` that `has` says are there.
fn found(known: &[(&str, &'static str)], has: impl Fn(&str) -> bool, stack: &mut Stack) {
    for (name, framework) in known {
        if has(name) {
            stack.frameworks.insert(framework);
        }
    }
}

/// The names `package.json` depends on, in any of its dependency lists.
fn npm_dependencies(text: &str) -> BTreeSet<String> {
    let Ok(serde_json::Value::Object(manifest)) = serde_json::from_str(text) else {
        return BTreeSet::new();
    };
    [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ]
    .iter()
    .filter_map(|list| manifest.get(*list)?.as_object())
    .flat_map(|deps| deps.keys().cloned())
    .collect()
}

/// The words of a manifest, lowercased: package names in a requirements file,
/// `pyproject.toml` or `Cargo.toml` are words in this sense, whatever the
/// version syntax around them.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|word| !word.is_empty())
        .map(|word| word.to_ascii_lowercase().replace('_', "-"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn names(set: &BTreeSet<&'static str>) -> Vec<&'static str> {
        set.iter().copied().collect()
    }

    #[test]
    fn an_empty_directory_is_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(detect(dir.path()), Stack::default());
    }

    #[test]
    fn finds_a_typescript_express_app() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "package.json",
            r#"{"dependencies":{"express":"^5"},"devDependencies":{"typescript":"^5"},
                "scripts":{"dev":"next dev"}}"#,
        );
        let stack = detect(dir.path());
        assert_eq!(names(&stack.langs), ["typescript"]);
        // `next` in a script is not a dependency on it.
        assert_eq!(names(&stack.frameworks), ["express"]);
    }

    #[test]
    fn finds_every_language_of_a_monorepo() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "services/api/go.mod",
            "module example.com/api\n\nrequire (\n\tgithub.com/go-chi/chi/v5 v5.0.0\n)\n",
        );
        write(
            dir.path(),
            "services/ml/pyproject.toml",
            "[project]\ndependencies = [\"FastAPI>=0.110\", \"uvicorn\"]\n",
        );
        write(
            dir.path(),
            "web/package.json",
            r#"{"dependencies":{"next":"15"}}"#,
        );
        let stack = detect(dir.path());
        assert_eq!(names(&stack.langs), ["go", "javascript", "python"]);
        assert_eq!(names(&stack.frameworks), ["chi", "fastapi", "nextjs"]);
    }

    #[test]
    fn finds_a_rust_crate_by_its_dependency() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"api\"\n\n[dependencies]\nactix_web = \"4\"\n",
        );
        let stack = detect(dir.path());
        assert_eq!(names(&stack.langs), ["rust"]);
        assert_eq!(names(&stack.frameworks), ["actix"]);
    }

    #[test]
    fn skips_dependencies_and_hidden_directories() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "node_modules/express/package.json",
            r#"{"dependencies":{"express":"5"}}"#,
        );
        write(dir.path(), ".cache/go.mod", "module x\n");
        assert_eq!(detect(dir.path()), Stack::default());
    }

    #[test]
    fn stops_below_its_depth() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a/b/c/go.mod", "module x\n");
        assert_eq!(detect(dir.path()), Stack::default());
    }
}
