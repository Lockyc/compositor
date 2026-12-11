use ignore::gitignore::Gitignore;
use ignore::Match;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Decides whether a docs-tree path is kept out of the site. Three rules,
/// unioned:
///
/// - any `.git` path component, always — the git database is never site
///   content and no `.gitignore` names it, so a docs dir that *is* the repo
///   root would otherwise publish the repo's config and full history.
/// - `compositor.toml`'s `exclude` — docs-dir-relative path prefixes, for a
///   *tracked* tree that is kept in git but deliberately not published.
/// - the repo's `.gitignore` files — for *untracked* scratch, which is not site
///   content by definition.
///
/// Built once per build/rebuild and shared by every exclusion point (rendering,
/// asset-copy, `serve`'s on-demand assets), so the three cannot disagree.
///
/// **Repo `.gitignore` files only** — never the global `~/.config/git/ignore` or
/// `.git/info/exclude`. Those are machine-local, and honoring them would make
/// the same repo render differently on a laptop than on a build host. Every
/// input to a render stays in the tree.
pub struct Excluder {
    patterns: Vec<String>,
    /// Canonical, so `docs_dir.join(rel)` is anchored the way `.gitignore`
    /// patterns are. Falls back to the path as given if canonicalization fails.
    docs_dir: PathBuf,
    /// Canonical repo root, or `None` outside a git repo. Bounds the ancestor
    /// walk for a path with no docs-relative form (see `is_gitignored`).
    repo_root: Option<PathBuf>,
    /// One matcher per `.gitignore` file, sorted shallowest-first; matched
    /// deepest-first so a nested file wins, as in git.
    gitignores: Vec<Gitignore>,
    warnings: Vec<String>,
    /// The site's build output (`canonical_lenient`), set by `with_build_output`.
    /// In a bare folder it sits inside the docs dir: it and its `<out>.tmp-*`
    /// staging are kept out, or a build copies a site into itself.
    build_output: Option<PathBuf>,
}

impl Excluder {
    /// Keep out `out`, where the site is built, and its `<out>.tmp-*` staging,
    /// a killed build's included.
    pub fn with_build_output(mut self, out: &Path) -> Excluder {
        self.build_output = Some(canonical_lenient(out));
        self
    }

    fn in_build_output(&self, rel: &Path) -> bool {
        self.build_output
            .as_deref()
            .is_some_and(|out| is_build_output(&self.docs_dir.join(rel), out))
    }

    pub fn new(project_dir: &Path, docs_dir: &Path, patterns: &[String]) -> Excluder {
        let docs_dir = canonical(docs_dir);
        let repo_root = find_repo_root(&canonical(project_dir));
        let (gitignores, warnings) = match &repo_root {
            // Not a git repo, or a docs tree outside it: nothing is ignored.
            // Both are graceful, and the second is load-bearing — see
            // `collect_gitignores` on the panic this guards.
            Some(root) if docs_dir.starts_with(root) => collect_gitignores(root, &docs_dir),
            _ => (Vec::new(), Vec::new()),
        };
        Excluder {
            patterns: patterns.to_vec(),
            docs_dir,
            repo_root,
            gitignores,
            warnings,
            build_output: None,
        }
    }

    /// True when `rel` — a docs-dir-relative path to a **file** — is kept out.
    pub fn is_excluded(&self, rel: &Path) -> bool {
        if in_git_dir(rel) || self.in_build_output(rel) {
            return true;
        }
        // `exclude` first, so it wins over a gitignore `!negation`: it is
        // compositor's own config, and git has no say in overriding it.
        if matches_patterns(rel, &self.patterns) {
            return true;
        }
        // Lexical only — no disk access — so a `rel` that doesn't exist (an
        // on-demand asset request for a bogus URL) matches fine.
        self.is_ignored_under(&self.docs_dir.join(rel), false)
    }

    /// True when `rel` — a docs-dir-relative path to a **directory** — is kept
    /// out, so a walk can prune it (`WalkDir::filter_entry`) instead of visiting
    /// every file under `target/` or `.git/` only to exclude each one. By git's
    /// directory-pruning rule nothing under an excluded directory is included.
    pub fn is_excluded_dir(&self, rel: &Path) -> bool {
        in_git_dir(rel)
            || self.in_build_output(rel)
            || matches_patterns(rel, &self.patterns)
            || self.is_ignored_under(&self.docs_dir.join(rel), true)
    }

    /// True when an **absolute** path is hidden by a repo `.gitignore`.
    ///
    /// The gitignore half of `is_excluded`, for a path with no docs-relative
    /// form — an asset outside the docs tree, referenced by a repo-root README
    /// (see compositor's `root_assets`). The `exclude` patterns are
    /// docs-dir-relative by definition, so they do not apply here and are not
    /// consulted. Shares `is_ignored_under` with `is_excluded`, so git's
    /// directory-pruning rule holds identically on both paths.
    ///
    /// **Only the `.gitignore` files `new` collected are consulted** — the repo
    /// root, each directory between it and the docs dir, and each directory
    /// beneath the docs dir (see `collect_gitignores`). A `.gitignore` inside an
    /// *outside-docs* directory (a repo-root `images/.gitignore`) is not among
    /// them, so a rule only that file carries is not honored. The repo-root
    /// `.gitignore` — what actually hides scratch in practice — is.
    pub fn is_gitignored(&self, abs: &Path) -> bool {
        match &self.repo_root {
            Some(root) if abs.starts_with(root) => {
                in_git_dir(abs.strip_prefix(root).unwrap_or(abs))
                    || self.is_ignored_under(abs, false)
            }
            // Not a git repo, or a path outside it: nothing is ignored.
            _ => false,
        }
    }

    /// Resolve `abs` against the matcher chain, applying git's directory-pruning
    /// rule from the repo root down.
    ///
    /// Git's rule: "it is not possible to re-include a file if a parent
    /// directory of that file is excluded." Once an ancestor directory is itself
    /// ignored, git prunes the walk right there — it never reads a nested
    /// `.gitignore` inside it and never honors a deeper `!negation`, for the
    /// directory or anything under it. Walk `abs`'s ancestor directories
    /// shallow -> deep (the repo root's direct children down to the file's
    /// immediate parent) so the same short-circuit applies here: the moment one
    /// resolves to `Ignore`, the path is excluded regardless of what a nested
    /// rule would say.
    fn is_ignored_under(&self, abs: &Path, is_dir: bool) -> bool {
        let Some(base) = &self.repo_root else {
            return false;
        };
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut cur = abs.parent();
        while let Some(d) = cur {
            if d == base || !d.starts_with(base) {
                break;
            }
            dirs.push(d.to_path_buf());
            cur = d.parent();
        }
        dirs.reverse(); // shallow -> deep, matching git's top-down traversal
        for dir in &dirs {
            if self.matched(dir, true) == Some(true) {
                return true;
            }
        }
        // No ancestor directory is ignored, so the path's own rule (including a
        // `!negation`) governs normally.
        self.matched(abs, is_dir).unwrap_or(false)
    }

    /// Resolves `abs` itself — not its parents, which `is_ignored_under` walks —
    /// against the matcher chain, deepest-first, honoring the first non-`None`
    /// result — git's own precedence. `Some(true)` = ignored, `Some(false)` =
    /// explicitly whitelisted (`!negation`), `None` = no rule matched anywhere in
    /// the chain. A whitelisted parent directory (`!dir/`) says nothing about a
    /// file under it, which a shallower `*.md` still ignores, so a parent match
    /// must never stand in for the path's own.
    fn matched(&self, abs: &Path, is_dir: bool) -> Option<bool> {
        for gi in self.gitignores.iter().rev() {
            // A matcher governs only paths under its own directory.
            if !abs.starts_with(gi.path()) {
                continue;
            }
            match gi.matched(abs, is_dir) {
                Match::Ignore(_) => return Some(true),
                // An explicit `!negation` in the deepest matching file wins, as
                // in git — stop, don't fall through to a shallower rule.
                Match::Whitelist(_) => return Some(false),
                Match::None => {}
            }
        }
        None
    }

    /// Non-fatal `.gitignore` parse problems, for the CLI to print.
    ///
    /// A malformed `.gitignore` is lenient, unlike a malformed `compositor.toml`
    /// (a hard, named error): `.gitignore` is git's file, not compositor's
    /// config, and failing a docs build over a glob git itself tolerates would
    /// be hostile. `Gitignore::new` drops the bad glob and returns the rest.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// True when `path` is a file the site may publish as an asset: a regular
    /// file, or a symlink to one, whose canonical target stays inside the repo
    /// root (the docs dir outside a git repo) — the containment `RootAssets`
    /// applies. `build_site`'s asset set, `copy_assets` and `serve`'s on-demand
    /// branch all ask this, so a symlinked image builds exactly when it serves,
    /// and a link out of the tree (`docs/x -> /etc`) does neither.
    pub fn is_contained_file(&self, path: &Path) -> bool {
        let Ok(target) = std::fs::canonicalize(path) else {
            return false;
        };
        let bound = match &self.repo_root {
            Some(root) if self.docs_dir.starts_with(root) => root,
            _ => &self.docs_dir,
        };
        target.is_file() && target.starts_with(bound)
    }
}

/// Falling back to the path as given when canonicalization fails silently
/// disables every gitignore rule for this `Excluder` — the `starts_with`
/// guards in `is_excluded`/`matched` then compare a non-canonical path
/// against canonical matcher roots (e.g. macOS `/tmp` vs `/private/tmp`) and
/// never match. That is inert today, not by construction: every real call
/// site constructs the `Excluder` and then immediately calls
/// `render_core::site::build_site`, whose own `WalkDir::new(docs_dir)` hard-
/// errors on the very first entry when `docs_dir` is unreadable or absent —
/// the same condition that would make `canonicalize` fail here. So a broken
/// canonicalization never survives to decide anything; the build stops
/// first. If a future call site ever uses an `Excluder` without going
/// through `build_site` right after, this fallback becomes a live way to
/// silently stop respecting `.gitignore`.
pub fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `path` canonicalized through its deepest existing ancestor, so a not-yet-
/// created `out_dir` still compares against canonical roots (macOS `/tmp` is
/// `/private/tmp`). Components below that ancestor are appended as written;
/// `resolve_out_dir` has already refused `.`/`..`, so they are plain names.
pub fn canonical_lenient(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            return tail.iter().rev().fold(c, |acc: PathBuf, n| acc.join(n));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// True for `out` and for any `<out>.tmp-*` build scratch beside it.
fn is_build_output(path: &Path, out: &Path) -> bool {
    if path.starts_with(out) {
        return true;
    }
    let (Some(parent), Some(stem)) = (out.parent(), out.file_name()) else {
        return false;
    };
    let mut prefix = stem.to_owned();
    prefix.push(".tmp-");
    let prefix = prefix.to_string_lossy().into_owned();
    path.strip_prefix(parent)
        .ok()
        .and_then(|rel| rel.components().next())
        .and_then(|first| first.as_os_str().to_str())
        .is_some_and(|first| first.starts_with(&prefix))
}

/// True when `rel` is inside a git dir (this repo's or a nested one's), or is
/// the `.git` entry itself — in a linked worktree that entry is a file.
fn in_git_dir(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == ".git")
}

/// True when `rel` falls under any exclude pattern. Each pattern is a path
/// prefix matched component-wise, so `superpowers` excludes `superpowers/x.md`
/// and any nesting below it, but NOT a sibling like `superpowers-notes.md`. A
/// trailing slash on a pattern is ignored.
fn matches_patterns(rel: &Path, patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        let pat = p.trim().trim_start_matches("./").trim_end_matches('/');
        !pat.is_empty() && rel.starts_with(pat)
    })
}

/// The nearest ancestor of `start` (inclusive) containing a `.git`.
///
/// Keying off `.git` rather than assuming `project_dir` is the repo root makes
/// "not a git repo -> nothing ignored" an explicit graceful state, and handles a
/// `project_dir` nested inside a repo whose governing `.gitignore` sits above it
/// (git honors it there).
///
/// `.git` is tested as an *entry*, not a directory: in a linked worktree it is a
/// **file** pointing at the real git dir.
fn find_repo_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Whether a directory is ignored by `found`, deepest matcher first, as in git.
fn dir_ignored(found: &[Gitignore], dir: &Path) -> bool {
    let mut under: Vec<&Gitignore> = found
        .iter()
        .filter(|gi| dir.starts_with(gi.path()))
        .collect();
    under.sort_by_key(|gi| std::cmp::Reverse(gi.path().components().count()));
    for gi in under {
        match gi.matched_path_or_any_parents(dir, true) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => {}
        }
    }
    false
}

/// Every `.gitignore` that can govern a path under `docs_dir`: the repo root,
/// each directory between it and `docs_dir`, and each directory beneath it.
///
/// The walk below `docs_dir` prunes `.git` and any directory ignored by the
/// ancestor or docs-root `.gitignore` files (`target/`, `node_modules/`), so a
/// bare-folder site doesn't pay for them. A directory ignored only by a *nested*
/// `.gitignore` is still walked — that file is loaded after the walk — which is
/// wasted but harmless: `Excluder::is_excluded` prunes at the first ignored
/// ancestor before ever consulting a deeper matcher.
fn collect_gitignores(repo_root: &Path, docs_dir: &Path) -> (Vec<Gitignore>, Vec<String>) {
    let mut found: Vec<Gitignore> = Vec::new();
    let mut warnings = Vec::new();
    let mut load = |dir: &Path, found: &mut Vec<Gitignore>| {
        let file = dir.join(".gitignore");
        if !file.is_file() {
            return;
        }
        // `Gitignore::new` roots the matcher at the file's own parent, which is
        // what makes a nested `.gitignore` scope correctly. Do NOT swap this for
        // one `GitignoreBuilder` with several `add` calls: `add` parses patterns
        // relative to the *builder's* root, so a nested file's rules would be
        // silently mis-scoped to the repo root.
        let (gi, err) = Gitignore::new(&file);
        if let Some(e) = err {
            warnings.push(format!("{}: {e}", file.display()));
        }
        found.push(gi);
    };
    for dir in docs_dir
        .ancestors()
        .take_while(|d| d.starts_with(repo_root))
    {
        load(dir, &mut found);
    }
    // Walk below the docs dir without descending into `.git` or a directory the
    // docs dir's own and ancestor `.gitignore` files ignore (`target/`,
    // `node_modules/`): git never reads a `.gitignore` there, and walking them is
    // the whole cost on a bare-folder repo.
    let walk = WalkDir::new(docs_dir).into_iter().filter_entry(|e| {
        e.depth() == 0
            || !e.file_type().is_dir()
            || (e.file_name() != ".git" && !dir_ignored(&found, e.path()))
    });
    let mut below = Vec::new();
    for entry in walk.filter_map(Result::ok) {
        if entry.file_type().is_dir() && entry.depth() > 0 {
            below.push(entry.into_path());
        }
    }
    for dir in below {
        load(&dir, &mut found);
    }
    // Sort shallowest-first by depth so `.rev()` at match time is deepest-first.
    // WalkDir is depth-first, so its raw order interleaves depths across branches.
    found.sort_by_key(|gi| gi.path().components().count());
    (found, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// A scratch project dir, cleaned first. `git` = whether to create the
    /// `.git` entry that makes repo-root discovery find it. Root discovery only
    /// needs the entry to exist — no `git init`, no git binary dependency.
    fn project(name: &str, git: bool) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("compositor-excl-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("docs")).unwrap();
        if git {
            fs::create_dir_all(d.join(".git")).unwrap();
        }
        d
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn contained_file_follows_in_repo_symlinks_only() {
        use std::os::unix::fs::symlink;
        let d = project("contained", true);
        write(&d, "assets/logo.png", "png");
        write(&d, "docs/real.png", "png");
        symlink(d.join("assets/logo.png"), d.join("docs/logo.png")).unwrap();
        symlink("/etc/hosts", d.join("docs/hosts")).unwrap();
        fs::create_dir_all(d.join("docs/dir")).unwrap();
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(e.is_contained_file(&d.join("docs/real.png")));
        assert!(
            e.is_contained_file(&d.join("docs/logo.png")),
            "in-repo symlink"
        );
        assert!(
            !e.is_contained_file(&d.join("docs/hosts")),
            "escapes the repo"
        );
        assert!(!e.is_contained_file(&d.join("docs/dir")), "a directory");
        assert!(!e.is_contained_file(&d.join("docs/missing.png")));
        let _ = fs::remove_dir_all(&d);
    }

    // ---- `exclude` patterns (behaviour preserved from the free function) ----

    #[test]
    fn pattern_excludes_file_directly_under_dir() {
        let d = project("pat-direct", false);
        let e = Excluder::new(&d, &d.join("docs"), &["superpowers/".to_string()]);
        assert!(e.is_excluded(Path::new("superpowers/spec.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pattern_excludes_nested_file() {
        let d = project("pat-nested", false);
        let e = Excluder::new(&d, &d.join("docs"), &["inbox".to_string()]);
        assert!(e.is_excluded(Path::new("inbox/archive/note.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pattern_does_not_exclude_prefix_sibling() {
        let d = project("pat-sibling", false);
        let e = Excluder::new(&d, &d.join("docs"), &["superpowers".to_string()]);
        assert!(!e.is_excluded(Path::new("superpowers-notes.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn no_patterns_exclude_nothing() {
        let d = project("pat-empty", false);
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(!e.is_excluded(Path::new("inbox/note.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pattern_leaves_unrelated_path_alone() {
        let d = project("pat-unrelated", false);
        let e = Excluder::new(
            &d,
            &d.join("docs"),
            &["superpowers/".to_string(), "inbox/".to_string()],
        );
        assert!(!e.is_excluded(Path::new("guides/watch.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn dot_slash_prefixed_pattern_still_excludes() {
        let d = project("pat-dotslash", false);
        let e = Excluder::new(&d, &d.join("docs"), &["./superpowers/".to_string()]);
        assert!(e.is_excluded(Path::new("superpowers/spec.md")));
        let _ = fs::remove_dir_all(&d);
    }

    // ---- gitignore ----

    #[test]
    fn excluded_dirs_are_reported_for_pruning() {
        // Bare folder: the docs dir is the repo, so `target/` and `.git/` sit in it.
        let d = project("gi-dirs", true);
        write(&d, ".gitignore", "target/\n");
        write(&d, "target/debug/x.o", "x");
        let e = Excluder::new(&d, &d, &["drafts".to_string()]);
        assert!(e.is_excluded_dir(Path::new("target")));
        assert!(e.is_excluded_dir(Path::new(".git")));
        assert!(e.is_excluded_dir(Path::new("drafts")));
        assert!(!e.is_excluded_dir(Path::new("docs")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn gitignored_dir_is_excluded() {
        let d = project("gi-basic", true);
        write(&d, ".gitignore", "docs/superpowers/\n");
        write(&d, "docs/superpowers/note.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(e.is_excluded(Path::new("superpowers/note.md")));
        assert!(!e.is_excluded(Path::new("guides/watch.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn non_git_dir_excludes_nothing() {
        // A stray `.gitignore` in a non-repo means nothing to git, so it means
        // nothing here. This is the case a host app hits serving a bare
        // Markdown folder that was never a repo.
        let d = project("gi-nogit", false);
        write(&d, ".gitignore", "docs/superpowers/\n");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(!e.is_excluded(Path::new("superpowers/note.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn nested_gitignore_is_scoped_to_its_own_dir() {
        // `GitignoreBuilder::add` parses patterns relative to the *builder's*
        // root, so a single root-rooted matcher would read `secret.md` as
        // repo-root-relative and wrongly hide docs/secret.md too. One matcher
        // per file is what makes this pass.
        let d = project("gi-nested", true);
        write(&d, ".gitignore", "/target\n");
        write(&d, "docs/sub/.gitignore", "secret.md\n");
        write(&d, "docs/sub/secret.md", "x");
        write(&d, "docs/secret.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(e.is_excluded(Path::new("sub/secret.md")));
        assert!(!e.is_excluded(Path::new("secret.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn negation_cannot_re_include_under_an_ignored_dir() {
        // Git: "it is not possible to re-include a file if a parent directory
        // of that file is excluded." `docs/gen/` is ignored by the root
        // `.gitignore`, so git prunes there — it never even reads the nested
        // `docs/gen/.gitignore`'s `!keep.md`, and `git check-ignore` reports
        // `gen/keep.md` as IGNORED (via the root rule), not whitelisted.
        let d = project("gi-negate", true);
        write(&d, ".gitignore", "docs/gen/\n");
        write(&d, "docs/gen/.gitignore", "!keep.md\n");
        write(&d, "docs/gen/keep.md", "x");
        write(&d, "docs/gen/other.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(e.is_excluded(Path::new("gen/keep.md")));
        assert!(e.is_excluded(Path::new("gen/other.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn negation_cannot_re_include_a_single_ignored_file() {
        // Same rule, the more common shape: a directory is ignored and a
        // later line in the *same* file tries to re-include one file inside
        // it. Git still prunes at the directory and never reaches the `!`
        // line — `git check-ignore -v` reports this IGNORED via the
        // `docs/priv/` rule, not the `!docs/priv/index.md` one.
        let d = project("gi-negate-single", true);
        write(&d, ".gitignore", "docs/priv/\n!docs/priv/index.md\n");
        write(&d, "docs/priv/index.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(e.is_excluded(Path::new("priv/index.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn negation_works_when_no_ancestor_directory_is_ignored() {
        // The positive case: git *does* honor a `!negation` when nothing
        // above the file is excluded. This must keep working — the fix for
        // the two tests above must not turn `!` into a no-op generally.
        let d = project("gi-negate-plain", true);
        write(&d, ".gitignore", "docs/*.md\n!docs/keep.md\n");
        write(&d, "docs/keep.md", "x");
        write(&d, "docs/other.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(!e.is_excluded(Path::new("keep.md")));
        assert!(e.is_excluded(Path::new("other.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn exclude_pattern_wins_over_gitignore_negation() {
        // `exclude` is compositor's own config; git's `!negation` has no say
        // over it (see the comment in `is_excluded`). The `.gitignore` here
        // has a real, applicable `!x/y.md` whitelist for this exact path
        // (no ignored ancestor directory is in play), so this isolates the
        // `exclude`-vs-`!` precedence specifically: without the `exclude`
        // wins-first rule, the whitelist would keep the file.
        let d = project("gi-negate-vs-exclude", true);
        write(&d, "docs/.gitignore", "!x/y.md\n");
        write(&d, "docs/x/y.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &["x/".to_string()]);
        assert!(e.is_excluded(Path::new("x/y.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn patterns_and_gitignore_compose_as_a_union() {
        // Two rules, two jobs: gitignore hides untracked scratch, `exclude`
        // hides a tracked tree that is kept in git but not published.
        let d = project("gi-union", true);
        write(&d, ".gitignore", "docs/scratch/\n");
        write(&d, "docs/scratch/a.md", "x");
        write(&d, "docs/tracked/b.md", "x");
        let e = Excluder::new(&d, &d.join("docs"), &["tracked/".to_string()]);
        assert!(e.is_excluded(Path::new("scratch/a.md")));
        assert!(e.is_excluded(Path::new("tracked/b.md")));
        assert!(!e.is_excluded(Path::new("guides/c.md")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn is_gitignored_judges_a_path_outside_the_docs_dir() {
        // A repo-root asset has no docs-relative path, so `is_excluded` cannot see
        // it. This is the check `RootAssets` uses for a README's images.
        let d = project("gi-abs", true);
        write(&d, ".gitignore", "scratch/\n");
        write(&d, "scratch/secret.png", "x");
        write(&d, "images/logo.png", "x");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        let root = std::fs::canonicalize(&d).unwrap();
        assert!(e.is_gitignored(&root.join("scratch/secret.png")));
        assert!(!e.is_gitignored(&root.join("images/logo.png")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn is_gitignored_applies_gits_directory_pruning_rule() {
        // The negation has to live in a matcher `collect_gitignores` actually
        // gathers, or this proves nothing: a `.gitignore` in a sibling/outside-
        // docs directory (e.g. a top-level `scratch/.gitignore`) is never
        // collected at all, so a naive single-matcher `matched(abs, false)`
        // call would only ever see the root matcher and pass this test
        // identically with or without the ancestor-pruning walk.
        //
        // Put `docs_dir` a level below the repo root (`d/sub/docs`) so
        // `collect_gitignores` gathers BOTH `d/.gitignore` (root) and
        // `d/sub/.gitignore` (between root and docs_dir). The root file
        // ignores `sub/scratch/`; the deeper, collected `d/sub/.gitignore`
        // tries to whitelist `scratch/keep.png` inside it. Git still prunes at
        // the ignored ancestor directory and never reaches that deeper
        // `!negation` — without the shared `is_ignored_under` walk, a naive
        // deepest-matcher-wins lookup would hit `d/sub/.gitignore`'s whitelist
        // directly and wrongly re-include the file.
        let d = project("gi-abs-prune", true);
        write(&d, ".gitignore", "sub/scratch/\n");
        write(&d, "sub/.gitignore", "!scratch/keep.png\n");
        write(&d, "sub/scratch/keep.png", "x");
        write(&d, "sub/docs/index.md", "x");
        let e = Excluder::new(&d, &d.join("sub/docs"), &[]);
        let root = std::fs::canonicalize(&d).unwrap();
        assert!(
            e.is_gitignored(&root.join("sub/scratch/keep.png")),
            "a `!negation` in a deeper collected matcher must not re-include \
             a file under an ancestor directory the root matcher ignores"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn is_gitignored_is_false_outside_a_repo() {
        // Not a git repo -> nothing is ignored, the same graceful default `new` has.
        let d = project("gi-abs-nogit", false);
        write(&d, ".gitignore", "scratch/\n");
        let e = Excluder::new(&d, &d.join("docs"), &[]);
        assert!(!e.is_gitignored(&d.join("scratch/secret.png")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn docs_dir_outside_repo_root_does_not_panic() {
        // Reachable via an absolute `docs_dir` in compositor.toml: `Path::join`
        // with an absolute arg discards the base, putting the docs tree outside
        // the repo. `matched_path_or_any_parents` *panics* on a path that
        // escapes its matcher root, so this must degrade to a no-match.
        let d = project("gi-outside", true);
        write(&d, ".gitignore", "docs/superpowers/\n");
        let elsewhere = project("gi-outside-docs", false);
        let e = Excluder::new(&d, &elsewhere, &[]);
        assert!(!e.is_excluded(Path::new("superpowers/note.md")));
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&elsewhere);
    }
    #[test]
    fn git_dir_is_always_excluded() {
        // `.gitignore` never names `.git/`, so without a rule of its own the
        // whole git database ships whenever the docs dir is the repo root.
        let d = project("git-dir", true);
        let e = Excluder::new(&d, &d, &[]);
        assert!(e.is_excluded(Path::new(".git/config")));
        assert!(e.is_excluded(Path::new(".git/objects/pack/p.pack")));
        assert!(e.is_excluded(Path::new("sub/.git/HEAD")), "nested repo too");
        assert!(e.is_excluded(Path::new(".git")), "worktree `.git` file");
        assert!(e.is_gitignored(&canonical(&d).join(".git/config")));
        assert!(!e.is_excluded(Path::new(".github/workflows/ci.yml")));
        assert!(!e.is_excluded(Path::new("guide.git.png")));
        let _ = fs::remove_dir_all(&d);
    }
}
