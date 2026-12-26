//! The web interface, compiled into the binary.
//!
//! Shipping the interface inside the executable means one file is the whole
//! product: it can be copied to a desktop, a server or an Android phone
//! (Termux) and started from any directory. Set `NEXUS_FRONTEND_DIR` to serve
//! the same files from disk instead while working on them.

use std::borrow::Cow;
use std::path::Path;

pub struct Asset {
    /// Request path, always starting with `/`.
    pub path: &'static str,
    pub content_type: &'static str,
    body: &'static [u8],
}

macro_rules! asset {
    ($file:literal, $content_type:literal) => {
        Asset {
            path: concat!("/", $file),
            content_type: $content_type,
            body: include_bytes!(concat!("../../frontend/", $file)),
        }
    };
}

static ASSETS: [Asset; 11] = [
    asset!("index.html", "text/html; charset=utf-8"),
    asset!("style.css", "text/css; charset=utf-8"),
    asset!("app.js", "application/javascript; charset=utf-8"),
    asset!("sw.js", "application/javascript; charset=utf-8"),
    asset!("manifest.webmanifest", "application/manifest+json"),
    asset!("whats-new.json", "application/json"),
    asset!("robots.txt", "text/plain; charset=utf-8"),
    asset!("icon.svg", "image/svg+xml"),
    asset!("icon-192.png", "image/png"),
    asset!("icon-512.png", "image/png"),
    asset!("icon-maskable-512.png", "image/png"),
];

/// Only the interface's own scripts and styles may run, and the page may
/// only talk to this server. Found pictures are shown from where they are.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; \
     img-src 'self' data: https://upload.wikimedia.org https://thumb.wikimedia.org; \
     object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// Finds the asset for a request path. The lookup is an exact match against
/// a fixed list, so no request can name any other file.
pub fn find(path: &str) -> Option<&'static Asset> {
    let path = if path == "/" { "/index.html" } else { path };
    ASSETS.iter().find(|asset| asset.path == path)
}

impl Asset {
    /// The file's content: from `override_dir` if it is set and has the
    /// file, otherwise the copy inside the binary.
    pub fn load(&self, override_dir: Option<&Path>) -> Cow<'static, [u8]> {
        let content = override_dir
            .and_then(|dir| std::fs::read(dir.join(&self.path[1..])).ok())
            .map_or(Cow::Borrowed(self.body), Cow::Owned);
        if self.path != "/index.html" {
            return content;
        }
        // The page carries the build it came from, so that it can tell when
        // the server has moved on to a newer one.
        let page = String::from_utf8_lossy(&content).replace("__NEXUS_BUILD__", build_id());
        Cow::Owned(page.into_bytes())
    }
}

/// Identifies this version of the interface: it changes when, and only
/// when, something a browser would have to load again has changed.
pub fn build_id() -> &'static str {
    static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BUILD.get_or_init(|| {
        let mut hash = crc32fast::Hasher::new();
        for asset in &ASSETS {
            hash.update(asset.body);
        }
        format!("{:08x}", hash.finalize())
    })
}

/// A validator that changes whenever the content does, so browsers can keep
/// their copy without ever showing an outdated one.
pub fn etag(content: &[u8]) -> String {
    format!("\"{:08x}-{:x}\"", crc32fast::hash(content), content.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_serves_the_page_and_unknown_paths_serve_nothing() {
        assert_eq!(find("/").unwrap().path, "/index.html");
        assert!(find("/../Cargo.toml").is_none());
        assert!(find("/index").is_none());
    }

    #[test]
    fn every_file_the_page_and_manifest_refer_to_is_served() {
        let page = String::from_utf8(find("/").unwrap().load(None).into_owned()).unwrap();
        for file in ["style.css", "app.js", "manifest.webmanifest", "icon.svg", "icon-192.png"] {
            assert!(page.contains(file), "page does not use {file}");
        }
        let manifest = find("/manifest.webmanifest").unwrap().load(None);
        let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
        for icon in manifest["icons"].as_array().unwrap() {
            let src = icon["src"].as_str().unwrap();
            assert!(find(src).is_some(), "{src} is not served");
        }
    }

    #[test]
    fn page_names_its_build_and_release_notes_cover_this_version() {
        let page = String::from_utf8(find("/").unwrap().load(None).into_owned()).unwrap();
        assert!(page.contains(&format!("content=\"{}\"", build_id())));
        let notes = find("/whats-new.json").unwrap().load(None);
        let notes: serde_json::Value = serde_json::from_slice(&notes).unwrap();
        assert_eq!(notes[0]["version"], env!("CARGO_PKG_VERSION"));
        assert!(!notes[0]["changes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn override_directory_wins_only_for_files_it_has() {
        let dir = std::env::temp_dir().join(format!("nexus-assets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.js"), "changed").unwrap();
        assert_eq!(&*find("/app.js").unwrap().load(Some(&dir)), b"changed");
        let css = find("/style.css").unwrap();
        assert_eq!(css.load(Some(&dir)), css.load(None));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn etag_follows_content() {
        assert_eq!(etag(b"a"), etag(b"a"));
        assert_ne!(etag(b"a"), etag(b"b"));
    }
}
