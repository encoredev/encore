//! Optional, local hints. Only the language filter and the user's own query
//! are sent to the index. Never forward a manifest, path or dependency list.
use crate::service::Lang;
use std::path::Path;

#[derive(Default)]
pub(super) struct Project {
    pub lang: Option<Lang>,
    pub packages: Vec<&'static str>,
}

impl Project {
    pub fn detect(dir: &Path) -> Self {
        let Ok(root) = crate::find_app_root_from(dir.to_path_buf()) else {
            return Self::default();
        };
        let service = dir
            .ancestors()
            .take_while(|p| p.starts_with(&root))
            .find(|p| p.join("encore.service.json").is_file());
        let nearby = service.unwrap_or(&root);
        let mut project = Self::default();
        for file in [
            "encore.service.json",
            "package.json",
            "pyproject.toml",
            "requirements.txt",
            "go.mod",
            "Cargo.toml",
        ] {
            let path = nearby.join(file);
            if !path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024)
            {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            if file == "encore.service.json" {
                use clap::ValueEnum;
                project.lang = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| Lang::from_str(v["lang"].as_str()?, false).ok());
                continue;
            }
            let lower = text.to_ascii_lowercase();
            let names: std::collections::HashSet<_> =
                lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
            for name in [
                "fastapi",
                "django",
                "flask",
                "sqlalchemy",
                "psycopg",
                "fastify",
                "express",
                "prisma",
                "drizzle",
                "axum",
                "gin",
                "gorm",
                "clickhouse",
                "postgres",
            ] {
                if names.contains(name) && !project.packages.contains(&name) {
                    project.packages.push(name);
                }
            }
        }
        if project.lang.is_none()
            && let Ok(langs) = crate::app::llm_rules::covered(Some(&root), &[])
            && let [lang] = langs.as_slice()
        {
            project.lang = Some(*lang);
        }
        project
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefers_nearest_service_in_a_polyglot_app() {
        let app = tempfile::tempdir().unwrap();
        let write = |path: &str, s: &str| std::fs::write(app.path().join(path), s).unwrap();
        write("encore.app.json", "{}");
        for (dir, lang) in [("backend", "python"), ("other", "go")] {
            std::fs::create_dir(app.path().join(dir)).unwrap();
            write(
                &format!("{dir}/encore.service.json"),
                &format!(r#"{{"lang":"{lang}"}}"#),
            );
        }
        write("backend/requirements.txt", "fastapi==1\npsycopg\n");
        assert!(Project::detect(app.path()).lang.is_none());
        let p = Project::detect(&app.path().join("backend"));
        assert_eq!(p.lang, Some(Lang::Python));
        assert_eq!(p.packages, ["fastapi", "psycopg"]);
    }
}
