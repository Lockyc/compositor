use crate::config::SiteConfig;
use crate::render_page::{depth_prefix, ThemedSite};
use anyhow::{anyhow, Result};
use notify::RecommendedWatcher;
use notify::{RecursiveMode, Watcher};
use render_core::site::{build_site, SiteModel};
use render_core::{Excluder, LinkPolicy};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use tiny_http::{Header, Request, Response, Server};

/// The live-reloaded site: url ("cli/tar.html") -> ready-to-send HTML (reload
/// script already injected), plus a monotonic build counter the browser polls.
///
/// The `Excluder` lives here, not captured alongside, so `handle`'s on-demand
/// asset check reads the same rules the live render used. Captured separately it
/// would silently drift the moment a rebuild picked up a `.gitignore` edit.
pub(crate) struct ServedSite {
    pub(crate) pages: HashMap<String, String>,
    pub(crate) epoch: u64,
    pub(crate) excluder: Arc<Excluder>,
    /// site url -> source file, for images the repo-root pages reference from
    /// outside the docs tree. `handle` cannot find these under `docs`, and
    /// rebuilding it alongside `pages` is what keeps the two from drifting.
    pub(crate) root_assets: HashMap<String, PathBuf>,
    /// site url -> the on-disk Markdown file that url writes to. Empty
    /// whenever `edit_enabled` is false (never populated by `build_pages`
    /// in that mode) — a later write endpoint must never trust a url that
    /// isn't in this map.
    pub(crate) editable: HashMap<String, PathBuf>,
    /// Whether this site is serving with inline editing on — decided once in
    /// `setup` from the bind host (see `host_is_loopback`) and carried
    /// unchanged through every rebuild.
    pub(crate) edit_enabled: bool,
    /// Whether the bind host is loopback — decided once in `setup`, apart from
    /// `edit_enabled` (which an embedder may force off). A loopback site answers
    /// only loopback `Host` headers, so a DNS-rebound name can't read it.
    pub(crate) loopback_bind: bool,
    /// Where `build` writes this site. In a bare folder it sits inside the docs
    /// dir, so the on-demand asset branch skips it and its `<out>.tmp-*`
    /// staging debris exactly as `build`'s asset copy does (`is_build_output`).
    /// `None` when `build` would refuse the configured `out_dir`
    /// (`build::resolve_out_dir`): there is no build output to skip.
    pub(crate) out_dir: Option<PathBuf>,
}

/// The client script, baselined at the epoch the page was built at (not the
/// first `/__reload` poll response) — otherwise a reload that lands between
/// page load and the first poll gets swallowed: see module docs.
///
/// Before reloading on an epoch change, it calls `window.__compositorBeforeReload(newEpoch)`
/// if the page installed one. Returning `true` suppresses the reload and adopts `newEpoch` as
/// the new baseline — an edit-mode client's escape hatch for a save it triggered itself, so its
/// own write doesn't blow away in-progress editor state with a full-page reload. No hook
/// installed (every non-editing page) means unchanged behavior: always reload on change.
fn reload_script(epoch: u64) -> String {
    format!(
        r#"<script>
(function () {{
  var e = "{epoch}";
  setInterval(function () {{
    fetch('/__reload').then(function (r) {{ return r.text(); }}).then(function (t) {{
      if (t !== e) {{
        if (window.__compositorBeforeReload && window.__compositorBeforeReload(t)) {{ e = t; return; }}
        location.reload();
      }}
    }}).catch(function () {{}});
  }}, 250);
}})();
</script>"#
    )
}

fn inject_reload(html: &str, epoch: u64) -> String {
    let script = reload_script(epoch);
    match html.rfind("</body>") {
        Some(i) => format!("{}{}{}", &html[..i], script, &html[i..]),
        None => format!("{html}{script}"),
    }
}

/// One page's edit-mode payload: the client's `#__editsrc` script tag decodes
/// this to map a rendered block back to a source line range for autosave (see
/// `EditSource`). Field names are the client's JS-camelCase contract, not
/// Rust's — `serde(rename)` is the single source for that mismatch.
#[derive(serde::Serialize)]
struct EditPayload<'a> {
    url: &'a str,
    source: &'a str,
    #[serde(rename = "fmLines")]
    fm_lines: usize,
    #[serde(rename = "lineMap")]
    line_map: &'a [Option<usize>],
}

/// Inject the edit-mode scaffolding into one already-rendered page: the editor
/// stylesheet, the toggle button, and the page's payload + client script.
/// Mirrors `inject_reload`'s splice-before-marker approach (degrade to
/// appending if the marker is missing — a rendered page always has all
/// three, but this must never panic on a hand-crafted or future template).
/// Call this *after* `inject_reload` so the reload script and the editor
/// script both land before `</body>`, reload first.
fn inject_editor(html: &str, payload_json: &str, asset_prefix: &str) -> String {
    let css = format!(
        r#"<link rel="stylesheet" href="{asset_prefix}{}">"#,
        crate::assets::EDITOR_CSS_URL
    );
    // `</head>` and the topbar's `</header>` precede the body in the template, so the
    // FIRST occurrence is theirs — a raw `<header>` in page content comes later.
    let out = match html.find("</head>") {
        Some(i) => format!("{}{}{}", &html[..i], css, &html[i..]),
        None => format!("{html}{css}"),
    };

    let toggle = r#"<button type="button" class="edit-toggle">Edit</button>"#;
    let out = match out.find("</header>") {
        Some(i) => format!("{}{}{}", &out[..i], toggle, &out[i..]),
        None => format!("{out}{toggle}"),
    };

    // The payload embeds the page's verbatim Markdown source inside a
    // `<script>` tag: a source file containing the literal text "</script"
    // (in a fenced code block, say) would otherwise close the tag early and
    // corrupt the page. The standard mitigation: escape every "</" the JSON
    // serializer could have emitted inside a string so no substring can ever
    // match a tag-closing sequence. Every `<` is escaped, not just `</`: an
    // unclosed `<!--` followed by `<script` would otherwise put the parser in a
    // state where the payload's own `</script>` doesn't end the element. `<`
    // only appears inside JSON strings, so `<` keeps it valid JSON.
    let safe_json = payload_json.replace('<', "\\u003c");
    let scripts = format!(
        r#"<script type="application/json" id="__editsrc">{safe_json}</script><script src="{asset_prefix}{}" defer></script>"#,
        crate::assets::EDITOR_JS_URL
    );
    match out.rfind("</body>") {
        Some(i) => format!("{}{}{}", &out[..i], scripts, &out[i..]),
        None => format!("{out}{scripts}"),
    }
}

/// Render every page, injecting the reload script and — when `edit_enabled`
/// — the editor scaffolding. `epoch` is baked into each page as the client's
/// baseline, so it must equal the epoch `/__reload` will report for this
/// build (see `rebuild_into`).
///
/// Also returns the `editable` map (site url -> on-disk source file), built
/// alongside the render so it can never drift from what was actually served.
/// The map holds **exactly** the pages that actually carry an editor — those
/// whose `Page.edit_source` is `Some` — and nothing else: the docs-tree pages
/// (`rel_path` real relative to the docs dir) plus the repo-root README
/// (served at `/`), CLAUDE, and AGENTS pages, each mapped to its real
/// repo-root file. The read-only pages — the generated index (no backing
/// file) and the promoted docs-root `home`/`readme` `/`-alias (already
/// editable at its own url) — render with `edit_source: None`, so they never
/// enter the map and a `POST /__edit` naming their url is refused. The map
/// being *exactly* the editable set is what stops `/__edit` writing a page
/// that has no editor.
#[allow(clippy::type_complexity)]
pub(crate) fn build_pages(
    cfg: &SiteConfig,
    site: &mut SiteModel,
    project_dir: &Path,
    epoch: u64,
    excluder: &Excluder,
    edit_enabled: bool,
) -> Result<(
    HashMap<String, String>,
    HashMap<String, PathBuf>,
    HashMap<String, PathBuf>,
)> {
    // Always lenient: `serve` must never halt an unattended rebuild, so a dead
    // image degrades to a 404 exactly as a dead link does.
    let themed = ThemedSite::new(
        cfg,
        site,
        project_dir,
        excluder,
        LinkPolicy::Lenient,
        edit_enabled,
    )?;

    let mut pages = HashMap::new();
    let mut editable = HashMap::new();
    for (p, html) in themed.pages() {
        let html = inject_reload(&html, epoch);
        // Exactly the pages that carry an editor enter `editable`, written
        // through `EditSource.path`, which addresses files both inside the docs
        // dir and outside it (repo-root pages).
        let html = match (&p.edit_source, edit_enabled) {
            (Some(es), true) => {
                editable.insert(p.url.clone(), es.path.clone());
                let payload = EditPayload {
                    url: &p.url,
                    source: &es.source,
                    fm_lines: es.fm_lines,
                    line_map: &es.line_map,
                };
                let payload_json = serde_json::to_string(&payload)
                    .expect("EditPayload has no non-serializable field");
                inject_editor(&html, &payload_json, &depth_prefix(&p.url))
            }
            _ => html,
        };
        pages.insert(p.url.clone(), html);
    }
    Ok((pages, themed.root_assets.into_iter().collect(), editable))
}

/// Map a request path to a site url: "" / "/" -> index.html, trailing "/" ->
/// append index.html, else the path with its leading slash stripped.
fn request_url(raw_path: &str) -> String {
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() {
        "index.html".to_string()
    } else if trimmed.ends_with('/') {
        format!("{trimmed}index.html")
    } else {
        trimmed.to_string()
    }
}

/// Reject any url that could escape the docs dir. Only the on-disk asset branch
/// uses the raw url against the filesystem; page lookups hit a known-key map.
fn is_safe(url: &str) -> bool {
    Path::new(url)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn respond(req: Request, status: u16, ctype: &str, body: Vec<u8>) {
    let ctype_header = Header::from_bytes(&b"Content-Type"[..], ctype.as_bytes())
        .expect("static content-type header is valid");
    // A live-reload server must never serve stale content: the `/__reload`
    // liveness poll especially must never be cached by a browser (fetch's
    // heuristic cache) or an interposed proxy, or the client polls a frozen
    // epoch and reload silently stops — and an edited asset would reload stale.
    // `no-store` on every response keeps "save and see it" honest.
    let cache_header = Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..])
        .expect("static cache-control header is valid");
    let resp = Response::from_data(body)
        .with_status_code(status)
        .with_header(ctype_header)
        .with_header(cache_header);
    let _ = req.respond(resp);
}

/// Body of a `POST /__edit` request: the site url being edited, its full
/// replacement Markdown source, and `base` — the source the editor last loaded
/// or wrote, which must still be what is on disk for the write to land.
#[derive(serde::Deserialize)]
struct EditRequest {
    url: String,
    source: String,
    base: String,
}

/// A generous but bounded cap on the `/__edit` request body — large enough for
/// any real Markdown page, small enough that a hostile or buggy client can't
/// make this endpoint buffer an unbounded amount of memory.
const MAX_EDIT_BODY: u64 = 10 * 1024 * 1024;

fn respond_text(req: Request, status: u16, msg: &str) {
    respond(
        req,
        status,
        "text/plain; charset=utf-8",
        msg.as_bytes().to_vec(),
    );
}

/// A request header's value by name (case-insensitive), or `None` if absent.
fn req_header<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// Same-origin gate for the write endpoint. Editing is on-by-default on
/// loopback, and a `text/plain`/simple POST is a CORS request that needs *no*
/// preflight — so a hostile web page the user opens while `serve` is running
/// could otherwise cross-origin `fetch` `http://127.0.0.1:PORT/__edit` and
/// silently overwrite the served `.md` files. The loopback bind alone does not
/// stop that: the browser, not the network, is the confused deputy. A
/// DNS-rebinding page never reaches here: editing runs only on a loopback bind,
/// where `handle` refuses every request whose `Host` is not loopback. Policy:
///
/// - **`Sec-Fetch-Site` is the cross-origin gate.** Modern browsers always
///   send it on `fetch`, so require `same-origin` or `none`; reject
///   `cross-site` / `same-site`.
/// - **`Origin` is the backstop** for any client that sends it but not
///   `Sec-Fetch-Site`: its host:port must equal the request's `Host`.
/// - **None of these headers present** is a non-browser client (curl, a test,
///   the CLI) — already loopback-gated and legitimate — so allow it.
fn edit_is_same_origin(req: &Request) -> bool {
    if let Some(site) = req_header(req, "Sec-Fetch-Site") {
        return site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none");
    }
    if let Some(origin) = req_header(req, "Origin") {
        // `Origin` is `scheme://authority`; compare its authority to `Host`.
        let authority = origin.split_once("://").map_or(origin, |(_, a)| a);
        return req_header(req, "Host").is_some_and(|host| authority.eq_ignore_ascii_case(host));
    }
    true
}

/// Handle `POST /__edit`: persist an edited page's Markdown to disk.
///
/// First gate is `edit_is_same_origin` — a cross-origin write is refused `403`
/// before the body is even read, so a hostile page cannot use the on-by-default
/// loopback editor as a write primitive (see that function).
///
/// `state.editable` is the sole authority for what a url may write to (see
/// its doc comment) — it only ever holds urls resolved to a real, existing
/// backing file. The write path always comes from the map, never from the
/// client, so a client can only ask "write to the url you already mapped."
///
/// A write whose `base` no longer matches the file on disk — or whose file can
/// no longer be read, e.g. deleted before the rebuild drops its url — is refused
/// `409`: the file changed under the editor (another editor, an agent,
/// `git checkout`), and writing would overwrite that change, or recreate the
/// removed file, with a page built from the old source.
/// The editor keeps the user's edit on screen and stops autosaving instead.
///
/// The write is atomic: the new content lands in a temp sibling
/// (`<path>.md.tmp-<pid>`, beside the symlink-resolved file) first, then an
/// atomic rename replaces the target.
/// A failure between those two steps (full disk, permissions) leaves the
/// last-good file on disk untouched and may leave the temp file behind —
/// harmless scratch, never a partially-written page — and is logged rather
/// than panicking, so the serve loop stays up.
fn handle_edit(mut req: Request, state: &RwLock<ServedSite>) {
    // Every refusal leaves a line, so a blocked cross-site write or a "my save was
    // refused" report has a server-side record of which page and why.
    let refuse = |req: Request, status: u16, url: &str, why: &str| {
        eprintln!("edit refused ({status}) {url}: {why}");
        respond_text(req, status, why);
    };
    if !edit_is_same_origin(&req) {
        refuse(req, 403, "-", "cross-origin edit refused");
        return;
    }

    let mut body = Vec::new();
    let read = req
        .as_reader()
        .take(MAX_EDIT_BODY + 1)
        .read_to_end(&mut body);
    if read.is_err() || body.len() as u64 > MAX_EDIT_BODY {
        refuse(req, 400, "-", "bad request body");
        return;
    }

    let edit: EditRequest = match serde_json::from_slice(&body) {
        Ok(e) => e,
        Err(_) => {
            refuse(req, 400, "-", "malformed edit request");
            return;
        }
    };

    let mapped = state
        .read()
        .expect("state lock")
        .editable
        .get(&edit.url)
        .cloned();
    let Some(path) = mapped else {
        refuse(req, 403, &edit.url, "not an editable target");
        return;
    };

    // Write through a symlink, not over it: renaming onto the link itself would
    // replace it with a regular file (splitting a `CLAUDE.md -> AGENTS.md`
    // pair). The temp file sits beside the real file so the rename stays on
    // one filesystem, and takes the original's permissions.
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref() != Some(edit.base.as_str()) {
        // The refusal carries what is on disk now, so a client sees the change
        // without a second read.
        eprintln!(
            "edit refused (409) {}: changed on disk since it was loaded",
            edit.url
        );
        let body = serde_json::json!({
            "error": "changed on disk since it was loaded",
            "current": current,
        });
        respond(req, 409, "application/json", body.to_string().into_bytes());
        return;
    }
    // Every earlier version is kept, outside the repo, before it is replaced.
    if let Err(e) = keep_version(&path, current.as_deref().unwrap_or_default()) {
        eprintln!(
            "edit refused (500) {}: earlier version not kept: {e}",
            edit.url
        );
        respond_text(req, 500, "earlier version could not be kept");
        return;
    }
    let tmp_path = path.with_extension(format!("md.tmp-{}", std::process::id()));
    let result = std::fs::write(&tmp_path, &edit.source)
        .and_then(|()| match std::fs::metadata(&path) {
            Ok(meta) => std::fs::set_permissions(&tmp_path, meta.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&tmp_path, &path));
    match result {
        Ok(()) => respond_text(req, 200, "ok"),
        Err(e) => {
            eprintln!("edit write to {} failed: {e}", path.display());
            let _ = std::fs::remove_file(&tmp_path);
            respond_text(req, 500, "write failed");
        }
    }
}

/// Where earlier versions of edited pages are kept: `$COMPOSITOR_HISTORY_DIR`, else
/// `$XDG_STATE_HOME/compositor/history`, else `~/.local/state/compositor/history`.
/// Outside the repo, so nothing lands in the consuming tree.
fn history_dir() -> Option<PathBuf> {
    // Tests keep their versions in a scratch dir, never the user's state.
    #[cfg(test)]
    return Some(
        std::env::temp_dir().join(format!("compositor-history-test-{}", std::process::id())),
    );
    #[allow(unreachable_code)]
    if let Some(d) = std::env::var_os("COMPOSITOR_HISTORY_DIR") {
        return Some(PathBuf::from(d));
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("compositor/history"))
}

/// Keep `content`, the version of `path` an edit is about to replace, as
/// `<history>/<path hash>/<unix nanos>.md`, beside a `source` file naming `path`.
/// Restoring one is a copy back.
fn keep_version(path: &Path, content: &str) -> std::io::Result<()> {
    use std::hash::{Hash, Hasher};
    let root = history_dir().ok_or_else(|| std::io::Error::other("no history dir"))?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    let dir = root.join(format!("{:016x}", h.finish()));
    std::fs::create_dir_all(&dir)?;
    let source = dir.join("source");
    if !source.exists() {
        std::fs::write(&source, path.to_string_lossy().as_bytes())?;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    std::fs::write(dir.join(format!("{nanos}.md")), content)
}

fn handle(req: Request, state: &RwLock<ServedSite>, docs: &Path) {
    // DNS rebinding: a hostile name resolved to 127.0.0.1 reaches a loopback
    // server with its own name in `Host`. Refuse it on every path, not just writes.
    if state.read().expect("state lock").loopback_bind
        && req_header(&req, "Host").is_some_and(|host| !host_header_is_loopback(host))
    {
        respond_text(req, 403, "forbidden host");
        return;
    }

    let raw = req.url().to_string();
    let raw_path = raw.split(['?', '#']).next().unwrap_or("");
    // Page urls keep literal spaces and non-ASCII, which the browser percent-encodes.
    // Decode before the lookup; `is_safe` below checks the decoded url.
    let Ok(decoded) = percent_encoding::percent_decode_str(raw_path).decode_utf8() else {
        respond_text(req, 400, "bad path encoding");
        return;
    };
    let path_only: &str = &decoded;

    if path_only == "/__reload" {
        let epoch = state.read().expect("state lock").epoch;
        respond(
            req,
            200,
            "text/plain; charset=utf-8",
            epoch.to_string().into_bytes(),
        );
        return;
    }

    // The one write path the browser can reach — only live at all when
    // `edit_enabled` (loopback-only, decided once in `setup`) *and* the
    // request is a POST. When disabled, or when hit with any other method,
    // the endpoint must not exist, so it falls through to the ordinary page
    // lookup below, which 404s for an unmapped url like this one.
    if path_only == "/__edit" {
        let enabled = state.read().expect("state lock").edit_enabled;
        if enabled && req.method() == &tiny_http::Method::Post {
            handle_edit(req, state);
            return;
        }
    }

    let url = request_url(path_only);

    let page = state.read().expect("state lock").pages.get(&url).cloned();
    if let Some(html) = page {
        respond(req, 200, "text/html; charset=utf-8", html.into_bytes());
        return;
    }

    // Embedded shell assets (not in the page map, not on disk under serve).
    if url == crate::assets::CSS_URL {
        respond(
            req,
            200,
            content_type(&url),
            crate::assets::stylesheet().as_bytes().to_vec(),
        );
        return;
    }
    if url == crate::assets::JS_URL {
        respond(
            req,
            200,
            content_type(&url),
            crate::assets::COMPOSITOR_JS.as_bytes().to_vec(),
        );
        return;
    }

    // Editor assets: only exist at all when this site is serving with
    // editing enabled (loopback-only, see `ServedSite::edit_enabled`) — off
    // loopback these urls fall through to the branches below and 404, same
    // as any other unmapped path.
    if state.read().expect("state lock").edit_enabled {
        if url == crate::assets::EDITOR_CSS_URL {
            respond(
                req,
                200,
                content_type(&url),
                crate::assets::EDITOR_CSS.as_bytes().to_vec(),
            );
            return;
        }
        if url == crate::assets::EDITOR_JS_URL {
            respond(
                req,
                200,
                content_type(&url),
                crate::assets::EDITOR_JS.as_bytes().to_vec(),
            );
            return;
        }
    }

    // On-demand asset straight from docs_dir (never .md, never traversing out,
    // never a path the `Excluder` hides — both `exclude` and gitignore rules hide
    // a tree from `build`, and serving it anyway on direct URL would defeat that,
    // especially with `serve --host 0.0.0.0`).
    let (excluder, out_dir) = {
        let s = state.read().expect("state lock");
        (Arc::clone(&s.excluder), s.out_dir.clone())
    };
    if is_safe(&url)
        && !render_core::is_page_source(Path::new(&url))
        && !excluder.is_excluded(Path::new(&url))
    {
        let asset = docs.join(&url);
        let built = out_dir
            .as_deref()
            .is_some_and(|out| crate::build::is_build_output(&asset, out));
        if !built && excluder.is_contained_file(&asset) {
            if let Ok(bytes) = std::fs::read(&asset) {
                respond(req, 200, content_type(&url), bytes);
                return;
            }
        }
    }

    // An image a repo-root README/CLAUDE.md referenced from outside the docs
    // tree. Only resolved, non-excluded files are ever in this map (see
    // `RootAssets`), so serving from it is safe by construction.
    let root_src = state
        .read()
        .expect("state lock")
        .root_assets
        .get(&url)
        .cloned();
    if let Some(src) = root_src {
        if let Ok(bytes) = std::fs::read(&src) {
            respond(req, 200, content_type(&url), bytes);
            return;
        }
    }

    respond(
        req,
        404,
        "text/plain; charset=utf-8",
        b"404 Not Found".to_vec(),
    );
}

/// One rebuild cycle: re-render leniently, swap the page map, bump the epoch.
/// A content error is impossible under the lenient policy; an IO race (a file
/// deleted between walk and read) logs and leaves the last-good map live — the
/// next filesystem event retries. Never crashes, never swallows a good build.
///
/// `build_pages` (the expensive render work) runs outside the write lock —
/// only the single watcher thread ever calls this, so read-then-write is
/// race-free — and the write-guard critical section is limited to the two
/// assignments so a panic during rendering can't poison the lock.
fn rebuild_into(state: &RwLock<ServedSite>, cfg: &SiteConfig, docs: &Path, project_dir: &Path) {
    // Rebuilt per cycle so a `.gitignore` edit takes effect, and stored into the
    // state alongside the pages it produced so the render and `handle`'s
    // on-demand asset check always agree.
    let excluder = Arc::new(Excluder::new(project_dir, docs, &cfg.exclude));
    for w in excluder.warnings() {
        eprintln!("warning: {w}");
    }
    // The bind host never changes mid-session, so `edit_enabled` (decided
    // once in `setup`) is read back rather than recomputed here.
    let edit_enabled = state.read().expect("state lock").edit_enabled;
    match build_site(docs, LinkPolicy::Lenient, &excluder, edit_enabled) {
        Ok(mut site) => {
            let next_epoch = state.read().expect("state lock").epoch + 1;
            match build_pages(
                cfg,
                &mut site,
                project_dir,
                next_epoch,
                &excluder,
                edit_enabled,
            ) {
                Ok((pages, root_assets, editable)) => {
                    let mut s = state.write().expect("state lock");
                    s.pages = pages;
                    s.epoch = next_epoch;
                    s.excluder = excluder;
                    s.root_assets = root_assets;
                    s.editable = editable;
                }
                Err(e) => eprintln!("rebuild failed, keeping last good site: {e:#}"),
            }
        }
        Err(e) => eprintln!("rebuild failed, keeping last good site: {e:#}"),
    }
}

/// Watch `docs` (and, when it is a subdir, the project dir's own entries) and
/// rebuild on change. A burst of editor saves is debounced into a single
/// rebuild by draining the event channel over a ~200ms quiet window before
/// rebuilding.
///
/// **The caller owns the returned watcher and must keep it alive** — dropping it drops the
/// notify sender, which ends the rebuild thread. That is the only shutdown path: ownership
/// lives with the caller so a host running many sites can stop one without leaking its
/// thread (see `ServeHandle`). `None` means live-reload is disabled (init or watch failed);
/// serving still works.
fn spawn_watcher(
    state: Arc<RwLock<ServedSite>>,
    cfg: SiteConfig,
    docs: PathBuf,
    project_dir: PathBuf,
) -> Option<(RecommendedWatcher, JoinHandle<()>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    // With no `docs/`, the recursive watch is the whole repo: drop an event whose
    // every path is one the site excludes (a `cargo build` in `target/`, a git
    // operation in `.git/`), so it doesn't trigger a full rebuild. A `.gitignore`
    // change always counts — it changes what is excluded.
    let filter_state = Arc::clone(&state);
    // Both sides canonical: FSEvents reports absolute, canonical paths, while
    // `docs` is as given (`.` under the default `--dir .`). A deleted file can't be
    // canonicalized, so its parent is.
    let filter_docs = std::fs::canonicalize(&docs).unwrap_or_else(|_| docs.clone());
    let relevant = move |path: &Path| {
        if path.file_name().is_some_and(|n| n == ".gitignore") {
            return true;
        }
        let path = std::fs::canonicalize(path)
            .ok()
            .or_else(|| {
                let parent = std::fs::canonicalize(path.parent()?).ok()?;
                Some(parent.join(path.file_name()?))
            })
            .unwrap_or_else(|| path.to_path_buf());
        let Ok(rel) = path.strip_prefix(&filter_docs) else {
            return true;
        };
        let excluder = Arc::clone(&filter_state.read().expect("state lock").excluder);
        !excluder.is_excluded(rel)
    };
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                if event.paths.is_empty() || event.paths.iter().any(|p| relevant(p)) {
                    let _ = tx.send(());
                }
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("file watcher init failed, live-reload disabled: {e}");
                return None;
            }
        };
    // A `docs/` subdir leaves the repo-root README/CLAUDE/AGENTS pages (which
    // `/__edit` writes) and the root `.gitignore` outside the docs watch; the
    // project dir's own entries cover them. Non-recursive, so `target/`,
    // `.git/` and the rest of the repo stay unwatched.
    let mut watches = vec![(docs.as_path(), RecursiveMode::Recursive)];
    if docs != project_dir {
        watches.push((project_dir.as_path(), RecursiveMode::NonRecursive));
    }
    for (path, mode) in watches {
        if let Err(e) = watcher.watch(path, mode) {
            eprintln!(
                "watching {} failed, live-reload disabled: {e}",
                path.display()
            );
            return None;
        }
    }
    let thread = std::thread::spawn(move || {
        loop {
            // Block until the first event, then drain the quiet window. `recv` errors once
            // the watcher (and with it the sender) is dropped — that is the exit.
            if rx.recv().is_err() {
                break;
            }
            while rx
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_ok()
            {}
            rebuild_into(&state, &cfg, &docs, &project_dir);
        }
    });
    Some((watcher, thread))
}

pub(crate) fn serve_loop(server: &Server, state: Arc<RwLock<ServedSite>>, docs: PathBuf) {
    for req in server.incoming_requests() {
        handle(req, &state, &docs);
    }
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(target_os = "linux")]
    let cmd = "xdg-open";
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd).arg(url).spawn();
}

/// Whether a bind host is loopback — the gate for edit capability. Parse as an
/// IP and ask the stdlib; treat the literal "localhost" as loopback; everything
/// else (including names we can't resolve here and unspecified `0.0.0.0`/`::`)
/// is treated as non-loopback so editing is never enabled by accident.
fn host_is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Whether a `Host` header value (`name[:port]`, `[v6][:port]`) names a
/// loopback host, by the same rule as `host_is_loopback`.
fn host_header_is_loopback(value: &str) -> bool {
    let name = match value.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(rest, |(v6, _)| v6),
        None => value.rsplit_once(':').map_or(value, |(name, _)| name),
    };
    host_is_loopback(name)
}

/// Bind the HTTP server. `None` port binds `:0` so the OS assigns a free
/// ephemeral port (the default — never fails on "address in use"); `Some(p)`
/// binds exactly `p` and errors loudly if it is taken (honoring `--port`).
fn bind_server(host: &str, port: Option<u16>) -> Result<Server> {
    let requested = port.unwrap_or(0);
    Server::http(format!("{host}:{requested}")).map_err(|e| match port {
        Some(p) => anyhow!("binding {host}:{p}: {e}"),
        None => anyhow!("binding {host} on an ephemeral port: {e}"),
    })
}

/// Everything a serve entry point needs, assembled but not yet blocking. Both `run_serve`
/// (CLI, blocks) and `serve_handle` (host apps, returns) build from this — one setup path,
/// so the two entry points cannot drift.
struct Serving {
    server: Server,
    state: Arc<RwLock<ServedSite>>,
    docs: PathBuf,
    /// `None` = live-reload disabled. The caller must keep this alive; see `spawn_watcher`.
    watcher: Option<(RecommendedWatcher, JoinHandle<()>)>,
}

/// Load the config, build the site, start the watcher, and bind the port — everything up to
/// (but not including) the blocking request loop.
///
/// `allow_edit = false` is the embedding read-only opt-out: edit capability is
/// off regardless of the bind host — no `/__edit`, no editor assets, no
/// injection. `true` leaves it loopback-derived; nothing can turn it on for a
/// non-loopback bind.
fn setup(project_dir: &Path, host: &str, port: Option<u16>, allow_edit: bool) -> Result<Serving> {
    let cfg = SiteConfig::load(project_dir)?;
    let docs = cfg.docs_path(project_dir);

    let excluder = Arc::new(Excluder::new(project_dir, &docs, &cfg.exclude));
    for w in excluder.warnings() {
        eprintln!("warning: {w}");
    }

    let edit_enabled = allow_edit && host_is_loopback(host);
    let out_dir = crate::build::resolve_out_dir(project_dir, &docs, cfg.out_dir())
        .inspect_err(|e| eprintln!("warning: {e}"))
        .ok();

    let mut site = build_site(&docs, LinkPolicy::Lenient, &excluder, edit_enabled)?;
    let (pages, root_assets, editable) =
        build_pages(&cfg, &mut site, project_dir, 0, &excluder, edit_enabled)?;
    let state = Arc::new(RwLock::new(ServedSite {
        pages,
        epoch: 0,
        excluder,
        root_assets,
        editable,
        edit_enabled,
        loopback_bind: host_is_loopback(host),
        out_dir,
    }));

    let watcher = spawn_watcher(
        Arc::clone(&state),
        cfg,
        docs.clone(),
        project_dir.to_path_buf(),
    );

    let server = bind_server(host, port)?;
    Ok(Serving {
        server,
        state,
        docs,
        watcher,
    })
}

pub fn run_serve(project_dir: &Path, host: &str, port: Option<u16>, open: bool) -> Result<()> {
    let Serving {
        server,
        state,
        docs,
        // Held until this function returns; dropping it would disable live-reload.
        watcher: _watcher,
    } = setup(project_dir, host, port, true)?;

    let listen = server.server_addr();
    println!("compositor serving {} on http://{listen}/", docs.display());
    if open {
        open_browser(&format!("http://{listen}/"));
    }
    serve_loop(&server, state, docs);
    Ok(())
}

/// A running site: bound, serving, and watching — shut down on demand.
///
/// Returned by [`serve_handle`] once the port is bound, so a host app can start a site and
/// immediately point a webview at `port`. Shutdown is idempotent and also runs on drop, so a
/// dropped handle never leaks its threads.
///
/// A returned handle means *bound*, not *fully healthy*: live-reload can be dead on arrival
/// (the watcher failed to start) while the site still serves. Check [`ServeHandle::live_reload`]
/// and [`ServeHandle::serving`] rather than treating a successful return as a live site.
pub struct ServeHandle {
    /// The bound loopback port. Assigned by the OS (`:0`), so it is never "address in use".
    pub port: u16,
    server: Option<Arc<Server>>,
    serve_thread: Option<JoinHandle<()>>,
    watcher: Option<(RecommendedWatcher, JoinHandle<()>)>,
}

impl ServeHandle {
    /// Whether live-reload is running for this site.
    ///
    /// `false` means the watcher failed to start (see `spawn_watcher`) and the site is serving
    /// a frozen render: pages still resolve, but no edit will ever reach them. Nothing else
    /// surfaces that to an embedded host — the reason goes to stderr, which is the CLI's channel,
    /// not a host app's — so a "bound port" does not mean "live site". A host driving a liveness
    /// indicator should read this rather than infer liveness from `serve_handle` having returned.
    ///
    /// Derived from the watcher this handle owns rather than stored, so it cannot drift from the
    /// truth. It reports `false` once the handle is stopped, which is honest: a stopped site is
    /// not live-reloading.
    pub fn live_reload(&self) -> bool {
        // A rebuild-thread panic ends the thread while the watcher handle is still held.
        self.watcher.as_ref().is_some_and(|(_, t)| !t.is_finished())
    }

    /// Whether the request loop is still answering for this site.
    ///
    /// `false` means the loop has exited (a panic while handling a request ends it). The port
    /// still accepts connections — tiny_http's accept thread lives as long as this handle holds
    /// the `Server` — but every request then hangs, so a TCP probe cannot tell a dead site from
    /// a live one; a host reads this instead. Derived from the thread this handle owns, like
    /// [`ServeHandle::live_reload`], and `false` once the handle is stopped.
    pub fn serving(&self) -> bool {
        self.serve_thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stop serving and watching, and wait for both threads to exit.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        // Watcher first: dropping it drops the notify sender, which is what ends the rebuild
        // thread (see `spawn_watcher`). There is no other exit.
        if let Some((watcher, thread)) = self.watcher.take() {
            drop(watcher);
            let _ = thread.join();
        }
        // `unblock` ends `incoming_requests`, which returns `serve_loop`.
        if let Some(server) = &self.server {
            server.unblock();
        }
        if let Some(thread) = self.serve_thread.take() {
            let _ = thread.join();
        }
        // Drop our last `Server` reference — everything this handle owns. `take()` also makes
        // a second `stop()` call (reachable from both `shutdown(self)` and `Drop` on the same
        // value) a safe no-op. Note this does *not* guarantee the OS-level port is free the
        // instant this returns: tiny_http's own `Drop for Server` signals its internal accept
        // thread but doesn't wait for it to exit (see the test, which is the one place that
        // postcondition actually matters).
        self.server.take();
    }
}

impl Drop for ServeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Serve `project_dir` on an OS-assigned loopback port, returning once bound.
///
/// The non-blocking counterpart to [`run_serve`], for hosts embedding many sites in one
/// process. Both build from the same `setup`, so the CLI and the embedded path cannot drift.
///
/// Editing is on (loopback-derived) — the writable default. A host that wants a
/// read-only site calls [`serve_handle_with`] with `editable = false`.
pub fn serve_handle(project_dir: &Path) -> Result<ServeHandle> {
    serve_handle_with(project_dir, true)
}

/// Serve `project_dir` on an OS-assigned loopback port, choosing whether inline
/// editing is available.
///
/// `editable = true` is [`serve_handle`]'s writable default (edit stays
/// loopback-derived, which on the loopback bind means on). `editable = false`
/// forces edit capability off regardless of the loopback bind: no `/__edit`
/// endpoint, no editor assets, and no editor scaffolding injected into pages —
/// a read-only embedded site. The flag is passed to `setup`, the single place
/// edit capability is decided.
pub fn serve_handle_with(project_dir: &Path, editable: bool) -> Result<ServeHandle> {
    let Serving {
        server,
        state,
        docs,
        watcher,
    } = setup(project_dir, "127.0.0.1", None, editable)?;

    let port = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .ok_or_else(|| anyhow!("serve bound a non-IP address"))?;

    let server = Arc::new(server);
    let loop_server = Arc::clone(&server);
    let serve_thread = std::thread::spawn(move || serve_loop(&loop_server, state, docs));

    Ok(ServeHandle {
        port,
        server: Some(server),
        serve_thread: Some(serve_thread),
        watcher,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn request_url_normalizes_paths() {
        assert_eq!(request_url("/"), "index.html");
        assert_eq!(request_url(""), "index.html");
        assert_eq!(request_url("/cli/tar.html"), "cli/tar.html");
        assert_eq!(request_url("/cli/"), "cli/index.html");
    }

    #[test]
    fn bind_server_none_picks_a_free_ephemeral_port() {
        // No --port: the OS assigns a free port, so the bound address must be
        // non-zero and reachable.
        let server = bind_server("127.0.0.1", None).expect("ephemeral bind");
        let port = server.server_addr().to_ip().unwrap().port();
        assert_ne!(port, 0, "ephemeral bind must resolve to a real port");
    }

    #[test]
    fn bind_server_explicit_taken_port_errors() {
        // --port N honors intent: if N is already taken, binding it again is a
        // hard error rather than silently falling back to another port.
        let held = bind_server("127.0.0.1", None).expect("hold a port");
        let taken = held.server_addr().to_ip().unwrap().port();
        let err = bind_server("127.0.0.1", Some(taken));
        assert!(err.is_err(), "rebinding a taken explicit port must error");
    }

    #[test]
    fn content_type_by_extension() {
        assert_eq!(content_type("a.html"), "text/html; charset=utf-8");
        assert_eq!(content_type("a.css"), "text/css; charset=utf-8");
        assert_eq!(content_type("a.png"), "image/png");
        assert_eq!(content_type("a.unknown"), "application/octet-stream");
    }

    #[test]
    fn inject_reload_inserts_once_before_body_close() {
        let out = inject_reload("<body>hi</body>", 0);
        assert!(out.contains("/__reload"));
        assert!(out.contains("hi"));
        // The script is spliced in immediately before "</body>", so the
        // original closing tag is untouched and still ends the output.
        assert!(out.ends_with("</body>"));
        assert_eq!(out.matches("/__reload").count(), 1);
    }

    #[test]
    fn inject_reload_bakes_the_build_epoch_as_baseline() {
        // The baseline must be the page's build epoch, not "unset" — a stale
        // first-poll baseline (the bug this guards against) would swallow an
        // edit that lands between page load and the first /__reload poll.
        let out = inject_reload("<body>hi</body>", 7);
        assert!(out.contains(r#"var e = "7""#), "script: {out}");
        assert!(
            !out.contains("=== null"),
            "no first-poll baseline logic: {out}"
        );
    }

    #[test]
    fn inject_editor_puts_the_toggle_in_the_topbar_not_a_content_header() {
        let html = "<head></head><body><header class=\"topbar\"></header>\
                    <main id=\"doc\"><header>raw</header></main></body>";
        let out = inject_editor(html, "{}", "/");
        let toggle = out.find("edit-toggle").expect("toggle injected");
        assert!(
            toggle < out.find("id=\"doc\"").unwrap(),
            "toggle landed in page content: {out}"
        );
        assert!(out.find("<link").unwrap() < out.find("</head>").unwrap());
    }

    #[test]
    fn is_safe_rejects_traversal() {
        assert!(is_safe("cli/tar.html"));
        assert!(!is_safe("../secret"));
        assert!(!is_safe("a/../../b"));
    }

    fn sample_state(excluder: Excluder) -> Arc<RwLock<ServedSite>> {
        let mut pages = HashMap::new();
        pages.insert(
            "index.html".to_string(),
            inject_reload("<body>Hello</body>", 0),
        );
        Arc::new(RwLock::new(ServedSite {
            pages,
            epoch: 0,
            excluder: Arc::new(excluder),
            root_assets: HashMap::new(),
            editable: HashMap::new(),
            edit_enabled: false,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }))
    }

    fn get(addr: std::net::SocketAddr, path: &str) -> String {
        get_with_host(addr, path, &addr.to_string())
    }

    fn get_with_host(addr: std::net::SocketAddr, path: &str, host: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    }

    fn post(addr: std::net::SocketAddr, path: &str, body: &str) -> String {
        post_with_headers(addr, path, body, &[])
    }

    fn post_with_headers(
        addr: std::net::SocketAddr,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        // A browser always sends the address it connected to as `Host`; a
        // test that passes its own `Host` replaces it.
        let mut extra = String::new();
        if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("Host")) {
            extra.push_str(&format!("Host: {addr}\r\n"));
        }
        for (name, value) in headers {
            extra.push_str(&format!("{name}: {value}\r\n"));
        }
        let req = format!(
            "POST {path} HTTP/1.1\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn serves_page_and_reload_endpoint() {
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        // A scoped scratch dir, not the real `/tmp`: `Excluder::new` walks
        // `docs_dir` looking for `.gitignore` files, so pointing it at `/tmp`
        // itself walks every file under it (and would walk a whole git repo
        // if any `/tmp` ancestor ever became one).
        let docs =
            std::env::temp_dir().join(format!("compositor-serve-basic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&docs);
        std::fs::create_dir_all(&docs).unwrap();
        let state = sample_state(Excluder::new(&docs, &docs, &[]));
        let docs_for_thread = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs_for_thread));

        let page = get(addr, "/");
        assert!(page.contains("200 OK"), "page resp: {page}");
        assert!(page.contains("Hello"));
        assert!(page.contains("/__reload"));
        // Live content must be uncacheable, or a browser/proxy cache defeats
        // live-reload (see `respond`).
        assert!(
            page.to_lowercase().contains("cache-control: no-store"),
            "page resp: {page}"
        );

        let reload = get(addr, "/__reload");
        assert!(reload.contains("200 OK"));
        assert!(reload.trim_end().ends_with('0')); // epoch 0
                                                   // The liveness poll especially must never be cached.
        assert!(
            reload.to_lowercase().contains("cache-control: no-store"),
            "reload resp: {reload}"
        );

        std::fs::remove_dir_all(&docs).ok();
    }

    #[test]
    fn decodes_paths_and_refuses_foreign_hosts() {
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let docs =
            std::env::temp_dir().join(format!("compositor-serve-decode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&docs);
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("my café.png"), b"PNG").unwrap();
        let state = sample_state(Excluder::new(&docs, &docs, &[]));
        state
            .write()
            .unwrap()
            .pages
            .insert("Meeting Notes.html".into(), "<body>Notes</body>".into());
        let docs_for_thread = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs_for_thread));

        let page = get(addr, "/Meeting%20Notes.html");
        assert!(
            page.contains("200 OK") && page.contains("Notes"),
            "spaced page: {page}"
        );
        let asset = get(addr, "/my%20caf%C3%A9.png");
        assert!(asset.contains("200 OK"), "non-ASCII asset: {asset}");
        let escape = get(addr, "/%2e%2e%2fsecret");
        assert!(
            !escape.contains("200 OK"),
            "encoded traversal must not resolve: {escape}"
        );

        let rebound = get_with_host(addr, "/Meeting%20Notes.html", "evil.example");
        assert!(
            rebound.contains("403"),
            "a foreign Host must be refused: {rebound}"
        );

        std::fs::remove_dir_all(&docs).ok();
    }

    #[test]
    fn serves_embedded_shell_css() {
        let docs = std::path::PathBuf::from(".");
        let state = sample_state(Excluder::new(&docs, &docs, &[]));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs));
        let css = get(addr, "/assets/compositor.css");
        assert!(css.contains(".topbar"));
    }

    #[test]
    fn serves_embedded_shell_js() {
        let docs = std::path::PathBuf::from(".");
        let state = sample_state(Excluder::new(&docs, &docs, &[]));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs));
        let js = get(addr, "/assets/compositor.js");
        assert!(js.contains("addEventListener"));
    }

    #[test]
    fn editor_assets_served_only_when_edit_enabled() {
        let docs = std::path::PathBuf::from(".");
        // edit_enabled = true -> served
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&docs, &docs, &[])),
            root_assets: HashMap::new(),
            editable: HashMap::new(),
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let s = std::sync::Arc::clone(&server);
        let d = docs.clone();
        std::thread::spawn(move || serve_loop(&s, state, d));
        assert!(get(addr, "/assets/editor.js").contains("200 OK"));

        // reload script exposes the suppress hook.
        assert!(reload_script(3).contains("__compositorBeforeReload"));
    }

    #[test]
    fn on_demand_asset_honors_exclude() {
        // An asset under an excluded prefix must not be servable by direct
        // URL, even though it sits right on disk under `docs` — the whole
        // point of `exclude` is to hide a tree, and the on-demand asset
        // branch used to bypass it entirely (a network exposure under
        // `serve --host 0.0.0.0`). A kept, non-excluded asset must still
        // serve normally.
        let tmp =
            std::env::temp_dir().join(format!("compositor-serve-excl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("superpowers")).unwrap();
        std::fs::create_dir_all(tmp.join("guides")).unwrap();
        std::fs::write(tmp.join("superpowers/note.txt"), "secret").unwrap();
        std::fs::write(tmp.join("guides/kept.txt"), "public").unwrap();

        let state = sample_state(Excluder::new(&tmp, &tmp, &["superpowers/".to_string()]));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let docs_for_thread = tmp.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs_for_thread));

        let excluded = get(addr, "/superpowers/note.txt");
        assert!(
            excluded.contains("404"),
            "excluded asset must not be served: {excluded}"
        );

        let kept = get(addr, "/guides/kept.txt");
        assert!(kept.contains("200 OK"), "kept asset resp: {kept}");
        assert!(kept.contains("public"), "kept asset resp: {kept}");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn on_demand_asset_honors_gitignore() {
        // Same exposure as `on_demand_asset_honors_exclude`, via the other rule:
        // a gitignored tree must not be servable by direct URL either, or
        // `serve --host 0.0.0.0` hands out the scratch the rule exists to hide.
        let tmp = std::env::temp_dir().join(format!("compositor-serve-gi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        std::fs::create_dir_all(tmp.join("superpowers")).unwrap();
        std::fs::create_dir_all(tmp.join("guides")).unwrap();
        std::fs::write(tmp.join(".gitignore"), "superpowers/\n").unwrap();
        std::fs::write(tmp.join("superpowers/note.txt"), "secret").unwrap();
        std::fs::write(tmp.join("guides/kept.txt"), "public").unwrap();

        // No `exclude` patterns at all: gitignore alone must hide the tree.
        let state = sample_state(Excluder::new(&tmp, &tmp, &[]));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let docs_for_thread = tmp.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs_for_thread));

        let excluded = get(addr, "/superpowers/note.txt");
        assert!(
            excluded.contains("404"),
            "gitignored asset must not be served: {excluded}"
        );

        let kept = get(addr, "/guides/kept.txt");
        assert!(kept.contains("200 OK"), "kept asset resp: {kept}");
        assert!(kept.contains("public"), "kept asset resp: {kept}");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn on_demand_docs_asset_wins_a_root_asset_url_collision() {
        // Same global constraint as `build.rs`'s
        // `docs_asset_wins_a_url_collision_with_a_repo_root_asset`, over HTTP:
        // when a docs-dir file and a `root_assets` entry (a repo-root README/CLAUDE
        // image) claim the same site url, docs wins. The whole mechanism here is
        // `handle`'s on-demand docs branch running — and returning — before the
        // `root_assets` branch; reorder those two and this test must catch it.
        let tmp =
            std::env::temp_dir().join(format!("compositor-serve-collision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("images")).unwrap();
        std::fs::write(tmp.join("images/logo.png"), "DOCS").unwrap();

        let outside = std::env::temp_dir().join(format!(
            "compositor-serve-collision-outside-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("logo.png"), "OUTSIDE").unwrap();

        let mut root_assets = HashMap::new();
        root_assets.insert("images/logo.png".to_string(), outside.join("logo.png"));
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &tmp, &[])),
            root_assets,
            editable: HashMap::new(),
            edit_enabled: false,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));

        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let docs_for_thread = tmp.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs_for_thread));

        let resp = get(addr, "/images/logo.png");
        assert!(resp.contains("200 OK"), "resp: {resp}");
        assert!(
            resp.contains("DOCS"),
            "on-disk docs content must win: {resp}"
        );
        assert!(!resp.contains("OUTSIDE"), "resp: {resp}");

        std::fs::remove_dir_all(&tmp).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn rebuild_bumps_epoch_and_swaps_content() {
        let tmp = std::env::temp_dir().join(format!("compositor-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("index.md"), "# One").unwrap();

        let cfg = SiteConfig {
            site_name: "T".to_string(),
            docs_dir: Some("docs".to_string()),
            ..Default::default()
        };
        let excluder = Arc::new(Excluder::new(&tmp, &docs, &[]));
        let mut site = build_site(&docs, LinkPolicy::Lenient, &excluder, false).unwrap();
        let (pages, root_assets, editable) =
            build_pages(&cfg, &mut site, &tmp, 0, &excluder, false).unwrap();
        let state = RwLock::new(ServedSite {
            pages,
            epoch: 0,
            excluder,
            root_assets,
            editable,
            edit_enabled: false,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        });
        assert!(state.read().unwrap().pages["index.html"].contains("One"));

        // A change lands; one rebuild must swap content and advance the epoch.
        std::fs::write(docs.join("index.md"), "# Two").unwrap();
        rebuild_into(&state, &cfg, &docs, &tmp);

        {
            let s = state.read().unwrap();
            assert_eq!(s.epoch, 1);
            assert!(s.pages["index.html"].contains("Two"));
            assert!(!s.pages["index.html"].contains("One"));
            // The served page's baked baseline must agree with the new epoch
            // that /__reload will report — this is the invariant the bug
            // broke (baseline from the first poll, not the build epoch).
            assert!(
                s.pages["index.html"].contains(r#"var e = "1""#),
                "page: {}",
                s.pages["index.html"]
            );
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn dropping_the_watcher_ends_the_rebuild_thread() {
        // The rebuild thread must terminate when its watcher is dropped. If it doesn't,
        // a host app that stops a site leaks a thread + an inotify/FSEvents handle per stop.
        // Failure mode is a hang on join(), not an assert — that is the bug.
        let tmp = std::env::temp_dir().join(format!("compositor-watcher-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Hi\n").unwrap();

        let cfg = SiteConfig::load(&tmp).unwrap();
        let docs = cfg.docs_path(&tmp);
        let state = sample_state(Excluder::new(&tmp, &docs, &[]));
        let (watcher, thread) =
            spawn_watcher(state, cfg, docs, tmp.clone()).expect("watcher starts");

        drop(watcher);
        thread
            .join()
            .expect("rebuild thread must exit once its watcher is dropped");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn spawn_watcher_returns_none_when_the_path_cannot_be_watched() {
        // The `None` branch is what `ServeHandle::live_reload()` reports as `false`, so it has to
        // be reachable for that report to mean anything. Watching a path that does not exist is
        // the forceable version of "the watcher failed to start".
        let missing =
            std::env::temp_dir().join(format!("compositor-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);

        let cfg = SiteConfig {
            site_name: "T".to_string(),
            ..Default::default()
        };
        let state = sample_state(Excluder::new(&missing, &missing, &[]));
        assert!(
            spawn_watcher(state, cfg, missing.clone(), missing).is_none(),
            "watching a non-existent dir must disable live-reload, not succeed"
        );
    }

    #[test]
    fn serve_handle_reports_live_reload_state() {
        // A bound port must not be mistaken for a live site: the host has no other signal that
        // live-reload died (the failure only ever went to stderr, which an embedded host never
        // sees), so the handle has to say so itself.
        let tmp = std::env::temp_dir().join(format!("compositor-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Live\n").unwrap();

        let h = serve_handle(&tmp).expect("serve_handle binds");
        assert!(
            h.live_reload(),
            "a watchable docs tree must report live-reload running"
        );
        h.shutdown();

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn serve_handle_reports_a_dead_request_loop() {
        // tiny_http's accept thread keeps taking connections while the handle holds the
        // `Server`, so a TCP probe succeeds against a dead request loop; `serving()` must not.
        let tmp = std::env::temp_dir().join(format!("compositor-serving-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Serving\n").unwrap();

        let h = serve_handle(&tmp).expect("serve_handle binds");
        assert!(h.serving(), "a fresh handle is serving");
        h.server.as_ref().unwrap().unblock();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while h.serving() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!h.serving(), "an exited request loop reports not serving");
        h.shutdown();

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn serve_handle_serves_then_releases_the_port() {
        let tmp = std::env::temp_dir().join(format!("compositor-handle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Handle\n").unwrap();

        let h = serve_handle(&tmp).expect("serve_handle binds");
        let port = h.port;
        assert!(port > 0, "an ephemeral port must be reported");

        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let page = get(addr, "/");
        assert!(page.contains("200 OK"), "page resp: {page}");
        assert!(
            page.contains("/__reload"),
            "live-reload must be injected: {page}"
        );

        h.shutdown();

        // This proves `ServeHandle` released its `Server` — the leak this plan exists to
        // prevent. (It does *not* prove the serve thread exited; `shutdown()`'s internal
        // `serve_thread.join()` already does that, and the serve thread never held the
        // listener in the first place — tiny_http's own internal accept thread does.)
        //
        // That accept thread is why this needs a retry rather than a single bind: `Drop for
        // Server` signals the accept thread and self-connects to unblock its blocking
        // `accept()` call, then returns immediately — it does not wait for that thread to
        // observe the signal, break its loop, and actually drop the `TcpListener`, which is
        // what releases the OS-level port. So the port's release is asynchronous relative to
        // `shutdown()` returning. Retrying the bind *is* the fix: the retry and the assertion
        // are the same operation, so there is no separate probe-then-assert gap for another
        // test (this file binds `127.0.0.1:0` in several places, running in parallel) to steal
        // the port in between. Bounded, not indefinite — a hang here is a real regression, not
        // something to paper over with a longer sleep.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let rebound = loop {
            match tiny_http::Server::http(("127.0.0.1", port)) {
                Ok(s) => break Some(s),
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break None,
            }
        };
        assert!(rebound.is_some(), "port {port} still bound after shutdown");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn loopback_hosts_enable_editing_others_do_not() {
        assert!(host_is_loopback("127.0.0.1"));
        assert!(host_is_loopback("localhost"));
        assert!(host_is_loopback("::1"));
        assert!(host_is_loopback("127.5.5.5")); // whole 127/8 is loopback
        assert!(!host_is_loopback("0.0.0.0"));
        assert!(!host_is_loopback("::"));
        assert!(!host_is_loopback("192.168.1.10"));
        assert!(!host_is_loopback("example.com")); // unknown name -> not editable
    }

    #[test]
    fn edit_pages_carry_toggle_and_payload_and_map_source() {
        let tmp = std::env::temp_dir().join(format!("comp-editpages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("index.md"), "# One\n\npara\n").unwrap();
        let cfg = SiteConfig {
            site_name: "T".into(),
            docs_dir: Some("docs".into()),
            ..Default::default()
        };
        let ex = Arc::new(Excluder::new(&tmp, &docs, &[]));

        let mut site = build_site(&docs, LinkPolicy::Lenient, &ex, true).unwrap();
        let (pages, _root, editable) = build_pages(&cfg, &mut site, &tmp, 0, &ex, true).unwrap();

        let idx = &pages["index.html"];
        assert!(
            idx.contains(r#"class="edit-toggle"#),
            "toggle injected: {idx}"
        );
        assert!(idx.contains(r#"id="__editsrc""#), "payload injected");
        assert!(idx.contains("editor.js"), "editor script injected");
        assert_eq!(
            editable["index.html"],
            docs.join("index.md"),
            "url maps to source file"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn build_pages_without_edit_are_clean() {
        let tmp = std::env::temp_dir().join(format!("comp-noedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("index.md"), "# One\n").unwrap();
        let cfg = SiteConfig {
            site_name: "T".into(),
            docs_dir: Some("docs".into()),
            ..Default::default()
        };
        let ex = Arc::new(Excluder::new(&tmp, &docs, &[]));
        let mut site = build_site(&docs, LinkPolicy::Lenient, &ex, false).unwrap();
        let (pages, _root, editable) = build_pages(&cfg, &mut site, &tmp, 0, &ex, false).unwrap();
        assert!(!pages["index.html"].contains("edit-toggle"));
        assert!(!pages["index.html"].contains("editor.js"));
        assert!(editable.is_empty());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_writes_only_mapped_urls_on_loopback() {
        let tmp = std::env::temp_dir().join(format!("comp-editep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n\npara\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        // A mapped url writes the file.
        let ok = post(
            addr,
            "/__edit",
            r##"{"url":"index.html","source":"# Edited\n\npara\n","base":"# One\n\npara\n"}"##,
        );
        assert!(ok.contains("200 OK"), "resp: {ok}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# Edited\n\npara\n");

        // A base that is no longer what is on disk is a conflict, and the file is untouched.
        let stale = post(
            addr,
            "/__edit",
            r##"{"url":"index.html","source":"# Mine\n","base":"# One\n\npara\n"}"##,
        );
        assert!(stale.contains("409"), "resp: {stale}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# Edited\n\npara\n");
        // The refusal carries what is on disk now.
        assert!(
            stale.contains(r##""current":"# Edited\n\npara\n""##),
            "resp: {stale}"
        );
        // The write kept the version it replaced.
        let kept: Vec<String> = std::fs::read_dir(history_dir().unwrap())
            .unwrap()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .filter(|f| f.path().extension().is_some_and(|e| e == "md"))
            .map(|f| std::fs::read_to_string(f.path()).unwrap())
            .collect();
        assert!(
            kept.iter().any(|k| k == "# One\n\npara\n"),
            "kept: {kept:?}"
        );

        // An unmapped url is refused — cannot write an arbitrary path.
        let bad = post(
            addr,
            "/__edit",
            r#"{"url":"../etc/x.html","source":"pwn","base":""}"#,
        );
        assert!(bad.contains("403"), "resp: {bad}");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn repo_root_pages_enter_editable_map_and_map_to_repo_root_files() {
        let tmp = std::env::temp_dir().join(format!("comp-rootedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("page.md"), "# P\n\nx\n").unwrap();
        std::fs::write(tmp.join("README.md"), "# R\n\nreadme body\n").unwrap();
        std::fs::write(tmp.join("CLAUDE.md"), "# C\n\nclaude body\n").unwrap();
        std::fs::write(tmp.join("AGENTS.md"), "# A\n\nagents body\n").unwrap();
        let cfg = SiteConfig {
            site_name: "T".into(),
            docs_dir: Some("docs".into()),
            ..Default::default()
        };
        let ex = Arc::new(Excluder::new(&tmp, &docs, &[]));

        let mut site = build_site(&docs, LinkPolicy::Lenient, &ex, true).unwrap();
        let (_pages, _root, editable) = build_pages(&cfg, &mut site, &tmp, 0, &ex, true).unwrap();

        assert_eq!(editable["index.html"], tmp.join("README.md"));
        assert_eq!(editable["CLAUDE.html"], tmp.join("CLAUDE.md"));
        assert_eq!(editable["AGENTS.html"], tmp.join("AGENTS.md"));

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn generated_index_and_promoted_alias_stay_out_of_editable_map() {
        let tmp = std::env::temp_dir().join(format!("comp-aliasedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        // A docs-root `home.md` is promoted to `/` (tier 2) and is editable at
        // its own url; the `/`-alias itself must not become independently
        // writable.
        std::fs::write(docs.join("home.md"), "# H\n\nh\n").unwrap();
        let cfg = SiteConfig {
            site_name: "T".into(),
            docs_dir: Some("docs".into()),
            ..Default::default()
        };
        let ex = Arc::new(Excluder::new(&tmp, &docs, &[]));

        let mut site = build_site(&docs, LinkPolicy::Lenient, &ex, true).unwrap();
        let (_pages, _root, editable) = build_pages(&cfg, &mut site, &tmp, 0, &ex, true).unwrap();

        assert!(
            !editable.contains_key("index.html"),
            "the / alias is read-only; edit home.md at its own url: {editable:?}"
        );
        assert!(
            editable.contains_key("home.html"),
            "the promoted page is editable at its own url: {editable:?}"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_writes_repo_root_claude_md() {
        let tmp = std::env::temp_dir().join(format!("comp-rootwrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("page.md"), "# P\n").unwrap();
        let claude = tmp.join("CLAUDE.md");
        std::fs::write(&claude, "# C\n\nold body\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("CLAUDE.html".to_string(), claude.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        let ok = post(
            addr,
            "/__edit",
            r##"{"url":"CLAUDE.html","source":"# C\n\nnew body\n","base":"# C\n\nold body\n"}"##,
        );
        assert!(ok.contains("200 OK"), "resp: {ok}");
        assert_eq!(
            std::fs::read_to_string(&claude).unwrap(),
            "# C\n\nnew body\n"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_refuses_cross_origin_and_writes_nothing() {
        // Editing is on-by-default on loopback, and a simple/`text/plain` POST
        // is a CORS request needing no preflight — so a hostile page the user
        // visits could cross-origin `fetch` `/__edit` and overwrite files. The
        // same-origin gate must refuse a `Sec-Fetch-Site: cross-site` POST
        // (`403`, no write) while the browser's own same-origin save — and a
        // non-browser client sending no such header — still writes.
        let tmp = std::env::temp_dir().join(format!("comp-editep-xorigin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n\npara\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        // Cross-site is refused and must not touch the file.
        let bad = post_with_headers(
            addr,
            "/__edit",
            r##"{"url":"index.html","source":"# HACKED\n","base":"# One\n\npara\n"}"##,
            &[("Sec-Fetch-Site", "cross-site")],
        );
        assert!(bad.contains("403"), "cross-site must be refused: {bad}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# One\n\npara\n");

        // The editor's own same-origin save still writes.
        let ok = post_with_headers(
            addr,
            "/__edit",
            r##"{"url":"index.html","source":"# Edited\n\npara\n","base":"# One\n\npara\n"}"##,
            &[("Sec-Fetch-Site", "same-origin")],
        );
        assert!(ok.contains("200 OK"), "same-origin must write: {ok}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# Edited\n\npara\n");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_rejects_malformed_json_and_writes_nothing() {
        let tmp = std::env::temp_dir().join(format!("comp-editep-badjson-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n\npara\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        let resp = post(addr, "/__edit", "not json");
        assert!(resp.contains("400"), "resp: {resp}");
        // A parse failure must not touch the file at all.
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# One\n\npara\n");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_rejects_oversized_body_and_writes_nothing() {
        let tmp = std::env::temp_dir().join(format!("comp-editep-oversize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n\npara\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        // One byte over the cap: `take(MAX_EDIT_BODY + 1)` reads exactly that
        // many bytes off the wire regardless of the (larger) Content-Length,
        // so the length check trips even though the body isn't valid JSON.
        let oversized = "a".repeat((MAX_EDIT_BODY + 1) as usize);
        let resp = post(addr, "/__edit", &oversized);
        assert!(resp.contains("400"), "resp: {resp}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# One\n\npara\n");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_500s_on_write_failure_and_keeps_serving() {
        let tmp = std::env::temp_dir().join(format!("comp-editep-ioerr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        // An existing page in a read-only directory: the base check passes, and
        // the atomic write's temp-sibling `fs::write` fails with an IO error.
        let ro = docs.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        let page = ro.join("page.md");
        std::fs::write(&page, "orig").unwrap();
        let set_mode = |mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o555);

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), page.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        let resp = post(
            addr,
            "/__edit",
            r#"{"url":"index.html","source":"still alive","base":"orig"}"#,
        );
        set_mode(0o755);
        assert!(resp.contains("500"), "resp: {resp}");
        assert_eq!(
            std::fs::read_to_string(&page).unwrap(),
            "orig",
            "write must not have landed"
        );

        // The failed write must not have taken the serve loop down: the same
        // connection-per-request loop must still answer the next request.
        let again = get(addr, "/__reload");
        assert!(again.contains("200 OK"), "resp after failure: {again}");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_409s_when_the_page_was_deleted() {
        let tmp = std::env::temp_dir().join(format!("comp-editep-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        // Still mapped (the rebuild hasn't dropped it yet), but gone from disk.
        let gone = docs.join("gone.md");

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), gone.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs));

        let resp = post(
            addr,
            "/__edit",
            r#"{"url":"index.html","source":"x","base":"x"}"#,
        );
        assert!(resp.contains("409"), "resp: {resp}");
        assert!(!gone.exists(), "a deleted page must not be recreated");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_404s_when_edit_disabled() {
        let tmp = std::env::temp_dir().join(format!("comp-editep-disabled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n\npara\n").unwrap();

        // editable stays populated here only to prove the *enabled* flag,
        // not the map, is what gates the endpoint's existence — in real use
        // `build_pages` never populates `editable` when disabled either.
        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: false,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        let resp = post(
            addr,
            "/__edit",
            r#"{"url":"index.html","source":"pwn","base":""}"#,
        );
        assert!(resp.contains("404"), "resp: {resp}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# One\n\npara\n");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn edit_endpoint_rejects_non_post_and_falls_through_to_404() {
        let tmp =
            std::env::temp_dir().join(format!("comp-editep-getmethod-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n\npara\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        // GET must fall through to the ordinary 404 path, not be parsed as
        // an edit request — proves the method guard, not just that GET
        // can't carry a body.
        let resp = get(addr, "/__edit");
        assert!(resp.contains("404"), "resp: {resp}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# One\n\npara\n");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn serve_serves_a_repo_root_readme_asset() {
        let tmp =
            std::env::temp_dir().join(format!("compositor-serve-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::create_dir_all(tmp.join("images")).unwrap();
        std::fs::write(tmp.join("images/logo.png"), "PNGDATA").unwrap();
        std::fs::write(tmp.join("README.md"), "# P\n\n![logo](images/logo.png)\n").unwrap();
        std::fs::write(tmp.join("docs/guide.md"), "# Guide\n").unwrap();
        std::fs::write(
            tmp.join("compositor.toml"),
            "site_name = \"X\"\ndocs_dir = \"docs\"\n",
        )
        .unwrap();

        let h = serve_handle(&tmp).expect("serve_handle binds");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], h.port));

        let home = get(addr, "/");
        assert!(home.contains(r#"src="images/logo.png""#), "home: {home}");

        // The asset lives outside the docs dir, so the docs on-demand branch can
        // never find it — it must come from the recorded root-asset map.
        let img = get(addr, "/images/logo.png");
        assert!(img.contains("200 OK"), "img resp: {img}");
        assert!(img.contains("PNGDATA"), "img resp: {img}");

        h.shutdown();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn serve_with_an_invalid_out_dir_still_serves_docs_assets() {
        let tmp = std::env::temp_dir().join(format!("compositor-bad-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs/img")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Hi\n\n![a](img/a.png)\n").unwrap();
        std::fs::write(tmp.join("docs/img/a.png"), "PNGDATA").unwrap();
        std::fs::write(
            tmp.join("compositor.toml"),
            "site_name = \"X\"\ndocs_dir = \"docs\"\nout_dir = \".\"\n",
        )
        .unwrap();

        let h = serve_handle(&tmp).expect("serve binds when build would refuse its out_dir");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], h.port));
        let img = get(addr, "/img/a.png");
        assert!(img.contains("200 OK"), "img resp: {img}");

        h.shutdown();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn serve_handle_readonly_refuses_edit() {
        let tmp = std::env::temp_dir().join(format!("comp-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Hi\n").unwrap();

        let h = serve_handle_with(&tmp, false).expect("binds");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], h.port));
        let resp = post(
            addr,
            "/__edit",
            r#"{"url":"index.html","source":"x","base":""}"#,
        );
        assert!(
            resp.contains("404"),
            "read-only handle must not expose /__edit: {resp}"
        );
        // and no editor assets
        assert!(get(addr, "/assets/editor.js").contains("404"));
        h.shutdown();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn serve_handle_default_is_editable_on_loopback() {
        let tmp = std::env::temp_dir().join(format!("comp-rw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/index.md"), "# Hi\n\npara\n").unwrap();
        let h = serve_handle(&tmp).expect("binds");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], h.port));
        assert!(get(addr, "/assets/editor.js").contains("200 OK"));
        h.shutdown();
        std::fs::remove_dir_all(&tmp).ok();
    }
    #[test]
    fn on_demand_asset_never_serves_the_git_dir() {
        // A bare-folder site serves the repo root as its docs dir; `.git/` is
        // never gitignored, so it needs its own refusal or `serve --host
        // 0.0.0.0` hands out the repo's config and full history.
        let tmp = std::env::temp_dir().join(format!("compositor-serve-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        std::fs::write(tmp.join(".git/config"), "[remote]\n").unwrap();
        std::fs::write(tmp.join("kept.txt"), "public").unwrap();

        let state = sample_state(Excluder::new(&tmp, &tmp, &[]));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let docs_for_thread = tmp.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, docs_for_thread));

        let git = get(addr, "/.git/config");
        assert!(git.contains("404"), "git dir must not be served: {git}");
        assert!(get(addr, "/kept.txt").contains("200 OK"));

        std::fs::remove_dir_all(&tmp).ok();
    }
    #[test]
    fn edit_endpoint_refuses_a_non_loopback_host_and_writes_nothing() {
        // DNS rebinding: a hostile name re-pointed at 127.0.0.1 is same-origin
        // with itself, so its POST carries `Sec-Fetch-Site: same-origin` and an
        // `Origin` matching `Host` — every header-only check passes. Only the
        // `Host` name gives it away.
        let tmp = std::env::temp_dir().join(format!("comp-editep-rebind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let src = docs.join("index.md");
        std::fs::write(&src, "# One\n").unwrap();

        let mut editable = HashMap::new();
        editable.insert("index.html".to_string(), src.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        let body = r##"{"url":"index.html","source":"# HACKED\n","base":"# One\n"}"##;
        for (host, origin) in [
            ("evil.example:1", "http://evil.example:1"),
            ("127.0.0.1.evil.example", "http://127.0.0.1.evil.example"),
        ] {
            let bad = post_with_headers(
                addr,
                "/__edit",
                body,
                &[
                    ("Host", host),
                    ("Sec-Fetch-Site", "same-origin"),
                    ("Origin", origin),
                ],
            );
            assert!(bad.contains("403"), "Host {host} must be refused: {bad}");
            assert_eq!(std::fs::read_to_string(&src).unwrap(), "# One\n");
        }

        // Every loopback spelling a browser can send still writes.
        let port = addr.port();
        for host in [
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
            "localhost".to_string(),
        ] {
            let ok = post_with_headers(
                addr,
                "/__edit",
                &serde_json::json!({
                    "url": "index.html",
                    "source": "# Edited\n",
                    "base": std::fs::read_to_string(&src).unwrap(),
                })
                .to_string(),
                &[("Host", &host), ("Sec-Fetch-Site", "same-origin")],
            );
            assert!(ok.contains("200 OK"), "Host {host} must write: {ok}");
        }
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "# Edited\n");

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn host_header_is_loopback_strips_the_port() {
        assert!(host_header_is_loopback("127.0.0.1:8000"));
        assert!(host_header_is_loopback("LOCALHOST:1"));
        assert!(host_header_is_loopback("[::1]:8000"));
        assert!(host_header_is_loopback("[::1]"));
        assert!(!host_header_is_loopback("evil.example:8000"));
        assert!(!host_header_is_loopback("localhost.evil.example"));
        assert!(!host_header_is_loopback("0.0.0.0:8000"));
        assert!(!host_header_is_loopback(""));
    }
    #[cfg(unix)]
    #[test]
    fn edit_through_a_symlink_updates_the_target_and_keeps_the_link() {
        // `CLAUDE.md -> AGENTS.md` is the common one-file-two-names setup: dedup
        // hides AGENTS and the CLAUDE page is the editable one. Renaming a temp
        // file over the *link* would replace it with a regular file and leave
        // AGENTS.md stale, splitting what the author kept as one.
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("comp-editep-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let docs = tmp.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let agents = tmp.join("AGENTS.md");
        std::fs::write(&agents, "# A\n\nold\n").unwrap();
        std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o640)).unwrap();
        let claude = tmp.join("CLAUDE.md");
        std::os::unix::fs::symlink("AGENTS.md", &claude).unwrap();

        let mut editable = HashMap::new();
        editable.insert("CLAUDE.html".to_string(), claude.clone());
        let state = Arc::new(RwLock::new(ServedSite {
            pages: HashMap::new(),
            epoch: 0,
            excluder: Arc::new(Excluder::new(&tmp, &docs, &[])),
            root_assets: HashMap::new(),
            editable,
            edit_enabled: true,
            loopback_bind: true,
            out_dir: Some(PathBuf::from("site")),
        }));
        let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let d = docs.clone();
        let s = std::sync::Arc::clone(&server);
        std::thread::spawn(move || serve_loop(&s, state, d));

        let ok = post(
            addr,
            "/__edit",
            r##"{"url":"CLAUDE.html","source":"# A\n\nnew\n","base":"# A\n\nold\n"}"##,
        );
        assert!(ok.contains("200 OK"), "resp: {ok}");
        assert!(
            std::fs::symlink_metadata(&claude)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must survive the edit"
        );
        assert_eq!(std::fs::read_to_string(&agents).unwrap(), "# A\n\nnew\n");
        assert_eq!(
            std::fs::metadata(&agents).unwrap().permissions().mode() & 0o777,
            0o640,
            "the edited file keeps its permissions"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }
    #[test]
    fn edit_to_a_repo_root_readme_rebuilds_the_served_page() {
        // The repo-root README (served at `/`) lives outside a `docs/` subdir.
        // Unless its own edit triggers a rebuild, the served page and its
        // `#__editsrc` payload stay pre-edit, and the next block edit
        // reconstructs from that stale source — silently reverting this one.
        let tmp = std::env::temp_dir().join(format!("comp-root-rebuild-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/guide.md"), "# Guide\n").unwrap();
        std::fs::write(tmp.join("README.md"), "# R\n\nbefore\n").unwrap();

        let h = serve_handle(&tmp).expect("serve_handle binds");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], h.port));
        assert!(get(addr, "/").contains("before"));

        let ok = post_with_headers(
            addr,
            "/__edit",
            r##"{"url":"index.html","source":"# R\n\nafter\n","base":"# R\n\nbefore\n"}"##,
            &[("Sec-Fetch-Site", "same-origin")],
        );
        assert!(ok.contains("200 OK"), "resp: {ok}");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let home = loop {
            let home = get(addr, "/");
            if home.contains("after") || std::time::Instant::now() >= deadline {
                break home;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(home.contains("after"), "served page must rebuild: {home}");
        let reload = get(addr, "/__reload");
        let epoch = reload.rsplit("\r\n\r\n").next().unwrap_or("");
        assert_ne!(epoch.trim(), "0", "the edit must bump the epoch: {reload}");

        h.shutdown();
        std::fs::remove_dir_all(&tmp).ok();
    }
}

/// Sequences of saves, outside writes, outside deletes and rebuilds, driven
/// through `handle_edit` and `rebuild_into` with no watcher, checked after
/// every step against a model of the disk and the last-served snapshot.
#[cfg(test)]
mod edit_sequences {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Site url -> project-relative file: two docs pages and the repo-root
    /// README served at `/` (the a7827cf shape).
    const PAGES: [(&str, &str); 3] = [
        ("a.html", "docs/a.md"),
        ("b.html", "docs/b.md"),
        ("index.html", "README.md"),
    ];

    #[derive(Clone, Debug)]
    enum Op {
        OutsideWrite(usize),
        OutsideDelete(usize),
        Rebuild,
        /// `true` sends the served payload's source as the base; `false` a stale one.
        Edit(usize, bool),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0..PAGES.len()).prop_map(Op::OutsideWrite),
            (0..PAGES.len()).prop_map(Op::OutsideDelete),
            Just(Op::Rebuild),
            (0..PAGES.len(), any::<bool>()).prop_map(|(p, fresh)| Op::Edit(p, fresh)),
        ]
    }

    /// The `#__editsrc` source each url serves, for the urls that carry one.
    fn served(state: &RwLock<ServedSite>) -> BTreeMap<String, String> {
        let s = state.read().unwrap();
        let mut out = BTreeMap::new();
        for (url, html) in &s.pages {
            let open = r#"<script type="application/json" id="__editsrc">"#;
            let Some(at) = html.find(open) else { continue };
            let rest = &html[at + open.len()..];
            let json = &rest[..rest.find("</script>").unwrap()];
            let payload: serde_json::Value = serde_json::from_str(json).unwrap();
            out.insert(url.clone(), payload["source"].as_str().unwrap().to_string());
        }
        out
    }

    fn post(addr: SocketAddr, body: &str) -> u16 {
        let mut stream = TcpStream::connect(addr).unwrap();
        let req = format!(
            "POST /__edit HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp.split(' ').nth(1).unwrap().parse().unwrap()
    }

    fn disk(tmp: &Path) -> BTreeMap<usize, Option<String>> {
        (0..PAGES.len())
            .map(|i| (i, std::fs::read_to_string(tmp.join(PAGES[i].1)).ok()))
            .collect()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn saves_never_overwrite_or_resurrect_and_rebuilds_serve_the_disk(
            ops in prop::collection::vec(op(), 1..=12)
        ) {
            static N: AtomicUsize = AtomicUsize::new(0);
            let tmp = std::env::temp_dir().join(format!(
                "compositor-editseq-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("docs")).unwrap();
            for (i, (_, file)) in PAGES.iter().enumerate() {
                std::fs::write(tmp.join(file), format!("# P{i}\n\nstart\n")).unwrap();
            }
            let cfg = SiteConfig {
                site_name: "T".to_string(),
                docs_dir: Some("docs".to_string()),
                ..Default::default()
            };
            let docs = tmp.join("docs");
            let excluder = Arc::new(Excluder::new(&tmp, &docs, &[]));
            let mut site = build_site(&docs, LinkPolicy::Lenient, &excluder, true).unwrap();
            let (pages, root_assets, editable) =
                build_pages(&cfg, &mut site, &tmp, 0, &excluder, true).unwrap();
            let state = Arc::new(RwLock::new(ServedSite {
                pages,
                epoch: 0,
                excluder,
                root_assets,
                editable,
                edit_enabled: true,
                loopback_bind: true,
                out_dir: Some(tmp.join("site")),
            }));
            let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
            let addr = server.server_addr().to_ip().unwrap();
            let (s, st, d) = (Arc::clone(&server), Arc::clone(&state), docs.clone());
            let thread = std::thread::spawn(move || serve_loop(&s, st, d));

            // The model: what each file holds, and what each url last served.
            let mut model_disk = disk(&tmp);
            let mut model_served = served(&state);
            prop_assert_eq!(model_served.len(), PAGES.len(), "every page carries an editor");

            for (n, op) in ops.iter().enumerate() {
                match *op {
                    Op::OutsideWrite(i) => {
                        let body = format!("# P{i}\n\noutside {n}\n");
                        std::fs::write(tmp.join(PAGES[i].1), &body).unwrap();
                        model_disk.insert(i, Some(body));
                    }
                    Op::OutsideDelete(i) => {
                        let _ = std::fs::remove_file(tmp.join(PAGES[i].1));
                        model_disk.insert(i, None);
                    }
                    Op::Rebuild => {
                        rebuild_into(&state, &cfg, &docs, &tmp);
                        model_served = served(&state);
                        for (i, (url, _)) in PAGES.iter().enumerate() {
                            prop_assert_eq!(
                                model_served.get(*url),
                                model_disk[&i].as_ref(),
                                "after a rebuild {} serves its file as on disk",
                                url
                            );
                        }
                    }
                    Op::Edit(i, fresh) => {
                        let url = PAGES[i].0;
                        let base = match (fresh, model_served.get(url)) {
                            (true, Some(src)) => src.clone(),
                            _ => format!("stale {n}\n"),
                        };
                        let source = format!("# P{i}\n\nedit {n}\n");
                        let body = serde_json::json!({ "url": url, "source": source, "base": base });
                        let status = post(addr, &body.to_string());
                        let expected = if !model_served.contains_key(url) {
                            403
                        } else if model_disk[&i].as_deref() == Some(base.as_str()) {
                            200
                        } else {
                            409
                        };
                        prop_assert_eq!(status, expected, "step {}: {:?} via {:?}", n, op, ops);
                        if status == 200 {
                            model_disk.insert(i, Some(source));
                        }
                    }
                }
                prop_assert_eq!(&disk(&tmp), &model_disk, "step {}: {:?} via {:?}", n, op, ops);
            }
            server.unblock();
            thread.join().unwrap();
            std::fs::remove_dir_all(&tmp).ok();
        }
    }
}
