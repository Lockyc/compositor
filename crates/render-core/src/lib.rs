pub mod admonitions;
pub mod exclude;
pub mod frontmatter;
pub mod markdown;
pub mod nav;
pub mod site;
pub mod wikilink;

pub use exclude::Excluder;
pub use markdown::{DocsAssets, ImageResolution, ImageResolver, LinkPolicy, TocEntry};
pub use wikilink::{WikiIndex, WikiResolution, WikiTarget};

use std::path::Path;

/// Whether `path` is a page source: a `.md` file, rendered to a page. Anything else
/// is an asset, copied or served as it is. The one answer the renderer, the link
/// rewrite, asset copy and serve all ask.
pub fn is_page_source(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("md")
}

/// The url a page source's `/`-separated path renders to: a *trailing* `.md`
/// swapped for `.html` (an all-occurrences replace would corrupt `notes.md.md`).
/// Any other path is returned unchanged.
pub fn page_url(path: &str) -> String {
    match path.strip_suffix(".md") {
        Some(stem) => format!("{stem}.html"),
        None => path.to_string(),
    }
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn page_sources_and_their_urls() {
        assert!(is_page_source(Path::new("a/b.md")));
        assert!(!is_page_source(Path::new("checksums.md5")));
        assert!(!is_page_source(Path::new("report.mdx")));
        assert_eq!(page_url("a/notes.md.md"), "a/notes.md.html");
        assert_eq!(page_url("img/x.png"), "img/x.png");
    }
}
