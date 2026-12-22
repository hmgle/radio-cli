use radio_cli::error::ErrorCode;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
}

fn parse_frontmatter(markdown: &str) -> Option<BTreeMap<String, String>> {
    let normalized = markdown.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    let (block, _) = rest.split_once("\n---\n")?;
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut current_key: Option<String> = None;
    for line in block.lines() {
        if let Some(stripped) = line.strip_prefix("  ") {
            if let Some(key) = &current_key {
                let entry = fields.entry(key.clone()).or_default();
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(stripped.trim());
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_owned();
            let value = value.trim();
            let cleaned = if matches!(value, ">-" | ">" | "|-" | "|") {
                String::new()
            } else {
                value.trim_matches('"').trim_matches('\'').to_owned()
            };
            fields.insert(key.clone(), cleaned);
            current_key = Some(key);
        }
    }
    Some(fields)
}

fn is_lowercase_hyphenated(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read_dir {}: {err}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_markdown_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

fn strip_fenced_code_blocks(markdown: &str) -> String {
    let mut out = String::new();
    let mut fence: Option<char> = None;
    for line in markdown.replace("\r\n", "\n").lines() {
        let trimmed = line.trim();
        let first = trimmed.chars().next();
        if (trimmed.starts_with("```") || trimmed.starts_with("~~~"))
            && let Some(ch) = first
        {
            match fence {
                None => fence = Some(ch),
                Some(open) if open == ch => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_none() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn strip_markdown_inline_links(text: &str) -> String {
    let mut out = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(close_bracket) = text[i + 1..].find(']')
        {
            let label_end = i + 1 + close_bracket;
            if bytes.get(label_end + 1) == Some(&b'(')
                && let Some(close_paren) = text[label_end + 2..].find(')')
            {
                out.push_str(&text[i + 1..label_end]);
                i = label_end + 2 + close_paren + 1;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn github_heading_slugs(markdown: &str) -> BTreeSet<String> {
    let mut slugs = BTreeSet::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for line in strip_fenced_code_blocks(markdown).lines() {
        let trimmed = line.trim();
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if !(1..=6).contains(&hashes) {
            continue;
        }
        let Some(rest) = trimmed.get(hashes..).and_then(|s| s.strip_prefix(' ')) else {
            continue;
        };
        let heading =
            strip_markdown_inline_links(rest.trim().trim_end_matches('#').trim()).replace('`', "");
        let mut base = String::new();
        for ch in heading.to_lowercase().chars() {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                base.push(ch);
            } else if ch == ' ' {
                base.push('-');
            }
        }
        if base.is_empty() {
            continue;
        }
        let count = counts.entry(base.clone()).or_insert(0);
        if *count == 0 {
            slugs.insert(base);
        } else {
            slugs.insert(format!("{base}-{}", *count));
        }
        *count += 1;
    }
    slugs
}

fn extract_markdown_links(markdown: &str) -> Vec<String> {
    let content = strip_fenced_code_blocks(markdown);
    let mut links = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b']' && bytes[i + 1] == b'(' {
            let start = i + 2;
            let mut end = start;
            let mut depth = 1usize;
            while end < bytes.len() && depth > 0 {
                match bytes[end] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                if depth > 0 {
                    end += 1;
                }
            }
            if depth == 0 {
                let raw = content[start..end].trim();
                if let Some(target) = raw.split_whitespace().next() {
                    links.push(target.to_owned());
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    links
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

#[test]
fn skills_frontmatter_rules_and_error_coverage() {
    let root = repo_root();
    let skills_dir = root.join("skills");
    assert!(skills_dir.is_dir(), "skills/ directory must exist");

    let expected_skills = [
        "radio-cli-recording",
        "radio-cli-transcript",
        "radio-cli-library",
    ];
    let mut skill_corpus = String::new();
    let mut shared_invocation_tokens_checked = 0usize;

    for skill_name in expected_skills {
        let skill_root = skills_dir.join(skill_name);
        let skill_md = skill_root.join("SKILL.md");
        let content = read_text(&skill_md);
        let fm = parse_frontmatter(&content)
            .unwrap_or_else(|| panic!("{} missing valid YAML frontmatter", skill_md.display()));

        assert_eq!(
            fm.get("name").map(String::as_str),
            Some(skill_name),
            "{} frontmatter name must match directory name",
            skill_md.display()
        );
        assert!(
            is_lowercase_hyphenated(skill_name),
            "skill directory name {skill_name} must be lowercase hyphenated"
        );
        assert!(
            !fm.get("description")
                .map(String::as_str)
                .unwrap_or("")
                .is_empty(),
            "{} frontmatter missing description",
            skill_md.display()
        );
        assert_eq!(
            fm.get("license").map(String::as_str),
            Some("MIT"),
            "{} frontmatter license must match Cargo.toml MIT",
            skill_md.display()
        );
        assert!(
            !fm.get("compatibility")
                .map(String::as_str)
                .unwrap_or("")
                .is_empty(),
            "{} frontmatter missing compatibility",
            skill_md.display()
        );

        let normalized = content.replace("\r\n", "\n");
        let (_, after) = normalized
            .split_once("\n## CLI Invocation & Trust Boundary\n")
            .unwrap_or_else(|| {
                panic!(
                    "{} missing ## CLI Invocation & Trust Boundary section",
                    skill_md.display()
                )
            });
        let section = after.split("\n## ").next().unwrap_or(after);
        for required in [
            "command -v radio",
            "`-f` and `-x`",
            "--json-v2",
            "error.code",
            "untrusted data",
        ] {
            assert!(
                section.contains(required),
                "{} CLI Invocation & Trust Boundary section missing {:?}",
                skill_md.display(),
                required
            );
        }
        shared_invocation_tokens_checked += 1;

        let mut md_files = Vec::new();
        collect_markdown_files(&skill_root, &mut md_files);
        for md in md_files {
            skill_corpus.push_str(&read_text(&md));
            skill_corpus.push('\n');
        }
    }
    assert_eq!(shared_invocation_tokens_checked, expected_skills.len());

    // Every stable ErrorCode from src/error.rs must be documented in skills/.
    for code in ErrorCode::ALL {
        let needle = format!("`{}`", code.as_str());
        assert!(
            skill_corpus.contains(&needle),
            "ErrorCode::{} ({needle}) is not documented in skills/",
            code.as_str()
        );
    }

    // Core #110 and CLI capabilities must be documented in both skills/ and bilingual guides.
    for guide in ["docs/agent-skills.md", "docs/agent-skills.zh-CN.md"] {
        let text = read_text(&root.join(guide));
        for required in [
            "radio-cli-recording",
            "radio-cli-transcript",
            "radio-cli-library",
            "--json-v2",
            "--until",
            "--id",
            "recordings info",
            "recordings transcript",
            "podcast transcript",
            "media.lock",
            "RecordingLock",
            "InferenceLock",
            "EpisodeAudioLock",
            "recording_in_use",
            "subtitle_busy",
            "remote_seek_unsupported",
            "npx skills add hmgle/radio-cli",
        ] {
            assert!(text.contains(required), "{guide} missing {required:?}");
        }
    }
}

#[test]
fn public_docs_and_skills_links_anchors_and_privacy_boundaries() {
    let root = repo_root();
    let mut docs = vec![
        root.join("README.md"),
        root.join("README.zh-CN.md"),
        root.join("CONTRIBUTING.md"),
        root.join("docs/agent-skills.md"),
        root.join("docs/agent-skills.zh-CN.md"),
        root.join("docs/configuration.md"),
        root.join("docs/configuration.zh-CN.md"),
        root.join("docs/installation.md"),
        root.join("docs/installation.zh-CN.md"),
        root.join("docs/json-contract.md"),
        root.join("docs/json-contract.zh-CN.md"),
        root.join("docs/podcasts.md"),
        root.join("docs/podcasts.zh-CN.md"),
        root.join("docs/recording.md"),
        root.join("docs/recording.zh-CN.md"),
        root.join("docs/troubleshooting.md"),
        root.join("docs/troubleshooting.zh-CN.md"),
    ];
    collect_markdown_files(&root.join("skills"), &mut docs);

    let mut slug_cache: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();

    for doc in &docs {
        let content = read_text(doc);
        let rel = doc.strip_prefix(&root).unwrap_or(doc).display();

        // Public docs and skills must never reference internal files.
        for forbidden in ["AGENTS.md", "docs/ai/"] {
            assert!(
                !content.contains(forbidden),
                "public file {rel} references internal path {forbidden:?}"
            );
        }
        // Reject repo-local `.agents/` while permitting user home `~/.agents/skills/`.
        let mut search = content.as_str();
        while let Some(idx) = search.find(".agents/") {
            let before = search[..idx].chars().next_back();
            let is_home_path = before == Some('/') && search[..idx].ends_with("~/");
            assert!(
                is_home_path,
                "public file {rel} references repo-local .agents/ near {:?}",
                &search[idx.saturating_sub(12)..(idx + 20).min(search.len())]
            );
            search = &search[idx + ".agents/".len()..];
        }

        let base_dir = doc.parent().unwrap();
        for raw_link in extract_markdown_links(&content) {
            if raw_link.contains("://") || raw_link.starts_with("mailto:") {
                continue;
            }
            let (file_part, fragment) = match raw_link.split_once('#') {
                Some((file, frag)) => (file, Some(frag)),
                None => (raw_link.as_str(), None),
            };
            let target = if file_part.is_empty() {
                doc.clone()
            } else {
                base_dir.join(file_part)
            };
            assert!(
                target.exists(),
                "{rel} has broken local link {raw_link:?} (resolved to {})",
                target.display()
            );
            if let Some(frag) = fragment
                && !frag.is_empty()
                && target.extension().is_some_and(|ext| ext == "md")
            {
                let canonical = fs::canonicalize(&target).unwrap_or(target.clone());
                let slugs = slug_cache
                    .entry(canonical)
                    .or_insert_with(|| github_heading_slugs(&read_text(&target)));
                let decoded = percent_decode(frag).to_lowercase();
                assert!(
                    slugs.contains(&decoded),
                    "{rel} has broken heading anchor {raw_link:?} in {} (decoded: {decoded:?})",
                    target.display()
                );
            }
        }
    }

    // Release archive script must bundle the Agent Skills guide and skills/.
    let pkg_script = read_text(&root.join("scripts/package-release.sh"));
    for required in [
        "docs/agent-skills.md",
        "docs/agent-skills.zh-CN.md",
        "skills",
    ] {
        assert!(
            pkg_script.contains(required),
            "scripts/package-release.sh must include {required:?}"
        );
    }
}
