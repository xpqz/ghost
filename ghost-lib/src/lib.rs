use pulldown_cmark::{Event, Parser, Tag};
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

/// Normalize a path by resolving `.` and `..` components without requiring filesystem access.
fn normalize_path(path: &Path) -> PathBuf {
    let mut result = Vec::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                // Pop the last component if it's a Normal component
                if result
                    .last()
                    .is_some_and(|c| matches!(c, Component::Normal(_)))
                {
                    result.pop();
                } else {
                    result.push(component);
                }
            }
            Component::CurDir => {
                // Skip "."
            }
            _ => {
                result.push(component);
            }
        }
    }
    result.into_iter().collect()
}

#[derive(Debug, Deserialize)]
pub struct MkDocsConfig {
    pub nav: Vec<NavItem>,
    /// The subsite's display name. The monorepo plugin mounts each `!include`d subsite
    /// at the slug of its `site_name` (not its directory name), so this drives the URL.
    #[serde(default)]
    pub site_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum NavItem {
    Page(HashMap<String, String>),
    Section(HashMap<String, Vec<NavItem>>),
    PlainPath(String),
}

#[derive(Debug)]
pub struct AuditResult {
    pub nav_missing: Vec<PathBuf>,
    pub ghost: Vec<PathBuf>,
    pub help_missing: Vec<PathBuf>,
    pub broken_links: Vec<BrokenLink>,
    pub missing_images: Vec<BrokenImage>,
    pub orphan_images: Vec<PathBuf>,
    pub pages_with_footnotes: Vec<PathBuf>,
    pub pages_with_images: Vec<PathBuf>,
    pub pages_with_links: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BrokenImage {
    pub from: PathBuf,
    pub image: String,
}

/// A `HELP_URL(...)` entry from help_urls.h that pulls in a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelpRef {
    /// 1-based line number in help_urls.h.
    pub line: usize,
    /// The `HELP_URL(...)` source text, shown verbatim in the report.
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BrokenLink {
    pub from: PathBuf,
    pub link: String,
    /// The `HELP_URL(...)` entries that pull in the `from` page (empty when the page is
    /// not referenced by help_urls.h). Lets the report cite the actual source line.
    pub help_refs: Vec<HelpRef>,
}

/// Which source files to produce a detailed processing trace for. Matched by path
/// *suffix*, case- and separator-insensitive, so a user can paste the tail of a path
/// shown in a report (e.g. `system-functions/system-functions-by-category.md`). Empty
/// ⇒ tracing is off.
#[derive(Debug, Default, Clone)]
pub struct TraceOptions {
    pub targets: Vec<String>,
}

/// A rendered, forward-ready processing trace — one section per traced file. Empty when
/// no targets were requested.
#[derive(Debug, Default)]
pub struct AuditTrace {
    pub text: String,
}

/// Accumulates per-file processing events for the traced source files.
struct Tracer {
    /// Normalised (lower-case, `/`-separated) path suffixes to trace.
    targets: Vec<String>,
    /// Per-file blow-by-blow lines, keyed by source path.
    events: HashMap<PathBuf, Vec<String>>,
}

impl Tracer {
    fn new(targets: &[String]) -> Self {
        let targets = targets
            .iter()
            .map(|t| t.replace('\\', "/").to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        Tracer {
            targets,
            events: HashMap::new(),
        }
    }

    fn active(&self) -> bool {
        !self.targets.is_empty()
    }

    /// Does `path` end with any requested target suffix?
    fn traces(&self, path: &Path) -> bool {
        if self.targets.is_empty() {
            return false;
        }
        let s = path.to_string_lossy().replace('\\', "/").to_lowercase();
        self.targets.iter().any(|t| s.ends_with(t))
    }

    fn record(&mut self, file: &Path, line: impl Into<String>) {
        self.events
            .entry(file.to_path_buf())
            .or_default()
            .push(line.into());
    }
}

/// What MkDocs does with one relative link in a page's body.
enum Rewrite {
    /// MkDocs rewrote the href to point at this source file, so the link works.
    Rewritten(PathBuf),
    /// The href was emitted verbatim, for the stated reason. Whether it works is then
    /// down to the browser resolving it from the page's own directory URL.
    Verbatim(String),
}

/// Whether a verbatim href lands on a page the site actually serves.
enum Served {
    Page(PathBuf),
    /// Nothing is served there; the string says why, for the trace.
    Missing(String),
}

pub fn audit(mkdocs_yaml: &Path, help_urls: &Path) -> Result<AuditResult, Box<dyn Error>> {
    let (result, _trace) = audit_traced(mkdocs_yaml, help_urls, &TraceOptions::default())?;
    Ok(result)
}

/// Like [`audit`], but additionally produces an [`AuditTrace`]: a detailed, forward-ready
/// blow-by-blow of how each file named in `trace_opts` was processed (discovery, role,
/// and per-link resolution). The trace text is empty when no targets are requested.
pub fn audit_traced(
    mkdocs_yaml: &Path,
    help_urls: &Path,
    trace_opts: &TraceOptions,
) -> Result<(AuditResult, AuditTrace), Box<dyn Error>> {
    let mut tracer = Tracer::new(&trace_opts.targets);
    let contents = fs::read_to_string(mkdocs_yaml)?;
    let config: MkDocsConfig = serde_yaml::from_str(&contents)?;
    let mut pages = HashSet::<PathBuf>::new();
    let parent = mkdocs_yaml.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "mkdocs file must reside within a directory",
        )
    })?;
    collect_pages(&config.nav, &mut pages, parent)?;
    let nav_missing = missing_files(&pages);
    let mut markdown_roots = Vec::new();
    // parent dir MUST NOT BE INCLUDED in markdown_roots!
    let include_dirs = include_roots(&config.nav, parent);
    markdown_roots.extend(include_dirs.clone());
    let files = find_markdown(markdown_roots)?;
    let files_set: HashSet<PathBuf> = files.iter().cloned().collect();
    let mut ghost = orphans(&pages, &files); // markdown files in the file system not referenced by nav

    let mounts = build_subsite_mounts(&config.nav, parent);

    // Each HELP_URL entry maps a page to the line it is defined on in help_urls.h.
    // Group by page so a broken link on a help-referenced page can cite every line that
    // pulls it in, and so the page is scanned once regardless of how many entries hit it.
    let help_url_refs = extract_help_url_refs(help_urls, parent);
    let help_files: Vec<PathBuf> = help_url_refs.iter().map(|(p, _)| p.clone()).collect();
    let help_missing = missing_files(&help_files);
    let mut help_refs: HashMap<PathBuf, Vec<HelpRef>> = HashMap::new();
    for (path, href) in &help_url_refs {
        help_refs
            .entry(path.clone())
            .or_default()
            .push(href.clone());
    }
    for refs in help_refs.values_mut() {
        refs.sort_by_key(|r| r.line);
        refs.dedup();
    }

    // Transitively scan links: start with nav pages AND help_urls references,
    // then follow links to discover more pages
    let mut scanned: HashSet<PathBuf> = HashSet::new();
    let mut to_scan: Vec<PathBuf> = pages
        .iter()
        .chain(help_files.iter())
        .filter(|p| p.is_file())
        .cloned()
        .collect();
    let mut all_referenced: HashSet<PathBuf> = help_files.iter().cloned().collect();
    let mut all_broken_links: Vec<BrokenLink> = Vec::new();

    while !to_scan.is_empty() {
        // `scanned.insert` returns false for a path already present, so this both marks
        // files scanned and de-duplicates within the batch. A page referenced many times
        // by help_urls (e.g. glyphs.md via a shared macro) must be analysed once, not
        // once per reference — otherwise its links are reported N times.
        let file_contents: Vec<(PathBuf, String)> = to_scan
            .iter()
            .filter(|p| scanned.insert((*p).clone()))
            .filter_map(|p| fs::read_to_string(p).ok().map(|c| (p.clone(), c)))
            .collect();

        if file_contents.is_empty() {
            break;
        }

        let (referenced, broken_links) = analyse_links(
            &file_contents,
            &files_set,
            parent,
            &help_refs,
            &mounts,
            &mut tracer,
        )?;

        all_broken_links.extend(broken_links);

        // Find newly discovered files to scan
        to_scan = referenced
            .iter()
            .filter(|p| !scanned.contains(*p) && p.is_file())
            .cloned()
            .collect();

        all_referenced.extend(referenced);
    }

    ghost.retain(|p| !all_referenced.contains(p));

    // Image analysis: find all image assets and check references
    let image_extensions = ["png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "bmp"];
    let all_images: HashSet<PathBuf> = include_dirs
        .iter()
        .flat_map(|dir| {
            WalkDir::new(dir)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_type().is_file()
                        && e.path()
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| image_extensions.contains(&ext.to_lowercase().as_str()))
                            .unwrap_or(false)
                })
                .map(|e| normalize_path(e.path()))
        })
        .collect();

    // Find CSS files in include dirs and documentation-assets
    let css_dirs: Vec<PathBuf> = include_dirs
        .iter()
        .cloned()
        .chain(std::iter::once(parent.join("documentation-assets")))
        .filter(|p| p.exists())
        .collect();

    let css_files: Vec<PathBuf> = css_dirs
        .iter()
        .flat_map(|dir| {
            WalkDir::new(dir)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_type().is_file()
                        && e.path()
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| ext == "css" || ext == "scss")
                            .unwrap_or(false)
                })
                .map(|e| e.path().to_path_buf())
        })
        .collect();

    // Analyse image references in ALL markdown files on disk (not just
    // nav-reachable ones) so that images used by orphaned pages are still
    // recognised as referenced.
    let (missing_images, referenced_images) =
        analyse_image_refs(&files_set, &css_files, &all_images, &include_dirs)?;

    // Find orphan images (images not referenced anywhere)
    let orphan_images: Vec<PathBuf> = all_images
        .iter()
        .filter(|img| !referenced_images.contains(*img))
        .cloned()
        .collect();

    // Find pages with footnotes
    let pages_with_footnotes: Vec<PathBuf> = scanned
        .iter()
        .filter(|p| {
            fs::read_to_string(p)
                .map(|content| has_footnotes(&content))
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    // Find pages with images
    let pages_with_images: Vec<PathBuf> = scanned
        .iter()
        .filter(|p| {
            fs::read_to_string(p)
                .map(|content| has_images(&content))
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    // Find pages with links
    let pages_with_links: Vec<PathBuf> = scanned
        .iter()
        .filter(|p| {
            fs::read_to_string(p)
                .map(|content| has_links(&content))
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    let trace = AuditTrace {
        text: render_trace(
            &tracer,
            &trace_opts.targets,
            parent,
            &pages,
            &help_files,
            &help_refs,
            &all_referenced,
            &scanned,
            &files_set,
            &all_broken_links,
        ),
    };

    Ok((
        AuditResult {
            nav_missing,
            ghost,
            help_missing,
            broken_links: all_broken_links,
            missing_images,
            orphan_images,
            pages_with_footnotes,
            pages_with_images,
            pages_with_links,
        },
        trace,
    ))
}

/// Render `p` relative to `base` using forward slashes, so trace output is identical and
/// portable across platforms (Windows `Path::display` would emit backslashes).
fn fwd_rel(p: &Path, base: &Path) -> String {
    p.strip_prefix(base)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Assemble the human-readable, forward-ready trace text from the collected per-file
/// events plus the file's role in the audit (discovery, reachability, analysis).
#[allow(clippy::too_many_arguments)]
fn render_trace(
    tracer: &Tracer,
    targets: &[String],
    mkdocs_dir: &Path,
    pages: &HashSet<PathBuf>,
    help_files: &[PathBuf],
    help_refs: &HashMap<PathBuf, Vec<HelpRef>>,
    all_referenced: &HashSet<PathBuf>,
    scanned: &HashSet<PathBuf>,
    files_set: &HashSet<PathBuf>,
    broken_links: &[BrokenLink],
) -> String {
    use std::fmt::Write;

    if !tracer.active() {
        return String::new();
    }

    // Every path ghost is aware of — files on disk, nav pages, help targets, scanned
    // pages — so a target can match even a file that is unreachable or missing from disk
    // (which is itself the useful diagnostic).
    let mut known: Vec<PathBuf> = files_set.iter().cloned().collect();
    for p in pages.iter().chain(help_files.iter()).chain(scanned.iter()) {
        known.push(p.clone());
    }
    known.sort();
    known.dedup();

    let mut out = String::new();
    for target in targets {
        let norm = target.replace('\\', "/").to_lowercase();
        if norm.is_empty() {
            continue;
        }
        let matches: Vec<&PathBuf> = known
            .iter()
            .filter(|p| {
                p.to_string_lossy()
                    .replace('\\', "/")
                    .to_lowercase()
                    .ends_with(&norm)
            })
            .collect();

        if matches.is_empty() {
            let _ = writeln!(out, "FILE (no file known to ghost matched \"{target}\")\n");
            continue;
        }

        for f in matches {
            let rel = fwd_rel(f, mkdocs_dir);
            let _ = writeln!(out, "FILE {rel}");
            let _ = writeln!(out, "  exists on disk : {}", f.is_file());

            let mut reached = Vec::new();
            if pages.contains(f) {
                reached.push("nav".to_string());
            }
            if let Some(refs) = help_refs.get(f) {
                let lines: Vec<String> = refs.iter().map(|r| r.line.to_string()).collect();
                reached.push(format!("help_urls.h (line {})", lines.join(", ")));
            }
            if all_referenced.contains(f) && !pages.contains(f) && !help_refs.contains_key(f) {
                reached.push("linked from another scanned page".to_string());
            }
            if reached.is_empty() {
                let _ = writeln!(
                    out,
                    "  reached by     : NOT REACHED — not in nav, not in help_urls.h, not linked \
                     from any scanned page (so its links are never checked)"
                );
            } else {
                let _ = writeln!(out, "  reached by     : {}", reached.join(" + "));
            }
            let _ = writeln!(out, "  analysed       : {}", scanned.contains(f));

            if let Some(events) = tracer.events.get(f) {
                for e in events {
                    let _ = writeln!(out, "  {e}");
                }
            }

            let broken_here = broken_links.iter().filter(|b| &b.from == f).count();
            let _ = writeln!(
                out,
                "  SUMMARY        : {broken_here} broken link(s) from this file"
            );
            let _ = writeln!(out);
        }
    }

    out
}

/// Check if markdown content contains footnote references or definitions.
/// Footnotes use syntax like `[^1]` for references and `[^1]:` for definitions.
pub fn has_footnotes(markdown: &str) -> bool {
    // Match footnote references [^identifier] or definitions [^identifier]:
    // The identifier can be alphanumeric with hyphens/underscores
    let footnote_re = Regex::new(r"\[\^[^\]]+\]").unwrap();
    footnote_re.is_match(markdown)
}

/// Check if markdown content contains image references (markdown or HTML).
pub fn has_images(markdown: &str) -> bool {
    !extract_image_refs(markdown).is_empty()
}

/// Check if markdown content contains links (markdown or HTML).
pub fn has_links(markdown: &str) -> bool {
    !extract_links(markdown).is_empty()
}

pub fn extract_links(markdown: &str) -> Vec<String> {
    let mut links = Vec::new();
    let parser = Parser::new(markdown);
    let link_selector = Selector::parse("a[href]").unwrap();

    for event in parser {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                links.push(dest_url.into_string());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let fragment = Html::parse_fragment(&html);
                for el in fragment.select(&link_selector) {
                    if let Some(href) = el.value().attr("href") {
                        links.push(href.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    // Regex fallback, for the same reason as in `extract_image_refs`: pulldown_cmark
    // misparses a raw HTML block that butts straight up against a fenced code block —
    // `<h2 class="example">Examples</h2>` on the line before ```apl is the shape that does
    // it — and swallows the rest of the file. In the Dyalog docs that silently hid 94
    // links across 28 files, several of them broken. Scan the source directly for what the
    // AST walk missed, with code blanked out first so that APL session output and .NET
    // signatures (`Create[T1](T1)`, `↑[.5](1 2)(3 4)`) can't masquerade as links.
    let mut from_ast: HashMap<String, usize> = HashMap::new();
    for link in &links {
        *from_ast.entry(link.clone()).or_default() += 1;
    }
    let mut missed = Vec::new();
    for dest in inline_link_targets(&blank_code(markdown)) {
        match from_ast.get_mut(&dest) {
            // Already found by the AST walk. Decrement, so a page that really does link to
            // the same target twice is still reported twice.
            Some(seen) if *seen > 0 => *seen -= 1,
            _ => missed.push(dest),
        }
    }
    links.extend(missed);

    links
}

/// Destinations of inline `[text](target)` links, skipping images (`![alt](src)`).
fn inline_link_targets(markdown: &str) -> Vec<String> {
    let re = Regex::new(r"\[[^\]\n]*\]\(\s*([^)\s]+)").unwrap();
    let bytes = markdown.as_bytes();
    re.captures_iter(markdown)
        .filter(|caps| {
            let start = caps.get(0).map_or(0, |m| m.start());
            start == 0 || bytes[start - 1] != b'!'
        })
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

/// Blank out fenced code blocks and inline code spans, keeping the line structure so the
/// result still lines up with the source. Anything inside code is content, not a link.
fn blank_code(markdown: &str) -> String {
    let raw: Vec<&str> = markdown.split_inclusive('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    // Fence character, its length, and the line it opened on.
    let mut fence: Option<(char, usize, usize)> = None;

    for (n, line) in raw.iter().enumerate() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~');
        let run = marker.map_or(0, |m| trimmed.chars().take_while(|c| *c == m).count());

        match fence {
            // A closing fence uses the same character, is at least as long, and carries
            // nothing else on the line.
            Some((open, len, _)) => {
                out.push(blank_line(line));
                if marker == Some(open) && run >= len && trimmed[run..].trim().is_empty() {
                    fence = None;
                }
            }
            None if indent <= 3 && run >= 3 => {
                fence = marker.map(|m| (m, run, n));
                out.push(blank_line(line));
            }
            None => out.push(blank_code_spans(line)),
        }
    }

    // A fence still open at end of file was more likely a misread line than a real code
    // block: these docs contain fences opened mid-line, whose *closing* fence is then the
    // first one to appear at the start of a line. Rather than let that swallow everything
    // after it, treat the unterminated opener as ordinary text.
    if let Some((_, _, from)) = fence {
        for (n, line) in raw.iter().enumerate().skip(from) {
            out[n] = blank_code_spans(line);
        }
    }

    out.concat()
}

/// Every character of `line` replaced with a space, keeping the line ending.
fn blank_line(line: &str) -> String {
    line.chars()
        .map(|c| if c == '\n' || c == '\r' { c } else { ' ' })
        .collect()
}

/// Blank inline code spans within one line. The backticks go too, so that a link whose
/// text is code — ``[`⎕PP`](pp)``, the dominant form in these docs — still reads as
/// `[     ](pp)` and matches.
fn blank_code_spans(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < chars.len() {
        if chars[i] != '`' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let open = chars[i..].iter().take_while(|c| **c == '`').count();

        // A code span ends at the next backtick run of exactly the same length.
        let mut j = i + open;
        let close = loop {
            if j >= chars.len() {
                break None;
            }
            if chars[j] == '`' {
                let run = chars[j..].iter().take_while(|c| **c == '`').count();
                if run == open {
                    break Some(j);
                }
                j += run;
            } else {
                j += 1;
            }
        };

        match close {
            Some(end) => {
                for _ in i..end + open {
                    out.push(' ');
                }
                i = end + open;
            }
            // Unterminated run: not a code span, so keep it verbatim.
            None => {
                out.extend(std::iter::repeat_n('`', open));
                i += open;
            }
        }
    }

    out
}

/// Extract image references from markdown content.
/// Handles both markdown syntax ![alt](path) and HTML <img src="path">
pub fn extract_image_refs(markdown: &str) -> Vec<String> {
    let mut images = HashSet::new();
    let parser = Parser::new(markdown);
    let img_selector = Selector::parse("img[src]").unwrap();

    for event in parser {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                images.insert(dest_url.into_string());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let fragment = Html::parse_fragment(&html);
                for el in fragment.select(&img_selector) {
                    if let Some(src) = el.value().attr("src") {
                        images.insert(src.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    // Regex fallback: pulldown_cmark can misparse markdown image syntax as
    // code/text when raw HTML blocks precede fenced code blocks that contain
    // blank lines.  A direct regex scan catches what the AST walk misses.
    let md_img_re = Regex::new(r"!\[[^\]]*\]\(([^)]+)\)").unwrap();
    for cap in md_img_re.captures_iter(markdown) {
        if let Some(m) = cap.get(1) {
            images.insert(m.as_str().to_string());
        }
    }

    images.into_iter().collect()
}

/// Extract image references from CSS content.
/// Handles url() references in background-image, content, etc.
pub fn extract_css_image_refs(css: &str) -> Vec<String> {
    let url_re = Regex::new(r#"url\s*\(\s*['"]?([^'")]+)['"]?\s*\)"#).unwrap();
    url_re
        .captures_iter(css)
        .filter_map(|cap| {
            let url = cap.get(1)?.as_str().trim();
            // Skip data URIs and external URLs
            if url.starts_with("data:") || url.starts_with("http://") || url.starts_with("https://")
            {
                return None;
            }
            Some(url.to_string())
        })
        .collect()
}

/// Normalise image paths - filter out external URLs
fn normalise_image_refs<I>(refs: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    refs.into_iter()
        .filter(|r| {
            !r.starts_with("http://") && !r.starts_with("https://") && !r.starts_with("data:")
        })
        .collect()
}

/// Analyse image references in markdown files and CSS files.
/// Returns (missing_images, referenced_images).
fn analyse_image_refs(
    markdown_files: &HashSet<PathBuf>,
    css_files: &[PathBuf],
    all_images: &HashSet<PathBuf>,
    include_dirs: &[PathBuf],
) -> io::Result<(Vec<BrokenImage>, HashSet<PathBuf>)> {
    let mut missing = Vec::new();
    let mut referenced = HashSet::new();

    // Process markdown files
    for src in markdown_files {
        if let Ok(content) = fs::read_to_string(src) {
            let image_refs = normalise_image_refs(extract_image_refs(&content));
            for img_ref in image_refs {
                if let Some(resolved) = resolve_image_ref(src, &img_ref, all_images, include_dirs) {
                    referenced.insert(resolved);
                } else {
                    missing.push(BrokenImage {
                        from: src.clone(),
                        image: img_ref,
                    });
                }
            }
        }
    }

    // Process CSS files
    for css_path in css_files {
        if let Ok(content) = fs::read_to_string(css_path) {
            let image_refs = extract_css_image_refs(&content);
            for img_ref in image_refs {
                if let Some(resolved) =
                    resolve_image_ref(css_path, &img_ref, all_images, include_dirs)
                {
                    referenced.insert(resolved);
                }
                // Don't report CSS broken images for now - they may reference build artifacts
            }
        }
    }

    Ok((missing, referenced))
}

/// Resolve an image reference to an absolute path.
fn resolve_image_ref(
    src: &Path,
    img_ref: &str,
    all_images: &HashSet<PathBuf>,
    include_dirs: &[PathBuf],
) -> Option<PathBuf> {
    // Handle absolute paths (starting with /)
    if let Some(abs_rel) = img_ref.strip_prefix('/') {
        // Try each include dir as potential root
        for dir in include_dirs {
            // The root for absolute paths is typically the docs/ subdirectory
            let docs_dir = dir.join("docs");
            let candidate = if docs_dir.exists() {
                normalize_path(&docs_dir.join(abs_rel))
            } else {
                normalize_path(&dir.join(abs_rel))
            };
            if all_images.contains(&candidate) {
                return Some(candidate);
            }
        }
        return None;
    }

    // Handle relative paths
    if let Some(parent) = src.parent() {
        let candidate = normalize_path(&parent.join(img_ref));
        if all_images.contains(&candidate) {
            return Some(candidate);
        }
        // Also check if it exists on disk (might not be in our include_dirs scan)
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // Try from each include dir's docs folder
    for dir in include_dirs {
        let docs_dir = dir.join("docs");
        if docs_dir.exists() {
            let candidate = normalize_path(&docs_dir.join(img_ref));
            if all_images.contains(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// A normalised internal link target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The link path exactly as authored, minus any `#fragment`/`?query`. This is the
    /// literal href MkDocs emits when it declines to rewrite the link, so it has to keep
    /// the author's extension, trailing slash and any stray `//` intact — those are
    /// precisely what decide whether the link resolves.
    pub target: String,
}

/// Normalise a single raw link. Returns `None` for external, mailto, empty, or
/// non-markdown links (which we don't check). Whether MkDocs rewrites the link is
/// `mkdocs_rewrite`'s decision, not this function's.
fn normalise_one(link: &str) -> Option<Link> {
    let path = strip_fragment(link).trim();
    if path.is_empty() || path.starts_with("http") || path.starts_with("mailto:") {
        return None;
    }

    // A non-markdown extension means a static asset; images and other assets are checked
    // separately, so drop those here. Extensionless and directory-style links stay.
    match Path::new(path).extension() {
        Some(ext) if !ext.eq_ignore_ascii_case("md") => None,
        _ => Some(Link {
            target: path.to_string(),
        }),
    }
}

pub fn normalise_links<I>(links: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    links
        .into_iter()
        .filter_map(|link| normalise_one(&link).map(|l| l.target))
        .collect()
}

/// MkDocs filenames are mandated lower-case, so any internal link whose path
/// contains an upper-case ASCII letter is broken on the (case-sensitive) production
/// server even if it resolves on a case-insensitive developer filesystem.
fn link_has_mixed_case(target: &str) -> bool {
    target.chars().any(|c| c.is_ascii_uppercase())
}

/// A link with any `#fragment` or `?query` removed.
fn strip_fragment(link: &str) -> &str {
    link.split(['#', '?']).next().unwrap_or("")
}

/// The host this documentation is published on. ghost is only ever run against this one
/// repository, so a fully-qualified link to this host is a link into the very site being
/// audited rather than an external reference — which is what lets the `docs/` rule below
/// judge it.
const DOCS_SITE_HOST: &str = "docs.dyalog.com";

/// The path part of a link *into this documentation site*, or `None` for a genuinely
/// external link. Covers relative and site-absolute links, plus fully-qualified URLs
/// pointing back at the published site.
fn path_within_this_site(link: &str) -> Option<&str> {
    let path = strip_fragment(link);
    for scheme in ["https://", "http://"] {
        if let Some(rest) = path.strip_prefix(scheme) {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            return (host == DOCS_SITE_HOST).then_some(path);
        }
    }
    (!path.contains("://") && !path.starts_with("mailto:")).then_some(path)
}

/// A `docs` path segment is always an authoring fault, never a link that merely happens to
/// be broken. Each subsite's `docs/` directory is its content *root*: the monorepo plugin
/// mounts what is inside it at `<mount>/`, so `docs` cannot appear in any URL the site
/// serves. A link containing one was written from the repository layout instead of the
/// published one, and stays wrong however the surrounding paths are adjusted.
fn link_has_docs_segment(path: &str) -> bool {
    path.split('/').any(|segment| segment == "docs")
}

/// Normalise a relative path, returning `None` if a `..` component escapes the root
/// instead of silently clamping — for the MkDocs source-relative `.md` resolution below,
/// escaping the merged root means "unresolvable". (Browser-style resolution in
/// `resolve_url` reports the same condition as an error for its own reasons.)
fn normalise_rel_strict(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(c) => parts.push(c.to_string_lossy().into_owned()),
        }
    }
    Some(parts.join("/"))
}

/// Where a source file sits in the merged monorepo docs tree, and the URL it is served
/// at. The monorepo plugin mounts each subsite's `docs/` at `<merged>/<mount>/`, where
/// `<mount>` is the slugified `site_name`; the root `mkdocs.yml`'s own `docs/` *is* the
/// merged root.
struct MergedPage {
    /// Source URI in the merged tree, e.g.
    /// `net-interface-guide/writing-dotnet-classes/tutorial.md`.
    src_uri: String,
    /// The directory URL the page is served at, which is what a browser resolves the
    /// page's relative links against: `…/tutorial` for `tutorial.md`, but `…/foo` for
    /// `foo/index.md` — an index page is served at its own directory, one level
    /// shallower, so its links start from one level further up.
    url_dir: String,
}

fn merged_page(src: &Path, monorepo_root: &Path, mounts: &SubsiteMounts) -> Option<MergedPage> {
    let docs_dir = src
        .ancestors()
        .find(|a| a.file_name() == Some("docs".as_ref()))?;
    let subsite_dir: PathBuf = docs_dir.parent()?.components().collect();
    let rel = fwd_rel(src, docs_dir);

    let src_uri = if subsite_dir == monorepo_root.components().collect::<PathBuf>() {
        rel
    } else {
        format!("{}/{rel}", mounts.dir_to_slug.get(&subsite_dir)?)
    };

    // Strip `.md`, then drop a trailing `index` segment: MkDocs serves `a/index.md` at
    // `a/`, so its relative links resolve from `a/`, not from `a/index/`.
    let stem = src_uri.strip_suffix(".md").unwrap_or(&src_uri);
    let url_dir = match stem.rsplit_once('/') {
        Some((parent, "index")) => parent.to_string(),
        None if stem == "index" => String::new(),
        _ => stem.to_string(),
    };

    Some(MergedPage { src_uri, url_dir })
}

/// Decide what MkDocs 1.6 does with one of `page`'s links.
///
/// `_RelativePathTreeprocessor.path_to_url` rewrites a link only when
/// `normpath(dirname(src_uri)/href)` is *exactly* a source file in the merged tree. That
/// is an exact `src_uri` lookup, so only a path already ending in `.md` can match, and
/// none of the `index.md`/`.md`-appending guesses in `_possible_target_uris` apply — those
/// only feed the "Did you mean" warning. Anything else is emitted verbatim.
///
/// Note `normpath` collapses a trailing slash and repeated slashes, so `index.md/#frag`
/// *is* rewritten (it normalises onto `index.md`), while a bare `pp` never is.
fn mkdocs_rewrite(
    page: &MergedPage,
    link: &str,
    monorepo_root: &Path,
    mounts: &SubsiteMounts,
    files_set: &HashSet<PathBuf>,
) -> Rewrite {
    // A site-absolute href is never rewritten: `validation.links.absolute_links` defaults
    // to leaving it exactly as written.
    if link.starts_with('/') {
        return Rewrite::Verbatim("site-absolute href, never rewritten".to_string());
    }

    let src_dir = page.src_uri.rsplit_once('/').map_or("", |(d, _)| d);
    let Some(target) = normalise_rel_strict(&Path::new(src_dir).join(link)) else {
        return Rewrite::Verbatim("climbs above the merged docs root".to_string());
    };
    if !target.ends_with(".md") {
        return Rewrite::Verbatim(format!("'{target}' is not a `.md` source path"));
    }

    let (subsite_dir, rest) = split_mount(&target, monorepo_root, mounts);
    let candidate: PathBuf = subsite_dir.join("docs").join(&rest).components().collect();
    if files_set.contains(&candidate) || candidate.is_file() {
        Rewrite::Rewritten(candidate)
    } else {
        Rewrite::Verbatim(format!("no source file '{target}'"))
    }
}

/// Where the browser lands when it follows a verbatim href from `page`, and whether the
/// site serves anything there. Every page is served as a directory URL, so a relative
/// href resolves against the page's *own* directory: `pp` on `system-functions/csv/`
/// means `system-functions/csv/pp`, not `system-functions/pp`.
fn serve_url(
    page: &MergedPage,
    link: &str,
    monorepo_root: &Path,
    mounts: &SubsiteMounts,
    files_set: &HashSet<PathBuf>,
) -> Served {
    let url = match resolve_url(&page.url_dir, link) {
        Ok(url) => url,
        Err(why) => return Served::Missing(format!("href resolves nowhere: {why}")),
    };
    match source_for_url(&url, monorepo_root, mounts, files_set) {
        Some(source) => Served::Page(source),
        None => Served::Missing(format!("nothing is served at '{url}'")),
    }
}

/// Join a relative href onto a base directory URL the way a browser does: split on `/`
/// and apply `.` and `..`.
///
/// A `..` that climbs above the merged root is an error rather than being clamped, because
/// these docs are deployed under a version prefix (`/21.0/`): climbing out of the merged
/// root leaves the documentation altogether and 404s. A site-absolute href restarts from
/// the merged root — an approximation, since the deployment prefix is not knowable from
/// `mkdocs.yml`, but it does catch an absolute href that names no page at all.
///
/// Repeated slashes are collapsed. They survive browser resolution, but the server
/// collapses them and serves the page regardless (verified: `/21.0//object-reference/…`
/// returns 200), so a stray `//` is untidy rather than broken.
fn resolve_url(base: &str, link: &str) -> Result<String, String> {
    let (link, absolute) = match link.strip_prefix('/') {
        Some(rest) => (rest, true),
        None => (link, false),
    };
    let mut parts: Vec<&str> = if absolute {
        Vec::new()
    } else {
        base.split('/').filter(|s| !s.is_empty()).collect()
    };

    for segment in link.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("climbs above the site root (too many '../')".to_string());
                }
            }
            segment => parts.push(segment),
        }
    }
    Ok(parts.join("/"))
}

/// Split a merged-tree path into the subsite directory it belongs to and the path within
/// that subsite's `docs/`. A first segment that is not a mount belongs to the root
/// `mkdocs.yml`'s own `docs/`, which is the merged root itself.
fn split_mount(path: &str, monorepo_root: &Path, mounts: &SubsiteMounts) -> (PathBuf, String) {
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    match mounts.slug_to_dir.get(first) {
        Some(dir) => (dir.clone(), rest.to_string()),
        None => (monorepo_root.to_path_buf(), path.to_string()),
    }
}

/// The markdown source that serves a merged-tree URL, if any. Pages are served as
/// directories, so `a/b` is served by `a/b.md` or by `a/b/index.md`.
fn source_for_url(
    url: &str,
    monorepo_root: &Path,
    mounts: &SubsiteMounts,
    files_set: &HashSet<PathBuf>,
) -> Option<PathBuf> {
    let (dir, rest) = split_mount(url, monorepo_root, mounts);
    let docs = dir.join("docs");
    let rest = rest.trim_end_matches('/');

    let candidates = if rest.is_empty() {
        vec![docs.join("index.md")]
    } else {
        vec![
            docs.join(format!("{rest}.md")),
            docs.join(rest).join("index.md"),
        ]
    };
    candidates
        .into_iter()
        .map(|c| c.components().collect::<PathBuf>())
        .find(|c| files_set.contains(c) || c.is_file())
}

/// The mount points of the monorepo's subsites, in both directions.
#[derive(Debug, Default)]
pub struct SubsiteMounts {
    /// URL mount → subsite root directory.
    pub slug_to_dir: HashMap<String, PathBuf>,
    /// Subsite root directory → URL mount.
    pub dir_to_slug: HashMap<PathBuf, String>,
}

/// Find where the mkdocs-monorepo plugin mounts each `!include`d subsite. The mount is the
/// slugified `site_name`, which need not match the directory name — e.g.
/// `.NET Interface Guide` → `net-interface-guide` while the directory is
/// `dotnet-interface-guide`. Only the slug is a real URL segment: a link that spells out
/// the directory name instead 404s, so the directory name must *not* be registered as a
/// mount however plausible it looks on disk.
pub fn build_subsite_mounts(nav: &[NavItem], mkdocs_dir: &Path) -> SubsiteMounts {
    let mut mounts = SubsiteMounts::default();
    collect_subsite_mounts(nav, mkdocs_dir, &mut mounts);
    mounts
}

fn collect_subsite_mounts(nav: &[NavItem], mkdocs_dir: &Path, mounts: &mut SubsiteMounts) {
    for item in nav {
        match item {
            NavItem::Page(m) => {
                for value in m.values() {
                    if let Some(include_path) = parse_include_target(value) {
                        register_subsite_mount(include_path, mkdocs_dir, mounts);
                    }
                }
            }
            NavItem::Section(m) => {
                for children in m.values() {
                    collect_subsite_mounts(children, mkdocs_dir, mounts);
                }
            }
            NavItem::PlainPath(_) => {}
        }
    }
}

fn register_subsite_mount(include_path: &str, mkdocs_dir: &Path, mounts: &mut SubsiteMounts) {
    let include_file = mkdocs_dir.join(include_path);
    let Some(parent) = include_file.parent() else {
        return;
    };
    let subsite_dir: PathBuf = parent.components().collect();

    let Ok(contents) = fs::read_to_string(&include_file) else {
        return;
    };
    let Ok(config) = serde_yaml::from_str::<MkDocsConfig>(&contents) else {
        return;
    };

    // `site_name` is what the plugin slugifies into the mount point; fall back to the
    // directory name only when the subsite declares no name at all.
    let mount = match &config.site_name {
        Some(name) => slugify(name),
        None => match subsite_dir.file_name().and_then(|s| s.to_str()) {
            Some(dir_name) => dir_name.to_string(),
            None => return,
        },
    };
    mounts
        .slug_to_dir
        .entry(mount.clone())
        .or_insert_with(|| subsite_dir.clone());
    mounts
        .dir_to_slug
        .entry(subsite_dir.clone())
        .or_insert(mount);

    // Nested includes, if any.
    collect_subsite_mounts(&config.nav, &subsite_dir, mounts);
}

fn slugify(s: &str) -> String {
    let re = Regex::new(r"[^A-Za-z0-9]+").unwrap();
    let slug = re.replace_all(s, "-");
    slug.trim_matches('-').to_ascii_lowercase()
}

/// Check every link on every scanned page, and collect the pages they reach.
///
/// Each link gets exactly the test MkDocs applies: it is valid if MkDocs rewrites it
/// (`mkdocs_rewrite`), and otherwise valid only if the verbatim href left behind lands on
/// a served page (`serve_url`). There are deliberately no filesystem fallbacks beyond
/// those two — a link that happens to name a real file on disk but resolves under neither
/// rule is broken on the site, and used to be accepted silently.
fn analyse_links(
    files: &[(PathBuf, String)],
    files_set: &HashSet<PathBuf>,
    mkdocs_dir: &Path,
    help_refs: &HashMap<PathBuf, Vec<HelpRef>>,
    mounts: &SubsiteMounts,
    tracer: &mut Tracer,
) -> io::Result<(HashSet<PathBuf>, Vec<BrokenLink>)> {
    let mut referenced = HashSet::new();
    let mut broken_links = Vec::new();

    // Render a resolved target relative to the monorepo root (forward slashes) for
    // readable, portable trace output.
    let rel = |p: &Path| -> String { fwd_rel(p, mkdocs_dir) };

    for (src, content) in files {
        let src_help_refs = help_refs.get(src).cloned().unwrap_or_default();
        // Keep each link as authored alongside its normalised form. The `docs/` rule below
        // applies to links into this site whether or not they are fully qualified, so an
        // external-looking URL back to the published site still has to be looked at, even
        // though `normalise_one` rightly declines to resolve it.
        let links: Vec<(String, Option<Link>)> = extract_links(content)
            .into_iter()
            .map(|raw| {
                let normalised = normalise_one(&raw);
                (raw, normalised)
            })
            .filter(|(raw, normalised)| {
                normalised.is_some()
                    || path_within_this_site(raw).is_some_and(link_has_docs_segment)
            })
            .collect();
        let tracing = tracer.traces(src);

        let Some(page) = merged_page(src, mkdocs_dir, mounts) else {
            if tracing {
                tracer.record(
                    src,
                    "not inside a mounted subsite `docs/` dir → links not checked",
                );
            }
            continue;
        };
        if tracing {
            tracer.record(src, format!("merged source uri: {}", page.src_uri));
            tracer.record(src, format!("served at        : {}/", page.url_dir));
            tracer.record(src, format!("internal links: {}", links.len()));
        }

        for (raw, normalised) in links {
            if tracing {
                tracer.record(src, format!("LINK  {raw}"));
            }

            // A `docs` segment is an outright authoring fault, so say so rather than
            // letting it surface as an ordinary unresolved link.
            if let Some(path) = path_within_this_site(&raw)
                && link_has_docs_segment(path)
            {
                if tracing {
                    tracer.record(
                        src,
                        "  `docs` is never a URL segment: a subsite's docs/ IS its mount \
                         point → BROKEN",
                    );
                }
                broken_links.push(BrokenLink {
                    from: src.clone(),
                    link: strip_fragment(&raw).to_string(),
                    help_refs: src_help_refs.clone(),
                });
                continue;
            }

            let Some(Link { target: link }) = normalised else {
                continue;
            };

            // Filenames are mandated lower-case: a mixed-case link is broken on the
            // case-sensitive production server even if it resolves on a case-insensitive
            // developer filesystem.
            if link_has_mixed_case(&link) {
                if tracing {
                    tracer.record(src, "  mixed-case → BROKEN (lower-case is mandated)");
                }
                broken_links.push(BrokenLink {
                    from: src.clone(),
                    link: link.clone(),
                    help_refs: src_help_refs.clone(),
                });
                continue;
            }

            match mkdocs_rewrite(&page, &link, mkdocs_dir, mounts, files_set) {
                Rewrite::Rewritten(target) => {
                    if tracing {
                        tracer.record(src, format!("  MkDocs rewrites it → {}", rel(&target)));
                    }
                    referenced.insert(target);
                    continue;
                }
                Rewrite::Verbatim(why) => {
                    if tracing {
                        tracer.record(src, format!("  href left verbatim: {why}"));
                    }
                }
            }

            match serve_url(&page, &link, mkdocs_dir, mounts, files_set) {
                Served::Page(target) => {
                    if tracing {
                        tracer.record(src, format!("  browser resolves it → {}", rel(&target)));
                    }
                    referenced.insert(target);
                }
                Served::Missing(why) => {
                    if tracing {
                        tracer.record(src, format!("  {why} → BROKEN"));
                    }
                    broken_links.push(BrokenLink {
                        from: src.clone(),
                        link: link.clone(),
                        help_refs: src_help_refs.clone(),
                    });
                }
            }
        }
    }

    Ok((referenced, broken_links))
}

pub fn collect_pages(
    items: &[NavItem],
    pages: &mut HashSet<PathBuf>,
    prefix: &Path,
) -> Result<(), Box<dyn Error>> {
    for item in items {
        match item {
            NavItem::Page(map) => {
                for path in map.values() {
                    if let Some(include_path) = parse_include_target(path) {
                        collect_include(include_path, pages, prefix)?;
                    } else {
                        let full_path = prefix.join("docs").join(path);
                        let normalised = full_path.components().collect::<PathBuf>(); // removes "./"
                        pages.insert(normalised);
                    }
                }
            }
            NavItem::Section(map) => {
                for children in map.values() {
                    collect_pages(children, pages, prefix)?;
                }
            }
            NavItem::PlainPath(path) => {
                let full_path = prefix.join("docs").join(path);
                let normalised = full_path.components().collect::<PathBuf>(); // removes "./"
                pages.insert(normalised);
            }
        }
    }

    Ok(())
}

fn include_roots(items: &[NavItem], prefix: &Path) -> Vec<PathBuf> {
    let mut roots = HashSet::new();
    for item in items {
        match item {
            NavItem::Page(map) => {
                for path in map.values() {
                    if let Some(include_path) = parse_include_target(path) {
                        let include_dir = prefix.join(include_path);
                        if let Some(parent) = include_dir.parent() {
                            roots.insert(parent.components().collect::<PathBuf>());
                        }
                    }
                }
            }
            NavItem::Section(map) => {
                for children in map.values() {
                    roots.extend(include_roots(children, prefix));
                }
            }
            NavItem::PlainPath(_) => {}
        }
    }
    roots.into_iter().collect()
}

fn parse_include_target(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    trimmed
        .strip_prefix("!include")
        .map(|target| target.trim().trim_matches(|c| c == '"' || c == '\''))
}

fn collect_include(
    include_path: &str,
    pages: &mut HashSet<PathBuf>,
    prefix: &Path,
) -> Result<(), Box<dyn Error>> {
    let include_file = prefix.join(include_path);
    let include_contents = fs::read_to_string(&include_file)?;
    let include_config: MkDocsConfig = serde_yaml::from_str(&include_contents)?;
    let include_parent = include_file.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "included mkdocs file must reside within a directory",
        )
    })?;
    collect_pages(&include_config.nav, pages, include_parent)?;
    Ok(())
}

fn strip_c_comments(content: &str) -> String {
    let mut result = String::new();
    let mut chars = content.chars().peekable();
    let mut in_block_comment = false;

    while let Some(ch) = chars.next() {
        if in_block_comment {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next(); // consume the '/'
                in_block_comment = false;
            } else if ch == '\n' {
                // Preserve newlines so line numbers stay aligned with the original file.
                result.push('\n');
            }
        } else if ch == '/' {
            match chars.peek() {
                Some(&'/') => {
                    // Line comment - skip until end of line
                    while let Some(&next_ch) = chars.peek() {
                        chars.next();
                        if next_ch == '\n' {
                            result.push('\n');
                            break;
                        }
                    }
                }
                Some(&'*') => {
                    // Block comment
                    chars.next(); // consume the '*'
                    in_block_comment = true;
                }
                _ => {
                    result.push(ch);
                }
            }
        } else {
            result.push(ch);
        }
    }

    result
}

pub fn extract_help_urls<P1, P2>(path: P1, doc_root: P2) -> Vec<PathBuf>
where
    P1: AsRef<Path>,
    P2: AsRef<Path>,
{
    extract_help_url_refs(path, doc_root)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

/// Like [`extract_help_urls`], but also returns the source [`HelpRef`] (line number and
/// verbatim `HELP_URL(...)` text) for each entry, so broken links on help-referenced
/// pages can be traced back to — and show — their `help_urls.h` definition.
pub fn extract_help_url_refs<P1, P2>(path: P1, doc_root: P2) -> Vec<(PathBuf, HelpRef)>
where
    P1: AsRef<Path>,
    P2: AsRef<Path>,
{
    let raw_content = fs::read_to_string(path).expect("failed to read file");
    // strip_c_comments preserves newlines, so offsets still map to original line numbers.
    let content = strip_c_comments(&raw_content);

    let define = Regex::new(r#"#define\s+(\w+)\s+"([^"]+)""#).unwrap();
    let macros: HashMap<String, String> = define
        .captures_iter(&content)
        .map(|cap| {
            // Store macro values without /docs/ injection - we'll inject later
            let name = cap.get(1).unwrap().as_str().to_string();
            let path = cap.get(2).unwrap().as_str().trim().to_string();
            (name, path)
        })
        .collect();

    // Match HELP_URL("first_arg", second_arg) where:
    // - first_arg is a quoted string (may contain any character including comma)
    // - second_arg can be a quoted string, macro, or concatenation like MACRO"/suffix"
    // We need to match the quoted first argument, then capture everything after the comma
    let url_re = Regex::new(r#"HELP_URL\s*\("([^"]|\\")*"\s*,\s*([^)]+)\)"#).unwrap();

    url_re
        .captures_iter(&content)
        .map(|cap| {
            let whole = cap.get(0).unwrap();
            let line = content[..whole.start()]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            let text = whole.as_str().to_string();
            let raw = cap.get(2).unwrap().as_str().trim();
            let expanded = expand_url(raw, &macros);
            let with_docs = inject_docs(&expanded);
            let relative_path = with_docs + ".md";
            (
                doc_root.as_ref().join(relative_path),
                HelpRef { line, text },
            )
        })
        .collect()
}

fn expand_url(raw: &str, macros: &HashMap<String, String>) -> String {
    let mut result = String::new();
    for part in raw.split('"') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(expanded) = macros.get(trimmed) {
            result.push_str(expanded);
        } else {
            result.push_str(trimmed);
        }
    }
    result
}

fn inject_docs(path: &str) -> String {
    // Inject /docs/ after the first path component
    // e.g., "language-reference-guide/symbols/comma" -> "language-reference-guide/docs/symbols/comma"
    // Build with forward slashes explicitly: this is a URL-style doc path (later joined
    // and compared), and using PathBuf here would emit backslashes on Windows.
    let mut comps = path.split(['/', '\\']).filter(|s| !s.is_empty());
    match comps.next() {
        Some(first) => {
            let mut out = vec![first, "docs"];
            out.extend(comps);
            out.join("/")
        }
        None => "docs".to_string(),
    }
}

pub fn missing_files<'a, I>(pages: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = &'a PathBuf>,
{
    pages
        .into_iter()
        .filter(|p| !p.is_file())
        .cloned()
        .collect()
}

fn find_markdown<P, I>(roots: I) -> io::Result<Vec<PathBuf>>
where
    P: AsRef<Path>,
    I: IntoIterator<Item = P>,
{
    let mut out = Vec::new();

    for root in roots {
        let mut paths = WalkDir::new(root.as_ref())
            .into_iter()
            .map(|res| {
                let entry = res.map_err(walkdir_error)?;
                let path = entry.path();
                if entry.file_type().is_file() && path.extension().is_some_and(|ext| ext == "md") {
                    let normalised = path.components().collect::<PathBuf>();
                    Ok(Some(normalised))
                } else {
                    Ok(None)
                }
            })
            .filter_map(Result::transpose) // flatten Option<Result<_>> to Result<Option<_>>
            .collect::<io::Result<Vec<_>>>()?; // error-propagating collect
        out.append(&mut paths);
    }

    Ok(out)
}

fn walkdir_error(err: walkdir::Error) -> io::Error {
    let msg = err.to_string();
    err.into_io_error().unwrap_or_else(|| io::Error::other(msg))
}

pub fn orphans(nav: &HashSet<PathBuf>, files: &[PathBuf]) -> Vec<PathBuf> {
    files
        .iter()
        .filter(|p| !nav.contains(*p))
        .filter(|p| {
            // Exclude *-print.md files (print variants of pages)
            !p.file_name()
                .map(|n| n.to_string_lossy().ends_with("-print.md"))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collect_pages_with_page() {
        let nav = vec![NavItem::Page({
            let mut map = HashMap::new();
            map.insert("Title".to_string(), "path/to/file.md".to_string());
            map
        })];

        let mut pages = HashSet::new();
        let prefix = Path::new("/tmp/docs");

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 1);
        assert!(pages.contains(&PathBuf::from("/tmp/docs/docs/path/to/file.md")));
    }

    #[test]
    fn test_collect_pages_with_plain_path() {
        let nav = vec![NavItem::PlainPath("example.md".to_string())];

        let mut pages = HashSet::new();
        let prefix = Path::new("/tmp/docs");

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 1);
        assert!(pages.contains(&PathBuf::from("/tmp/docs/docs/example.md")));
    }

    #[test]
    fn test_collect_pages_with_section() {
        let nav = vec![NavItem::Section({
            let mut map = HashMap::new();
            map.insert(
                "Section".to_string(),
                vec![NavItem::Page({
                    let mut inner = HashMap::new();
                    inner.insert("Page1".to_string(), "page1.md".to_string());
                    inner
                })],
            );
            map
        })];

        let mut pages = HashSet::new();
        let prefix = Path::new("/tmp/docs");

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 1);
        assert!(pages.contains(&PathBuf::from("/tmp/docs/docs/page1.md")));
    }

    #[test]
    fn test_collect_pages_nested_sections() {
        let nav = vec![NavItem::Section({
            let mut map = HashMap::new();
            map.insert(
                "Outer".to_string(),
                vec![NavItem::Section({
                    let mut inner_map = HashMap::new();
                    inner_map.insert(
                        "Inner".to_string(),
                        vec![NavItem::PlainPath("nested/file.md".to_string())],
                    );
                    inner_map
                })],
            );
            map
        })];

        let mut pages = HashSet::new();
        let prefix = Path::new("/base");

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 1);
        assert!(pages.contains(&PathBuf::from("/base/docs/nested/file.md")));
    }

    #[test]
    fn test_collect_pages_multiple_items() {
        let nav = vec![
            NavItem::PlainPath("first.md".to_string()),
            NavItem::Page({
                let mut map = HashMap::new();
                map.insert("Second".to_string(), "second.md".to_string());
                map
            }),
            NavItem::Section({
                let mut map = HashMap::new();
                map.insert(
                    "Section".to_string(),
                    vec![NavItem::PlainPath("third.md".to_string())],
                );
                map
            }),
        ];

        let mut pages = HashSet::new();
        let prefix = Path::new("/root");

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 3);
        assert!(pages.contains(&PathBuf::from("/root/docs/first.md")));
        assert!(pages.contains(&PathBuf::from("/root/docs/second.md")));
        assert!(pages.contains(&PathBuf::from("/root/docs/third.md")));
    }

    #[test]
    fn test_collect_pages_empty_nav() {
        let nav = vec![];
        let mut pages = HashSet::new();
        let prefix = Path::new("/tmp");

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 0);
    }

    #[test]
    fn test_collect_pages_with_include() {
        let temp_dir = tempfile::tempdir().unwrap();
        let prefix = temp_dir.path();

        let include_dir = prefix.join("release-notes");
        fs::create_dir_all(include_dir.join("docs")).unwrap();
        let include_yaml = r#"
nav:
  - Child Page: child.md
"#;
        fs::write(include_dir.join("mkdocs.yml"), include_yaml).unwrap();

        let nav = vec![NavItem::Page({
            let mut map = HashMap::new();
            map.insert(
                "Release Notes".to_string(),
                "!include ./release-notes/mkdocs.yml".to_string(),
            );
            map
        })];

        let mut pages = HashSet::new();

        collect_pages(&nav, &mut pages, prefix).unwrap();

        assert_eq!(pages.len(), 1);
        assert!(pages.contains(&include_dir.join("docs").join("child.md")));
    }

    #[test]
    fn test_missing_files_all_exist() {
        let mut pages = HashSet::new();
        pages.insert(PathBuf::from("src/lib.rs"));

        let missing = missing_files(&pages);

        assert!(missing.is_empty());
    }

    #[test]
    fn test_missing_files_detects_missing() {
        let mut pages = HashSet::new();
        pages.insert(PathBuf::from("/nonexistent/file.md"));

        let missing = missing_files(&pages);

        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0], PathBuf::from("/nonexistent/file.md"));
    }

    #[test]
    fn test_orphans_no_orphans() {
        let mut nav = HashSet::new();
        nav.insert(PathBuf::from("/docs/file1.md"));
        nav.insert(PathBuf::from("/docs/file2.md"));

        let files = vec![
            PathBuf::from("/docs/file1.md"),
            PathBuf::from("/docs/file2.md"),
        ];

        let orphan_files = orphans(&nav, &files);

        assert_eq!(orphan_files.len(), 0);
    }

    #[test]
    fn test_orphans_some_orphans() {
        let mut nav = HashSet::new();
        nav.insert(PathBuf::from("/docs/included.md"));

        let files = vec![
            PathBuf::from("/docs/included.md"),
            PathBuf::from("/docs/orphan1.md"),
            PathBuf::from("/docs/orphan2.md"),
        ];

        let orphan_files = orphans(&nav, &files);

        assert_eq!(orphan_files.len(), 2);
        assert!(orphan_files.contains(&PathBuf::from("/docs/orphan1.md")));
        assert!(orphan_files.contains(&PathBuf::from("/docs/orphan2.md")));
    }

    #[test]
    fn test_orphans_all_orphans() {
        let nav = HashSet::new();

        let files = vec![
            PathBuf::from("/docs/orphan1.md"),
            PathBuf::from("/docs/orphan2.md"),
        ];

        let orphan_files = orphans(&nav, &files);

        assert_eq!(orphan_files.len(), 2);
    }

    #[test]
    fn test_orphans_empty_files() {
        let mut nav = HashSet::new();
        nav.insert(PathBuf::from("/docs/file.md"));

        let files = vec![];

        let orphan_files = orphans(&nav, &files);

        assert!(orphan_files.is_empty());
    }

    #[test]
    fn test_merged_page_and_include_resolution() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let root_docs = root.join("docs");
        fs::create_dir_all(root_docs.join("dir")).unwrap();
        fs::write(root_docs.join("a.md"), "# A").unwrap();
        fs::write(root_docs.join("dir").join("b.md"), "# B").unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let inc_dir = root.join("release-notes");
        fs::create_dir_all(inc_dir.join("docs")).unwrap();
        fs::write(inc_dir.join("docs").join("child.md"), "# Child").unwrap();

        let inc_mkdocs = r#"
nav:
  - Child: child.md
"#;
        fs::write(inc_dir.join("mkdocs.yml"), inc_mkdocs).unwrap();

        let nav = vec![
            NavItem::Page({
                let mut m = HashMap::new();
                m.insert("A".to_string(), "a.md".to_string());
                m
            }),
            NavItem::Page({
                let mut m = HashMap::new();
                m.insert("B".to_string(), "dir/b.md".to_string());
                m
            }),
            NavItem::Page({
                let mut m = HashMap::new();
                m.insert(
                    "Include".to_string(),
                    "!include ./release-notes/mkdocs.yml".to_string(),
                );
                m
            }),
        ];

        let mounts = build_subsite_mounts(&nav, root);
        assert_eq!(
            mounts.slug_to_dir.get("release-notes"),
            Some(&inc_dir),
            "the include should mount at its site_name slug: {:?}",
            mounts.slug_to_dir
        );

        // The root mkdocs.yml's own docs/ IS the merged root, so its pages carry no mount
        // prefix; a subsite page is prefixed with the mount.
        let from_src = root_docs.join("dir").join("b.md");
        let page = merged_page(&from_src, root, &mounts).unwrap();
        assert_eq!(page.src_uri, "dir/b.md");
        assert_eq!(page.url_dir, "dir/b");
        let child = merged_page(&inc_dir.join("docs").join("child.md"), root, &mounts).unwrap();
        assert_eq!(child.src_uri, "release-notes/child.md");

        let files_set: HashSet<PathBuf> = find_markdown(vec![root]).unwrap().into_iter().collect();
        let rewritten = |link: &str| match mkdocs_rewrite(&page, link, root, &mounts, &files_set) {
            Rewrite::Rewritten(target) => Some(target),
            Rewrite::Verbatim(_) => None,
        };
        let served = |link: &str| match serve_url(&page, link, root, &mounts, &files_set) {
            Served::Page(target) => Some(target),
            Served::Missing(_) => None,
        };

        // A `.md` link is resolved source-relative, so from dir/b.md a single `../` reaches
        // the root-level a.md and MkDocs rewrites the href.
        assert_eq!(rewritten("../a.md"), Some(root_docs.join("a.md")));
        // One `../` too many escapes the merged root, so the `.md` href is left verbatim —
        // and no `.md` URL is ever served, so it is broken either way.
        assert_eq!(rewritten("../../a.md"), None);
        assert_eq!(served("../../a.md"), None);

        // An extensionless link is never rewritten; the browser resolves it from the page's
        // own directory URL (dir/b/), so it needs one `../` MORE than the `.md` form.
        assert_eq!(rewritten("../a"), None);
        assert_eq!(served("../a"), None);
        assert_eq!(served("../../a"), Some(root_docs.join("a.md")));

        // Site-absolute hrefs are never rewritten either, so they must name a served URL.
        assert_eq!(
            served("/release-notes/child/"),
            Some(inc_dir.join("docs").join("child.md"))
        );
        assert_eq!(served("/release-notes/child.md"), None);
    }

    #[test]
    fn test_ghost_removed_when_linked() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("a.md"), "[Link](orphan.md)").unwrap();
        fs::write(docs.join("orphan.md"), "# Orphan").unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - A: a.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(!result.ghost.contains(&docs.join("orphan.md")));
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_broken_link_reported() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("a.md"), "[Missing](missing)").unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - A: a.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        let extracted = extract_links(&fs::read_to_string(docs.join("a.md")).unwrap());
        assert_eq!(extracted, vec!["missing"]);

        let files = find_markdown(vec![root]).unwrap();
        assert_eq!(files.len(), 1);

        let links = normalise_links(extract_links(
            &fs::read_to_string(docs.join("a.md")).unwrap(),
        ));
        // The link is kept exactly as authored — no `.md` is invented, because whether the
        // author wrote one decides how MkDocs resolves it.
        assert_eq!(links, vec!["missing"]);

        let files_set: HashSet<PathBuf> = files.iter().cloned().collect();
        let file_contents: Vec<(PathBuf, String)> = files
            .iter()
            .map(|p| fs::read_to_string(p).map(|c| (p.clone(), c)))
            .collect::<io::Result<_>>()
            .unwrap();
        let (_refd, broken_direct) = analyse_links(
            &file_contents,
            &files_set,
            root,
            &HashMap::new(),
            &SubsiteMounts::default(),
            &mut Tracer::new(&[]),
        )
        .unwrap();
        assert_eq!(broken_direct.len(), 1, "{:?}", broken_direct);

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert_eq!(result.broken_links.len(), 1, "{:?}", result.broken_links);
        assert_eq!(result.broken_links[0].from, docs.join("a.md"));
        assert_eq!(result.broken_links[0].link, "missing");
    }

    #[test]
    fn test_relative_parent_link_with_anchor_resolves() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs").join("primitive-operators");
        fs::create_dir_all(&docs).unwrap();
        // From primitive-operators/beside/ (directory URL), ../../operator-syntax
        // goes up to docs root then to operator-syntax — the correct path.
        fs::write(
            docs.join("beside.md"),
            "see [Function Composition](../../operator-syntax#function-composition)",
        )
        .unwrap();
        fs::write(
            root.join("docs").join("operator-syntax.md"),
            "# Operator Syntax",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - Beside: primitive-operators/beside.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_non_nav_fs_link_resolves() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs").join("primitive-operators");
        fs::create_dir_all(&docs).unwrap();
        // From primitive-operators/beside/ (directory URL), ../../operator-syntax
        // goes up to docs root then to operator-syntax.
        fs::write(
            docs.join("beside.md"),
            "see [Function Composition](../../operator-syntax#function-composition)",
        )
        .unwrap();
        // target exists on filesystem but is not in nav
        fs::write(
            root.join("docs").join("operator-syntax.md"),
            "# Operator Syntax",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - Beside: primitive-operators/beside.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_strip_c_comments_line_comment() {
        let input = "line1\n// this is a comment\nline2";
        let result = strip_c_comments(input);
        assert_eq!(result, "line1\n\nline2");
    }

    #[test]
    fn test_strip_c_comments_block_comment() {
        let input = "line1\n/* block comment */line2";
        let result = strip_c_comments(input);
        assert_eq!(result, "line1\nline2");
    }

    #[test]
    fn test_expand_url_simple_string() {
        let macros = HashMap::new();
        let result = expand_url("path/to/file", &macros);
        assert_eq!(result, "path/to/file");
    }

    #[test]
    fn test_expand_url_with_macro() {
        let mut macros = HashMap::new();
        macros.insert(
            "SY".to_string(),
            "language-reference-guide/symbols".to_string(),
        );
        let result = expand_url("SY\"/comma\"", &macros);
        assert_eq!(result, "language-reference-guide/symbols/comma");
    }

    #[test]
    fn test_inject_docs() {
        let result = inject_docs("language-reference-guide/symbols/comma");
        assert_eq!(result, "language-reference-guide/docs/symbols/comma");
    }

    #[test]
    fn test_inject_docs_single_component() {
        let result = inject_docs("file");
        assert_eq!(result, "file/docs");
    }

    #[test]
    fn test_extract_help_urls_ignores_comments() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(
            temp_file,
            r#"
// This is a comment with HELP_URL("test", "fake/path")
#define SY "language-reference-guide/symbols"
HELP_URL(",", SY"/comma")
"#
        )
        .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let doc_root = temp_dir.path();

        let result = extract_help_urls(temp_file.path(), doc_root);

        // Should have 1 URL (the comma one), not 2 (comment should be ignored)
        assert_eq!(result.len(), 1);
        assert!(
            result[0]
                .to_string_lossy()
                .contains("language-reference-guide/docs/symbols/comma.md")
        );
    }

    #[test]
    fn test_extract_help_urls_expands_macros() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(
            temp_file,
            r#"
#define SY "language-reference-guide/symbols"
HELP_URL(",", SY"/comma")
"#
        )
        .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let doc_root = temp_dir.path();

        let result = extract_help_urls(temp_file.path(), doc_root);

        assert_eq!(result.len(), 1);
        let path_str = result[0].to_string_lossy();
        assert!(path_str.contains("language-reference-guide/docs/symbols/comma.md"));
    }

    #[test]
    fn test_extract_help_urls_injects_docs() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(
            temp_file,
            r#"
HELP_URL(":if", "programming-reference-guide/defined-functions-and-operators/traditional-functions-and-operators/control-structures/if")
"#
        )
        .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let doc_root = temp_dir.path();

        let result = extract_help_urls(temp_file.path(), doc_root);

        assert_eq!(result.len(), 1);
        let path_str = result[0].to_string_lossy();
        assert!(path_str.contains("/docs/"));
        assert!(
            path_str.contains("programming-reference-guide/docs/defined-functions-and-operators")
        );
    }

    #[test]
    fn test_adjacent_nav_pages_resolve_parent_link() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs").join("primitive-operators");
        fs::create_dir_all(&docs).unwrap();
        fs::write(
            docs.join("beside.md"),
            "see [Operator Syntax](../operator-syntax.md)",
        )
        .unwrap();
        fs::write(
            root.join("docs").join("operator-syntax.md"),
            "# Operator Syntax",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - Operator Syntax: operator-syntax.md
  - Beside: primitive-operators/beside.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_cross_subsite_link_resolves() {
        // Simulates monorepo structure:
        //   root/
        //     release-notes/docs/new-enhanced.md  (links to programming-reference-guide)
        //     programming-reference-guide/docs/introduction/arrays/array-notation.md
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        // Create release-notes subsite.
        // NB: cross-subsite links must be written *without* a `.md` extension —
        // MkDocs/monorepo only rewrites `.md` links that stay within a subsite, so a
        // cross-subsite `.md` href 404s on the live site (see issue #876). The valid
        // form is the directory-style URL below.
        let rn_docs = root.join("release-notes").join("docs");
        fs::create_dir_all(&rn_docs).unwrap();
        fs::write(
            rn_docs.join("new-enhanced.md"),
            "see [Array Notation](../../programming-reference-guide/introduction/arrays/array-notation)",
        )
        .unwrap();
        let rn_mkdocs = r#"
nav:
  - New: new-enhanced.md
"#;
        fs::write(root.join("release-notes").join("mkdocs.yml"), rn_mkdocs).unwrap();

        // Create programming-reference-guide subsite
        let prg_docs = root
            .join("programming-reference-guide")
            .join("docs")
            .join("introduction")
            .join("arrays");
        fs::create_dir_all(&prg_docs).unwrap();
        fs::write(prg_docs.join("array-notation.md"), "# Array Notation").unwrap();
        let prg_mkdocs = r#"
nav:
  - Introduction:
    - Arrays:
      - Array Notation: introduction/arrays/array-notation.md
"#;
        fs::write(
            root.join("programming-reference-guide").join("mkdocs.yml"),
            prg_mkdocs,
        )
        .unwrap();

        // Create root mkdocs.yml that includes both subsites
        let root_mkdocs = r#"
nav:
  - Release Notes: '!include ./release-notes/mkdocs.yml'
  - Programming Reference: '!include ./programming-reference-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_sibling_file_via_parent_link_resolves() {
        // A *bare* (extensionless) link is served as a directory URL and resolved by the
        // browser page-as-directory: `../aplan-for-editor` from page `config-params/aplan-for-output`
        // resolves to `config-params/aplan-for-editor`. This mirrors the real docs, where
        // the link is written without a `.md` extension. (An explicit `.md` here would be
        // broken — MkDocs resolves `.md` links source-relative, see issue #876.)
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let docs = root
            .join("windows-guide")
            .join("docs")
            .join("config-params");
        fs::create_dir_all(&docs).unwrap();

        fs::write(
            docs.join("aplan-for-output.md"),
            "see [Editor](../aplan-for-editor)",
        )
        .unwrap();
        fs::write(docs.join("aplan-for-editor.md"), "# Editor").unwrap();

        let mkdocs = r#"
nav:
  - Config:
    - Output: config-params/aplan-for-output.md
    - Editor: config-params/aplan-for-editor.md
"#;
        fs::write(root.join("windows-guide").join("mkdocs.yml"), mkdocs).unwrap();

        let root_mkdocs = r#"
nav:
  - Windows Guide: '!include ./windows-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_md_link_to_directory_index_is_broken() {
        // A `.md` link is matched against source paths *exactly*: `foo.md` does not match
        // `foo/index.md`. MkDocs looks up only the one normalised candidate, so this link
        // is left verbatim and 404s — the `index.md` guess in `_possible_target_uris` only
        // feeds its "Did you mean" warning.
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let lrg_docs = root.join("language-reference-guide").join("docs");
        let intro = lrg_docs.join("introduction").join("arrays");
        let ravel_dir = lrg_docs.join("primitive-functions").join("ravel");
        fs::create_dir_all(&intro).unwrap();
        fs::create_dir_all(&ravel_dir).unwrap();

        // Source file links to ravel.md, but ravel is a directory with index.md.
        fs::write(
            intro.join("structuring.md"),
            "see [Ravel](../../primitive-functions/ravel.md)",
        )
        .unwrap();
        fs::write(ravel_dir.join("index.md"), "# Ravel").unwrap();

        let lrg_mkdocs = r#"
nav:
  - Introduction:
    - Arrays:
      - Structuring: introduction/arrays/structuring.md
  - Primitive Functions:
    - Ravel: primitive-functions/ravel/index.md
"#;
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            lrg_mkdocs,
        )
        .unwrap();

        let root_mkdocs = r#"
nav:
  - Language Reference: '!include ./language-reference-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert_eq!(result.broken_links.len(), 1, "{:?}", result.broken_links);

        // Naming index.md explicitly is an exact match, so MkDocs rewrites it.
        fs::write(
            intro.join("structuring.md"),
            "see [Ravel](../../primitive-functions/ravel/index.md)",
        )
        .unwrap();
        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);

        // So is the extensionless directory URL — resolved by the browser from the page's
        // own directory, which needs one more `../` than the source-relative form.
        fs::write(
            intro.join("structuring.md"),
            "see [Ravel](../../../primitive-functions/ravel/)",
        )
        .unwrap();
        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_within_subsite_deep_relative_link_resolves() {
        // Simulates link within same subsite that goes up multiple levels but stays
        // inside docs/ (so MkDocs rewrites it):
        //   root/
        //     language-reference-guide/docs/system-functions/i-beam/shell.md
        //       links to ../../primitive-operators/i-beam/shell-process-control.md
        //     language-reference-guide/docs/primitive-operators/i-beam/shell-process-control.md
        //
        // This should NOT be treated as cross-subsite (primitive-operators is not a subsite).
        // The two `../` land back at docs/ root, not above it — contrast with the
        // over-deep case in test_issue876_overdeep_md_link_is_broken.
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        // Create language-reference-guide subsite with nested structure
        let lrg_docs = root.join("language-reference-guide").join("docs");
        let sys_funcs = lrg_docs.join("system-functions").join("i-beam");
        let prim_ops = lrg_docs.join("primitive-operators").join("i-beam");
        fs::create_dir_all(&sys_funcs).unwrap();
        fs::create_dir_all(&prim_ops).unwrap();

        fs::write(
            sys_funcs.join("shell.md"),
            "see [Shell Process Control](../../primitive-operators/i-beam/shell-process-control.md)",
        )
        .unwrap();
        fs::write(
            prim_ops.join("shell-process-control.md"),
            "# Shell Process Control",
        )
        .unwrap();

        let lrg_mkdocs = r#"
nav:
  - System Functions:
    - Shell: system-functions/i-beam/shell.md
  - Primitive Operators:
    - I-Beam:
      - Shell Process Control: primitive-operators/i-beam/shell-process-control.md
"#;
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            lrg_mkdocs,
        )
        .unwrap();

        // Create root mkdocs.yml
        let root_mkdocs = r#"
nav:
  - Language Reference: '!include ./language-reference-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    // ---- Regression tests for issue #876 (links ghost previously failed to flag) ----

    /// An over-deep `.md` link with one too many `../` escapes the subsite docs/ root,
    /// so MkDocs leaves the literal `.md` href and it 404s. Mirrors the reported
    /// `system-functions-by-category.md -> ../../primitive-operators/spawn.md`.
    #[test]
    fn test_issue876_overdeep_md_link_is_broken() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("language-reference-guide").join("docs");
        fs::create_dir_all(docs.join("system-functions")).unwrap();
        fs::create_dir_all(docs.join("primitive-operators")).unwrap();
        // One `../` too many: ../../ from system-functions/ escapes docs/.
        fs::write(
            docs.join("system-functions").join("by-category.md"),
            "threads via [Spawn](../../primitive-operators/spawn.md)",
        )
        .unwrap();
        fs::write(docs.join("primitive-operators").join("spawn.md"), "# Spawn").unwrap();

        let lrg_mkdocs = r#"
nav:
  - By Category: system-functions/by-category.md
  - Spawn: primitive-operators/spawn.md
"#;
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            lrg_mkdocs,
        )
        .unwrap();
        let root_mkdocs = r#"
nav:
  - Language Reference: '!include ./language-reference-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert_eq!(result.broken_links.len(), 1, "{:?}", result.broken_links);
        assert_eq!(
            result.broken_links[0].link,
            "../../primitive-operators/spawn.md"
        );
    }

    /// A cross-subsite link carrying a `.md` extension is not rewritten by the monorepo
    /// plugin, so the `.md` href 404s even though the target page exists. Mirrors the
    /// reported `system-functions-by-category.md -> .../interface-guide/dde/shared-variable-principles.md`.
    #[test]
    fn test_issue876_cross_subsite_md_link_is_broken() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let lrg_docs = root.join("language-reference-guide").join("docs");
        fs::create_dir_all(lrg_docs.join("system-functions")).unwrap();
        fs::write(
            lrg_docs.join("system-functions").join("by-category.md"),
            "the [shared variable](../../../interface-guide/dde/shared-variable-principles.md) interface",
        )
        .unwrap();
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            "nav:\n  - By Category: system-functions/by-category.md\n",
        )
        .unwrap();

        let ig_docs = root.join("interface-guide").join("docs").join("dde");
        fs::create_dir_all(&ig_docs).unwrap();
        // The target page genuinely exists — only the `.md` extension makes it broken.
        fs::write(
            ig_docs.join("shared-variable-principles.md"),
            "# Shared Variables",
        )
        .unwrap();
        fs::write(
            root.join("interface-guide").join("mkdocs.yml"),
            "nav:\n  - Principles: dde/shared-variable-principles.md\n",
        )
        .unwrap();

        let root_mkdocs = r#"
nav:
  - Language Reference: '!include ./language-reference-guide/mkdocs.yml'
  - Interfaces: '!include ./interface-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(
            result
                .broken_links
                .iter()
                .any(|bl| bl.link == "../../../interface-guide/dde/shared-variable-principles.md"),
            "{:?}",
            result.broken_links
        );
    }

    /// The same cross-subsite target written *without* a `.md` extension (directory-style
    /// URL) is valid — MkDocs serves it. This must keep resolving so we don't regress the
    /// hundreds of legitimate bare cross-subsite links.
    #[test]
    fn test_bare_cross_subsite_link_resolves() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let lrg_docs = root.join("language-reference-guide").join("docs");
        fs::create_dir_all(lrg_docs.join("system-functions")).unwrap();
        fs::write(
            lrg_docs.join("system-functions").join("by-category.md"),
            "the [shared variable](../../../interface-guide/dde/shared-variable-principles) interface",
        )
        .unwrap();
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            "nav:\n  - By Category: system-functions/by-category.md\n",
        )
        .unwrap();

        let ig_docs = root.join("interface-guide").join("docs").join("dde");
        fs::create_dir_all(&ig_docs).unwrap();
        fs::write(
            ig_docs.join("shared-variable-principles.md"),
            "# Shared Variables",
        )
        .unwrap();
        fs::write(
            root.join("interface-guide").join("mkdocs.yml"),
            "nav:\n  - Principles: dde/shared-variable-principles.md\n",
        )
        .unwrap();

        let root_mkdocs = r#"
nav:
  - Language Reference: '!include ./language-reference-guide/mkdocs.yml'
  - Interfaces: '!include ./interface-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    /// Filenames are mandated lower-case, so a link with mixed case is flagged even
    /// though it resolves on a case-insensitive (macOS) filesystem. Mirrors the reported
    /// `thorn.md -> ../primitive-functions/format-by-Specification.md`.
    #[test]
    fn test_issue876_mixed_case_link_is_broken() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("language-reference-guide").join("docs");
        fs::create_dir_all(docs.join("symbols")).unwrap();
        fs::create_dir_all(docs.join("primitive-functions")).unwrap();
        fs::write(
            docs.join("symbols").join("thorn.md"),
            "[Format By Specification](../primitive-functions/format-by-Specification.md)",
        )
        .unwrap();
        // The real (lower-case) file exists; the link's capital S is the defect.
        fs::write(
            docs.join("primitive-functions")
                .join("format-by-specification.md"),
            "# Fmt",
        )
        .unwrap();

        let lrg_mkdocs = r#"
nav:
  - Thorn: symbols/thorn.md
  - Format: primitive-functions/format-by-specification.md
"#;
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            lrg_mkdocs,
        )
        .unwrap();
        let root_mkdocs = r#"
nav:
  - Language Reference: '!include ./language-reference-guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert_eq!(result.broken_links.len(), 1, "{:?}", result.broken_links);
        assert_eq!(
            result.broken_links[0].link,
            "../primitive-functions/format-by-Specification.md"
        );
    }

    /// The monorepo plugin mounts a subsite at slug(site_name), which may differ from the
    /// directory name. A cross-subsite link using the slug must resolve to the directory
    /// on disk (regression for the net-interface-guide false positives).
    #[test]
    fn test_cross_subsite_link_uses_site_name_slug() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        let lrg = root.join("language-reference-guide").join("docs");
        fs::create_dir_all(&lrg).unwrap();
        fs::write(
            lrg.join("glyphs.md"),
            "see [Adv](../../net-interface-guide/dotnet-classes/advanced-techniques/)",
        )
        .unwrap();
        fs::write(
            root.join("language-reference-guide").join("mkdocs.yml"),
            "site_name: Language Reference Guide\nnav:\n  - Glyphs: glyphs.md\n",
        )
        .unwrap();

        // Directory is dotnet-interface-guide, but site_name slugifies to net-interface-guide.
        let dni = root
            .join("dotnet-interface-guide")
            .join("docs")
            .join("dotnet-classes");
        fs::create_dir_all(&dni).unwrap();
        fs::write(dni.join("advanced-techniques.md"), "# Adv").unwrap();
        fs::write(
            root.join("dotnet-interface-guide").join("mkdocs.yml"),
            "site_name: .NET Interface Guide\nnav:\n  - Adv: dotnet-classes/advanced-techniques.md\n",
        )
        .unwrap();

        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - LRG: '!include ./language-reference-guide/mkdocs.yml'\n  - DNI: '!include ./dotnet-interface-guide/mkdocs.yml'\n",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    /// A page pulled in by several HELP_URL entries must be analysed once (not once per
    /// entry), and a broken link on it should cite every help_urls.h line that references
    /// it. Regression for the "40 reports from 2 links" duplication.
    #[test]
    fn test_help_url_broken_link_deduped_and_cites_lines() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let docs = root.join("guide").join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("page.md"), "[bad](nonexistent)").unwrap();
        fs::write(
            root.join("guide").join("mkdocs.yml"),
            "site_name: Guide\nnav:\n  - P: page.md\n",
        )
        .unwrap();
        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - G: '!include ./guide/mkdocs.yml'\n",
        )
        .unwrap();
        // page.md is referenced by two HELP_URL entries (lines 2 and 3).
        fs::write(
            root.join("help_urls.h"),
            "#define P \"guide/page\"\nHELP_URL(\"a\", P)\nHELP_URL(\"b\", P)\n",
        )
        .unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        let bad: Vec<&BrokenLink> = result
            .broken_links
            .iter()
            .filter(|b| b.link == "nonexistent")
            .collect();
        assert_eq!(
            bad.len(),
            1,
            "expected one report, got {:?}",
            result.broken_links
        );
        let lines: Vec<usize> = bad[0].help_refs.iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![2, 3]);
        assert_eq!(bad[0].help_refs[0].text, r#"HELP_URL("a", P)"#);
        assert_eq!(bad[0].help_refs[1].text, r#"HELP_URL("b", P)"#);
    }

    /// `audit_traced` produces a per-file blow-by-blow for the requested targets:
    /// discovery/role, per-link verdicts, and "NOT REACHED" for unreachable files.
    #[test]
    fn test_audit_traced_reports_processing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let docs = root.join("guide").join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(
            docs.join("page.md"),
            "[bad](nonexistent.md) and [ok](other.md)",
        )
        .unwrap();
        fs::write(docs.join("other.md"), "# Other").unwrap();
        fs::write(docs.join("orphan.md"), "not linked from anywhere").unwrap();
        fs::write(
            root.join("guide").join("mkdocs.yml"),
            "site_name: Guide\nnav:\n  - Page: page.md\n  - Other: other.md\n",
        )
        .unwrap();
        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - G: '!include ./guide/mkdocs.yml'\n",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let opts = TraceOptions {
            targets: vec!["guide/docs/page.md".to_string(), "orphan.md".to_string()],
        };
        let (_res, trace) =
            audit_traced(&root.join("mkdocs.yml"), &root.join("help_urls.h"), &opts).unwrap();
        let t = trace.text;

        // Reached, analysed page with one broken and one good link.
        assert!(t.contains("FILE guide/docs/page.md"), "{t}");
        assert!(t.contains("reached by     : nav"), "{t}");
        assert!(t.contains("analysed       : true"), "{t}");
        assert!(t.contains("LINK  nonexistent.md"), "{t}");
        assert!(t.contains("BROKEN"), "{t}");
        assert!(t.contains("MkDocs rewrites it"), "{t}"); // the [ok](other.md) link

        // Orphan file: on disk but never reached, so its links are never checked.
        assert!(t.contains("FILE guide/docs/orphan.md"), "{t}");
        assert!(t.contains("NOT REACHED"), "{t}");

        // No targets ⇒ no trace.
        let (_r2, empty) = audit_traced(
            &root.join("mkdocs.yml"),
            &root.join("help_urls.h"),
            &TraceOptions::default(),
        )
        .unwrap();
        assert!(empty.text.is_empty());
    }

    #[test]
    fn test_absolute_link_is_not_rewritten() {
        // MkDocs leaves a site-absolute href exactly as written
        // (`validation.links.absolute_links` defaults to that), so it has to name a URL the
        // site actually serves. `/guide/index.md` does not: pages are served as
        // directories, and no `.md` URL exists.
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let guide_docs = root.join("guide").join("docs");
        let nested = guide_docs.join("nested").join("deep");
        fs::create_dir_all(&nested).unwrap();

        // Deep nested file links to the subsite's home page with an absolute path.
        fs::write(
            nested.join("page.md"),
            "see [Home](/guide/index.md) and [Home again](/guide/)",
        )
        .unwrap();
        fs::write(guide_docs.join("index.md"), "# Home").unwrap();

        let mkdocs = r#"
nav:
  - Home: index.md
  - Nested:
    - Deep:
      - Page: nested/deep/page.md
"#;
        fs::write(root.join("guide").join("mkdocs.yml"), mkdocs).unwrap();

        let root_mkdocs = r#"
nav:
  - Guide: '!include ./guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        let broken: Vec<&str> = result
            .broken_links
            .iter()
            .map(|b| b.link.as_str())
            .collect();
        assert_eq!(
            broken,
            vec!["/guide/index.md"],
            "the `.md` form is broken, the directory form resolves"
        );
    }

    #[test]
    fn test_link_without_extension_resolves() {
        // Links without .md extension resolve via MkDocs link rewriting only when
        // the path is correct for the page-as-directory URL model.
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let docs = root.join("guide").join("docs");
        fs::create_dir_all(&docs).unwrap();

        fs::write(
            docs.join("source.md"),
            "see [Target](../target)", // from source/ go up to guide/ then to target
        )
        .unwrap();
        fs::write(docs.join("target.md"), "# Target").unwrap();

        let mkdocs = r#"
nav:
  - Source: source.md
  - Target: target.md
"#;
        fs::write(root.join("guide").join("mkdocs.yml"), mkdocs).unwrap();

        let root_mkdocs = r#"
nav:
  - Guide: '!include ./guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_link_with_trailing_slash_resolves() {
        // Links with trailing slash (directory-style) resolve via the same
        // page-as-directory model.
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let docs = root.join("guide").join("docs");
        fs::create_dir_all(&docs).unwrap();

        fs::write(
            docs.join("source.md"),
            "see [Target](../target/)", // from source/ go up to guide/ then to target/
        )
        .unwrap();
        fs::write(docs.join("target.md"), "# Target").unwrap();

        let mkdocs = r#"
nav:
  - Source: source.md
  - Target: target.md
"#;
        fs::write(root.join("guide").join("mkdocs.yml"), mkdocs).unwrap();

        let root_mkdocs = r#"
nav:
  - Guide: '!include ./guide/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_normalise_links_filters_correctly() {
        // Unit test for link normalisation logic
        let links = vec![
            "page.md".to_string(),                 // explicit .md
            "page".to_string(),                    // extensionless
            "dir/page".to_string(),                // extensionless, in a subdirectory
            "page#anchor".to_string(),             // anchor should be stripped
            "page.md#anchor".to_string(),          // anchor should be stripped
            "https://example.com".to_string(),     // external, should be dropped
            "mailto:test@example.com".to_string(), // mailto, should be dropped
            "path/to/dir/".to_string(),            // trailing slash
            "image.png".to_string(),               // non-md extension, should be dropped
            "#just-anchor".to_string(),            // just anchor, should be dropped
        ];

        let normalised = normalise_links(links);

        // Paths are kept exactly as authored: an extension is never invented and a
        // trailing slash is never trimmed, because both change how MkDocs resolves the
        // link (see `mkdocs_rewrite`).
        assert!(normalised.contains(&"page.md".to_string()));
        assert!(normalised.contains(&"page".to_string()));
        assert!(normalised.contains(&"dir/page".to_string()));
        assert!(normalised.contains(&"path/to/dir/".to_string()));
        assert!(!normalised.iter().any(|l| l.contains('#')));
        assert!(!normalised.iter().any(|l| l.starts_with("http")));
        assert!(!normalised.iter().any(|l| l.starts_with("mailto")));
        assert!(!normalised.iter().any(|l| l.ends_with(".png")));
    }

    #[test]
    fn test_extract_links_from_markdown_and_html() {
        // Verify both markdown links and HTML links are extracted
        let content = r#"
# Test Page

Here is a [markdown link](markdown-target.md).

And here is <a href="html-target.md">an HTML link</a>.

And an inline <a href="inline.md">inline link</a> in text.
"#;

        let links = extract_links(content);

        assert!(links.contains(&"markdown-target.md".to_string()));
        assert!(links.contains(&"html-target.md".to_string()));
        assert!(links.contains(&"inline.md".to_string()));
    }

    #[test]
    fn test_extract_links_with_bold_text() {
        // Links with bold text inside should still be extracted
        let content = r#"[**Applies To**](../propertyapplies/accelerator.md)"#;
        let links = extract_links(content);
        eprintln!("Links found: {:?}", links);
        assert!(links.contains(&"../propertyapplies/accelerator.md".to_string()));
    }

    #[test]
    fn test_extract_links_from_markdown_table() {
        // Links inside markdown tables should be extracted
        let content = r#"
|----------------------------------------------|----------------------------------------|
|[ActiveXControl](../objects/activexcontrol.md)|[Bitmap](../objects/bitmap.md)          |
|[ButtonEdit](../objects/buttonedit.md)        |[Calendar](../objects/calendar.md)      |
"#;
        let links = extract_links(content);
        eprintln!("Table links found: {:?}", links);
        assert!(links.contains(&"../objects/activexcontrol.md".to_string()));
        assert!(links.contains(&"../objects/bitmap.md".to_string()));
        assert!(links.contains(&"../objects/buttonedit.md".to_string()));
        assert!(links.contains(&"../objects/calendar.md".to_string()));
    }

    #[test]
    fn test_linked_file_not_orphan() {
        // A file linked from a nav page should not be reported as orphan
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let docs = root.join("object-ref").join("docs");
        let properties = docs.join("properties");
        let propertyapplies = docs.join("propertyapplies");
        fs::create_dir_all(&properties).unwrap();
        fs::create_dir_all(&propertyapplies).unwrap();

        // Nav page links to non-nav page
        fs::write(
            properties.join("accelerator.md"),
            r#"[**Applies To**](../propertyapplies/accelerator.md)"#,
        )
        .unwrap();
        // Non-nav page (should not be orphan because it's linked)
        fs::write(propertyapplies.join("accelerator.md"), "# Applies").unwrap();

        let mkdocs = r#"
nav:
  - Properties:
    - Accelerator: properties/accelerator.md
"#;
        fs::write(root.join("object-ref").join("mkdocs.yml"), mkdocs).unwrap();

        let root_mkdocs = r#"
nav:
  - Object Reference: '!include ./object-ref/mkdocs.yml'
"#;
        fs::write(root.join("mkdocs.yml"), root_mkdocs).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();

        eprintln!("Ghost files: {:?}", result.ghost);
        eprintln!("Broken links: {:?}", result.broken_links);

        // propertyapplies/accelerator.md should NOT be an orphan
        assert!(
            !result
                .ghost
                .iter()
                .any(|p| p.to_string_lossy().contains("propertyapplies")),
            "propertyapplies/accelerator.md should not be an orphan"
        );
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    #[test]
    fn test_extract_image_after_html_heading() {
        // Reproduces bug: pulldown_cmark may swallow markdown image syntax
        // that follows raw HTML blocks.
        let md = "<h2 class=\"example\">Example</h2>\n\
```apl\n\
\n\
      \u{2395}USING\u{2190}'System'\n\
```\n\
\n\
![](img/status-window.png)\n";
        let refs = extract_image_refs(md);
        assert_eq!(
            refs,
            vec!["img/status-window.png"],
            "image ref after HTML heading should be extracted"
        );
    }

    // Regression tests for the external muffet crawl (docs.dyalog.com-21.0-2026-08-12).
    // Three patterns were found:

    /// Pattern 1 (28 instances): bare relative link written without the required
    /// `../` prefix.  e.g. `pp` in `system-functions/csv.md` should be `../pp`
    /// because csv is served at `system-functions/csv/` and pp lives at
    /// `system-functions/pp`.
    #[test]
    fn test_report_pattern1_bare_relative_missing_dotdot() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs");
        fs::create_dir_all(docs.join("system-functions")).unwrap();
        fs::write(docs.join("system-functions").join("csv.md"), "# CSV").unwrap();
        fs::write(docs.join("system-functions").join("pp.md"), "# PP").unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - System Functions:
    - CSV: system-functions/csv.md
    - PP: system-functions/pp.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        // csv.md body contains bare `pp` — broken because from csv/ it resolves
        // to system-functions/csv/pp, not system-functions/pp.
        let csv = docs.join("system-functions").join("csv.md");
        fs::write(&csv, "[pp](pp)").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(
            !result.broken_links.is_empty(),
            "bare `pp` should be detected as broken"
        );

        // Fix: use `../pp` which correctly reaches the sibling directory.
        let fixed = docs.join("system-functions").join("csv.md");
        fs::write(fixed, "[pp](../pp)").unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(
            result.broken_links.is_empty(),
            "`../pp` should resolve correctly: {:?}",
            result.broken_links
        );
    }

    /// Pattern 2 (3 instances): the link spells out the subsite's *directory* name where
    /// the site is mounted at the slug of its `site_name`. The directory plainly exists on
    /// disk with the target file in it, so resolving such a link on the filesystem — as
    /// ghost used to — hid three real broken links.
    #[test]
    fn test_report_pattern2_directory_name_is_not_a_mount() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        // Directory `dotnet-framework-interface-guide`, mounted at
        // `net-framework-interface-guide` (the slug of its site_name).
        let framework = root.join("dotnet-framework-interface-guide");
        fs::create_dir_all(framework.join("docs").join("implementation-details")).unwrap();
        fs::write(
            framework
                .join("docs")
                .join("implementation-details")
                .join("isolation-mode.md"),
            "# Isolation Mode",
        )
        .unwrap();
        fs::write(
            framework.join("mkdocs.yml"),
            "site_name: .NET Framework Interface Guide\nnav:\n  - Isolation: implementation-details/isolation-mode.md\n",
        )
        .unwrap();

        let guide = root.join("windows-guide");
        fs::create_dir_all(guide.join("docs")).unwrap();
        fs::write(
            guide.join("mkdocs.yml"),
            "site_name: Windows Guide\nnav:\n  - Runtime: runtime.md\n",
        )
        .unwrap();

        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - F: '!include ./dotnet-framework-interface-guide/mkdocs.yml'\n  - W: '!include ./windows-guide/mkdocs.yml'\n",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let runtime = guide.join("docs").join("runtime.md");
        let audit_now = || audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();

        // As authored in the real docs: the directory name, which is not a URL segment.
        fs::write(
            &runtime,
            "see [Isolation](../../dotnet-framework-interface-guide/implementation-details/isolation-mode)",
        )
        .unwrap();
        let result = audit_now();
        assert_eq!(result.broken_links.len(), 1, "{:?}", result.broken_links);

        // The mount point is the site_name slug.
        fs::write(
            &runtime,
            "see [Isolation](../../net-framework-interface-guide/implementation-details/isolation-mode/)",
        )
        .unwrap();
        let result = audit_now();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    /// Pattern 3 (1 instance): a `docs` segment in the link path. Each subsite's `docs/`
    /// directory is its content root — the plugin mounts its *contents* at `<mount>/` — so
    /// `docs` can never appear in a served URL, and a link containing one is a fault
    /// outright rather than a link that happens to miss. The audit's actual instance is
    /// written as a fully-qualified URL back to the published site, so the rule has to
    /// apply to those too.
    #[test]
    fn test_report_pattern3_docs_segment_is_a_fault() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs");
        fs::create_dir_all(docs.join("getting-started")).unwrap();
        fs::write(docs.join("getting-started").join("intro.md"), "# Intro").unwrap();
        fs::write(
            docs.join("getting-started").join("quickstart.md"),
            "# Quickstart",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let mkdocs = r#"
nav:
  - Getting Started:
    - Intro: getting-started/intro.md
    - Quickstart: getting-started/quickstart.md
"#;
        fs::write(root.join("mkdocs.yml"), mkdocs).unwrap();

        let quickstart = docs.join("getting-started").join("quickstart.md");
        let broken = || {
            let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
            result
                .broken_links
                .iter()
                .map(|b| b.link.clone())
                .collect::<Vec<String>>()
        };

        // Relative form.
        fs::write(&quickstart, "[link](../docs/getting-started/intro.md)").unwrap();
        assert_eq!(broken(), vec!["../docs/getting-started/intro.md"]);

        // As the audit found it: a fully-qualified URL back to the published site, with the
        // fragment trimmed but the URL otherwise reported as authored.
        fs::write(
            &quickstart,
            "[link](https://docs.dyalog.com/21.0/windows-guide/docs/configuration-parameters/layout-file/#x)",
        )
        .unwrap();
        assert_eq!(
            broken(),
            vec![
                "https://docs.dyalog.com/21.0/windows-guide/docs/configuration-parameters/layout-file/"
            ]
        );

        // Same fault, site-absolute.
        fs::write(&quickstart, "[link](/windows-guide/docs/layout-file/)").unwrap();
        assert_eq!(broken(), vec!["/windows-guide/docs/layout-file/"]);

        // Another site's `/docs/` path is its own business, and a fully-qualified link to
        // this site that gets the path right is left alone — ghost cannot verify those
        // (it is not told the deployed version prefix), but it must not invent faults.
        fs::write(
            &quickstart,
            "[a](https://example.com/docs/getting-started/) and \
             [b](https://docs.dyalog.com/21.0/windows-guide/configuration-parameters/layout-file/)",
        )
        .unwrap();
        assert!(broken().is_empty(), "{:?}", broken());

        // `docs` must match a whole segment, not merely appear in one.
        fs::write(
            &quickstart,
            "[link](../getting-started/intro.md) and [assets](../docs-assets/style/)",
        )
        .unwrap();
        assert_eq!(
            broken(),
            vec!["../docs-assets/style/"],
            "only the missing page"
        );
    }

    /// An index page is served at its own directory (`foo/index.md` → `foo/`), one level
    /// shallower than a normal page, so its relative links start one level higher up.
    /// Resolving them from `foo/index/` reported three valid links in the real docs broken.
    #[test]
    fn test_index_page_links_resolve_from_its_own_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        let interfaces = root.join("interface-guide");
        fs::create_dir_all(interfaces.join("docs").join("dde")).unwrap();
        fs::write(
            interfaces.join("mkdocs.yml"),
            "site_name: Interface Guide\nnav:\n  - Home: index.md\n  - DDE: dde/introduction.md\n",
        )
        .unwrap();

        let objects = root.join("object-reference");
        fs::create_dir_all(objects.join("docs")).unwrap();
        fs::write(objects.join("docs").join("index.md"), "# Object Reference").unwrap();
        fs::write(
            objects.join("mkdocs.yml"),
            "site_name: Object Reference\nnav:\n  - Home: index.md\n",
        )
        .unwrap();

        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - I: '!include ./interface-guide/mkdocs.yml'\n  - O: '!include ./object-reference/mkdocs.yml'\n",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();

        let index = interfaces.join("docs").join("index.md");
        let deep = interfaces.join("docs").join("dde").join("introduction.md");
        fs::write(&deep, "# DDE").unwrap();
        let audit_now = || audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();

        // From the subsite home page, served at `interface-guide/`, a single `../` reaches
        // the merged root — exactly as authored in the real docs.
        fs::write(&index, "see [Object Reference](../object-reference/)").unwrap();
        assert!(audit_now().broken_links.is_empty(), "{:?}", audit_now());

        // Two would climb out of the site altogether.
        fs::write(&index, "see [Object Reference](../../object-reference/)").unwrap();
        assert_eq!(audit_now().broken_links.len(), 1);

        // A normal page two levels down needs three, so the same link text is not portable
        // between an index page and its neighbours.
        fs::write(&index, "# Home").unwrap();
        fs::write(&deep, "see [Object Reference](../../../object-reference/)").unwrap();
        assert!(audit_now().broken_links.is_empty(), "{:?}", audit_now());
        fs::write(&deep, "see [Object Reference](../../object-reference/)").unwrap();
        assert_eq!(audit_now().broken_links.len(), 1);
    }

    /// `normpath` drops a trailing slash, so `index.md/#frag` matches the source file
    /// `index.md` exactly and MkDocs rewrites it — verified live, where the page emits
    /// `href=../#IdentityElements`. Treating it as an extensionless link instead reported
    /// two valid links as broken.
    #[test]
    fn test_md_link_with_trailing_slash_is_rewritten() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let reduce = root.join("docs").join("reduce");
        fs::create_dir_all(&reduce).unwrap();
        fs::write(reduce.join("index.md"), "# Reduce").unwrap();
        fs::write(
            reduce.join("reduce-n-wise.md"),
            "see [Identity Elements](index.md/#IdentityElements)",
        )
        .unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();
        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - Reduce: reduce/index.md\n  - N-wise: reduce/reduce-n-wise.md\n",
        )
        .unwrap();

        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        assert!(result.broken_links.is_empty(), "{:?}", result.broken_links);
    }

    /// A raw HTML block on the line immediately before a fenced code block makes
    /// pulldown_cmark misparse the rest of the file, which silently hid 94 links across 28
    /// files in the real docs — links that were therefore never checked at all.
    #[test]
    fn test_links_after_html_block_abutting_fence_are_checked() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs").join("primitive-functions");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("floor.md"), "# Floor").unwrap();

        // Mirrors ceiling.md: an <h2> block, then a fence whose body contains a
        // whitespace-only line, then the links.
        let ceiling = "# Ceiling\n\n<h2 class=\"example\">Examples</h2>\n```apl\n      ⌈¯2.3\n¯2\n \n      ⌈1.2\n2\n```\n\nsee [Floor](../../primitive-functions/floor/) and [Nope](../../nope)\n";
        fs::write(docs.join("ceiling.md"), ceiling).unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();
        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - Ceiling: primitive-functions/ceiling.md\n  - Floor: primitive-functions/floor.md\n",
        )
        .unwrap();

        let extracted = extract_links(&fs::read_to_string(docs.join("ceiling.md")).unwrap());
        assert!(
            extracted.contains(&"../../primitive-functions/floor/".to_string()),
            "the link after the fence must be found: {extracted:?}"
        );

        // The good link resolves, the bad one is reported — and reported once, not twice.
        let result = audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();
        let broken: Vec<&str> = result
            .broken_links
            .iter()
            .map(|b| b.link.as_str())
            .collect();
        assert_eq!(broken, vec!["../../nope"], "{:?}", result.broken_links);
    }

    /// A fence opened mid-line is not a fence, so the next line-initial ``` looks like an
    /// opener and would otherwise swallow the remainder of the file.
    #[test]
    fn test_unterminated_fence_does_not_swallow_later_links() {
        let markdown = "text with an inline fence:<br />```nonAPL\nC:\\Program Files\\...\n```\n\nsee [Threading](implementation-details/threading.md)\n";
        let links = extract_links(markdown);
        assert_eq!(
            links,
            vec!["implementation-details/threading.md"],
            "{links:?}"
        );
    }

    /// The server collapses repeated slashes and serves the page regardless (verified:
    /// `/21.0//object-reference/…` returns 200), so a stray `//` is untidy rather than
    /// broken — but the `../` count still has to be right.
    #[test]
    fn test_repeated_slashes_are_collapsed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let docs = root.join("docs");
        fs::create_dir_all(docs.join("threads")).unwrap();
        fs::create_dir_all(docs.join("objects")).unwrap();
        fs::write(docs.join("objects").join("event.md"), "# Event").unwrap();
        fs::write(root.join("help_urls.h"), "").unwrap();
        fs::write(
            root.join("mkdocs.yml"),
            "nav:\n  - Multi: threads/multi.md\n  - Event: objects/event.md\n",
        )
        .unwrap();

        let multi = docs.join("threads").join("multi.md");
        let audit_now = || audit(&root.join("mkdocs.yml"), &root.join("help_urls.h")).unwrap();

        fs::write(&multi, "see [Event](../..//objects/event/)").unwrap();
        assert!(audit_now().broken_links.is_empty(), "{:?}", audit_now());

        // One `../` short: the double slash does not make up the difference.
        fs::write(&multi, "see [Event](..//objects/event/)").unwrap();
        assert_eq!(audit_now().broken_links.len(), 1);
    }
}
