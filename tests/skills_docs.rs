use radio_cli::{error::ErrorCode, model::Recording, recorder::parse_recording_id, store::Store};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
}

fn radio_cmd(data_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_radio"));
    cmd.args([
        "--lang",
        "en",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--config",
        data_dir.join("missing-or-unused.toml").to_str().unwrap(),
    ]);
    cmd
}

fn radio_isolated(data_dir: &Path) -> Command {
    let cfg = data_dir.join("test.toml");
    if !cfg.exists() {
        fs::write(&cfg, "").unwrap();
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_radio"));
    cmd.args([
        "--lang",
        "en",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--config",
        cfg.to_str().unwrap(),
    ]);
    cmd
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

fn parse_git_archive_paths(script: &str) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    let mut collecting = false;
    for raw_line in script.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("git archive HEAD") {
            collecting = true;
            let before_pipe = rest.split('|').next().unwrap_or(rest);
            for tok in before_pipe.split_whitespace() {
                if tok != "\\" {
                    paths.insert(tok.to_owned());
                }
            }
            if rest.contains('|') || !line.ends_with('\\') {
                collecting = false;
            }
        } else if collecting {
            let before_pipe = line.split('|').next().unwrap_or(line);
            for tok in before_pipe.split_whitespace() {
                if tok != "\\" {
                    paths.insert(tok.to_owned());
                }
            }
            if line.contains('|') || !line.ends_with('\\') {
                collecting = false;
            }
        }
    }
    paths
}

fn validate_archive_dir(root: &Path, dir: &Path, count: &mut usize) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|err| format!("failed to read archived directory {}: {err}", dir.display()))?
        .map(|entry| {
            entry
                .map(|e| e.path())
                .map_err(|err| format!("failed to read entry in {}: {err}", dir.display()))
        })
        .collect::<Result<_, _>>()?;
    entries.sort();
    for path in entries {
        let meta = fs::metadata(&path)
            .map_err(|err| format!("archived entry {} is unreadable: {err}", path.display()))?;
        if meta.is_dir() {
            validate_archive_dir(root, &path, count)?;
        } else if meta.is_file() {
            if meta.len() == 0 {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                return Err(format!("archived file {:?} is empty", rel.display()));
            }
            *count += 1;
        } else {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            return Err(format!(
                "archived entry {:?} is not a regular file or directory",
                rel.display()
            ));
        }
    }
    Ok(())
}

fn validate_release_archive_paths(root: &Path, archived: &BTreeSet<String>) -> Result<(), String> {
    if archived.is_empty() {
        return Err("scripts/package-release.sh git archive path list is empty".to_owned());
    }
    for required in [
        "docs/agent-skills.md",
        "docs/agent-skills.zh-CN.md",
        "skills",
    ] {
        if !archived.contains(required) {
            return Err(format!(
                "scripts/package-release.sh git archive list missing exact path {required:?} (parsed: {archived:?})"
            ));
        }
    }
    for rel in archived {
        let full = root.join(rel);
        let meta = fs::metadata(&full).map_err(|err| {
            format!("archived path {rel:?} does not exist or is unreadable: {err}")
        })?;
        if meta.is_file() {
            if meta.len() == 0 {
                return Err(format!("archived file {rel:?} is empty"));
            }
        } else if meta.is_dir() {
            let mut file_count = 0usize;
            validate_archive_dir(root, &full, &mut file_count)?;
            if file_count == 0 {
                return Err(format!("archived directory {rel:?} contains no files"));
            }
        } else {
            return Err(format!(
                "archived path {rel:?} is neither a regular file nor a directory"
            ));
        }
    }
    Ok(())
}

#[test]
fn skills_frontmatter_rules_contracts_and_error_coverage() {
    let root = repo_root();
    let skills_dir = root.join("skills");
    assert!(skills_dir.is_dir(), "skills/ directory must exist");

    let expected_skills = [
        "radio-cli-recording",
        "radio-cli-transcript",
        "radio-cli-library",
    ];
    let mut skill_corpus = String::new();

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

        let mut md_files = Vec::new();
        collect_markdown_files(&skill_root, &mut md_files);
        for md in md_files {
            skill_corpus.push_str(&read_text(&md));
            skill_corpus.push('\n');
        }
    }

    // Every ErrorCode in src/error.rs must be accounted for in skills/ (distinguishing
    // CLI-visible vs. Clap-wrapped/TUI-only codes).
    for code in ErrorCode::ALL {
        let needle = format!("`{}`", code.as_str());
        assert!(
            skill_corpus.contains(&needle),
            "ErrorCode::{} ({needle}) is not documented in skills/",
            code.as_str()
        );
    }

    // Verify specific behavioral guidance that prevents agent pitfalls.
    let rec_skill = read_text(&skills_dir.join("radio-cli-recording/SKILL.md"));
    let rec_ref =
        read_text(&skills_dir.join("radio-cli-recording/references/recording-contract.md"));
    for required in [
        "general_error",
        "recovery_pending",
        "tr '[:upper:]' '[:lower:]'",
        "can coexist",
        "subtitle_busy",
    ] {
        assert!(
            rec_skill.contains(required) || rec_ref.contains(required),
            "recording skill/ref missing critical guidance {required:?}"
        );
    }
    assert!(
        rec_ref.contains("--on-active")
            && rec_ref.contains("mkdir -p")
            && rec_ref.contains("/proc/sys/kernel/random/uuid")
            && rec_ref.contains("test -n \"$REC_ID\""),
        "recording scheduler templates must distinguish delayed start, create log dir, and guard UUID generation"
    );
    assert!(
        !rec_ref.contains("$(uuidgen | tr") && !rec_skill.contains("$(uuidgen | tr"),
        "must not pipe uuidgen directly to tr without checking generator exit status"
    );
    // Verify crontab(5) fenced blocks contain no unescaped `%`.
    if let Some((_, after_cron)) = rec_ref.split_once("```cron\n")
        && let Some((cron_block, _)) = after_cron.split_once("\n```")
    {
        let mut prev_backslash = false;
        for ch in cron_block.chars() {
            assert!(
                ch != '%' || prev_backslash,
                "crontab example contains unescaped '%': {cron_block}"
            );
            prev_backslash = ch == '\\' && !prev_backslash;
        }
    } else {
        panic!("recording-contract.md missing ```cron example block");
    }

    let tr_skill = read_text(&skills_dir.join("radio-cli-transcript/SKILL.md"));
    let tr_ref =
        read_text(&skills_dir.join("radio-cli-transcript/references/transcript-contract.md"));
    for required in [
        "v0.15.0",
        "recordings transcript --help",
        "requested window",
        "15-second",
        "101",
        "has_more",
        "WEBVTT",
        "1..=N",
    ] {
        assert!(
            tr_skill.contains(required) || tr_ref.contains(required),
            "transcript skill/ref missing critical guidance {required:?}"
        );
    }

    let lib_skill = read_text(&skills_dir.join("radio-cli-library/SKILL.md"));
    for required in ["skip_intro", "skip_outro", "position_ms", "data\":[]"] {
        assert!(
            lib_skill.contains(required),
            "library skill missing critical guidance {required:?}"
        );
    }

    // Bilingual guides must stay synchronized on core contracts.
    for guide in ["docs/agent-skills.md", "docs/agent-skills.zh-CN.md"] {
        let text = read_text(&root.join(guide));
        for required in [
            "radio-cli-recording",
            "radio-cli-transcript",
            "radio-cli-library",
            "--json-v2",
            "v0.15.0",
            "has_more",
            "general_error",
            "recovery_pending",
            "skip_intro",
            "skip_outro",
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
fn public_docs_and_skills_links_anchors_privacy_and_release_archive_paths() {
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

    // Parse exact `git archive HEAD ...` path arguments in scripts/package-release.sh
    // and verify every archived input exists and is non-empty.
    let pkg_script = read_text(&root.join("scripts/package-release.sh"));
    let archived = parse_git_archive_paths(&pkg_script);
    validate_release_archive_paths(&root, &archived).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn release_archive_path_validation_rejects_missing_and_empty_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let script = r#"
git archive HEAD SECURITY.md \
    docs/agent-skills.md docs/agent-skills.zh-CN.md \
    locales/LICENSE.unicode \
    skills | tar -x -C "$release_dir"
"#;
    let archived = parse_git_archive_paths(script);

    let write = |rel: &str, content: &[u8]| {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
    };
    write("SECURITY.md", b"# Security\n");
    write("docs/agent-skills.md", b"# Skills\n");
    write("docs/agent-skills.zh-CN.md", b"# Skills ZH\n");
    write("locales/LICENSE.unicode", b"Unicode license\n");
    write("skills/radio-cli-library/SKILL.md", b"# Skill\n");

    assert!(validate_release_archive_paths(root, &archived).is_ok());

    // Deleting a non-docs archive input must be caught.
    fs::remove_file(root.join("SECURITY.md")).unwrap();
    let err = validate_release_archive_paths(root, &archived).unwrap_err();
    assert!(err.contains("SECURITY.md"), "{err}");
    write("SECURITY.md", b"# Security\n");

    // Emptying an archived regular file must be caught.
    write("locales/LICENSE.unicode", b"");
    let err = validate_release_archive_paths(root, &archived).unwrap_err();
    assert!(
        err.contains("locales/LICENSE.unicode") && err.contains("empty"),
        "{err}"
    );
    write("locales/LICENSE.unicode", b"Unicode license\n");

    // Emptying a file inside an archived directory must be caught.
    write("skills/radio-cli-library/SKILL.md", b"");
    let err = validate_release_archive_paths(root, &archived).unwrap_err();
    assert!(err.contains("SKILL.md") && err.contains("empty"), "{err}");

    // Removing all files from an archived directory must be caught.
    fs::remove_file(root.join("skills/radio-cli-library/SKILL.md")).unwrap();
    let err = validate_release_archive_paths(root, &archived).unwrap_err();
    assert!(err.contains("skills") && err.contains("no files"), "{err}");
}

#[test]
fn documented_cli_contracts_match_actual_offline_binary_behavior() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Malformed --id, --duration, --until fail CLI parsing with usage_error (exit 2).
    for extra in [["--id", "bad"], ["--duration", "bad"], ["--until", "bad"]] {
        let out = radio_isolated(dir.path())
            .args([
                "--json-v2",
                "record",
                "00000000-0000-0000-0000-000000000000",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{extra:?}");
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["ok"], false);
        assert_eq!(j["error"]["code"], "usage_error", "{extra:?}");
    }

    // 2. Past --until -> until_expired (exit 1); >365d --until -> duration_range (exit 2).
    //    Use relative timestamps so this test never expires.
    let now = jiff::Timestamp::now();
    let past_ts = (now - jiff::SignedDuration::from_hours(1)).to_string();
    let far_ts = (now + jiff::SignedDuration::from_hours(366 * 24)).to_string();
    let past = radio_isolated(dir.path())
        .args([
            "--json-v2",
            "record",
            "00000000-0000-0000-0000-000000000000",
            "--until",
            &past_ts,
        ])
        .output()
        .unwrap();
    assert_eq!(past.status.code(), Some(1));
    let past_j: serde_json::Value = serde_json::from_slice(&past.stdout).unwrap();
    assert_eq!(past_j["error"]["code"], "until_expired");

    let far = radio_isolated(dir.path())
        .args([
            "--json-v2",
            "record",
            "00000000-0000-0000-0000-000000000000",
            "--until",
            &far_ts,
        ])
        .output()
        .unwrap();
    assert_eq!(far.status.code(), Some(2));
    let far_j: serde_json::Value = serde_json::from_slice(&far.stdout).unwrap();
    assert_eq!(far_j["error"]["code"], "duration_range");

    // 2b. Verify --help capability hint matches what radio-cli-transcript documents.
    let help = radio_isolated(dir.path())
        .args(["recordings", "transcript", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_txt.contains("for the requested window"),
        "recordings transcript --help missing windowed capability hint: {help_txt}"
    );

    // 3. Unknown station on record & info returns station_not_found (exit 1);
    //    search on an empty DB returns ok: true, data: [] (exit 0).
    let unknown_rec = radio_isolated(dir.path())
        .args([
            "--json-v2",
            "record",
            "00000000-0000-0000-0000-000000000000",
            "--duration",
            "10s",
        ])
        .output()
        .unwrap();
    assert_eq!(unknown_rec.status.code(), Some(1));
    let unknown_j: serde_json::Value = serde_json::from_slice(&unknown_rec.stdout).unwrap();
    assert_eq!(unknown_j["error"]["code"], "station_not_found");

    let empty_search = radio_isolated(dir.path())
        .args(["--json-v2", "search", "jazz"])
        .output()
        .unwrap();
    assert_eq!(empty_search.status.code(), Some(0));
    let search_j: serde_json::Value = serde_json::from_slice(&empty_search.stdout).unwrap();
    assert_eq!(search_j["ok"], true);
    assert_eq!(search_j["data"], serde_json::json!([]));

    // 4. Uppercase UUID normalization & exact lookup semantics.
    let upper = "550E8400-E29B-41D4-A716-446655440000";
    let lower = parse_recording_id(upper).unwrap();
    assert_eq!(lower, "550e8400-e29b-41d4-a716-446655440000");

    // 5. recordings recover failure under --json-v2 emits general_error (exit 1) with NO data.warnings;
    //    recordings info reveals recovery_pending and error on exact lowercase ID.
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let broken_rec = Recording {
        id: lower.clone(),
        stationuuid: "st-1".into(),
        station_name: "Radio".into(),
        track: None,
        source_url_resolved: "https://example.test/live".into(),
        started_at: "2026-12-18T09:00:00+00:00".into(),
        stopped_at: Some("2026-12-18T09:01:00+00:00".into()),
        media_duration_ms: Some(10_000),
        codec: "mp3".into(),
        container: "mp3".into(),
        path: dir.path().join("missing.mp3.part").to_string_lossy().into(),
        final_path: Some(dir.path().join("missing.mp3").to_string_lossy().into()),
        size_bytes: 123,
        status: "finalizing".into(),
        error: Some("disk full".into()),
        reconnects: 0,
        recovery_pending: true,
        requested_duration_ms: None,
        requested_until: None,
    };
    store.save_recording(&broken_rec).unwrap();

    let recover = radio_isolated(dir.path())
        .args(["--json-v2", "recordings", "recover"])
        .output()
        .unwrap();
    assert_eq!(recover.status.code(), Some(1));
    let rec_j: serde_json::Value = serde_json::from_slice(&recover.stdout).unwrap();
    assert_eq!(rec_j["ok"], false);
    assert_eq!(rec_j["error"]["code"], "general_error");
    assert!(rec_j.get("data").is_none());

    let info_upper = radio_isolated(dir.path())
        .args(["--json-v2", "recordings", "info", upper])
        .output()
        .unwrap();
    assert_eq!(info_upper.status.code(), Some(1));
    let info_upper_j: serde_json::Value = serde_json::from_slice(&info_upper.stdout).unwrap();
    assert_eq!(info_upper_j["error"]["code"], "recording_not_found");

    let info_lower = radio_isolated(dir.path())
        .args(["--json-v2", "recordings", "info", &lower])
        .output()
        .unwrap();
    assert!(info_lower.status.success());
    let info_lower_j: serde_json::Value = serde_json::from_slice(&info_lower.stdout).unwrap();
    assert_eq!(info_lower_j["data"]["recovery_pending"], true);

    // 6. Paginated export with 101 cues: default limit is 100 (even with coverage=complete),
    //    SRT restarts numbering at 1 on page 2, and VTT repeats WEBVTT header on page 2.
    let audio = dir.path().join("clip-101.mp3");
    fs::write(&audio, b"dummy").unwrap();
    let rec_101 = Recording {
        id: "rec-101".into(),
        stationuuid: "st-1".into(),
        station_name: "Radio".into(),
        track: None,
        source_url_resolved: "https://example.test/live".into(),
        started_at: "2026-12-18T09:00:00+00:00".into(),
        stopped_at: Some("2026-12-18T09:10:00+00:00".into()),
        media_duration_ms: Some(200_000),
        codec: "mp3".into(),
        container: "mp3".into(),
        path: audio.to_string_lossy().into(),
        final_path: None,
        size_bytes: 5,
        status: "complete".into(),
        error: None,
        reconnects: 0,
        recovery_pending: false,
        requested_duration_ms: None,
        requested_until: None,
    };
    store.save_recording(&rec_101).unwrap();
    let cache_key = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"rec-101"));
    let cache_dir = dir.path().join("recordings/transcripts");
    fs::create_dir_all(&cache_dir).unwrap();
    let segments: Vec<_> = (0u64..101)
        .map(|i| {
            serde_json::json!({
                "epoch": 0,
                "start_ms": i * 1_000,
                "end_ms": i * 1_000 + 500,
                "text": format!("Line {}", i + 1)
            })
        })
        .collect();
    fs::write(
        cache_dir.join(format!("{cache_key}.json")),
        serde_json::json!({
            "version": 1,
            "path": rec_101.path,
            "size_bytes": rec_101.size_bytes,
            "source": "local-asr",
            "language": "en",
            "segments": segments
        })
        .to_string(),
    )
    .unwrap();

    let page1_v2 = radio_isolated(dir.path())
        .args(["--json-v2", "recordings", "transcript", "rec-101"])
        .output()
        .unwrap();
    assert!(page1_v2.status.success());
    let p1_j: serde_json::Value = serde_json::from_slice(&page1_v2.stdout).unwrap();
    assert_eq!(p1_j["data"]["coverage"], "complete");
    assert_eq!(p1_j["data"]["total"], 101);
    assert_eq!(p1_j["data"]["items"].as_array().unwrap().len(), 100);
    assert_eq!(p1_j["data"]["has_more"], true);

    let srt_p1 = radio_isolated(dir.path())
        .args(["recordings", "transcript", "rec-101", "--format", "srt"])
        .output()
        .unwrap();
    let srt_p1_txt = String::from_utf8_lossy(&srt_p1.stdout);
    assert!(srt_p1_txt.contains("Line 100"));
    assert!(!srt_p1_txt.contains("Line 101"));

    let srt_p2 = radio_isolated(dir.path())
        .args([
            "recordings",
            "transcript",
            "rec-101",
            "--offset",
            "100",
            "--format",
            "srt",
        ])
        .output()
        .unwrap();
    let srt_p2_txt = String::from_utf8_lossy(&srt_p2.stdout);
    assert!(srt_p2_txt.starts_with("1\n"));
    assert!(srt_p2_txt.contains("Line 101"));

    let vtt_p2 = radio_isolated(dir.path())
        .args([
            "recordings",
            "transcript",
            "rec-101",
            "--offset",
            "100",
            "--format",
            "vtt",
        ])
        .output()
        .unwrap();
    let vtt_p2_txt = String::from_utf8_lossy(&vtt_p2.stdout);
    assert!(vtt_p2_txt.starts_with("WEBVTT\n\n"));

    // Silence unused helper warning if removed; keep config-file error probe as sanity check.
    let missing_cfg = radio_cmd(dir.path())
        .args(["--json-v2", "doctor"])
        .output()
        .unwrap();
    assert_eq!(missing_cfg.status.code(), Some(1));
    let cfg_j: serde_json::Value = serde_json::from_slice(&missing_cfg.stdout).unwrap();
    assert_eq!(cfg_j["error"]["code"], "read_config");
}
