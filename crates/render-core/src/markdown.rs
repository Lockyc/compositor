use crate::wikilink::{relative_url, WikiIndex, WikiResolution, WikiTarget};
use anyhow::{anyhow, Result};
use comrak::adapters::{HeadingAdapter, HeadingMeta};
use comrak::nodes::{AstNode, NodeLink, NodeValue, NodeWikiLink, Sourcepos};
use comrak::plugins::syntect::SyntectAdapter;
use comrak::{format_html_with_plugins, parse_document, Anchorizer, Arena, Options, Plugins};
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug)]
pub struct Rendered {
    pub html: String,
    pub first_h1: Option<String>,
    pub toc: Vec<TocEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TocEntry {
    pub level: u8,
    pub id: String,
    pub text: String,
}

/// Whether an unresolvable internal link is a hard error (`build`) or is
/// tolerated and left as an honest broken link (`serve`, which must never
/// halt an unattended rebuild).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkPolicy {
    Strict,
    Lenient,
}

pub fn comrak_options<'c>() -> Options<'c> {
    let mut o = Options::default();
    o.extension.table = true;
    o.extension.tasklist = true;
    o.extension.strikethrough = true;
    o.extension.autolink = true;
    // Heading anchors. Every render path installs `HeadingIds`, which owns the
    // emitted ids, so comrak's own header_ids pass never runs there; it stays on
    // so a bare `format_html` with these options still anchors its headings.
    o.extension.header_ids = Some(String::new());
    o.extension.wikilinks_title_after_pipe = true;
    // Emit raw HTML (the admonition preprocessor injects <div>/<details>
    // wrappers). Also lets author-written HTML pass through, matching MkDocs/
    // python-markdown. Content is author-trusted, so untrusted-HTML XSS is out
    // of scope.
    o.render.unsafe_ = true;
    o
}

/// Parse just enough to return the first H1's text — used by `build_site` pass 1
/// to resolve a page's title before the full render pass.
pub fn first_h1(body: &str) -> Option<String> {
    let arena = Arena::new();
    let options = comrak_options();
    let root = parse_document(&arena, body, &options);
    take_explicit_ids(root);
    find_first_h1(root)
}

pub fn render_markdown(
    body: &str,
    page_dir: &Path,
    known_urls: &HashSet<String>,
    wiki: &WikiIndex,
    policy: LinkPolicy,
    images: &dyn ImageResolver,
) -> Result<Rendered> {
    let preprocessed = crate::admonitions::preprocess_admonitions(body);
    render_inner(
        &preprocessed,
        page_dir,
        known_urls,
        wiki,
        policy,
        images,
        false,
    )
}

/// Edit-mode sibling of [`render_markdown`], used only by `serve`'s (future)
/// inline-editing path: same rendering, plus comrak `sourcepos` attributes on
/// every emitted block and the admonition preprocessor's per-output-line map
/// back to `body`'s source lines (`None` for a synthesized admonition-wrapper
/// line — see `preprocess_admonitions_mapped`).
pub fn render_markdown_editable(
    body: &str,
    page_dir: &Path,
    known_urls: &HashSet<String>,
    wiki: &WikiIndex,
    policy: LinkPolicy,
    images: &dyn ImageResolver,
) -> Result<(Rendered, Vec<Option<usize>>)> {
    let (preprocessed, line_map) = crate::admonitions::preprocess_admonitions_mapped(body);
    let rendered = render_inner(
        &preprocessed,
        page_dir,
        known_urls,
        wiki,
        policy,
        images,
        true,
    )?;
    Ok((rendered, line_map))
}

/// Shared render body for [`render_markdown`] and [`render_markdown_editable`]:
/// `preprocessed` is the already-admonition-expanded source; `sourcepos`
/// toggles comrak's `data-sourcepos` output (edit mode only — `build` output
/// must stay clean of it).
fn render_inner(
    preprocessed: &str,
    page_dir: &Path,
    known_urls: &HashSet<String>,
    wiki: &WikiIndex,
    policy: LinkPolicy,
    images: &dyn ImageResolver,
    sourcepos: bool,
) -> Result<Rendered> {
    let arena = Arena::new();
    let mut options = comrak_options();
    options.render.sourcepos = sourcepos;
    let root = parse_document(&arena, preprocessed, &options);

    let explicit_ids = take_explicit_ids(root);
    let first_h1 = find_first_h1(root);

    // First pass (read-only w.r.t. tree shape): rewrite md-link urls in place and
    // plan each wikilink's replacement. We defer tree surgery (detach/append) to a
    // second pass so we never mutate structure while iterating descendants.
    let mut wl_actions: Vec<(&AstNode, WikiAction)> = Vec::new();
    // Edit mode only: the Markdown each rewritten link was written as, for the
    // editor to write back (see `wikilink_marker`).
    let mut markers: Vec<(&AstNode, String)> = Vec::new();
    for node in root.descendants() {
        enum Kind {
            Link(Option<String>),
            Image(Option<String>),
            Html(Option<String>),
            Wiki(WikiAction),
            None,
        }
        let kind = {
            let data = node.data.borrow();
            match &data.value {
                NodeValue::Link(link) => {
                    Kind::Link(rewrite_link(&link.url, page_dir, known_urls, policy)?)
                }
                NodeValue::Image(img) => Kind::Image(resolve_image(&img.url, page_dir, images)?),
                // Author-written raw HTML (`o.render.unsafe_`) reaches the output
                // untouched by comrak, so an `<img src="…">` an author uses in place
                // of `![](…)` — commonly to set width= — bypasses image resolution
                // entirely. Route its relative `src` urls through the same resolver.
                NodeValue::HtmlBlock(b) => {
                    Kind::Html(rewrite_html_assets(&b.literal, page_dir, images)?)
                }
                NodeValue::HtmlInline(h) => Kind::Html(rewrite_html_assets(h, page_dir, images)?),
                NodeValue::WikiLink(wl) => Kind::Wiki(plan_wikilink(
                    &wl.url,
                    &text_of(node),
                    page_dir,
                    wiki,
                    policy,
                )?),
                _ => Kind::None,
            }
        };
        match kind {
            Kind::Link(Some(new_url)) => {
                let mut data = node.data.borrow_mut();
                if let NodeValue::Link(ref mut link) = data.value {
                    if sourcepos {
                        markers.push((
                            node,
                            format!(
                                r#"<span data-md-href="{}"></span>"#,
                                crate::admonitions::html_escape(&link.url)
                            ),
                        ));
                    }
                    link.url = new_url;
                }
            }
            Kind::Image(Some(new_url)) => {
                let mut data = node.data.borrow_mut();
                if let NodeValue::Image(ref mut img) = data.value {
                    img.url = new_url;
                }
            }
            Kind::Html(Some(new_html)) => {
                let mut data = node.data.borrow_mut();
                match data.value {
                    NodeValue::HtmlBlock(ref mut b) => b.literal = new_html,
                    NodeValue::HtmlInline(ref mut h) => *h = new_html,
                    _ => {}
                }
            }
            Kind::Wiki(action) => {
                if sourcepos {
                    let rendered = match &action {
                        WikiAction::Link { text, .. } | WikiAction::Dead { text } => text,
                    };
                    markers.push((node, wikilink_marker(node, rendered)));
                }
                wl_actions.push((node, action))
            }
            _ => {}
        }
    }
    // Second pass: apply wikilink tree surgery using the arena for new text nodes.
    for (node, action) in wl_actions {
        apply_wikilink(node, action, &arena);
    }

    // Ids are assigned after wikilink surgery: a heading's auto id is the slug
    // of its *rendered* text, which is what comrak itself would anchorize.
    let headings = assign_heading_ids(root, explicit_ids);
    let toc = headings
        .iter()
        .filter(|h| h.level == 2 || h.level == 3)
        .cloned()
        .collect();
    let heading_ids = HeadingIds::new(headings.into_iter().map(|h| h.id).collect());

    // After ids and titles are read from the tree, so the markers never reach them.
    for (node, marker) in markers {
        node.prepend(arena.alloc(NodeValue::HtmlInline(marker).into()));
    }

    let adapter = SyntectAdapter::new(Some("InspiredGitHub"));
    let mut plugins = Plugins::default();
    plugins.render.codefence_syntax_highlighter = Some(&adapter);
    plugins.render.heading_adapter = Some(&heading_ids);

    let mut out = Vec::new();
    format_html_with_plugins(root, &options, &mut out, &plugins)
        .expect("comrak html formatting is infallible for in-memory writer");
    Ok(Rendered {
        html: String::from_utf8(out).expect("comrak emits valid utf-8"),
        first_h1,
        toc,
    })
}

fn rewrite_link(
    url: &str,
    page_dir: &Path,
    known: &HashSet<String>,
    policy: LinkPolicy,
) -> Result<Option<String>> {
    // Skip external (any scheme, or protocol-relative) and anchor links.
    if url.starts_with("mailto:")
        || url.starts_with('#')
        || url.contains("://")
        || url.starts_with("//")
    {
        return Ok(None);
    }
    let (path_part, suffix, decoded) = split_url(url);
    // Only a page link: `checksums.md5` or `report.mdx` is an asset, not a page.
    if !path_part.ends_with(".md") {
        return Ok(None);
    }
    // Resolve relative to the page's directory, normalizing `..`/`.`, purely
    // to validate the link against the known (site-root-relative) urls.
    let joined = page_dir.join(decoded);
    let normalized = normalize(&joined);
    let resolved_target = md_ext_to_html(&normalized.to_string_lossy());
    // The emitted href stays relative to the page (only the extension
    // changes) — we don't want to rewrite "tar.md" into "cli/tar.html".
    let new_path = md_ext_to_html(path_part);
    if !known.contains(&resolved_target) {
        match policy {
            LinkPolicy::Strict => {
                return Err(anyhow!(
                    "unresolvable internal link: {url} (from {})",
                    page_dir.display()
                ));
            }
            // Lenient: emit the rewritten (dead) href so the rebuild never
            // aborts, and say which link in the log.
            LinkPolicy::Lenient => {
                eprintln!(
                    "warning: unresolvable internal link: {url} (from {})",
                    page_dir.display()
                );
            }
        }
    }
    Ok(Some(format!("{new_path}{suffix}")))
}

/// A relative url as `(path, suffix, decoded path)`: the suffix is everything from
/// the first `#` or `?`, re-attached verbatim to whatever url is emitted, and the
/// decoded path is the filesystem-relative lookup key. A Markdown author must
/// percent-encode a filename with a space (or other reserved character) for the
/// url to parse at all; a path that isn't valid percent-encoded UTF-8 is used
/// as-is rather than failing resolution over an encoding quirk.
fn split_url(url: &str) -> (&str, &str, String) {
    let cut = url.find(['#', '?']).unwrap_or(url.len());
    let (path, suffix) = url.split_at(cut);
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| path.to_string());
    (path, suffix, decoded)
}

/// What to do with one image url.
#[derive(Debug)]
pub enum ImageResolution {
    /// Leave the url exactly as the author wrote it.
    Keep,
    /// Replace the url with this one.
    Rewrite(String),
}

/// Resolves a page's relative image urls against whatever asset base that page
/// is rendered from — the docs tree for a normal page, the repo root for the
/// README/CLAUDE pages compositor surfaces from outside it (see compositor's
/// `root_assets`).
///
/// The traversal filters external / anchor / root-relative urls out before
/// calling this, so an implementation only ever sees a genuinely relative url.
///
/// Each implementation owns its own strictness: returning `Err` is how an
/// unresolvable image fails a strict `build`. That is deliberate — a repo-root
/// page renders its *links* leniently while still resolving its *images*
/// strictly, so one shared policy argument could not express both.
pub trait ImageResolver {
    fn resolve(&self, url: &str, page_dir: &Path) -> Result<ImageResolution>;

    /// Whether `abs`, a file from outside the docs tree, is gitignored and so never
    /// published. The repo-root resolver asks the build's `Excluder`; a resolver over
    /// the docs tree alone has no such files.
    fn gitignored(&self, _abs: &Path) -> bool {
        false
    }
}

/// Validates a docs page's images against the asset set `build_site` collected
/// while walking the docs tree.
///
/// Resolution is validate-only: a docs asset is already mirrored into the output
/// by compositor's `copy_assets`, so the url the author wrote already resolves
/// and is kept as-is.
pub struct DocsAssets {
    /// Docs-dir-relative, `/`-separated.
    assets: HashSet<String>,
    policy: LinkPolicy,
}

impl DocsAssets {
    pub fn new(assets: HashSet<String>, policy: LinkPolicy) -> DocsAssets {
        DocsAssets { assets, policy }
    }
}

impl ImageResolver for DocsAssets {
    fn resolve(&self, url: &str, page_dir: &Path) -> Result<ImageResolution> {
        let key = normalize(&page_dir.join(url))
            .to_string_lossy()
            .replace('\\', "/");
        if self.assets.contains(&key) {
            return Ok(ImageResolution::Keep);
        }
        match self.policy {
            LinkPolicy::Strict => Err(anyhow!(
                "unresolvable image: {url} (from {})",
                page_dir.display()
            )),
            // Lenient: emit the dead src rather than abort an unattended
            // rebuild, and say which image in the log.
            LinkPolicy::Lenient => {
                eprintln!(
                    "warning: unresolvable image: {url} (from {})",
                    page_dir.display()
                );
                Ok(ImageResolution::Keep)
            }
        }
    }
}

/// Urls the resolver never sees: absolute, protocol-relative, `data:`, anchors,
/// site-root-relative, and empty. These are not compositor's to resolve.
fn is_external_image_url(url: &str) -> bool {
    url.is_empty()
        || url.starts_with('#')
        || url.starts_with('/')
        || url.starts_with("data:")
        || url.contains("://")
}

fn resolve_image(url: &str, page_dir: &Path, images: &dyn ImageResolver) -> Result<Option<String>> {
    if is_external_image_url(url) {
        return Ok(None);
    }
    let (_, suffix, decoded) = split_url(url);
    match images.resolve(&decoded, page_dir)? {
        ImageResolution::Keep => Ok(None),
        ImageResolution::Rewrite(u) => Ok(Some(format!("{u}{suffix}"))),
    }
}

/// Resolve relative asset urls inside an author-written raw-HTML fragment,
/// routing each `src="…"` through the same [`ImageResolver`] the Markdown image
/// path uses so an `<img src="…">` (or `<video>`/`<source src>`) gets identical
/// resolve-and-copy treatment. Returns the rewritten fragment when any url
/// changed, else `None`.
///
/// Deliberately narrow for now — quoted `src` only. `srcset` (and the `<source
/// srcset>` dark/light `<picture>` idiom) is deferred: the `<img src>` fallback
/// resolves here, so such a `<picture>` still renders its default variant; add
/// srcset parsing when a repo needs the responsive variant served. Unquoted
/// values and HTML-entity-escaped urls are likewise left as-authored.
fn rewrite_html_assets(
    html: &str,
    page_dir: &Path,
    images: &dyn ImageResolver,
) -> Result<Option<String>> {
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    let mut changed = false;
    while let Some(attr) = next_src_attr(&html[cursor..]) {
        // `attr` offsets are relative to the un-consumed tail; the value span
        // excludes the surrounding quotes.
        let value_start = cursor + attr.value_start;
        let value_end = cursor + attr.value_end;
        out.push_str(&html[cursor..value_start]);
        let raw = &html[value_start..value_end];
        match resolve_image(raw, page_dir, images)? {
            Some(new) => {
                out.push_str(&new);
                changed = true;
            }
            None => out.push_str(raw),
        }
        out.push_str(&html[value_end..value_end + 1]); // closing quote
        cursor = value_end + 1;
    }
    if !changed {
        return Ok(None);
    }
    out.push_str(&html[cursor..]);
    Ok(Some(out))
}

/// The value span of the next `src="…"` / `src='…'` attribute in `s`, byte
/// offsets into `s` bounding the value between (but excluding) its quotes.
struct SrcAttr {
    value_start: usize,
    value_end: usize,
}

/// Find the next `src` attribute with a quoted value. Matches `src` only as a
/// whole attribute name — preceded by ASCII whitespace (so `data-src` is
/// skipped) and not itself the prefix of a longer name like `srcset`/`srcdoc`
/// (the byte after `src` must be `=` or whitespace).
fn next_src_attr(s: &str) -> Option<SrcAttr> {
    let b = s.as_bytes();
    let mut i = 0;
    while i + 3 <= b.len() {
        let name_ok = (i == 0 || b[i - 1].is_ascii_whitespace())
            && b[i..].len() >= 3
            && b[i..i + 3].eq_ignore_ascii_case(b"src")
            && matches!(b.get(i + 3), Some(c) if *c == b'=' || c.is_ascii_whitespace());
        if name_ok {
            // name end -> optional ws -> '=' -> optional ws -> quote.
            let mut j = i + 3;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b'=') {
                j += 1;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if let Some(&q) = b.get(j) {
                    if q == b'"' || q == b'\'' {
                        let value_start = j + 1;
                        if let Some(rel) = s[value_start..].find(q as char) {
                            return Some(SrcAttr {
                                value_start,
                                value_end: value_start + rel,
                            });
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// The planned replacement for one `[[wikilink]]` node.
enum WikiAction {
    /// Resolved (or the lenient pick of an ambiguous set): become a plain `<a>`.
    Link { href: String, text: String },
    /// Unresolved under the lenient policy: stay a `WikiLink` with an empty url so
    /// the formatter emits `<a href="" data-wikilink="true">…</a>` (the CSS hook).
    Dead { text: String },
}

/// Decide what a wikilink becomes, or error under the strict policy.
fn plan_wikilink(
    raw_url: &str,
    label: &str,
    page_dir: &Path,
    wiki: &WikiIndex,
    policy: LinkPolicy,
) -> Result<WikiAction> {
    // comrak's `clean_url` (applied to a parsed wikilink's url) trims, unescapes
    // HTML entities, and un-backslash-escapes — it does NOT percent-encode. So
    // `raw_url` is already the plain typed name (spaces intact); no decode step
    // is needed, and running one would corrupt a name containing a literal
    // `%xx` sequence.
    let (name, frag) = match raw_url.split_once('#') {
        Some((n, f)) => (n, Some(f)),
        None => (raw_url, None),
    };
    // Bare `[[name]]` when comrak's default label equals the typed url; a piped
    // `[[name|label]]` differs, so the author's label is used verbatim.
    let bare = label == raw_url;

    let make = |t: &WikiTarget| -> WikiAction {
        let mut href = crate::nav::url_href(&relative_url(page_dir, &t.url));
        if let Some(f) = frag {
            href.push('#');
            href.push_str(f);
        }
        let text = if bare {
            t.title.clone()
        } else {
            label.to_string()
        };
        WikiAction::Link { href, text }
    };

    match wiki.resolve(name) {
        WikiResolution::Resolved(t) => Ok(make(&t)),
        WikiResolution::Ambiguous(cands) => match policy {
            LinkPolicy::Strict => Err(anyhow!(
                "ambiguous wikilink: [[{name}]] matches {} (from {})",
                cands
                    .iter()
                    .map(|c| c.url.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                page_dir.display()
            )),
            LinkPolicy::Lenient => {
                eprintln!(
                    "warning: ambiguous wikilink: [[{name}]] resolved to {} of {} (from {})",
                    cands[0].url,
                    cands.len(),
                    page_dir.display()
                );
                Ok(make(&cands[0]))
            }
        },
        WikiResolution::Unresolved => match policy {
            LinkPolicy::Strict => Err(anyhow!(
                "unresolvable wikilink: [[{name}]] (from {})",
                page_dir.display()
            )),
            LinkPolicy::Lenient => {
                eprintln!(
                    "warning: unresolvable wikilink: [[{name}]] (from {})",
                    page_dir.display()
                );
                Ok(WikiAction::Dead {
                    text: if bare {
                        name.to_string()
                    } else {
                        label.to_string()
                    },
                })
            }
        },
    }
}

/// The edit-mode marker a rendered link carries as its first child: an empty
/// `<span>` holding the Markdown the link was written as, which the rendered
/// `<a>` no longer shows (a `.md` link's href is rewritten to `.html`; a
/// `[[wikilink]]` becomes a plain link). `editor.js` writes that source back
/// for an unchanged link instead of serializing the rendered one. For a
/// wikilink, `data-md-text` is the text it rendered with, so the editor can
/// tell when the link text itself was edited.
fn wikilink_marker<'a>(node: &'a AstNode<'a>, rendered: &str) -> String {
    let NodeValue::WikiLink(wl) = &node.data.borrow().value else {
        return String::new();
    };
    let label = text_of(node);
    let source = if label == wl.url {
        format!("[[{}]]", wl.url)
    } else {
        format!("[[{}|{label}]]", wl.url)
    };
    format!(
        r#"<span data-md-wikilink="{}" data-md-target="{}" data-md-text="{}"></span>"#,
        crate::admonitions::html_escape(&source),
        crate::admonitions::html_escape(&wl.url),
        crate::admonitions::html_escape(rendered),
    )
}

/// Apply a planned wikilink action: replace the node's children with a single
/// text node and swap its value to a plain `Link` (resolved) or leave it a
/// `WikiLink` with an empty url (dead).
fn apply_wikilink<'a>(node: &'a AstNode<'a>, action: WikiAction, arena: &'a Arena<AstNode<'a>>) {
    for child in node.children() {
        child.detach();
    }
    let (value, text) = match action {
        WikiAction::Link { href, text } => (
            NodeValue::Link(NodeLink {
                url: href,
                title: String::new(),
            }),
            text,
        ),
        WikiAction::Dead { text } => (
            NodeValue::WikiLink(NodeWikiLink { url: String::new() }),
            text,
        ),
    };
    node.data.borrow_mut().value = value;
    node.append(arena.alloc(NodeValue::Text(text).into()));
}

/// Swap a *trailing* `.md` for `.html`, leaving any earlier `.md` substring
/// intact — mirroring `site::url_for`'s `strip_suffix(".md")`. An
/// all-occurrences replace would corrupt a path like `notes.md.md`.
fn md_ext_to_html(path: &str) -> String {
    match path.strip_suffix(".md") {
        Some(stem) => format!("{stem}.html"),
        None => path.to_string(),
    }
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        use std::path::Component::*;
        match c {
            ParentDir => {
                out.pop();
            }
            CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn find_first_h1<'a>(node: &'a AstNode<'a>) -> Option<String> {
    for child in node.descendants() {
        if let NodeValue::Heading(h) = &child.data.borrow().value {
            if h.level == 1 {
                return Some(text_of(child));
            }
        }
    }
    None
}

/// Characters an explicit `{#id}` may use. A subset of what MkDocs attr_list
/// accepts, chosen so the id needs no escaping in an HTML attribute or a url
/// fragment; a block with any other character is not an id block and stays
/// literal heading text.
fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')
}

/// Split a trailing MkDocs attr_list id block — `{#id}`, `{ #id }`, `{: #id }`
/// — off heading text. Returns the byte length of the text that remains
/// (trailing whitespace before the block excluded) and the id.
fn split_explicit_id(text: &str) -> Option<(usize, &str)> {
    let inner = text.trim_end().strip_suffix('}')?;
    let open = inner.rfind('{')?;
    let body = inner[open + 1..].trim();
    let body = body.strip_prefix(':').map_or(body, str::trim_start);
    let id = body.strip_prefix('#')?;
    if id.is_empty() || !id.chars().all(is_id_char) {
        return None;
    }
    Some((text[..open].trim_end().len(), id))
}

/// Strip each heading's trailing `{#id}` block from its text, returning the
/// explicit id per heading in document order (`None` where it has none). The
/// block is matched across the heading's trailing run of text nodes, since
/// comrak may split one run of literal text into several.
fn take_explicit_ids<'a>(root: &'a AstNode<'a>) -> Vec<Option<String>> {
    let mut ids = Vec::new();
    for node in root.descendants() {
        if !matches!(node.data.borrow().value, NodeValue::Heading(_)) {
            continue;
        }
        let mut tail: Vec<&AstNode> = Vec::new();
        let mut child = node.last_child();
        while let Some(c) = child {
            if !matches!(c.data.borrow().value, NodeValue::Text(_)) {
                break;
            }
            tail.push(c);
            child = c.previous_sibling();
        }
        tail.reverse();
        let joined: String = tail
            .iter()
            .map(|c| match &c.data.borrow().value {
                NodeValue::Text(t) => t.clone(),
                _ => String::new(),
            })
            .collect();
        let Some((keep, id)) = split_explicit_id(&joined) else {
            ids.push(None);
            continue;
        };
        ids.push(Some(id.to_string()));
        // Truncate the text run to its first `keep` bytes, dropping emptied nodes.
        let mut offset = 0;
        for c in tail {
            let mut data = c.data.borrow_mut();
            let NodeValue::Text(ref mut t) = data.value else {
                continue;
            };
            let end = offset + t.len();
            if end <= keep {
                offset = end;
                continue;
            }
            if offset >= keep {
                drop(data);
                c.detach();
            } else {
                t.truncate(keep - offset);
                offset = keep;
            }
        }
    }
    ids
}

/// Give every heading its id, in document order. An explicit `{#id}` is used
/// verbatim — a duplicate explicit id is emitted as written, as MkDocs does.
/// Auto ids are comrak's slug of the heading text, deduplicated with comrak's
/// `-1`, `-2` suffixing against every id already taken, explicit ones
/// included (all explicit ids are reserved up front, so an auto id never
/// claims one that appears later on the page). With no explicit ids this is
/// exactly comrak's own `header_ids` assignment.
fn assign_heading_ids<'a>(root: &'a AstNode<'a>, explicit: Vec<Option<String>>) -> Vec<TocEntry> {
    let mut used: HashSet<String> = explicit.iter().flatten().cloned().collect();
    let mut explicit = explicit.into_iter();
    let mut out = Vec::new();
    for node in root.descendants() {
        let level = match &node.data.borrow().value {
            NodeValue::Heading(h) => h.level,
            _ => continue,
        };
        let id = match explicit.next().flatten() {
            Some(id) => id,
            None => {
                let slug = Anchorizer::new().anchorize(heading_slug_text(node));
                let mut id = slug.clone();
                let mut n = 0;
                while used.contains(&id) {
                    n += 1;
                    id = format!("{slug}-{n}");
                }
                used.insert(id.clone());
                id
            }
        };
        out.push(TocEntry {
            level,
            id,
            text: text_of(node),
        });
    }
    out
}

/// The text comrak anchorizes for a heading (its `collect_text`): literal and
/// code text, with line breaks as spaces.
fn heading_slug_text<'a>(node: &'a AstNode<'a>) -> String {
    let mut s = String::new();
    for d in node.descendants() {
        match &d.data.borrow().value {
            NodeValue::Text(t) => s.push_str(t),
            NodeValue::Code(code) => s.push_str(&code.literal),
            NodeValue::LineBreak | NodeValue::SoftBreak => s.push(' '),
            _ => {}
        }
    }
    s
}

/// Emits each heading's open tag and anchor with the id `assign_heading_ids`
/// gave it, byte-for-byte in comrak's own `header_ids` shape. comrak calls
/// `enter` once per heading in document order — the order the ids were
/// assigned in — so the ids are handed out from a queue.
struct HeadingIds(Mutex<std::vec::IntoIter<String>>);

impl HeadingIds {
    fn new(ids: Vec<String>) -> HeadingIds {
        HeadingIds(Mutex::new(ids.into_iter()))
    }
}

impl HeadingAdapter for HeadingIds {
    fn enter(
        &self,
        output: &mut dyn Write,
        heading: &HeadingMeta,
        sourcepos: Option<Sourcepos>,
    ) -> io::Result<()> {
        write!(output, "<h{}", heading.level)?;
        if let Some(sp) = sourcepos.filter(|sp| sp.start.line > 0) {
            write!(output, " data-sourcepos=\"{sp}\"")?;
        }
        let id = self
            .0
            .lock()
            .ok()
            .and_then(|mut ids| ids.next())
            .unwrap_or_default();
        write!(
            output,
            "><a href=\"#{id}\" aria-hidden=\"true\" class=\"anchor\" id=\"{id}\"></a>"
        )
    }

    fn exit(&self, output: &mut dyn Write, heading: &HeadingMeta) -> io::Result<()> {
        writeln!(output, "</h{}>", heading.level)
    }
}

fn text_of<'a>(node: &'a AstNode<'a>) -> String {
    let mut s = String::new();
    for d in node.descendants() {
        match &d.data.borrow().value {
            NodeValue::Text(t) => s.push_str(t),
            NodeValue::Code(code) => s.push_str(&code.literal),
            _ => {}
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wikilink::WikiIndex;
    use std::path::PathBuf;

    fn wiki_fixture() -> WikiIndex {
        let mut w = WikiIndex::new();
        w.add_page(
            "guide/getting-started.html",
            "Getting Started",
            &PathBuf::from("guide/getting-started.md"),
            "getting-started",
            &[],
        );
        w
    }

    #[test]
    fn links_that_only_contain_md_are_not_page_links() {
        for md in [
            "[sums](checksums.md5)",
            "[r](report.mdx)",
            "[f](ftp://host/x.md)",
            "[c](//cdn/x.md)",
        ] {
            let r = render_markdown(
                md,
                Path::new(""),
                &HashSet::new(),
                &WikiIndex::new(),
                LinkPolicy::Strict,
                &no_images(),
            );
            assert!(r.is_ok(), "{md}: {:?}", r.err());
        }
        let err = render_markdown(
            "[g](gone.md)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        );
        assert!(err.is_err(), "a real page link still has to resolve");
    }

    #[test]
    fn percent_encoded_page_link_resolves_and_keeps_its_suffix() {
        let known: HashSet<String> = ["guide/my page.html".to_string()].into();
        let r = render_markdown(
            "[a](my%20page.md) [b](my%20page.md?v=1#top)",
            Path::new("guide"),
            &known,
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .expect("a %20 link to a real page resolves under strict");
        assert!(r.html.contains("href=\"my%20page.html\""), "{}", r.html);
        assert!(
            r.html.contains("href=\"my%20page.html?v=1#top\""),
            "{}",
            r.html
        );
    }

    #[test]
    fn renders_gfm_table() {
        let r = render_markdown(
            "| a | b |\n|---|---|\n| 1 | 2 |",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(r.html.contains("<table>"));
    }

    #[test]
    fn highlights_fenced_code() {
        let r = render_markdown(
            "```rust\nfn main() {}\n```",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        // syntect emits inline styles on a <pre>/<code> span structure
        assert!(r.html.contains("style=\"") && r.html.contains("main"));
    }

    #[test]
    fn extracts_first_h1() {
        let r = render_markdown(
            "# Title Here\n\nbody",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert_eq!(r.first_h1.as_deref(), Some("Title Here"));
    }

    #[test]
    fn no_h1_is_none() {
        let r = render_markdown(
            "## Sub only\n\nbody",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(r.first_h1.is_none());
    }

    #[test]
    fn extracts_first_h1_with_inline_code() {
        let r = render_markdown(
            "# Prettier `just` recipe list (`x.sh`)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert_eq!(
            r.first_h1,
            Some("Prettier just recipe list (x.sh)".to_string())
        );
    }

    #[test]
    fn toc_collects_h2_and_h3_only() {
        let r = render_markdown(
            "# Title\n\n## Alpha\n\ntext\n\n### Beta\n\n#### Deep\n\ntext",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        let levels: Vec<u8> = r.toc.iter().map(|t| t.level).collect();
        let texts: Vec<&str> = r.toc.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(levels, vec![2, 3]); // h1 and h4 excluded
        assert_eq!(texts, vec!["Alpha", "Beta"]);
    }

    #[test]
    fn toc_ids_match_emitted_heading_anchors() {
        let r = render_markdown(
            "## Getting Started\n\ntext",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        let id = &r.toc[0].id;
        assert_eq!(id, "getting-started");
        // The id must resolve to an anchor comrak actually emitted in the HTML.
        assert!(
            r.html.contains(&format!("id=\"{id}\"")),
            "emitted html missing id={id}: {}",
            r.html
        );
    }

    #[test]
    fn toc_dedup_numbering_tracks_comrak() {
        // Two identical headings: comrak suffixes the second id (`-1`). The TOC
        // must use the same suffixing, which requires deduplicating every heading
        // in document order against one shared set of taken ids.
        let r = render_markdown(
            "## Dup\n\n## Dup\n\ntext",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        let ids: Vec<&str> = r.toc.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["dup", "dup-1"]);
        assert!(r.html.contains("id=\"dup\"") && r.html.contains("id=\"dup-1\""));
    }

    #[test]
    fn toc_empty_when_no_subheadings() {
        let r = render_markdown(
            "# Only H1\n\nbody with no sub-headings",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(r.toc.is_empty());
    }

    fn render(md: &str) -> Rendered {
        render_markdown(
            md,
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap()
    }

    /// comrak's own rendering of `md` with its built-in `header_ids` — the
    /// reference output the heading adapter must reproduce byte-for-byte.
    fn comrak_reference(md: &str, sourcepos: bool) -> String {
        let arena = Arena::new();
        let mut options = comrak_options();
        options.render.sourcepos = sourcepos;
        let root = parse_document(&arena, md, &options);
        let adapter = SyntectAdapter::new(Some("InspiredGitHub"));
        let mut plugins = Plugins::default();
        plugins.render.codefence_syntax_highlighter = Some(&adapter);
        let mut out = Vec::new();
        format_html_with_plugins(root, &options, &mut out, &plugins).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// Headings with no `{#id}`: every auto-id shape (duplicates, inline marks,
    /// code, unicode, punctuation, setext, every level, a `{` that is not an id
    /// block) renders exactly as comrak's own `header_ids` does, in build and
    /// edit (`sourcepos`) mode alike.
    #[test]
    fn auto_id_output_is_byte_identical_to_comrak() {
        let md = "# Title\n\n## Dup\n\n## Dup\n\n### `code` and *em* **bold**\n\n\
                  #### Ünïcödé — dash's \"quotes\"\n\n##### Set {a, b}\n\n###### Brace {.class}\n\n\
                  Setext one\n==========\n\nSetext two\n----------\n\n## Dup-1\n\n## \n\ntext\n";
        assert_eq!(render(md).html, comrak_reference(md, false));
        let (editable, _) = render_markdown_editable(
            md,
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert_eq!(editable.html, comrak_reference(md, true));
    }

    #[test]
    fn explicit_id_is_stripped_and_becomes_the_heading_id() {
        let r = render("### The operating set — three lines {#operating-set}\n\ntext");
        assert!(
            r.html.contains(r##"<h3><a href="#operating-set" aria-hidden="true" class="anchor" id="operating-set"></a>The operating set — three lines</h3>"##),
            "got: {}",
            r.html
        );
        assert!(!r.html.contains("{#"));
        assert_eq!(
            r.toc,
            vec![TocEntry {
                level: 3,
                id: "operating-set".into(),
                text: "The operating set — three lines".into(),
            }]
        );
    }

    #[test]
    fn explicit_id_accepts_attr_list_spacing_and_colon_forms() {
        let r = render(
            "## A {#a}\n\n## B   { #b }\n\n## C {: #c }\n\n## D {:#d}\n\n## E{#e}\n\n\
             ## F *em* {#f} ##\n\n## G_x {#g_x.y:z}\n",
        );
        let got: Vec<(&str, &str)> = r
            .toc
            .iter()
            .map(|t| (t.id.as_str(), t.text.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("a", "A"),
                ("b", "B"),
                ("c", "C"),
                ("d", "D"),
                ("e", "E"),
                ("f", "F em"),
                ("g_x.y:z", "G_x"),
            ]
        );
        assert!(!r.html.contains('{'), "got: {}", r.html);
    }

    #[test]
    fn non_id_brace_blocks_stay_literal_with_auto_ids() {
        let r = render(
            "## Set {a, b}\n\n## Class {.wide}\n\n## Spaced {#two words}\n\n\
             ## Mid {#x} tail\n\n## Empty {#}\n\n## Quote {#a\"b}\n",
        );
        let ids: Vec<&str> = r.toc.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "set-a-b",
                "class-wide",
                "spaced-two-words",
                "mid-x-tail",
                "empty-",
                "quote-ab",
            ]
        );
        assert!(r.html.contains("Spaced {#two words}"));
    }

    #[test]
    fn explicit_ids_are_reserved_before_auto_ids_are_assigned() {
        // The auto id `alpha` would collide with the explicit `{#alpha}` that
        // appears later on the page, so the auto heading takes `alpha-1`.
        let r = render("## Alpha\n\n## Beta {#alpha}\n\n## Alpha\n");
        let ids: Vec<&str> = r.toc.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha-1", "alpha", "alpha-2"]);
    }

    #[test]
    fn duplicate_explicit_ids_are_emitted_as_written() {
        let r = render("## One {#same}\n\n## Two {#same}\n");
        let ids: Vec<&str> = r.toc.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["same", "same"]);
        assert_eq!(r.html.matches(r#"id="same""#).count(), 2);
    }

    #[test]
    fn first_h1_and_title_exclude_the_explicit_id() {
        assert_eq!(first_h1("# Insurance {#top}\n"), Some("Insurance".into()));
        assert_eq!(
            render("# Insurance {#top}\n").first_h1,
            Some("Insurance".into())
        );
    }

    #[test]
    fn explicit_id_in_edit_mode_keeps_the_sourcepos_attribute() {
        let (r, _) = render_markdown_editable(
            "## Heading {#h}\n",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html.starts_with(r##"<h2 data-sourcepos="1:1-1:15"><a href="#h" aria-hidden="true" class="anchor" id="h"></a>Heading</h2>"##),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn link_source_markers_ride_only_in_edit_mode() {
        let md = "[a](getting-started.md) and [[getting-started]]\n";
        let known: HashSet<String> = ["getting-started.html".to_string()].into();
        let (edit, _) = render_markdown_editable(
            md,
            Path::new(""),
            &known,
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        let html = edit.html;
        assert!(
            html.contains(r#"<a href="getting-started.html"><span data-md-href="getting-started.md"></span>a</a>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span data-md-wikilink="[[getting-started]]" data-md-target="getting-started" data-md-text="Getting Started"></span>Getting Started</a>"#),
            "{html}"
        );
        let build = render_markdown(
            md,
            Path::new(""),
            &known,
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(!build.html.contains("data-md-"), "build output stays clean");
    }

    #[test]
    fn toc_id_of_a_wikilink_heading_matches_its_rendered_anchor() {
        // The TOC is derived from the rendered heading (wikilink resolved to its
        // target's title), so its href lands on the anchor actually emitted.
        let r = render("## See [[getting-started]]\n");
        assert_eq!(r.toc[0].text, "See Getting Started");
        assert_eq!(r.toc[0].id, "see-getting-started");
        assert!(r.html.contains(r#"id="see-getting-started""#));
    }

    #[test]
    fn bare_wikilink_renders_target_title_as_link_text() {
        // Typed as a stem; display text must be the resolved page's title.
        let r = render_markdown(
            "See [[getting-started]].",
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html
                .contains(r#"<a href="guide/getting-started.html">Getting Started</a>"#),
            "got: {}",
            r.html
        );
        // Resolved wikilinks are plain <a> — no data-wikilink attribute.
        assert!(!r.html.contains("data-wikilink"));
    }

    #[test]
    fn piped_wikilink_uses_author_label() {
        let r = render_markdown(
            "[[getting-started|start here]]",
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html
                .contains(r#"<a href="guide/getting-started.html">start here</a>"#),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn wikilink_anchor_is_appended_to_href() {
        let r = render_markdown(
            "[[Getting Started#install]]",
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html
                .contains(r##"href="guide/getting-started.html#install""##),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn wikilink_href_is_page_relative() {
        // A page in admin/ links to a page in guide/ -> ../ prefix.
        let r = render_markdown(
            "[[Getting Started]]",
            Path::new("admin"),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html.contains(r#"href="../guide/getting-started.html""#),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn unresolved_wikilink_is_error_under_strict() {
        let err = render_markdown(
            "[[No Such Page]]",
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("No Such Page"), "got: {err}");
    }

    #[test]
    fn unresolved_wikilink_is_dead_anchor_under_lenient() {
        let r = render_markdown(
            "[[No Such Page]]",
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Lenient,
            &no_images(),
        )
        .unwrap();
        // Neutered anchor keeps the data-wikilink attribute and has no valid href.
        assert!(
            r.html.contains(r#"data-wikilink="true""#),
            "got: {}",
            r.html
        );
        assert!(r.html.contains("No Such Page"), "got: {}", r.html);
        assert!(r.html.contains(r#"href="""#), "got: {}", r.html);
    }

    #[test]
    fn ambiguous_wikilink_errors_under_strict_picks_first_under_lenient() {
        let mut w = WikiIndex::new();
        w.add_page(
            "admin/setup.html",
            "Admin",
            &PathBuf::from("admin/setup.md"),
            "setup",
            &[],
        );
        w.add_page(
            "ref/setup.html",
            "Ref",
            &PathBuf::from("ref/setup.md"),
            "setup",
            &[],
        );

        let err = render_markdown(
            "[[setup]]",
            Path::new(""),
            &HashSet::new(),
            &w,
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("admin/setup.html")
                && err.to_string().contains("ref/setup.html"),
            "got: {err}"
        );

        let r = render_markdown(
            "[[setup]]",
            Path::new(""),
            &HashSet::new(),
            &w,
            LinkPolicy::Lenient,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html.contains(r#"href="admin/setup.html""#),
            "got: {}",
            r.html
        ); // sorted-first
    }

    #[test]
    fn wikilink_inside_code_span_is_untouched() {
        let r = render_markdown(
            "`[[getting-started]]`",
            Path::new(""),
            &HashSet::new(),
            &wiki_fixture(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        // Comrak does not parse wikilinks inside code spans, so it stays literal text.
        assert!(r.html.contains("[[getting-started]]"), "got: {}", r.html);
        assert!(!r.html.contains("<a href"), "got: {}", r.html);
    }

    #[test]
    fn admonition_body_renders_as_markdown() {
        let known = HashSet::new();
        let r = render_markdown(
            "!!! note\n    This is **bold** text.\n",
            Path::new(""),
            &known,
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html.contains("<div class=\"admonition note\">"),
            "{}",
            r.html
        );
        assert!(r.html.contains("<strong>bold</strong>"), "{}", r.html);
    }

    #[test]
    fn admonition_body_link_is_rewritten() {
        let mut known = HashSet::new();
        known.insert("cli/tar.html".to_string());
        let r = render_markdown(
            "!!! tip\n    See [tar](tar.md).\n",
            Path::new("cli"),
            &known,
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html.contains("<div class=\"admonition tip\">")
                && r.html.contains("href=\"tar.html\""),
            "{}",
            r.html
        );
    }

    #[test]
    fn heading_inside_admonition_is_in_toc() {
        let r = render_markdown(
            "!!! note\n    ## Inner Heading\n\n    text\n",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert_eq!(r.toc.len(), 1);
        assert_eq!(r.toc[0].text, "Inner Heading");
        let id = &r.toc[0].id;
        assert!(r.html.contains(&format!("id=\"{id}\"")), "{}", r.html);
    }

    #[test]
    fn code_fence_inside_admonition_is_highlighted() {
        // A fenced code block in an admonition body still goes through syntect in
        // the single pass (the body renders as Markdown, not raw HTML).
        let r = render_markdown(
            "!!! note\n    ```rust\n    fn main() {}\n    ```\n",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &no_images(),
        )
        .unwrap();
        assert!(
            r.html.contains("<div class=\"admonition note\">"),
            "{}",
            r.html
        );
        // syntect emits inline styles on the highlighted tokens.
        assert!(
            r.html.contains("style=\"") && r.html.contains("main"),
            "{}",
            r.html
        );
    }

    fn no_images() -> DocsAssets {
        DocsAssets::new(HashSet::new(), LinkPolicy::Lenient)
    }

    /// A resolver that rewrites every relative image url to a fixed target,
    /// used to prove the raw-HTML `src` path actually routes through resolution
    /// (a `Keep` resolver like `DocsAssets` leaves the url untouched, which is
    /// indistinguishable from "never resolved").
    struct RewriteAll(&'static str);
    impl ImageResolver for RewriteAll {
        fn resolve(&self, _url: &str, _page_dir: &Path) -> Result<ImageResolution> {
            Ok(ImageResolution::Rewrite(self.0.to_string()))
        }
    }

    #[test]
    fn html_img_src_is_resolved_and_rewritten() {
        // A README's raw `<img src="…">` (set for its width= attribute) must get
        // the same resolve-and-copy treatment as a Markdown `![](…)`.
        let r = render_markdown(
            r#"<img src="assets/logo.png" width="128">"#,
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Lenient,
            &RewriteAll("copied/logo.png"),
        )
        .unwrap();
        assert!(
            r.html.contains(r#"src="copied/logo.png""#),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn html_img_src_inline_is_resolved() {
        // Mid-paragraph `<img>` arrives as an inline-HTML node, not a block.
        let r = render_markdown(
            r#"before <img src="a.png"> after"#,
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Lenient,
            &RewriteAll("X"),
        )
        .unwrap();
        assert!(r.html.contains(r#"src="X""#), "got: {}", r.html);
    }

    #[test]
    fn html_img_multiple_srcs_in_one_block_all_resolve() {
        let r = render_markdown(
            "<div>\n<img src=\"a.png\">\n<img src='b.png'>\n</div>",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Lenient,
            &RewriteAll("X"),
        )
        .unwrap();
        // Both the double- and single-quoted src are resolved, each keeping its
        // original quote char.
        assert!(
            r.html.contains(r#"src="X""#) && r.html.contains(r#"src='X'"#),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn html_img_external_src_is_never_resolved() {
        // Shields.io badges are absolute; the resolver must never see or touch them.
        let r = render_markdown(
            r#"<img src="https://img.shields.io/x.svg"> <img src="/root.png">"#,
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Lenient,
            &RewriteAll("X"),
        )
        .unwrap();
        assert!(
            r.html.contains(r#"src="https://img.shields.io/x.svg""#)
                && r.html.contains(r#"src="/root.png""#),
            "got: {}",
            r.html
        );
        assert!(!r.html.contains(r#"src="X""#), "got: {}", r.html);
    }

    #[test]
    fn html_img_src_missing_errors_under_strict() {
        let images = docs_assets(&[], LinkPolicy::Strict);
        let err = render_markdown(
            r#"<img src="gone.png">"#,
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap_err();
        assert!(err.to_string().contains("gone.png"), "got: {err}");
    }

    #[test]
    fn html_src_prefix_attrs_are_not_mistaken_for_src() {
        // `data-src` (preceded by `-`, not whitespace) and `srcset` (a longer
        // name) must not be rewritten by the `src` scanner.
        let r = render_markdown(
            r#"<img data-src="a.png" srcset="b.png 2x" src="c.png">"#,
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Lenient,
            &RewriteAll("X"),
        )
        .unwrap();
        assert!(
            r.html.contains(r#"data-src="a.png""#) && r.html.contains(r#"srcset="b.png 2x""#),
            "non-src attrs must be untouched: {}",
            r.html
        );
        assert!(r.html.contains(r#"src="X""#), "got: {}", r.html);
    }

    fn docs_assets(paths: &[&str], policy: LinkPolicy) -> DocsAssets {
        DocsAssets::new(paths.iter().map(|s| s.to_string()).collect(), policy)
    }

    #[test]
    fn image_in_docs_assets_is_left_alone() {
        let images = docs_assets(&["img/shot.png"], LinkPolicy::Strict);
        let r = render_markdown(
            "![a](img/shot.png)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap();
        assert!(r.html.contains(r#"src="img/shot.png""#), "got: {}", r.html);
    }

    #[test]
    fn image_resolves_relative_to_the_page_dir() {
        // A page at sub/page.md writing "img/shot.png" means sub/img/shot.png.
        let images = docs_assets(&["sub/img/shot.png"], LinkPolicy::Strict);
        let r = render_markdown(
            "![a](img/shot.png)",
            Path::new("sub"),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap();
        // The emitted src stays relative to the page, as rewrite_link does for links.
        assert!(r.html.contains(r#"src="img/shot.png""#), "got: {}", r.html);
    }

    #[test]
    fn missing_image_errors_under_strict() {
        let images = docs_assets(&[], LinkPolicy::Strict);
        let err = render_markdown(
            "![a](img/gone.png)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap_err();
        assert!(err.to_string().contains("img/gone.png"), "got: {err}");
    }

    #[test]
    fn missing_image_degrades_under_lenient() {
        let images = docs_assets(&[], LinkPolicy::Lenient);
        let r = render_markdown(
            "![a](img/gone.png)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Lenient,
            &images,
        )
        .unwrap();
        assert!(r.html.contains(r#"src="img/gone.png""#), "got: {}", r.html);
    }

    #[test]
    fn external_and_root_relative_images_are_never_validated() {
        // Badges in a README are absolute; a strict resolver with an empty asset set
        // must not touch or reject them.
        let images = docs_assets(&[], LinkPolicy::Strict);
        let r = render_markdown(
            "![c](https://img.shields.io/badge/x.svg)\n\n![d](data:image/png;base64,AA)\n\n![e](//cdn/x.png)\n\n![f](/root.png)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap();
        assert!(
            r.html
                .contains(r#"src="https://img.shields.io/badge/x.svg""#),
            "got: {}",
            r.html
        );
        assert!(
            r.html.contains(r#"src="data:image/png;base64,AA""#),
            "got: {}",
            r.html
        );
        assert!(r.html.contains(r#"src="//cdn/x.png""#), "got: {}", r.html);
        assert!(r.html.contains(r#"src="/root.png""#), "got: {}", r.html);
    }

    #[test]
    fn image_url_with_fragment_resolves_and_keeps_its_fragment() {
        // sprite.svg#icon: the asset on disk is "sprite.svg"; the fragment must
        // survive into the emitted src unchanged, matching rewrite_link's anchor
        // handling for ordinary links.
        let images = docs_assets(&["sprite.svg"], LinkPolicy::Strict);
        let r = render_markdown(
            "![sprite](sprite.svg#icon)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap();
        assert!(
            r.html.contains(r#"src="sprite.svg#icon""#),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn image_url_with_query_resolves_and_keeps_its_query() {
        let images = docs_assets(&["sprite.svg"], LinkPolicy::Strict);
        let r = render_markdown(
            "![query](sprite.svg?v=1)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap();
        assert!(
            r.html.contains(r#"src="sprite.svg?v=1""#),
            "got: {}",
            r.html
        );
    }

    #[test]
    fn percent_encoded_image_url_resolves_and_stays_encoded() {
        // Filenames with spaces are a live, acknowledged shape (see this repo's
        // CLAUDE.md); an author must percent-encode the space for Markdown to
        // parse the url at all, so the asset on disk is the decoded "my image.png".
        let images = docs_assets(&["my image.png"], LinkPolicy::Strict);
        let r = render_markdown(
            "![spaces](my%20image.png)",
            Path::new(""),
            &HashSet::new(),
            &WikiIndex::new(),
            LinkPolicy::Strict,
            &images,
        )
        .unwrap();
        assert!(
            r.html.contains(r#"src="my%20image.png""#),
            "the Keep path must not rewrite the author's url: {}",
            r.html
        );
    }
}
