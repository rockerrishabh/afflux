//! Declarative Packagizer-lite rule engine and automatic package-name grouping.
//!
//! Zero regex dependencies: wildcard matching uses a linear-time iterative glob matcher
//! (`*` matches any sequence, `?` matches any single character) immune to ReDoS.

use serde::{Deserialize, Serialize};

/// Persisted declarative rule evaluated when links enter LinkGrabber or start downloading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackagizerRuleRecord {
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub priority: i32,
    /// Optional host glob (case-insensitive, e.g. `*.blender.org`).
    pub host_pattern: Option<String>,
    /// Optional filename glob (case-insensitive, e.g. `keynote-*.mkv`).
    pub glob_pattern: Option<String>,
    /// Optional comma-separated extensions without leading dots (e.g. `zip,7z,tar`).
    pub extension: Option<String>,
    /// Optional MIME prefix match (case-insensitive, e.g. `video/`).
    pub mime_prefix: Option<String>,
    /// Optional minimum known size in bytes.
    pub min_size_bytes: Option<u64>,
    pub target_category: Option<String>,
    pub target_dir: Option<String>,
    pub target_queue_id: Option<u64>,
    pub target_priority: Option<i32>,
    pub auto_extract: bool,
    /// Optional override package name template (`{name}` = inferred package, `{host}` = host).
    pub package_template: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Candidate item evaluated against [`PackagizerRuleRecord`]s.
#[derive(Debug, Clone)]
pub struct PackagizerCandidate<'a> {
    pub host: &'a str,
    pub filename: &'a str,
    pub mime_type: Option<&'a str>,
    pub size_bytes: Option<u64>,
}

/// Resolved overrides produced by matching enabled rules (highest priority wins per field).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackagizerOutcome {
    pub matched_rule_name: Option<String>,
    pub category: Option<String>,
    pub output_dir: Option<String>,
    pub queue_id: Option<u64>,
    pub priority: Option<i32>,
    pub auto_extract: bool,
    pub package_name: Option<String>,
}

/// Iterative linear-time ASCII-case-insensitive glob match supporting `*` and `?`.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn file_extension_lower(filename: &str) -> String {
    let lower = filename.trim().to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if lower.ends_with(compound) {
            return compound.trim_start_matches('.').to_string();
        }
    }
    lower
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_string())
        .unwrap_or_default()
}

fn rule_matches(rule: &PackagizerRuleRecord, c: &PackagizerCandidate<'_>) -> bool {
    if !rule.enabled {
        return false;
    }
    if let Some(hp) = rule
        .host_pattern
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !glob_matches(hp, c.host)
    {
        return false;
    }
    if let Some(gp) = rule
        .glob_pattern
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !glob_matches(gp, c.filename)
    {
        return false;
    }
    if let Some(exts) = rule
        .extension
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let actual = file_extension_lower(c.filename);
        let matches_any = exts
            .split(',')
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .any(|e| e == actual || actual.ends_with(&format!(".{e}")));
        if !matches_any {
            return false;
        }
    }
    if let Some(mp) = rule
        .mime_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some(actual) = c.mime_type else {
            return false;
        };
        if !actual
            .to_ascii_lowercase()
            .starts_with(&mp.to_ascii_lowercase())
        {
            return false;
        }
    }
    if let Some(min_sz) = rule.min_size_bytes {
        let Some(actual) = c.size_bytes else {
            return false;
        };
        if actual < min_sz {
            return false;
        }
    }
    true
}

/// Evaluates enabled rules sorted by descending `priority`, then ascending `id`.
pub fn apply_rules(
    rules: &[PackagizerRuleRecord],
    candidate: &PackagizerCandidate<'_>,
) -> PackagizerOutcome {
    let mut ordered: Vec<&PackagizerRuleRecord> = rules.iter().filter(|r| r.enabled).collect();
    ordered.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));

    let mut out = PackagizerOutcome::default();
    let inferred = infer_package_name(candidate.filename, candidate.host);
    for rule in ordered {
        if !rule_matches(rule, candidate) {
            continue;
        }
        if out.matched_rule_name.is_none() {
            out.matched_rule_name = Some(rule.name.clone());
        }
        if out.category.is_none() {
            out.category = rule.target_category.clone().filter(|s| !s.is_empty());
        }
        if out.output_dir.is_none() {
            out.output_dir = rule.target_dir.clone().filter(|s| !s.is_empty());
        }
        if out.queue_id.is_none() {
            out.queue_id = rule.target_queue_id;
        }
        if out.priority.is_none() {
            out.priority = rule.target_priority;
        }
        if rule.auto_extract {
            out.auto_extract = true;
        }
        if out.package_name.is_none()
            && let Some(tpl) = rule
                .package_template
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let expanded = tpl
                .replace("{name}", &inferred)
                .replace("{host}", candidate.host);
            let clean = expanded.trim();
            if !clean.is_empty() {
                out.package_name = Some(clean.to_string());
            }
        }
    }
    out
}

/// Infers a clean package name from a filename by stripping compound extensions,
/// multi-part suffixes (`.part01`, `.001`), and trailing copy numbers (` (1)`).
pub fn infer_package_name(filename: &str, host: &str) -> String {
    let mut stem = filename.trim();
    if stem.is_empty() {
        return if host.trim().is_empty() {
            "Package".to_string()
        } else {
            host.trim().to_string()
        };
    }

    let lower = stem.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if lower.ends_with(compound) && stem.len() > compound.len() {
            stem = &stem[..stem.len() - compound.len()];
            break;
        }
    }
    if let Some((base, ext)) = stem.rsplit_once('.')
        && !base.is_empty()
        && ext.len() <= 6
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
    {
        // Handle numeric split volumes like `archive.7z.001` or `data.zip.002`.
        if ext.chars().all(|c| c.is_ascii_digit()) {
            stem = base;
            if let Some((base2, ext2)) = stem.rsplit_once('.')
                && matches!(
                    ext2.to_ascii_lowercase().as_str(),
                    "zip" | "7z" | "rar" | "tar" | "gz" | "xz"
                )
            {
                stem = base2;
            }
        } else {
            stem = base;
        }
    }

    // Strip `.part01` / `.part1` style multi-volume markers.
    if let Some((base, tail)) = stem.rsplit_once(".part")
        && !base.is_empty()
        && !tail.is_empty()
        && tail.chars().all(|c| c.is_ascii_digit())
    {
        stem = base;
    }

    // Strip trailing ` (1)` collision suffixes.
    if let Some(open) = stem.rfind(" (")
        && stem.ends_with(')')
    {
        let digits = &stem[open + 2..stem.len() - 1];
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && open > 0 {
            stem = &stem[..open];
        }
    }

    let cleaned = stem.trim_matches([' ', '.', '_', '-']);
    if cleaned.is_empty() {
        host.trim().to_string()
    } else {
        cleaned.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rule(id: u64, priority: i32) -> PackagizerRuleRecord {
        PackagizerRuleRecord {
            id,
            name: format!("rule-{id}"),
            enabled: true,
            priority,
            host_pattern: None,
            glob_pattern: None,
            extension: None,
            mime_prefix: None,
            min_size_bytes: None,
            target_category: None,
            target_dir: None,
            target_queue_id: None,
            target_priority: None,
            auto_extract: false,
            package_template: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn glob_matcher_handles_wildcards_case_insensitively() {
        assert!(glob_matches("*.blender.org", "MEDIA.BLENDER.ORG"));
        assert!(glob_matches("keynote-202?.mkv", "keynote-2026.mkv"));
        assert!(!glob_matches("keynote-202?.mkv", "keynote-20260.mkv"));
        assert!(glob_matches("a*b*c*d", "axxbxxcxxd"));
        assert!(!glob_matches("a*b*c*d", "axxbxxcxxe"));
    }

    #[test]
    fn apply_rules_merges_by_priority_and_respects_conditions() {
        let mut r1 = mk_rule(1, 10);
        r1.host_pattern = Some("*.example.org".into());
        r1.extension = Some("zip,7z".into());
        r1.target_category = Some("Compressed".into());
        r1.auto_extract = true;

        let mut r2 = mk_rule(2, 50);
        r2.glob_pattern = Some("dataset-*".into());
        r2.min_size_bytes = Some(1024);
        r2.target_queue_id = Some(2);
        r2.package_template = Some("DS · {name}".into());

        let c = PackagizerCandidate {
            host: "dl.example.org",
            filename: "dataset-v4.7z",
            mime_type: Some("application/x-7z-compressed"),
            size_bytes: Some(2048),
        };
        let out = apply_rules(&[r1, r2], &c);
        assert_eq!(out.matched_rule_name.as_deref(), Some("rule-2"));
        assert_eq!(out.queue_id, Some(2));
        assert_eq!(out.category.as_deref(), Some("Compressed"));
        assert!(out.auto_extract);
        assert_eq!(out.package_name.as_deref(), Some("DS · dataset-v4"));
    }

    #[test]
    fn infer_package_name_groups_multipart_and_compound_archives() {
        assert_eq!(
            infer_package_name("backup.part01.rar", "example.com"),
            "backup"
        );
        assert_eq!(
            infer_package_name("backup.part02.rar", "example.com"),
            "backup"
        );
        assert_eq!(
            infer_package_name("weights.7z.001", "example.com"),
            "weights"
        );
        assert_eq!(
            infer_package_name("dataset-v4.tar.xz", "example.com"),
            "dataset-v4"
        );
        assert_eq!(
            infer_package_name("report (2).pdf", "example.com"),
            "report"
        );
    }
}
