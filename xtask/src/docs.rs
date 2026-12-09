//! `cargo xtask docs`: regenerate the Cloud SDKs' API references.
//!
//! Each SDK's reference is generated from its source into `docs/<lang>/runtime/`,
//! one `.mdx` page per public module, which the docs site (encoredev/www)
//! fetches from `main`, Encore v2's upstream, at build time. The pages follow the site's
//! contract: frontmatter with only `title` (the module's import path) and
//! `toc`; `##` per group and `###` per symbol, each symbol's
//! `<SymbolSource href=… />` on the line after its heading (on the heading's
//! own line, the site keeps the space before it in the heading's anchor);
//! links between pages as
//! `/<lang>/runtime/<slug>`; and the same slug for the same concept in every
//! language, so the site's language control moves between them.
//!
//! - `ts`: TypeDoc, from `sdk/ts/infra` (`npm run docs`): `@encore.dev/sdk`,
//!   `@encore.dev/framework` and `@encore.dev/frontend`.
//! - `go`: `go/doc`, from `sdk/go/internal/docgen`: `sdk.encore.dev` and
//!   `framework.encore.dev`.
//! - `py`: griffe, from `sdk/py/infra/scripts/gen_docs.py`: `encore`.
//! - `rs`: rustdoc's JSON output on a pinned nightly, rendered here
//!   (`docs_rust`): `encore` (the `encore-dev` crate).
//!
//! With `--check`, the pages are regenerated and the task fails if the
//! committed pages differ from them, as CI does.

use std::path::Path;
use std::process::Command;

use clap::{Args, ValueEnum};

use crate::{BuildError, docs_rust, run};

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum Lang {
    Ts,
    Go,
    Py,
    Rs,
}

impl Lang {
    fn dir(self) -> &'static str {
        match self {
            Lang::Ts => "docs/ts/runtime",
            Lang::Go => "docs/go/runtime",
            Lang::Py => "docs/py/runtime",
            Lang::Rs => "docs/rs/runtime",
        }
    }
}

#[derive(Args)]
pub struct DocsArgs {
    /// The SDKs to regenerate; all of them by default.
    #[arg(long, value_enum, value_delimiter = ',')]
    lang: Vec<Lang>,
    /// Fail if the committed pages differ from the regenerated ones.
    #[arg(long)]
    check: bool,
}

pub fn generate(repo: &Path, args: &DocsArgs) -> Result<(), BuildError> {
    let langs = if args.lang.is_empty() {
        vec![Lang::Ts, Lang::Go, Lang::Py, Lang::Rs]
    } else {
        args.lang.clone()
    };
    for &lang in &langs {
        match lang {
            Lang::Ts => typescript(repo)?,
            Lang::Go => run(Command::new("go")
                .args(["run", "./internal/docgen", "--out"])
                .arg(repo.join(Lang::Go.dir()))
                .current_dir(repo.join("sdk/go")))?,
            Lang::Py => run(Command::new("uv")
                .args([
                    "run",
                    "--locked",
                    "--group",
                    "docs",
                    "python",
                    "scripts/gen_docs.py",
                    "--out",
                ])
                .arg(repo.join(Lang::Py.dir()))
                .current_dir(repo.join("sdk/py/infra")))?,
            Lang::Rs => docs_rust::generate(repo, &repo.join(Lang::Rs.dir()))?,
        }
    }
    if args.check {
        check(repo, &langs)?;
    }
    Ok(())
}

/// TypeDoc runs from `sdk/ts/infra`, and reads the framework's and the
/// frontend client's sources, whose imports resolve through their own
/// packages' dependencies.
fn typescript(repo: &Path) -> Result<(), BuildError> {
    for pkg in ["sdk/ts/infra", "sdk/ts-api/api", "sdk/frontend"] {
        if !repo.join(pkg).join("node_modules").is_dir() {
            run(Command::new("npm")
                .args(["ci", "--prefix", pkg])
                .current_dir(repo))?;
        }
    }
    run(Command::new("npm")
        .args(["run", "docs", "--prefix", "sdk/ts/infra"])
        .current_dir(repo))
}

/// Fails, showing the difference, if the regenerated pages are not the ones
/// committed: changed, added or deleted.
fn check(repo: &Path, langs: &[Lang]) -> Result<(), BuildError> {
    let dirs: Vec<&str> = langs.iter().map(|l| l.dir()).collect();
    let output = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=all", "--"])
        .args(&dirs)
        .current_dir(repo)
        .output()?;
    if !output.status.success() {
        return Err(BuildError::CommandFailed(
            "git status".into(),
            output.status,
        ));
    }
    if output.stdout.is_empty() {
        return Ok(());
    }
    eprintln!("{}", String::from_utf8_lossy(&output.stdout));
    let _ = Command::new("git")
        .args(["--no-pager", "diff", "--"])
        .args(&dirs)
        .current_dir(repo)
        .status();
    Err(std::io::Error::other(
        "the API reference pages are stale; run `cargo xtask docs` and commit the result",
    )
    .into())
}
