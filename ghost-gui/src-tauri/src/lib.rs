use ghost_lib::{
    AuditResult, BrokenAnchor, BrokenImage, BrokenLink, HelpRef, NonMdLink, TraceOptions,
    audit_traced, has_footnotes, has_images, has_links,
};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

#[derive(Debug, Deserialize)]
pub struct AuditOptions {
    pub mkdocs_yaml: String,
    pub help_urls: String,
    pub nav_missing: bool,
    pub ghost: bool,
    pub help_missing: bool,
    pub broken_links: bool,
    #[serde(default)]
    pub broken_anchors: bool,
    /// Opt-in: never part of the "show all" set, so an unchecked box costs nothing.
    #[serde(default)]
    pub non_md_links: bool,
    pub missing_images: bool,
    pub orphan_images: bool,
    pub footnotes: bool,
    pub has_images: bool,
    pub has_links: bool,
    pub summary: bool,
    pub exclude: String,
    /// Newline/comma-separated path suffixes to trace (empty ⇒ no tracing).
    #[serde(default)]
    pub trace: String,
}

#[derive(Debug, Serialize)]
pub struct AuditOutput {
    pub success: bool,
    pub error: Option<String>,
    pub output: String,
    pub counts: AuditCounts,
    pub items: AuditItems,
    pub git_info: Option<GitInfo>,
    /// Full processing trace (header + per-file blow-by-blow), empty unless requested.
    pub trace: String,
}

#[derive(Debug, Serialize, Default)]
pub struct AuditItems {
    pub nav_missing: Vec<String>,
    pub ghost: Vec<String>,
    pub help_missing: Vec<String>,
    pub broken_links: Vec<BrokenLinkItem>,
    pub broken_anchors: Vec<BrokenAnchorItem>,
    pub non_md_links: Vec<NonMdLinkItem>,
    pub missing_images: Vec<BrokenImageItem>,
    pub orphan_images: Vec<String>,
    pub footnotes: Vec<String>,
    pub has_images: Vec<String>,
    pub has_links: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BrokenLinkItem {
    pub from: String,
    pub link: String,
    /// HELP_URL(...) entries in help_urls.h that reference `from` (empty if not a
    /// help-URL page). Carries the verbatim source text and line number for the report.
    pub help_refs: Vec<HelpRef>,
}

#[derive(Debug, Serialize)]
pub struct BrokenAnchorItem {
    pub from: String,
    pub link: String,
    /// The fragment the page the link reaches does not define.
    pub fragment: String,
    pub help_refs: Vec<HelpRef>,
}

#[derive(Debug, Serialize)]
pub struct NonMdLinkItem {
    pub from: String,
    pub link: String,
    /// The page the link lands on, relative to the monorepo root.
    pub target: String,
    /// The `.md` form MkDocs would rewrite and validate.
    pub suggestion: String,
    pub help_refs: Vec<HelpRef>,
}

#[derive(Debug, Serialize)]
pub struct BrokenImageItem {
    pub from: String,
    pub image: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct GitInfo {
    pub branch: String,
    pub hash_short: String,
}

// Search-related structs
#[derive(Debug, Deserialize)]
pub struct SearchOptions {
    pub mkdocs_yaml: String,
    pub query: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    pub context_lines: usize,
    pub max_results: usize,
    pub filter_footnotes: bool,
    pub filter_has_images: bool,
    pub filter_has_links: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchMatch {
    pub line_number: usize,
    pub line_content: String,
    pub context_before: Vec<String>,
    pub context_after: Vec<String>,
    pub match_start: usize,
    pub match_end: usize,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub file_path: String,
    pub matches: Vec<SearchMatch>,
}

#[derive(Debug, Serialize)]
pub struct SearchOutput {
    pub success: bool,
    pub error: Option<String>,
    pub results: Vec<SearchResult>,
    pub total_matches: usize,
    pub files_searched: usize,
    pub truncated: bool,
    pub git_info: Option<GitInfo>,
}

fn detect_git_info(dir: &Path) -> Option<GitInfo> {
    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;

    let hash_short = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;

    Some(GitInfo { branch, hash_short })
}

#[derive(Debug, Serialize, Default)]
pub struct AuditCounts {
    pub nav_missing: usize,
    pub ghost: usize,
    pub help_missing: usize,
    pub broken_links: usize,
    pub broken_anchors: usize,
    pub non_md_links: usize,
    pub missing_images: usize,
    pub orphan_images: usize,
    pub footnotes: usize,
    pub has_images: usize,
    pub has_links: usize,
    pub total: usize,
}

fn relative_path(p: &Path, root: Option<&Path>) -> String {
    if let Some(r) = root {
        p.strip_prefix(r)
            .map(|rel| rel.display().to_string())
            .unwrap_or_else(|_| p.display().to_string())
    } else {
        p.display().to_string()
    }
}

fn is_excluded(p: &Path, root: Option<&Path>, excluded: &[&str]) -> bool {
    if let Some(r) = root
        && let Ok(rel) = p.strip_prefix(r)
        && let Some(first) = rel.components().next()
    {
        let subsite = first.as_os_str().to_string_lossy();
        return excluded.iter().any(|&ex| ex == subsite);
    }
    false
}

fn format_result(
    result: &AuditResult,
    options: &AuditOptions,
    monorepo_root: Option<&Path>,
) -> (String, AuditCounts, AuditItems) {
    let excluded: Vec<&str> = if options.exclude.is_empty() {
        vec![]
    } else {
        options.exclude.split(',').map(|s| s.trim()).collect()
    };

    // Filter results
    let nav_missing: Vec<&PathBuf> = result
        .nav_missing
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();
    let ghost: Vec<&PathBuf> = result
        .ghost
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();
    let help_missing: Vec<&PathBuf> = result
        .help_missing
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();
    let broken_links: Vec<&BrokenLink> = result
        .broken_links
        .iter()
        .filter(|bl| !is_excluded(&bl.from, monorepo_root, &excluded))
        .collect();
    let broken_anchors: Vec<&BrokenAnchor> = result
        .broken_anchors
        .iter()
        .filter(|ba| !is_excluded(&ba.from, monorepo_root, &excluded))
        .collect();
    let non_md_links: Vec<&NonMdLink> = result
        .non_md_links
        .iter()
        .filter(|l| !is_excluded(&l.from, monorepo_root, &excluded))
        .collect();
    let missing_images: Vec<&BrokenImage> = result
        .missing_images
        .iter()
        .filter(|bi| !is_excluded(&bi.from, monorepo_root, &excluded))
        .collect();
    let orphan_images: Vec<&PathBuf> = result
        .orphan_images
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();
    let footnotes: Vec<&PathBuf> = result
        .pages_with_footnotes
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();
    let has_images: Vec<&PathBuf> = result
        .pages_with_images
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();
    let has_links: Vec<&PathBuf> = result
        .pages_with_links
        .iter()
        .filter(|p| !is_excluded(p, monorepo_root, &excluded))
        .collect();

    // Determine which reports to show
    let show_all = !options.nav_missing
        && !options.ghost
        && !options.help_missing
        && !options.broken_links
        && !options.broken_anchors
        && !options.non_md_links
        && !options.missing_images
        && !options.orphan_images
        && !options.footnotes
        && !options.has_images
        && !options.has_links;

    let show_nav_missing = show_all || options.nav_missing;
    let show_ghost = show_all || options.ghost;
    let show_help_missing = show_all || options.help_missing;
    let show_broken_links = show_all || options.broken_links;
    let show_broken_anchors = show_all || options.broken_anchors;
    let show_non_md_links = options.non_md_links;
    let show_missing_images = show_all || options.missing_images;
    let show_orphan_images = show_all || options.orphan_images;
    let show_footnotes = options.footnotes;
    let show_has_images = options.has_images;
    let show_has_links = options.has_links;

    let mut output = String::new();
    let mut counts = AuditCounts::default();

    if show_nav_missing {
        counts.nav_missing = nav_missing.len();
        format_pathbuf_section(
            &mut output,
            "Missing nav entries",
            &nav_missing,
            options.summary,
            monorepo_root,
        );
    }

    if show_ghost {
        counts.ghost = ghost.len();
        format_pathbuf_section(
            &mut output,
            "Ghost files (orphans)",
            &ghost,
            options.summary,
            monorepo_root,
        );
    }

    if show_help_missing {
        counts.help_missing = help_missing.len();
        format_pathbuf_section(
            &mut output,
            "Missing help URLs",
            &help_missing,
            options.summary,
            monorepo_root,
        );
    }

    if show_broken_links {
        counts.broken_links = broken_links.len();
        format_broken_links_section(
            &mut output,
            "Broken links",
            &broken_links,
            options.summary,
            monorepo_root,
        );
    }

    if show_broken_anchors {
        counts.broken_anchors = broken_anchors.len();
        format_broken_anchors_section(
            &mut output,
            "Broken anchors",
            &broken_anchors,
            options.summary,
            monorepo_root,
        );
    }

    if show_non_md_links {
        counts.non_md_links = non_md_links.len();
        format_non_md_links_section(
            &mut output,
            "Non-.md links",
            &non_md_links,
            options.summary,
            monorepo_root,
        );
    }

    if show_missing_images {
        counts.missing_images = missing_images.len();
        format_broken_images_section(
            &mut output,
            "Missing images",
            &missing_images,
            options.summary,
            monorepo_root,
        );
    }

    if show_orphan_images {
        counts.orphan_images = orphan_images.len();
        format_pathbuf_section(
            &mut output,
            "Orphan images",
            &orphan_images,
            options.summary,
            monorepo_root,
        );
    }

    if show_footnotes {
        counts.footnotes = footnotes.len();
        format_pathbuf_section(
            &mut output,
            "Pages with footnotes",
            &footnotes,
            options.summary,
            monorepo_root,
        );
    }

    if show_has_images {
        counts.has_images = has_images.len();
        format_pathbuf_section(
            &mut output,
            "Pages with images",
            &has_images,
            options.summary,
            monorepo_root,
        );
    }

    if show_has_links {
        counts.has_links = has_links.len();
        format_pathbuf_section(
            &mut output,
            "Pages with links",
            &has_links,
            options.summary,
            monorepo_root,
        );
    }

    counts.total = counts.nav_missing
        + counts.ghost
        + counts.help_missing
        + counts.broken_links
        + counts.broken_anchors
        + counts.non_md_links
        + counts.missing_images
        + counts.orphan_images;

    if !options.summary {
        output.push_str(&format!("\nTotal issues: {}\n", counts.total));
    }

    // Build items for rich view
    let mut items = AuditItems::default();

    if show_nav_missing {
        items.nav_missing = nav_missing
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    if show_ghost {
        items.ghost = ghost
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    if show_help_missing {
        items.help_missing = help_missing
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    if show_broken_links {
        items.broken_links = broken_links
            .iter()
            .map(|bl| BrokenLinkItem {
                from: relative_path(&bl.from, monorepo_root),
                link: bl.link.clone(),
                help_refs: bl.help_refs.clone(),
            })
            .collect();
    }

    if show_broken_anchors {
        items.broken_anchors = broken_anchors
            .iter()
            .map(|ba| BrokenAnchorItem {
                from: relative_path(&ba.from, monorepo_root),
                link: ba.link.clone(),
                fragment: ba.fragment.clone(),
                help_refs: ba.help_refs.clone(),
            })
            .collect();
    }

    if show_non_md_links {
        items.non_md_links = non_md_links
            .iter()
            .map(|l| NonMdLinkItem {
                from: relative_path(&l.from, monorepo_root),
                link: l.link.clone(),
                target: relative_path(&l.target, monorepo_root),
                suggestion: l.suggestion.clone(),
                help_refs: l.help_refs.clone(),
            })
            .collect();
    }

    if show_missing_images {
        items.missing_images = missing_images
            .iter()
            .map(|bi| BrokenImageItem {
                from: relative_path(&bi.from, monorepo_root),
                image: bi.image.clone(),
            })
            .collect();
    }

    if show_orphan_images {
        items.orphan_images = orphan_images
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    if show_footnotes {
        items.footnotes = footnotes
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    if show_has_images {
        items.has_images = has_images
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    if show_has_links {
        items.has_links = has_links
            .iter()
            .map(|p| relative_path(p, monorepo_root))
            .collect();
    }

    (output, counts, items)
}

fn format_pathbuf_section(
    output: &mut String,
    title: &str,
    items: &[&PathBuf],
    summary: bool,
    monorepo_root: Option<&Path>,
) {
    if summary {
        output.push_str(&format!("{}: {}\n", title, items.len()));
    } else {
        output.push_str(&format!("\n{}:\n", title));
        if items.is_empty() {
            output.push_str("  (none)\n");
        } else {
            for item in items {
                output.push_str(&format!("  {}\n", relative_path(item, monorepo_root)));
            }
        }
    }
}

fn format_broken_links_section(
    output: &mut String,
    title: &str,
    items: &[&BrokenLink],
    summary: bool,
    monorepo_root: Option<&Path>,
) {
    if summary {
        output.push_str(&format!("{}: {}\n", title, items.len()));
    } else {
        output.push_str(&format!("\n{}:\n", title));
        if items.is_empty() {
            output.push_str("  (none)\n");
        } else {
            for bl in items {
                output.push_str(&format!(
                    "  {} -> {}\n",
                    help_source_label(&bl.from, &bl.help_refs, monorepo_root),
                    bl.link
                ));
            }
        }
    }
}

/// `[H]` marks a page that only help_urls.h reaches — it is not in the nav. The page is
/// what needs editing, so name it rather than the HELP_URL(...) entry that pulled it in.
fn help_source_label(from: &Path, help_refs: &[HelpRef], monorepo_root: Option<&Path>) -> String {
    let path = relative_path(from, monorepo_root);
    if help_refs.is_empty() {
        path
    } else {
        format!("[H] {path}")
    }
}

fn format_broken_anchors_section(
    output: &mut String,
    title: &str,
    items: &[&BrokenAnchor],
    summary: bool,
    monorepo_root: Option<&Path>,
) {
    if summary {
        output.push_str(&format!("{}: {}\n", title, items.len()));
    } else {
        output.push_str(&format!("\n{}:\n", title));
        if items.is_empty() {
            output.push_str("  (none)\n");
        } else {
            for ba in items {
                let source = help_source_label(&ba.from, &ba.help_refs, monorepo_root);
                // The missing fragment is usually visible in the link itself; spell it
                // out only when it isn't, as for a build-generated footnote backlink.
                if ba.link.ends_with(&format!("#{}", ba.fragment)) {
                    output.push_str(&format!("  {} -> {}\n", source, ba.link));
                } else {
                    output.push_str(&format!(
                        "  {} -> {} (no #{})\n",
                        source, ba.link, ba.fragment
                    ));
                }
            }
        }
    }
}

fn format_non_md_links_section(
    output: &mut String,
    title: &str,
    items: &[&NonMdLink],
    summary: bool,
    monorepo_root: Option<&Path>,
) {
    if summary {
        output.push_str(&format!("{}: {}\n", title, items.len()));
    } else {
        output.push_str(&format!("\n{}:\n", title));
        if items.is_empty() {
            output.push_str("  (none)\n");
        } else {
            for l in items {
                output.push_str(&format!(
                    "  {} -> {} (write {})\n",
                    help_source_label(&l.from, &l.help_refs, monorepo_root),
                    l.link,
                    l.suggestion
                ));
            }
        }
    }
}

fn format_broken_images_section(
    output: &mut String,
    title: &str,
    items: &[&BrokenImage],
    summary: bool,
    monorepo_root: Option<&Path>,
) {
    if summary {
        output.push_str(&format!("{}: {}\n", title, items.len()));
    } else {
        output.push_str(&format!("\n{}:\n", title));
        if items.is_empty() {
            output.push_str("  (none)\n");
        } else {
            for bi in items {
                output.push_str(&format!(
                    "  {} -> {}\n",
                    relative_path(&bi.from, monorepo_root),
                    bi.image
                ));
            }
        }
    }
}

#[tauri::command]
fn get_home_dir() -> Option<String> {
    // Only return home dir on Unix systems where ~ is a recognized convention
    #[cfg(unix)]
    {
        dirs::home_dir().map(|p| p.to_string_lossy().into_owned())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn find_vscode_windows() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    // Check common VS Code installation locations on Windows
    let candidates: Vec<PathBuf> = vec![
        // User install (most common for fresh installs)
        dirs::data_local_dir().map(|d| {
            d.join("Programs")
                .join("Microsoft VS Code")
                .join("bin")
                .join("code.cmd")
        }),
        dirs::data_local_dir().map(|d| {
            d.join("Programs")
                .join("Microsoft VS Code")
                .join("Code.exe")
        }),
        // System-wide install
        Some(PathBuf::from(
            r"C:\Program Files\Microsoft VS Code\bin\code.cmd",
        )),
        Some(PathBuf::from(
            r"C:\Program Files\Microsoft VS Code\Code.exe",
        )),
    ]
    .into_iter()
    .flatten()
    .collect();

    candidates.into_iter().find(|p| p.exists())
}

#[tauri::command]
fn open_in_editor(
    mkdocs_yaml: String,
    relative_path: String,
    line_number: Option<usize>,
) -> Result<(), String> {
    let mkdocs_path = PathBuf::from(&mkdocs_yaml);
    let base = mkdocs_path.parent().ok_or("Invalid mkdocs.yml path")?;
    let full_path = base.join(&relative_path);
    let file_arg = match line_number {
        Some(n) => format!("{}:{}", full_path.display(), n),
        None => full_path.display().to_string(),
    };

    // Try to open with 'code' command (VS Code CLI, works if in PATH)
    let result = Command::new("code").arg(&file_arg).spawn();

    match result {
        Ok(_) => Ok(()),
        Err(_) => {
            #[cfg(target_os = "windows")]
            {
                // Try to find VS Code at known installation paths
                if let Some(vscode_path) = find_vscode_windows() {
                    let res = if vscode_path.extension().and_then(|e| e.to_str()) == Some("cmd") {
                        Command::new("cmd")
                            .args(["/c", &vscode_path.to_string_lossy(), &file_arg])
                            .spawn()
                    } else {
                        Command::new(&vscode_path).arg(&file_arg).spawn()
                    };
                    match res {
                        Ok(_) => return Ok(()),
                        Err(_) => {} // fall through to generic fallback
                    }
                }
                // Final fallback: open with system default
                Command::new("cmd")
                    .args(["/c", "start", "", &file_arg])
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            #[cfg(target_os = "macos")]
            {
                Command::new("open")
                    .arg(&file_arg)
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                Err("No fallback editor available".to_string())
            }
        }
    }
}

#[tauri::command]
fn search_docs(options: SearchOptions) -> SearchOutput {
    let mkdocs_path = PathBuf::from(&options.mkdocs_yaml);
    let docs_path = match mkdocs_path.parent() {
        Some(p) => p.to_path_buf(),
        None => {
            return SearchOutput {
                success: false,
                error: Some("Invalid mkdocs.yml path".to_string()),
                results: vec![],
                total_matches: 0,
                files_searched: 0,
                truncated: false,
                git_info: None,
            };
        }
    };
    let git_info = detect_git_info(&docs_path);

    if !docs_path.exists() || !docs_path.is_dir() {
        return SearchOutput {
            success: false,
            error: Some(format!("Directory not found: {}", docs_path.display())),
            results: vec![],
            total_matches: 0,
            files_searched: 0,
            truncated: false,
            git_info,
        };
    }

    let has_query = !options.query.is_empty();
    let has_filters =
        options.filter_footnotes || options.filter_has_images || options.filter_has_links;

    // Build the regex pattern if we have a query
    let pattern = if has_query {
        let pat = if options.is_regex {
            match RegexBuilder::new(&options.query)
                .case_insensitive(!options.case_sensitive)
                .build()
            {
                Ok(re) => re,
                Err(e) => {
                    return SearchOutput {
                        success: false,
                        error: Some(format!("Invalid regex: {}", e)),
                        results: vec![],
                        total_matches: 0,
                        files_searched: 0,
                        truncated: false,
                        git_info,
                    };
                }
            }
        } else {
            // Escape regex special characters for literal search
            let escaped = regex::escape(&options.query);
            RegexBuilder::new(&escaped)
                .case_insensitive(!options.case_sensitive)
                .build()
                .unwrap() // Safe: escaped pattern is always valid
        };
        Some(pat)
    } else {
        None
    };

    let mut results: Vec<SearchResult> = vec![];
    let mut total_matches: usize = 0;
    let mut files_searched: usize = 0;
    let mut truncated = false;

    // Walk through all markdown files
    for entry in WalkDir::new(&docs_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().is_file() && e.path().extension().and_then(|s| s.to_str()) == Some("md")
        })
    {
        if total_matches >= options.max_results {
            truncated = true;
            break;
        }

        files_searched += 1;
        let file_path = entry.path();

        if let Ok(content) = fs::read_to_string(file_path) {
            // Check filters first
            if has_filters {
                let passes_filter = (!options.filter_footnotes || has_footnotes(&content))
                    && (!options.filter_has_images || has_images(&content))
                    && (!options.filter_has_links || has_links(&content));

                if !passes_filter {
                    continue;
                }
            }

            let relative = file_path
                .strip_prefix(&docs_path)
                .unwrap_or(file_path)
                .to_string_lossy()
                .to_string();

            // If no query, just list the file (filter-only mode)
            if pattern.is_none() {
                results.push(SearchResult {
                    file_path: relative,
                    matches: vec![], // No matches, just listing files
                });
                total_matches += 1;
                continue;
            }

            // Search for pattern matches
            let pat = pattern.as_ref().unwrap();
            let lines: Vec<&str> = content.lines().collect();
            let mut file_matches: Vec<SearchMatch> = vec![];

            for (idx, line) in lines.iter().enumerate() {
                if total_matches >= options.max_results {
                    truncated = true;
                    break;
                }

                // Find all matches in this line
                for mat in pat.find_iter(line) {
                    if total_matches >= options.max_results {
                        truncated = true;
                        break;
                    }

                    // Collect context lines before
                    let start_ctx = idx.saturating_sub(options.context_lines);
                    let context_before: Vec<String> = lines[start_ctx..idx]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();

                    // Collect context lines after
                    let end_ctx = (idx + 1 + options.context_lines).min(lines.len());
                    let context_after: Vec<String> = lines[(idx + 1)..end_ctx]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();

                    file_matches.push(SearchMatch {
                        line_number: idx + 1,
                        line_content: line.to_string(),
                        context_before,
                        context_after,
                        match_start: mat.start(),
                        match_end: mat.end(),
                    });

                    total_matches += 1;
                }
            }

            if !file_matches.is_empty() {
                results.push(SearchResult {
                    file_path: relative,
                    matches: file_matches,
                });
            }
        }
    }

    SearchOutput {
        success: true,
        error: None,
        results,
        total_matches,
        files_searched,
        truncated,
        git_info,
    }
}

#[tauri::command]
fn run_audit(options: AuditOptions) -> AuditOutput {
    let mkdocs_path = PathBuf::from(&options.mkdocs_yaml);
    let help_urls_path = PathBuf::from(&options.help_urls);

    let monorepo_root = mkdocs_path.parent().map(|p| p.to_path_buf());
    let git_info = monorepo_root.as_deref().and_then(detect_git_info);

    let targets: Vec<String> = options
        .trace
        .split(['\n', ','])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    match audit_traced(&mkdocs_path, &help_urls_path, &TraceOptions { targets }) {
        Ok((result, trace)) => {
            let (output, counts, items) =
                format_result(&result, &options, monorepo_root.as_deref());
            let trace = if trace.text.is_empty() {
                String::new()
            } else {
                format!(
                    "{}{}",
                    trace_header(
                        &mkdocs_path,
                        &help_urls_path,
                        &options.trace,
                        git_info.as_ref()
                    ),
                    trace.text
                )
            };
            AuditOutput {
                success: true,
                error: None,
                output,
                counts,
                items,
                git_info,
                trace,
            }
        }
        Err(e) => AuditOutput {
            success: false,
            error: Some(e.to_string()),
            output: String::new(),
            counts: AuditCounts::default(),
            items: AuditItems::default(),
            git_info,
            trace: String::new(),
        },
    }
}

/// Self-contained header prepended to the GUI's processing trace so it can be saved and
/// forwarded as-is.
fn trace_header(mkdocs: &Path, help: &Path, targets: &str, git: Option<&GitInfo>) -> String {
    let mut h = String::new();
    h.push_str("=== ghost processing trace ===\n");
    h.push_str(&format!("ghost {}\n", env!("CARGO_PKG_VERSION")));
    h.push_str(&format!("mkdocs    : {}\n", mkdocs.display()));
    h.push_str(&format!("help-urls : {}\n", help.display()));
    if let Some(g) = git {
        h.push_str(&format!("docs git  : {} @ {}\n", g.branch, g.hash_short));
    }
    let targets = targets
        .split(['\n', ','])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    h.push_str(&format!("targets   : {targets}\n"));
    h.push_str("==============================\n\n");
    h
}

/// Write the processing trace to a user-chosen path (from the frontend save dialog).
#[tauri::command]
fn save_trace(path: String, contents: String) -> Result<(), String> {
    std::fs::write(&path, contents).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .invoke_handler(tauri::generate_handler![
            run_audit,
            get_home_dir,
            open_in_editor,
            search_docs,
            save_trace
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
