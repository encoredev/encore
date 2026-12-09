//! JavaScript package-manager detection, the JS analogue of [`super::python`].
//!
//! The manager is the one `package.json` names in `packageManager`, as
//! corepack reads it, else the one whose lockfile is in the service's root
//! directory, and `package.json` scripts are run through it so they resolve
//! the same environment the developer's own tooling does.

use std::path::Path;

/// A JavaScript package manager, named by a service's `package.json` or
/// inferred from its lockfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JsTool {
    /// `bun.lock` or `bun.lockb`.
    Bun,
    /// `pnpm-lock.yaml`.
    Pnpm,
    /// `yarn.lock`.
    Yarn,
    /// `package-lock.json`, or no recognized lockfile.
    Npm,
}

impl JsTool {
    /// The package manager of the package in `root_dir`: the one its
    /// `package.json` names in `packageManager`, else the one whose lockfile
    /// is there, else npm.
    pub(crate) fn detect(root_dir: &Path) -> Self {
        if let Some(tool) = package_manager(root_dir).and_then(|(name, _)| Self::named(&name)) {
            return tool;
        }
        let exists = |name: &str| root_dir.join(name).exists();
        if exists("bun.lock") || exists("bun.lockb") {
            Self::Bun
        } else if exists("pnpm-lock.yaml") {
            Self::Pnpm
        } else if exists("yarn.lock") {
            Self::Yarn
        } else {
            Self::Npm
        }
    }

    /// The manager called `name`, as `packageManager` names it.
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "bun" => Self::Bun,
            "pnpm" => Self::Pnpm,
            "yarn" => Self::Yarn,
            "npm" => Self::Npm,
            _ => return None,
        })
    }

    /// The program that runs it. Rust resolves .exe automatically on Windows,
    /// but batch shims need an explicit extension; Command handles their
    /// argument escaping itself.
    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Bun => "bun",
            #[cfg(windows)]
            Self::Pnpm => "pnpm.cmd",
            #[cfg(not(windows))]
            Self::Pnpm => "pnpm",
            #[cfg(windows)]
            Self::Yarn => "yarn.cmd",
            #[cfg(not(windows))]
            Self::Yarn => "yarn",
            #[cfg(windows)]
            Self::Npm => "npm.cmd",
            #[cfg(not(windows))]
            Self::Npm => "npm",
        }
    }

    /// The command that runs the `package.json` script named `script`.
    pub(crate) fn script_command(self, script: &str) -> Vec<String> {
        vec![
            self.program().to_string(),
            "run".to_string(),
            script.to_string(),
        ]
    }

    /// The command that runs `script` with positional `args` forwarded to it.
    /// npm forwards positionals only after a `--` separator; the others pass
    /// them straight through.
    pub(crate) fn script_command_args(self, script: &str, args: &[String]) -> Vec<String> {
        let mut cmd = self.script_command(script);
        if args.is_empty() {
            return cmd;
        }
        if self == Self::Npm {
            cmd.push("--".to_string());
        }
        cmd.extend(args.iter().cloned());
        cmd
    }
}

/// The `packageManager` field of the `package.json` in `dir`, as its name and
/// version: `"pnpm@9.1.0+sha512…"` is `("pnpm", "9.1.0+sha512…")`.
pub(crate) fn package_manager(dir: &Path) -> Option<(String, String)> {
    let field = read_package_json(dir)?
        .get("packageManager")?
        .as_str()?
        .to_string();
    let (name, version) = field.split_once('@').unwrap_or((field.as_str(), ""));
    Some((name.to_string(), version.to_string()))
}

/// The `package.json` in `dir`, if there is one that parses.
pub(crate) fn read_package_json(dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// The script named `name` in the `package.json` in `root_dir`, when it
/// declares one. A missing or malformed `package.json` declares none.
pub(crate) fn package_script(root_dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(root_dir.join("package.json")).ok()?;
    let pkg = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    pkg.get("scripts")?.get(name)?.as_str().map(str::to_string)
}

/// The directories holding a `package.json` from `dir` up to `app_root`,
/// nearest first: the packages a service in `dir` may get its dependencies
/// from, as one in a subdirectory of an app whose `package.json` is at its
/// root does. Just `dir`'s when it is not in `app_root`.
pub(crate) fn package_dirs<'a>(
    dir: &'a Path,
    app_root: &'a Path,
) -> impl Iterator<Item = &'a Path> {
    let in_app = dir.starts_with(app_root);
    dir.ancestors()
        .take_while(move |d| *d == dir || (in_app && d.starts_with(app_root)))
        .filter(|d| d.join("package.json").is_file())
}

/// Whether a service's `run` command starts Bun, so that `encore run` runs
/// it on Bun as its image may not (see its `runtime`): only a hint, as a
/// script `bun run` runs may start Node.
pub(crate) fn starts_bun(run: &encore_parser::ir::RunConfig) -> bool {
    let encore_parser::ir::RunConfig::Custom(custom) = run else {
        return false;
    };
    custom
        .cmd
        .first()
        .and_then(|program| Path::new(program).file_stem()?.to_str())
        .is_some_and(|program| matches!(program, "bun" | "bunx"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn detects_tool_from_lockfile() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(JsTool::detect(dir), JsTool::Npm);

        fs::write(dir.join("yarn.lock"), "").unwrap();
        assert_eq!(JsTool::detect(dir), JsTool::Yarn);
        fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(JsTool::detect(dir), JsTool::Pnpm);
        // bun wins over everything else.
        fs::write(dir.join("bun.lock"), "").unwrap();
        assert_eq!(JsTool::detect(dir), JsTool::Bun);

        // Except what `packageManager` names.
        fs::write(
            dir.join("package.json"),
            r#"{ "packageManager": "pnpm@9.1.0+sha512.abc" }"#,
        )
        .unwrap();
        assert_eq!(JsTool::detect(dir), JsTool::Pnpm);
        assert_eq!(
            package_manager(dir),
            Some(("pnpm".to_string(), "9.1.0+sha512.abc".to_string()))
        );
        // One it doesn't know leaves it to the lockfiles.
        fs::write(
            dir.join("package.json"),
            r#"{ "packageManager": "deno@2" }"#,
        )
        .unwrap();
        assert_eq!(JsTool::detect(dir), JsTool::Bun);
    }

    #[test]
    fn tells_a_command_starting_bun() {
        let custom = |cmd: &[&str]| {
            encore_parser::ir::RunConfig::Custom(encore_parser::ir::CustomCmd {
                cmd: cmd.iter().map(|a| a.to_string()).collect(),
                ..Default::default()
            })
        };
        assert!(starts_bun(&custom(&["bun", "run", "start"])));
        assert!(starts_bun(&custom(&["/usr/local/bin/bunx", "next"])));
        assert!(!starts_bun(&custom(&["node", "dist/main.js"])));
        assert!(!starts_bun(&custom(&["npm", "start"])));
        assert!(!starts_bun(&custom(&[])));
    }

    #[test]
    fn finds_package_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(package_script(dir, "test"), None);

        fs::write(
            dir.join("package.json"),
            r#"{ "scripts": { "test": "vitest run", "lint": 1 } }"#,
        )
        .unwrap();
        assert_eq!(package_script(dir, "test").as_deref(), Some("vitest run"));
        assert_eq!(package_script(dir, "start"), None);
        assert_eq!(package_script(dir, "lint"), None);

        fs::write(dir.join("package.json"), "{ not json").unwrap();
        assert_eq!(package_script(dir, "test"), None);
    }

    #[test]
    fn finds_packages_up_to_the_app_root() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        let svc = app.join("services/users");
        fs::create_dir_all(&svc).unwrap();
        // Above the app root: not the app's.
        fs::write(tmp.path().join("package.json"), "{}").unwrap();
        fs::write(app.join("package.json"), "{}").unwrap();
        assert_eq!(
            package_dirs(&svc, &app).collect::<Vec<_>>(),
            [app.as_path()]
        );

        fs::write(svc.join("package.json"), "{}").unwrap();
        assert_eq!(
            package_dirs(&svc, &app).collect::<Vec<_>>(),
            [svc.as_path(), app.as_path()]
        );

        // A service outside the app has only its own.
        let outside = tmp.path().join("lib");
        fs::create_dir_all(&outside).unwrap();
        assert!(package_dirs(&outside, &app).next().is_none());
    }

    #[test]
    fn builds_commands() {
        assert_eq!(
            JsTool::Bun.script_command("test"),
            vec!["bun", "run", "test"]
        );
        assert_eq!(
            JsTool::Npm.script_command("test"),
            vec![if cfg!(windows) { "npm.cmd" } else { "npm" }, "run", "test"]
        );
        for (tool, unix, windows) in [
            (JsTool::Npm, "npm", "npm.cmd"),
            (JsTool::Pnpm, "pnpm", "pnpm.cmd"),
            (JsTool::Yarn, "yarn", "yarn.cmd"),
        ] {
            let args = vec!["a b".to_string(), "x&y".to_string()];
            let argv = tool.script_command_args("test:unit", &args);
            assert_eq!(argv[0], if cfg!(windows) { windows } else { unix });
            assert_eq!(&argv[1..3], ["run", "test:unit"]);
            assert_eq!(&argv[argv.len() - 2..], args);
            assert_eq!(
                argv.get(3).map(String::as_str) == Some("--"),
                tool == JsTool::Npm
            );
        }
    }
}
