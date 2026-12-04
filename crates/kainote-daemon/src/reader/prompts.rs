use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const BUILTIN_TRIAGE: &str = include_str!("../../prompts/triage.md");
const BUILTIN_EXTRACT: &str = include_str!("../../prompts/extract.md");
const BUILTIN_CONDENSE: &str = include_str!("../../prompts/condense.md");
const BUILTIN_BRIEF: &str = include_str!("../../prompts/brief.md");
const BUILTIN_SEARCH: &str = include_str!("../../prompts/search.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Triage,
    Extract,
    Condense,
    #[allow(dead_code)]
    Brief,
    Search,
}

impl PromptKind {
    pub fn filename(self) -> &'static str {
        match self {
            Self::Triage => "triage.md",
            Self::Extract => "extract.md",
            Self::Condense => "condense.md",
            Self::Brief => "brief.md",
            Self::Search => "search.md",
        }
    }

    pub fn builtin(self) -> &'static str {
        match self {
            Self::Triage => BUILTIN_TRIAGE,
            Self::Extract => BUILTIN_EXTRACT,
            Self::Condense => BUILTIN_CONDENSE,
            Self::Brief => BUILTIN_BRIEF,
            Self::Search => BUILTIN_SEARCH,
        }
    }
}

fn resolve_prompts_dir(
    prompts_dir: &str,
    data_dir: &Path,
    home_override: Option<&Path>,
) -> PathBuf {
    let trimmed = prompts_dir.trim();
    if trimmed == "~" {
        if let Some(h) = home_override {
            return h.to_path_buf();
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(h) = home_override {
            return h.join(rest);
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        data_dir.join(p)
    }
}

pub fn load_prompt(prompts_dir: &str, data_dir: &Path, kind: PromptKind) -> Result<String> {
    let trimmed = prompts_dir.trim();
    if trimmed.is_empty() {
        return Ok(kind.builtin().to_string());
    }
    let dir = resolve_prompts_dir(trimmed, data_dir, None);
    let candidate = dir.join(kind.filename());
    if candidate.is_file() {
        let content = fs::read_to_string(&candidate)
            .with_context(|| format!("failed reading prompt override {}", candidate.display()))?;
        return Ok(content);
    }
    Ok(kind.builtin().to_string())
}

pub fn render_prompt(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for &(key, val) in vars {
        let placeholder = format!("{{{{{key}}}}}");
        out = out.replace(&placeholder, val);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("kainote_{prefix}_{}", Uuid::new_v4()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            // Best-effort cleanup of test temporary directory.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn loads_all_builtin_prompts_when_prompts_dir_is_empty() {
        let tmp = TempDirGuard::new("prompts_builtin");
        let cases = [
            (PromptKind::Triage, "triage.md", "{{candidates}}"),
            (PromptKind::Extract, "extract.md", "\"key_details\""),
            (PromptKind::Condense, "condense.md", "ASD-STE100"),
            (PromptKind::Brief, "brief.md", "# X brief — {{date}}"),
            (PromptKind::Search, "search.md", "{{query}}"),
        ];
        for (kind, expected_file, expected_needle) in cases {
            assert_eq!(kind.filename(), expected_file);
            assert!(kind.builtin().contains(expected_needle));
            let loaded = load_prompt("   ", tmp.path(), kind).unwrap();
            assert_eq!(loaded, kind.builtin());
        }
    }

    #[test]
    fn overrides_single_prompt_and_falls_back_to_builtin_for_others() {
        let tmp = TempDirGuard::new("prompts_override");
        let custom_dir = tmp.path().join("custom_prompts");
        fs::create_dir_all(&custom_dir).unwrap();
        let custom_triage = "Custom triage for {{interests}} (max={{max_articles}})";
        fs::write(custom_dir.join("triage.md"), custom_triage).unwrap();

        // Absolute prompts_dir
        let dir_str = custom_dir.to_str().unwrap();
        assert_eq!(
            load_prompt(dir_str, tmp.path(), PromptKind::Triage).unwrap(),
            custom_triage
        );
        assert_eq!(
            load_prompt(dir_str, tmp.path(), PromptKind::Extract).unwrap(),
            PromptKind::Extract.builtin()
        );

        // Relative prompts_dir resolved against data_dir
        assert_eq!(
            load_prompt("custom_prompts", tmp.path(), PromptKind::Triage).unwrap(),
            custom_triage
        );
        assert_eq!(
            load_prompt("custom_prompts", tmp.path(), PromptKind::Search).unwrap(),
            PromptKind::Search.builtin()
        );

        // Leading ~/ resolution helper
        let fake_home = tmp.path().join("fake_home");
        assert_eq!(
            resolve_prompts_dir("~/my-prompts", tmp.path(), Some(&fake_home)),
            fake_home.join("my-prompts")
        );
    }

    #[test]
    fn render_prompt_substitutes_all_placeholders() {
        let rendered = render_prompt(
            PromptKind::Search.builtin(),
            &[
                ("limit", "5"),
                ("days", "7"),
                ("query", "LSM-tree compaction"),
                ("interests", "Database internals; Rust"),
            ],
        );
        assert!(rendered.contains("Find up to 5 recent (last 7 days)"));
        assert!(rendered.contains("\"LSM-tree compaction\""));
        assert!(rendered.contains("Reader's interests: Database internals; Rust."));
        assert!(!rendered.contains("{{limit}}"));
        assert!(!rendered.contains("{{query}}"));
    }
}
