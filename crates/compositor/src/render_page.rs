use crate::config::SiteConfig;
use crate::root_assets::RootAssets;
use anyhow::Result;
use askama::Template;
use render_core::admonitions::html_escape;
use render_core::frontmatter::split_frontmatter;
use render_core::markdown::{ImageResolver, TocEntry};
use render_core::nav::{flatten, url_href, NavLink, NavNode, NavTree};
use render_core::site::{render_page_source, Page, SiteModel};
use render_core::{Excluder, LinkPolicy};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Template)]
#[template(path = "page.html")]
struct PageTemplate<'a> {
    page_title: &'a str,
    site_name: &'a str,
    home_href: String,
    /// `assets::CSS_URL` / `JS_URL` under the page's depth prefix, so the template restates no path.
    css_href: String,
    js_href: String,
    nav_html: String,
    toc_html: String,
    has_toc: bool,
    body: &'a str,
    has_prev: bool,
    prev_href: String,
    prev_title: &'a str,
    has_next: bool,
    next_href: String,
    next_title: &'a str,
}

/// Linear reading order for prev/next, single-sourced from the nav tree. The
/// landing page leads: a docs-root `index.md` is already the tree's first page,
/// but a *synthetic* home (repo README / generated index — see `resolve_home`)
/// isn't in the nav, so it's prepended here so `index.html` is always first.
pub fn reading_order(nav: &NavTree, home: Option<&Page>) -> Vec<NavLink> {
    let mut order = flatten(nav);
    if !order.iter().any(|l| l.url == "index.html") {
        if let Some(h) = home {
            order.insert(
                0,
                NavLink {
                    title: h.title.clone(),
                    url: "index.html".to_string(),
                },
            );
        }
    }
    order
}

/// The page before and after `url` in reading order (each `None` at an end, or
/// when the page isn't in the order — e.g. nothing to page through).
pub fn neighbours<'a>(
    order: &'a [NavLink],
    url: &str,
) -> (Option<&'a NavLink>, Option<&'a NavLink>) {
    match order.iter().position(|l| l.url == url) {
        Some(i) => (i.checked_sub(1).map(|j| &order[j]), order.get(i + 1)),
        None => (None, None),
    }
}

/// A site's whole page set — the docs tree, the surfaced repo-root CLAUDE/AGENTS
/// pages and the home — ready to theme, plus the repo-root assets those pages
/// reference. The one page-set assembly `build` and `serve` share: they differ
/// only in `policy`, `edit`, and what `serve` injects into each rendered page.
pub struct ThemedSite<'a> {
    cfg: &'a SiteConfig,
    site: &'a SiteModel,
    home: Option<Page>,
    order: Vec<NavLink>,
    /// Site url -> repo-root source file, for every asset a repo-root page
    /// referenced from outside the docs tree (see `RootAssets`).
    pub root_assets: BTreeMap<String, PathBuf>,
}

impl<'a> ThemedSite<'a> {
    /// Surface the repo-root agent files into `site`, resolve the home, and fix the
    /// reading order. Fails on a content error `policy` makes fatal.
    pub fn new(
        cfg: &'a SiteConfig,
        site: &'a mut SiteModel,
        project_dir: &Path,
        excluder: &Excluder,
        policy: LinkPolicy,
        edit: bool,
    ) -> Result<ThemedSite<'a>> {
        let docs = cfg.docs_path(project_dir);
        // The pages compositor renders from outside the docs tree resolve their
        // images against the repo root; `images` records what must be copied.
        let images = RootAssets::new(project_dir, &docs, excluder, policy);
        surface_repo_agent_files(site, cfg, project_dir, &images, edit)?;
        let home = resolve_home(site, cfg, project_dir, &images, edit)?;
        let order = reading_order(&site.nav, home.as_ref());
        Ok(ThemedSite {
            cfg,
            site,
            home,
            order,
            root_assets: images.copies(),
        })
    }

    /// Every page with its themed HTML, the home included.
    pub fn pages(&self) -> impl Iterator<Item = (&Page, String)> {
        self.site.pages.iter().chain(self.home.as_ref()).map(|p| {
            let (prev, next) = neighbours(&self.order, &p.url);
            (p, render_page(self.cfg, &self.site.nav, p, prev, next))
        })
    }
}

/// The prefix that makes a site-root-relative url relative to the page at `url`:
/// one `../` per directory of depth in the page's own url.
pub fn depth_prefix(url: &str) -> String {
    "../".repeat(url.matches('/').count())
}

pub fn render_page(
    cfg: &SiteConfig,
    nav: &NavTree,
    page: &Page,
    prev: Option<&NavLink>,
    next: Option<&NavLink>,
) -> String {
    // Nav links are emitted site-root-relative (e.g. "cli/tar.html"), but the
    // page being rendered may live in a subdirectory.
    let prefix = depth_prefix(&page.url);

    let toc_html = toc_to_html(&page.toc);
    let has_toc = !page.toc.is_empty();

    PageTemplate {
        page_title: &page.title,
        site_name: &cfg.site_name,
        // The site name links back to the home page (`/`), relative to this
        // page's depth (the menu also carries a "Home" entry, see `nav_to_html`).
        home_href: format!("{prefix}index.html"),
        css_href: format!("{prefix}{}", crate::assets::CSS_URL),
        js_href: format!("{prefix}{}", crate::assets::JS_URL),
        nav_html: nav_to_html(nav, &prefix, &page.url, false),
        toc_html,
        has_toc,
        body: &page.html,
        has_prev: prev.is_some(),
        prev_href: prev
            .map(|l| format!("{prefix}{}", url_href(&l.url)))
            .unwrap_or_default(),
        prev_title: prev.map(|l| l.title.as_str()).unwrap_or_default(),
        has_next: next.is_some(),
        next_href: next
            .map(|l| format!("{prefix}{}", url_href(&l.url)))
            .unwrap_or_default(),
        next_title: next.map(|l| l.title.as_str()).unwrap_or_default(),
    }
    .render()
    .expect("template render is infallible")
}

/// Render the page's h2/h3 TOC as a nested list: each h3 nests inside the
/// preceding h2's `<li>` (a proper `<ul>` sublist). An h3 with no preceding h2
/// (a page whose first sub-heading is an h3) renders at top level rather than
/// producing an `<li>`-less nested `<ul>`. Empty input yields an empty string
/// (the caller then omits the `<aside id="toc">` entirely).
fn toc_to_html(toc: &[TocEntry]) -> String {
    if toc.is_empty() {
        return String::new();
    }
    let mut s = String::from("<ul>");
    let mut open_li = false; // a top-level <li> is open, awaiting its close
    let mut in_sub = false; // a nested <ul> is currently open inside that <li>
    for e in toc {
        let link = format!(
            "<a href=\"#{}\">{}</a>",
            html_escape(&e.id),
            html_escape(&e.text)
        );
        if e.level >= 3 {
            if open_li {
                if !in_sub {
                    s.push_str("<ul>");
                    in_sub = true;
                }
                s.push_str(&format!("<li>{link}</li>"));
            } else {
                // Orphan h3: no parent h2, so render it at the top level.
                s.push_str(&format!("<li>{link}</li>"));
            }
        } else {
            if in_sub {
                s.push_str("</ul>");
                in_sub = false;
            }
            if open_li {
                s.push_str("</li>");
            }
            // Leave the <li> open so any following h3s nest inside it.
            s.push_str(&format!("<li>{link}"));
            open_li = true;
        }
    }
    if in_sub {
        s.push_str("</ul>");
    }
    if open_li {
        s.push_str("</li>");
    }
    s.push_str("</ul>");
    s
}

/// Ensure the site has a home page served at `/` (`index.html`). compositor owns
/// the shell, so a docs tree with no landing page still gets a working `/`. The
/// fallback chain, first match wins:
/// 1. a docs-tree root `index.md` already produces `index.html` — nothing to add;
/// 2. otherwise a docs-tree root `index`/`home`/`readme` (any case) is promoted,
///    aliased at `index.html` while keeping its own url so links still work;
/// 3. otherwise the **repo-root `README.md`** (any case), when the docs dir is a
///    subdir rather than the repo root itself — rendered as the landing page;
/// 4. otherwise a **generated index** — the site name over the nav as a link list
///    — so `/` is never a blank body.
///
/// The repo README (tier 3) is rendered with the *lenient* link policy for its
/// `.md` links: it is landing chrome sourced from outside the docs tree, so its
/// links don't share the docs tree's url base and must not be validated against
/// it (nor hard-fail a strict `build`). Its **images** are a different matter —
/// `images` carries the build's real policy, so an unresolvable one still fails
/// a strict `build` rather than shipping a silently broken `<img>`.
///
/// Returned (when `Some`) as an extra page for callers to render alongside the
/// real pages; it is intentionally not part of the nav tree.
pub fn resolve_home(
    site: &SiteModel,
    cfg: &SiteConfig,
    project_dir: &Path,
    images: &dyn ImageResolver,
    edit: bool,
) -> Result<Option<Page>> {
    if site.pages.iter().any(|p| p.url == "index.html") {
        return Ok(None);
    }
    for stem in ["index", "home", "readme"] {
        if let Some(src) = site.pages.iter().find(|p| is_root_named(p, stem)) {
            return Ok(Some(Page {
                url: "index.html".to_string(),
                rel_path: PathBuf::from("index.md"),
                title: src.title.clone(),
                html: src.html.clone(),
                toc: src.toc.clone(),
                edit_source: None,
            }));
        }
    }
    // Tier 3 only applies when the docs dir is a subdir: when it *is* the repo
    // root (a bare Markdown folder), a root README is already a docs page and
    // was handled by the promotion loop above.
    if cfg.docs_path(project_dir) != project_dir {
        if let Some(home) = repo_readme_home(project_dir, &cfg.site_name, images, edit)? {
            return Ok(Some(home));
        }
    }
    Ok(Some(generated_index(&cfg.site_name, &site.nav)))
}

/// Render the repo-root `README.md` (filename matched case-insensitively) into a
/// home page. `Ok(None)` when there is no README to read — the graceful default.
/// An `Err` means the README exists but did not render (e.g. an unresolvable
/// image under a strict `build`), which must surface rather than silently fall
/// through to the generated index.
fn repo_readme_home(
    project_dir: &Path,
    site_name: &str,
    images: &dyn ImageResolver,
    edit: bool,
) -> Result<Option<Page>> {
    let Some(path) = find_repo_root_md(project_dir, "readme", images) else {
        return Ok(None);
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let (fm, body) = split_frontmatter(&raw);
    // Empty known-urls + lenient *links*: the README is not part of the strict
    // docs link contract, and its link base differs from the docs tree's. Its
    // *images* are a different matter — they resolve against the repo root and
    // either exist on disk or don't, so `images` carries the build's real
    // policy and a dead one still fails a strict build.
    let (rendered, edit_source) = render_page_source(
        &raw,
        &body,
        Path::new(""),
        &HashSet::new(),
        &render_core::wikilink::WikiIndex::new(),
        LinkPolicy::Lenient,
        images,
        edit.then_some(path),
    )?;
    let title = fm
        .title
        .or(rendered.first_h1)
        .unwrap_or_else(|| site_name.to_string());
    Ok(Some(Page {
        url: "index.html".to_string(),
        rel_path: PathBuf::from("index.md"),
        title,
        html: rendered.html,
        toc: rendered.toc,
        edit_source,
    }))
}

/// A top-level `*.md` file in `dir` whose stem equals `stem` (case-insensitive) —
/// the one discovery function for the repo-root files compositor surfaces from
/// outside the docs tree (`README.md` → home, `CLAUDE.md`/`AGENTS.md` → nav entry).
/// A symlink counts only when its target is inside `dir` (`CLAUDE.md` → `AGENTS.md`
/// does; a link to a file elsewhere would publish it). A gitignored file never
/// counts: gitignored means never rendered (`images` asks the build's `Excluder`).
fn find_repo_root_md(dir: &Path, stem: &str, images: &dyn ImageResolver) -> Option<PathBuf> {
    let root = std::fs::canonicalize(dir).ok()?;
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.is_file()
                && p.extension().and_then(|e| e.to_str()) == Some("md")
                && p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(stem))
                && std::fs::canonicalize(p).is_ok_and(|t| t.starts_with(&root))
                && !images.gitignored(p)
        })
}

/// Surface one repo-root instruction file — `<label>.md` matched case-insensitively
/// (e.g. `label = "CLAUDE"` matches `CLAUDE.md`/`claude.md`) — as a top-level nav
/// page labelled `label`, at `<label>.html`, adjacent to Home. Returns the file's
/// raw content when it added an entry (so a caller can dedup a sibling against it),
/// or `None` when nothing was surfaced.
///
/// A no-op unless the docs dir is a *subdir* (when it *is* the repo root, a file at
/// the root is already an ordinary docs page), such a file exists, and no page
/// already occupies the url (a docs-tree file of the same name is already surfaced —
/// don't double-add). `skip_if_content_eq` is a dedup guard: when the raw content
/// equals it, treat as a no-op (the sibling already carries identical content).
///
/// The label is fixed, never content-derived: these files conventionally open with
/// a `# <projectname>` H1 the normal title chain would wrongly surface as the label.
/// Links render leniently (outside the docs link contract); images follow `images`,
/// the build's real policy, so a dead one still fails a strict build.
#[allow(clippy::too_many_arguments)]
fn surface_repo_instruction_file(
    site: &mut SiteModel,
    cfg: &SiteConfig,
    project_dir: &Path,
    images: &dyn ImageResolver,
    label: &str,
    after: Option<&str>,
    skip_if_content_eq: Option<&str>,
    edit: bool,
) -> Result<Option<String>> {
    let stem = label.to_ascii_lowercase();
    let url = format!("{label}.html");
    // Docs dir *is* the repo root → a root file is already a docs page.
    if cfg.docs_path(project_dir) == project_dir {
        return Ok(None);
    }
    // Already surfaced (e.g. a docs-tree file of the same name) → no duplicate.
    if site.pages.iter().any(|p| p.url == url) {
        return Ok(None);
    }
    let Some(path) = find_repo_root_md(project_dir, &stem, images) else {
        return Ok(None);
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    // Dedup: identical to an already-surfaced sibling (symlink or byte-identical).
    if skip_if_content_eq == Some(raw.as_str()) {
        return Ok(None);
    }
    let (_fm, body) = split_frontmatter(&raw);
    let (rendered, edit_source) = render_page_source(
        &raw,
        &body,
        Path::new(""),
        &HashSet::new(),
        &render_core::wikilink::WikiIndex::new(),
        LinkPolicy::Lenient,
        images,
        edit.then_some(path),
    )?;
    site.pages.push(Page {
        url: url.clone(),
        rel_path: PathBuf::from(format!("{label}.md")),
        title: label.to_string(),
        html: rendered.html,
        toc: rendered.toc,
        edit_source,
    });
    // Insert adjacent to Home: right after a leading `index.html` page if the nav
    // has one, else first. When `after` names the url now sitting at that spot (the
    // sibling this call was just placed after), step one past it so CLAUDE stays
    // ahead of AGENTS — without mistaking an unrelated docs-tree page of the same
    // url for a freshly-surfaced sibling.
    let base = usize::from(matches!(
        site.nav.0.first(),
        Some(NavNode::Page { url, .. }) if url.as_str() == "index.html"
    ));
    let pos = match after {
        Some(sibling)
            if matches!(
                site.nav.0.get(base),
                Some(NavNode::Page { url, .. }) if url == sibling
            ) =>
        {
            base + 1
        }
        _ => base,
    };
    site.nav.0.insert(
        pos,
        NavNode::Page {
            title: label.to_string(),
            url: url.clone(),
        },
    );
    Ok(Some(raw))
}

/// Surface the repo-root agent-instruction files as top-level nav pages: `CLAUDE.md`
/// then `AGENTS.md`, each gated by its `surface_*_md` toggle (both default on). When
/// both are enabled and `AGENTS.md`'s raw content is identical to a surfaced
/// `CLAUDE.md`'s (symlink or byte-identical), the AGENTS entry is dropped so the nav
/// carries no duplicate.
pub fn surface_repo_agent_files(
    site: &mut SiteModel,
    cfg: &SiteConfig,
    project_dir: &Path,
    images: &dyn ImageResolver,
    edit: bool,
) -> Result<()> {
    let claude_raw = if cfg.surface_claude_md() {
        surface_repo_instruction_file(site, cfg, project_dir, images, "CLAUDE", None, None, edit)?
    } else {
        None
    };
    if cfg.surface_agents_md() {
        let after = if claude_raw.is_some() {
            Some("CLAUDE.html")
        } else {
            None
        };
        surface_repo_instruction_file(
            site,
            cfg,
            project_dir,
            images,
            "AGENTS",
            after,
            claude_raw.as_deref(),
            edit,
        )?;
    }
    Ok(())
}

/// A generated landing page for a docs tree with no authored home: the site name
/// as an `<h1>`, followed by the nav rendered as a root-relative link list (the
/// same `nav_to_html` the sidebar uses — one source of truth for the markup).
fn generated_index(site_name: &str, nav: &NavTree) -> Page {
    let html = format!(
        "<h1>{}</h1>\n{}",
        html_escape(site_name),
        nav_to_html(nav, "", "index.html", /* expand_all */ true)
    );
    Page {
        url: "index.html".to_string(),
        rel_path: PathBuf::from("index.md"),
        title: site_name.to_string(),
        html,
        toc: vec![],
        edit_source: None,
    }
}

/// A root-level (no subdirectory) page whose filename stem equals `stem`,
/// case-insensitively — so `README.md`, `Home.md`, etc. all match.
fn is_root_named(page: &Page, stem: &str) -> bool {
    let at_root = page
        .rel_path
        .parent()
        .is_none_or(|p| p.as_os_str().is_empty());
    let name_matches = page
        .rel_path
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(stem));
    at_root && name_matches
}

/// True when any page in this subtree has `current_url` — used to auto-expand
/// the active path's ancestor sections. Recurses into nested sections.
fn section_contains_url(children: &[NavNode], current_url: &str) -> bool {
    children.iter().any(|n| match n {
        NavNode::Page { url, .. } => url == current_url,
        NavNode::Section { children, .. } => section_contains_url(children, current_url),
    })
}

fn nav_to_html(nav: &NavTree, prefix: &str, current_url: &str, expand_all: bool) -> String {
    let mut s = String::from("<ul>");
    // The menu leads with a "Home" link back to `/` — unless a real page already
    // occupies index.html (a docs-root index.md), which is itself the home and
    // already leads the tree, so a synthetic entry would just duplicate it.
    let has_index_page = nav
        .0
        .iter()
        .any(|n| matches!(n, NavNode::Page { url, .. } if url == "index.html"));
    if !has_index_page {
        let current = if current_url == "index.html" {
            " aria-current=\"page\""
        } else {
            ""
        };
        s.push_str(&format!(
            "<li><a href=\"{}\"{current}>Home</a></li>",
            html_escape(&format!("{prefix}index.html"))
        ));
    }
    for node in &nav.0 {
        node_html(node, prefix, current_url, expand_all, &mut s);
    }
    s.push_str("</ul>");
    s
}

fn node_html(node: &NavNode, prefix: &str, current_url: &str, expand_all: bool, s: &mut String) {
    match node {
        NavNode::Page { title, url } => {
            let current = if url == current_url {
                " aria-current=\"page\""
            } else {
                ""
            };
            s.push_str(&format!(
                "<li><a href=\"{}\"{}>{}</a></li>",
                html_escape(&format!("{prefix}{}", url_href(url))),
                current,
                html_escape(title)
            ));
        }
        NavNode::Section { title, children } => {
            let open = if expand_all || section_contains_url(children, current_url) {
                " open"
            } else {
                ""
            };
            s.push_str(&format!(
                "<li class=\"section\"><details{open}><summary>{}</summary><ul>",
                html_escape(title)
            ));
            for c in children {
                node_html(c, prefix, current_url, expand_all, s);
            }
            s.push_str("</ul></details></li>");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(rel: &str, url: &str, html: &str) -> Page {
        Page {
            rel_path: PathBuf::from(rel),
            url: url.to_string(),
            title: "T".to_string(),
            html: html.to_string(),
            toc: vec![],
            edit_source: None,
        }
    }

    fn site(pages: Vec<Page>) -> SiteModel {
        SiteModel {
            pages,
            nav: NavTree(vec![]),
        }
    }

    fn cfg_named(name: &str) -> SiteConfig {
        SiteConfig {
            site_name: name.to_string(),
            docs_dir: Some("docs".to_string()),
            ..SiteConfig::default()
        }
    }

    /// A fresh temp project dir with a `docs/` subdir (so `docs_path` differs
    /// from the project root and the repo-root README tier is reachable).
    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("compositor-home-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("docs")).unwrap();
        p
    }

    /// A permissive resolver for tests not concerned with image handling —
    /// nothing under it is ever expected to render an `<img>`.
    fn no_images() -> render_core::DocsAssets {
        render_core::DocsAssets::new(HashSet::new(), LinkPolicy::Lenient)
    }

    #[test]
    fn no_home_added_when_index_exists() {
        let s = site(vec![page("index.md", "index.html", "x")]);
        // Short-circuits before touching the filesystem, so any path works.
        assert!(resolve_home(
            &s,
            &cfg_named("S"),
            Path::new("/nonexistent"),
            &no_images(),
            false
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn docs_tree_readme_is_promoted_to_home_any_case() {
        let s = site(vec![page("README.md", "README.html", "readme body")]);
        let home = resolve_home(
            &s,
            &cfg_named("S"),
            Path::new("/nonexistent"),
            &no_images(),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(home.url, "index.html");
        assert_eq!(home.html, "readme body");
    }

    #[test]
    fn docs_tree_home_md_beats_readme() {
        let s = site(vec![
            page("readme.md", "readme.html", "R"),
            page("home.md", "home.html", "H"),
        ]);
        assert_eq!(
            resolve_home(
                &s,
                &cfg_named("S"),
                Path::new("/nonexistent"),
                &no_images(),
                false
            )
            .unwrap()
            .unwrap()
            .html,
            "H"
        );
    }

    #[test]
    fn repo_root_readme_becomes_home_when_docs_is_a_subdir() {
        let tmp = scratch("repo-readme");
        std::fs::write(tmp.join("README.md"), "# Welcome\n\nhello world").unwrap();
        let s = site(vec![page("guide.md", "guide.html", "g")]);
        let home = resolve_home(&s, &cfg_named("S"), &tmp, &no_images(), false)
            .unwrap()
            .unwrap();
        assert_eq!(home.url, "index.html");
        assert_eq!(home.title, "Welcome");
        assert!(home.html.contains("hello world"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_readme_found_case_insensitively() {
        let tmp = scratch("repo-readme-case");
        std::fs::write(tmp.join("readme.md"), "# Casing\n\nbody").unwrap();
        let s = site(vec![page("guide.md", "guide.html", "g")]);
        let home = resolve_home(&s, &cfg_named("S"), &tmp, &no_images(), false)
            .unwrap()
            .unwrap();
        assert_eq!(home.title, "Casing");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn docs_tree_candidate_beats_repo_root_readme() {
        // A purpose-authored docs landing wins over the repo-root README.
        let tmp = scratch("docs-beats-repo");
        std::fs::write(tmp.join("README.md"), "# Repo\n\nrepo body").unwrap();
        let s = site(vec![page("home.md", "home.html", "docs home body")]);
        let home = resolve_home(&s, &cfg_named("S"), &tmp, &no_images(), false)
            .unwrap()
            .unwrap();
        assert_eq!(home.html, "docs home body");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn generated_index_when_no_landing_candidate() {
        // No docs landing and no repo-root README -> a generated index, not blank.
        let tmp = scratch("gen-index");
        let s = site(vec![page("guide.md", "guide.html", "g")]);
        let home = resolve_home(&s, &cfg_named("My Site"), &tmp, &no_images(), false)
            .unwrap()
            .unwrap();
        assert_eq!(home.url, "index.html");
        assert_eq!(home.title, "My Site");
        assert!(home.html.contains("<h1>My Site</h1>"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn nested_readme_is_not_promoted() {
        // A README inside a subdirectory must not become the site home; with no
        // repo-root README either, the home is the generated index.
        let tmp = scratch("nested-readme");
        let s = site(vec![page("sub/readme.md", "sub/readme.html", "R")]);
        let home = resolve_home(&s, &cfg_named("S"), &tmp, &no_images(), false)
            .unwrap()
            .unwrap();
        assert!(!home.html.contains("R"));
        assert!(home.html.contains("<h1>S</h1>"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_claude_md_surfaced_as_nav_page_when_docs_is_a_subdir() {
        let tmp = scratch("repo-claude");
        // Opens with an H1 that is the project name — the label must NOT derive
        // from it, or the menu would read "compositor" instead of "CLAUDE".
        std::fs::write(tmp.join("CLAUDE.md"), "# compositor\n\nagent notes").unwrap();
        let mut s = site(vec![page("guide.md", "guide.html", "g")]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();

        let p = s
            .pages
            .iter()
            .find(|p| p.url == "CLAUDE.html")
            .expect("CLAUDE page added");
        assert_eq!(p.title, "CLAUDE", "label is the fixed stem, not the H1");
        assert!(p.html.contains("agent notes"), "body rendered: {}", p.html);

        assert!(
            s.nav.0.iter().any(|n| matches!(
                n,
                NavNode::Page { url, title } if url == "CLAUDE.html" && title == "CLAUDE"
            )),
            "nav gained a CLAUDE entry"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_claude_found_case_insensitively() {
        let tmp = scratch("repo-claude-case");
        std::fs::write(tmp.join("claude.md"), "lower body").unwrap();
        let mut s = site(vec![page("guide.md", "guide.html", "g")]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        assert!(s.pages.iter().any(|p| p.url == "CLAUDE.html"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn no_claude_surfaced_when_absent() {
        let tmp = scratch("repo-no-claude");
        let mut s = site(vec![page("guide.md", "guide.html", "g")]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        assert!(!s.pages.iter().any(|p| p.url == "CLAUDE.html"));
        assert!(s.nav.0.is_empty());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn docs_tree_claude_is_not_double_added() {
        // A CLAUDE.md already inside the docs tree is already a page/nav entry;
        // the repo-root pass must not add a second CLAUDE.html.
        let tmp = scratch("repo-claude-dup");
        std::fs::write(tmp.join("CLAUDE.md"), "repo root claude").unwrap();
        let mut s = site(vec![page("CLAUDE.md", "CLAUDE.html", "docs-tree claude")]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        let claude: Vec<_> = s.pages.iter().filter(|p| p.url == "CLAUDE.html").collect();
        assert_eq!(claude.len(), 1, "no duplicate CLAUDE.html");
        assert_eq!(claude[0].html, "docs-tree claude", "docs-tree page kept");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn claude_nav_entry_sits_after_a_leading_index_page() {
        let tmp = scratch("repo-claude-order");
        std::fs::write(tmp.join("CLAUDE.md"), "notes").unwrap();
        let mut s = site(vec![page("guide.md", "guide.html", "g")]);
        // Nav leads with a real index page (as a docs-root index.md would).
        s.nav.0.insert(
            0,
            NavNode::Page {
                title: "Welcome".into(),
                url: "index.html".into(),
            },
        );
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        // Order: index.html, then CLAUDE.html.
        match (&s.nav.0[0], &s.nav.0[1]) {
            (NavNode::Page { url: u0, .. }, NavNode::Page { url: u1, .. }) => {
                assert_eq!(u0, "index.html");
                assert_eq!(u1, "CLAUDE.html");
            }
            _ => panic!("unexpected nav shape: {} nodes", s.nav.0.len()),
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn claude_sits_adjacent_to_home_past_an_unrelated_docs_tree_agents_page() {
        // A docs-tree page already occupying AGENTS.html sits right after Home;
        // surfacing a repo-root CLAUDE.md must still land CLAUDE immediately after
        // Home (index), not after the unrelated docs-tree AGENTS entry.
        let tmp = scratch("repo-claude-order-sibling");
        std::fs::write(tmp.join("CLAUDE.md"), "claude notes").unwrap();
        let mut s = site(vec![
            page("index.md", "index.html", "home"),
            page("AGENTS.md", "AGENTS.html", "docs-tree agents"),
        ]);
        s.nav = NavTree(vec![
            NavNode::Page {
                title: "Home".into(),
                url: "index.html".into(),
            },
            NavNode::Page {
                title: "AGENTS".into(),
                url: "AGENTS.html".into(),
            },
        ]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        let urls: Vec<&str> = s
            .nav
            .0
            .iter()
            .filter_map(|n| match n {
                NavNode::Page { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["index.html", "CLAUDE.html", "AGENTS.html"]);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn claude_not_surfaced_when_docs_is_the_repo_root() {
        // When docs_dir is ".", a repo-root CLAUDE.md is already a docs page; the
        // repo-root pass must not add it again.
        let tmp = scratch("repo-claude-flat");
        std::fs::write(tmp.join("CLAUDE.md"), "notes").unwrap();
        let cfg = SiteConfig {
            site_name: "S".to_string(),
            docs_dir: Some(".".to_string()),
            ..SiteConfig::default()
        };
        let mut s = site(vec![page("guide.md", "guide.html", "g")]);
        surface_repo_agent_files(&mut s, &cfg, &tmp, &no_images(), false).unwrap();
        assert!(!s.pages.iter().any(|p| p.url == "CLAUDE.html"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn menu_includes_home_link_when_no_index_page() {
        // A synthetic home (repo README / generated index) is not a nav page, so
        // the menu gains an explicit "Home" entry linking back to `/`.
        let cfg = cfg_named("S");
        let nav = NavTree(vec![NavNode::Page {
            title: "Guide".into(),
            url: "guide.html".into(),
        }]);
        let out = render_page(
            &cfg,
            &nav,
            &page("guide.md", "guide.html", "<p>x</p>"),
            None,
            None,
        );
        assert!(
            out.contains(r#"<li><a href="index.html">Home</a></li>"#),
            "{out}"
        );
    }

    #[test]
    fn menu_home_is_marked_current_on_the_home_page() {
        let cfg = cfg_named("S");
        let nav = NavTree(vec![NavNode::Page {
            title: "Guide".into(),
            url: "guide.html".into(),
        }]);
        let out = render_page(
            &cfg,
            &nav,
            &page("index.md", "index.html", "<p>home</p>"),
            None,
            None,
        );
        assert!(
            out.contains(r#"<li><a href="index.html" aria-current="page">Home</a></li>"#),
            "{out}"
        );
    }

    #[test]
    fn menu_omits_synthetic_home_when_a_real_index_page_exists() {
        // A docs-root index.md already occupies index.html and leads the menu, so
        // no duplicate synthetic "Home" is added.
        let cfg = cfg_named("S");
        let nav = NavTree(vec![
            NavNode::Page {
                title: "Welcome".into(),
                url: "index.html".into(),
            },
            NavNode::Page {
                title: "Guide".into(),
                url: "guide.html".into(),
            },
        ]);
        let out = render_page(
            &cfg,
            &nav,
            &page("guide.md", "guide.html", "<p>x</p>"),
            None,
            None,
        );
        assert!(!out.contains(">Home</a>"), "{out}");
        assert!(out.contains(">Welcome</a>"));
    }

    fn page_with_toc(url: &str, html: &str, toc: Vec<render_core::markdown::TocEntry>) -> Page {
        Page {
            rel_path: PathBuf::from(url.replace(".html", ".md")),
            url: url.to_string(),
            title: "T".to_string(),
            html: html.to_string(),
            toc,
            edit_source: None,
        }
    }

    #[test]
    fn renders_topbar_and_toc_when_headings_present() {
        let cfg = SiteConfig {
            site_name: "S".into(),
            ..SiteConfig::default()
        };
        let toc = vec![render_core::markdown::TocEntry {
            level: 2,
            id: "alpha".into(),
            text: "Alpha".into(),
        }];
        let p = page_with_toc("guide.html", "<h2 id=\"alpha\">Alpha</h2>", toc);
        let out = render_page(&cfg, &NavTree(vec![]), &p, None, None);
        assert!(out.contains("class=\"topbar\""));
        assert!(out.contains("theme-toggle"));
        assert!(out.contains("id=\"toc\""));
        assert!(out.contains("href=\"#alpha\""));
        assert!(out.contains("has-toc"));
    }

    #[test]
    fn omits_toc_aside_when_no_headings() {
        let cfg = SiteConfig {
            site_name: "S".into(),
            ..SiteConfig::default()
        };
        let p = page_with_toc("guide.html", "<p>flat</p>", vec![]);
        let out = render_page(&cfg, &NavTree(vec![]), &p, None, None);
        assert!(!out.contains("id=\"toc\""));
        assert!(!out.contains("has-toc"));
    }

    #[test]
    fn toc_nests_h3_inside_preceding_h2_li() {
        let toc = vec![
            render_core::markdown::TocEntry {
                level: 2,
                id: "alpha".into(),
                text: "Alpha".into(),
            },
            render_core::markdown::TocEntry {
                level: 3,
                id: "beta".into(),
                text: "Beta".into(),
            },
            render_core::markdown::TocEntry {
                level: 3,
                id: "gamma".into(),
                text: "Gamma".into(),
            },
            render_core::markdown::TocEntry {
                level: 2,
                id: "delta".into(),
                text: "Delta".into(),
            },
        ];
        assert_eq!(
            toc_to_html(&toc),
            "<ul><li><a href=\"#alpha\">Alpha</a><ul><li><a href=\"#beta\">Beta</a></li><li><a href=\"#gamma\">Gamma</a></li></ul></li><li><a href=\"#delta\">Delta</a></li></ul>"
        );
    }

    #[test]
    fn toc_leading_h3_renders_at_top_level_not_orphan_sublist() {
        let toc = vec![
            render_core::markdown::TocEntry {
                level: 3,
                id: "sub".into(),
                text: "Sub".into(),
            },
            render_core::markdown::TocEntry {
                level: 2,
                id: "top".into(),
                text: "Top".into(),
            },
        ];
        let html = toc_to_html(&toc);
        assert!(
            !html.contains("<ul><ul>"),
            "orphan h3 produced an <li>-less nested <ul>: {html}"
        );
        assert_eq!(
            html,
            "<ul><li><a href=\"#sub\">Sub</a></li><li><a href=\"#top\">Top</a></li></ul>"
        );
    }

    fn link(title: &str, url: &str) -> NavLink {
        NavLink {
            title: title.into(),
            url: url.into(),
        }
    }

    #[test]
    fn page_nav_renders_prev_and_next_with_depth_relative_hrefs() {
        let cfg = SiteConfig {
            site_name: "S".into(),
            ..SiteConfig::default()
        };
        let prev = link("Alpha", "topics/alpha.html");
        let next = link("Gamma", "topics/gamma.html");
        // A page one directory deep: hrefs must be rewritten relative to it.
        let p = page("topics/beta.md", "topics/beta.html", "<p>b</p>");
        let out = render_page(&cfg, &NavTree(vec![]), &p, Some(&prev), Some(&next));
        assert!(out.contains("class=\"page-nav\""), "{out}");
        assert!(out.contains(r#"href="../topics/alpha.html""#), "{out}");
        assert!(out.contains(">Alpha</span>"), "{out}");
        assert!(out.contains(r#"href="../topics/gamma.html""#), "{out}");
        assert!(out.contains(">Gamma</span>"), "{out}");
        assert!(out.contains("← Previous"));
        assert!(out.contains("Next →"));
    }

    #[test]
    fn page_nav_omitted_when_no_neighbours() {
        let cfg = SiteConfig {
            site_name: "S".into(),
            ..SiteConfig::default()
        };
        let out = render_page(
            &cfg,
            &NavTree(vec![]),
            &page("only.md", "only.html", "<p>x</p>"),
            None,
            None,
        );
        assert!(!out.contains("class=\"page-nav\""), "{out}");
    }

    #[test]
    fn footer_attribution_is_present() {
        let cfg = SiteConfig {
            site_name: "S".into(),
            ..SiteConfig::default()
        };
        let out = render_page(
            &cfg,
            &NavTree(vec![]),
            &page("a.md", "a.html", "<p>x</p>"),
            None,
            None,
        );
        assert!(out.contains("class=\"site-footer\""), "{out}");
        assert!(out.contains("Built with"), "{out}");
    }

    #[test]
    fn reading_order_prepends_synthetic_home() {
        // Nav has no index.html (synthetic home from resolve_home). The home
        // page is prepended so index.html leads the reading order.
        let nav = NavTree(vec![NavNode::Page {
            title: "Guide".into(),
            url: "guide.html".into(),
        }]);
        let home = page("index.md", "index.html", "home");
        let order = reading_order(&nav, Some(&home));
        let urls: Vec<&str> = order.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls, ["index.html", "guide.html"]);
    }

    #[test]
    fn reading_order_keeps_real_index_first_without_duplicating() {
        // A docs-root index.md is already index.html in the nav; it must not be
        // duplicated by the synthetic-home prepend.
        let nav = NavTree(vec![
            NavNode::Page {
                title: "Welcome".into(),
                url: "index.html".into(),
            },
            NavNode::Page {
                title: "Guide".into(),
                url: "guide.html".into(),
            },
        ]);
        let order = reading_order(&nav, None);
        let urls: Vec<&str> = order.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls, ["index.html", "guide.html"]);
    }

    #[test]
    fn neighbours_reports_ends_and_middle() {
        let order = vec![
            link("H", "index.html"),
            link("A", "a.html"),
            link("B", "b.html"),
        ];
        let (p, n) = neighbours(&order, "index.html");
        assert!(p.is_none());
        assert_eq!(n.unwrap().url, "a.html");
        let (p, n) = neighbours(&order, "a.html");
        assert_eq!(p.unwrap().url, "index.html");
        assert_eq!(n.unwrap().url, "b.html");
        let (p, n) = neighbours(&order, "b.html");
        assert_eq!(p.unwrap().url, "a.html");
        assert!(n.is_none());
        let (p, n) = neighbours(&order, "missing.html");
        assert!(p.is_none() && n.is_none());
    }

    #[test]
    fn repo_root_agents_md_surfaced_as_nav_page() {
        let tmp = scratch("repo-agents");
        std::fs::write(tmp.join("AGENTS.md"), "# proj\n\nagent notes").unwrap();
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        let p = s
            .pages
            .iter()
            .find(|p| p.url == "AGENTS.html")
            .expect("AGENTS page added");
        assert_eq!(p.title, "AGENTS", "label is the fixed stem, not the H1");
        assert!(s.nav.0.iter().any(|n| matches!(
            n,
            NavNode::Page { url, title } if url == "AGENTS.html" && title == "AGENTS"
        )));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_agents_found_case_insensitively() {
        let tmp = scratch("repo-agents-case");
        std::fs::write(tmp.join("agents.md"), "lower body").unwrap();
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        assert!(s.pages.iter().any(|p| p.url == "AGENTS.html"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn both_surfaced_in_claude_then_agents_order() {
        let tmp = scratch("repo-both");
        std::fs::write(tmp.join("CLAUDE.md"), "claude body").unwrap();
        std::fs::write(tmp.join("AGENTS.md"), "agents body").unwrap();
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        let urls: Vec<&str> = s
            .nav
            .0
            .iter()
            .filter_map(|n| match n {
                NavNode::Page { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, vec!["CLAUDE.html", "AGENTS.html"]);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn identical_agents_deduped_to_claude_only() {
        let tmp = scratch("repo-dup");
        std::fs::write(tmp.join("CLAUDE.md"), "same body").unwrap();
        std::fs::write(tmp.join("AGENTS.md"), "same body").unwrap();
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        assert!(s.pages.iter().any(|p| p.url == "CLAUDE.html"));
        assert!(
            !s.pages.iter().any(|p| p.url == "AGENTS.html"),
            "identical AGENTS is deduped away"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn agents_surfaces_alone_when_claude_off_even_if_identical() {
        let tmp = scratch("repo-claude-off");
        std::fs::write(tmp.join("CLAUDE.md"), "same body").unwrap();
        std::fs::write(tmp.join("AGENTS.md"), "same body").unwrap();
        let cfg = SiteConfig {
            surface_claude_md: Some(false),
            ..cfg_named("S")
        };
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg, &tmp, &no_images(), false).unwrap();
        assert!(!s.pages.iter().any(|p| p.url == "CLAUDE.html"));
        assert!(
            s.pages.iter().any(|p| p.url == "AGENTS.html"),
            "dedup must not hide AGENTS when CLAUDE is toggled off"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn agents_toggle_off_hides_entry() {
        let tmp = scratch("repo-agents-off");
        std::fs::write(tmp.join("AGENTS.md"), "notes").unwrap();
        let cfg = SiteConfig {
            surface_agents_md: Some(false),
            ..cfg_named("S")
        };
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg, &tmp, &no_images(), false).unwrap();
        assert!(!s.pages.iter().any(|p| p.url == "AGENTS.html"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn claude_toggle_off_hides_entry() {
        let tmp = scratch("repo-claude-off-only");
        std::fs::write(tmp.join("CLAUDE.md"), "notes").unwrap();
        let cfg = SiteConfig {
            surface_claude_md: Some(false),
            ..cfg_named("S")
        };
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg, &tmp, &no_images(), false).unwrap();
        assert!(!s.pages.iter().any(|p| p.url == "CLAUDE.html"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn docs_tree_agents_is_not_double_added() {
        let tmp = scratch("repo-agents-dup");
        std::fs::write(tmp.join("AGENTS.md"), "repo root agents").unwrap();
        let mut s = site(vec![page("AGENTS.md", "AGENTS.html", "docs-tree agents")]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), false).unwrap();
        let agents: Vec<_> = s.pages.iter().filter(|p| p.url == "AGENTS.html").collect();
        assert_eq!(agents.len(), 1, "no duplicate AGENTS.html");
        assert_eq!(agents[0].html, "docs-tree agents", "docs-tree page kept");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn agents_not_surfaced_when_docs_is_the_repo_root() {
        let tmp = scratch("repo-agents-flat");
        std::fs::write(tmp.join("AGENTS.md"), "notes").unwrap();
        let cfg = SiteConfig {
            docs_dir: Some(".".to_string()),
            ..cfg_named("S")
        };
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg, &tmp, &no_images(), false).unwrap();
        assert!(!s.pages.iter().any(|p| p.url == "AGENTS.html"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_readme_home_is_editable_under_edit() {
        let tmp = scratch("repo-readme-edit");
        std::fs::write(tmp.join("README.md"), "# Project\n\nintro\n").unwrap();
        let s = site(vec![page("guide.md", "guide.html", "g")]);
        let home = resolve_home(&s, &cfg_named("S"), &tmp, &no_images(), true)
            .unwrap()
            .unwrap();
        let es = home.edit_source.as_ref().expect("editable under edit");
        assert_eq!(es.path, tmp.join("README.md"));
        assert_eq!(es.source, "# Project\n\nintro\n");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_readme_home_is_readonly_without_edit() {
        let tmp = scratch("repo-readme-readonly");
        std::fs::write(tmp.join("README.md"), "# Project\n").unwrap();
        let s = site(vec![page("guide.md", "guide.html", "g")]);
        let home = resolve_home(&s, &cfg_named("S"), &tmp, &no_images(), false)
            .unwrap()
            .unwrap();
        assert!(
            home.edit_source.is_none(),
            "build/false path carries no editor"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn surfaced_claude_agents_are_editable_under_edit() {
        let tmp = scratch("repo-claude-agents-edit");
        std::fs::write(tmp.join("CLAUDE.md"), "# C\n\nc\n").unwrap();
        std::fs::write(tmp.join("AGENTS.md"), "# A\n\na\n").unwrap();
        let mut s = site(vec![]);
        surface_repo_agent_files(&mut s, &cfg_named("S"), &tmp, &no_images(), true).unwrap();
        let claude = s.pages.iter().find(|p| p.url == "CLAUDE.html").unwrap();
        let agents = s.pages.iter().find(|p| p.url == "AGENTS.html").unwrap();
        assert_eq!(
            claude.edit_source.as_ref().unwrap().path,
            tmp.join("CLAUDE.md")
        );
        assert_eq!(
            agents.edit_source.as_ref().unwrap().path,
            tmp.join("AGENTS.md")
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn nav_section_on_active_path_renders_open_details() {
        let nav = NavTree(vec![
            NavNode::Section {
                title: "Guides".into(),
                children: vec![NavNode::Page {
                    title: "Install".into(),
                    url: "guides/install.html".into(),
                }],
            },
            NavNode::Section {
                title: "Reference".into(),
                children: vec![NavNode::Page {
                    title: "API".into(),
                    url: "reference/api.html".into(),
                }],
            },
        ]);
        let html = nav_to_html(&nav, "", "guides/install.html", false);
        // Active section is open; the sibling is a closed <details>.
        assert!(
            html.contains(r#"<li class="section"><details open><summary>Guides</summary>"#),
            "active section not open: {html}"
        );
        assert!(
            html.contains(r#"<li class="section"><details><summary>Reference</summary>"#),
            "inactive section not closed: {html}"
        );
    }

    #[test]
    fn nav_expand_all_opens_every_section() {
        let nav = NavTree(vec![NavNode::Section {
            title: "Reference".into(),
            children: vec![NavNode::Page {
                title: "API".into(),
                url: "reference/api.html".into(),
            }],
        }]);
        // current_url matches nothing in the tree, but expand_all forces open.
        let html = nav_to_html(&nav, "", "index.html", true);
        assert!(
            html.contains(r#"<details open><summary>Reference</summary>"#),
            "expand_all did not open section: {html}"
        );
    }

    #[test]
    fn nav_section_contains_url_is_recursive() {
        let children = vec![NavNode::Section {
            title: "Advanced".into(),
            children: vec![NavNode::Page {
                title: "Config".into(),
                url: "guides/advanced/config.html".into(),
            }],
        }];
        assert!(section_contains_url(
            &children,
            "guides/advanced/config.html"
        ));
        assert!(!section_contains_url(&children, "nope.html"));
    }

    #[cfg(unix)]
    #[test]
    fn a_root_file_symlinked_outside_the_repo_is_not_found() {
        let base = std::env::temp_dir().join(format!("cmp-rootmd-{}", std::process::id()));
        let (repo, outside) = (base.join("repo"), base.join("outside"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# a\n").unwrap();
        std::fs::write(outside.join("private.md"), "# p\n").unwrap();
        std::os::unix::fs::symlink(repo.join("AGENTS.md"), repo.join("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink(outside.join("private.md"), repo.join("README.md")).unwrap();
        assert!(
            find_repo_root_md(&repo, "claude", &no_images()).is_some(),
            "an in-repo link counts"
        );
        assert!(
            find_repo_root_md(&repo, "readme", &no_images()).is_none(),
            "an escaping link does not"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
