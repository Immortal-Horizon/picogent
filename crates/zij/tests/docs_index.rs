//! The README points readers to the full static guide, and every local site
//! destination must be present in the published tree.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set for tests"));
    let mut path: &Path = &manifest_dir;
    loop {
        let manifest = path.join("Cargo.toml");
        if manifest.is_file()
            && std::fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]"))
        {
            return path.to_path_buf();
        }
        path = path
            .parent()
            .unwrap_or_else(|| panic!("no workspace root above {}", manifest_dir.display()));
    }
}

fn local_attributes(html: &str) -> impl Iterator<Item = &str> {
    ["href=\"", "src=\""].into_iter().flat_map(move |needle| {
        html.match_indices(needle).filter_map(move |(index, _)| {
            let value = &html[index + needle.len()..];
            value.find('"').map(|end| &value[..end])
        })
    })
}

#[test]
fn readme_is_a_quick_start_that_points_to_the_website() {
    let root = workspace_root();
    let readme = std::fs::read_to_string(root.join("README.md")).expect("read README");
    let words = readme.split_whitespace().count();

    assert!(words < 150, "README should stay a quick introduction, found {words} words");
    assert!(
        readme.contains("https://immortal-horizon.github.io/zij/"),
        "README must point to the deployed documentation website"
    );
    assert!(readme.contains("Quick start"), "README should retain install/run steps");
}

#[test]
fn every_local_website_link_and_asset_resolves() {
    let root = workspace_root().canonicalize().expect("canonical workspace root");
    let site = root.join("docs");
    let site_root = site.canonicalize().expect("docs directory exists");
    let mut pages = Vec::new();
    for directory in [site.clone(), site.join("guide"), site.join("schema")] {
        for entry in std::fs::read_dir(&directory).expect("read site directory") {
            let path = entry.expect("read entry").path();
            if path.extension().is_some_and(|extension| extension == "html") {
                pages.push(path);
            }
        }
    }
    pages.sort();
    assert!(!pages.is_empty(), "the website needs HTML pages to validate");

    let mut broken = Vec::new();
    for page in pages {
        let html = std::fs::read_to_string(&page).expect("read HTML page");
        for target in local_attributes(&html) {
            if target.is_empty()
                || target.starts_with("//")
                || target.contains("://")
                || target.starts_with("mailto:")
                || target.starts_with("data:")
            {
                continue;
            }
            let (path_part, anchor) = target.split_once('#').unwrap_or((target, ""));
            let path_part = path_part.split('?').next().unwrap_or(path_part);
            let destination = if path_part.is_empty() {
                page.clone()
            } else {
                page.parent().expect("page has parent").join(path_part)
            };
            let Ok(canonical) = destination.canonicalize() else {
                broken.push(format!("{} -> {target}", page.strip_prefix(&root).unwrap().display()));
                continue;
            };
            if !canonical.starts_with(&site_root) {
                broken.push(format!("{} -> escapes repository: {target}", page.display()));
                continue;
            }
            if !anchor.is_empty()
                && canonical.extension().is_some_and(|extension| extension == "html")
            {
                let destination_html =
                    std::fs::read_to_string(&canonical).expect("read linked page");
                if !destination_html.contains(&format!("id=\"{anchor}\""))
                    && !destination_html.contains(&format!("name=\"{anchor}\""))
                {
                    broken.push(format!("{} -> missing anchor #{anchor}", page.display()));
                }
            }
        }
    }
    assert!(broken.is_empty(), "broken website destinations:\n{}", broken.join("\n"));
}

#[test]
fn every_guide_and_schema_reference_is_in_the_search_index() {
    let root = workspace_root();
    let index =
        std::fs::read_to_string(root.join("docs/assets/site.js")).expect("read search index");
    for page in [
        "guide/index.html",
        "guide/terminal.html",
        "guide/configuration.html",
        "guide/sessions.html",
        "guide/tasks.html",
        "guide/tools.html",
        "guide/context.html",
        "guide/integrations.html",
        "guide/security.html",
        "guide/linux-service.html",
        "guide/freebsd-service.html",
        "guide/architecture.html",
        "guide/troubleshooting.html",
        "schema/index.html",
        "schema/system.html",
    ] {
        assert!(index.contains(page), "{page} is missing from the site search index");
    }
    let guide_names = [
        "index.html",
        "terminal.html",
        "configuration.html",
        "sessions.html",
        "tasks.html",
        "tools.html",
        "context.html",
        "integrations.html",
        "security.html",
        "linux-service.html",
        "freebsd-service.html",
        "architecture.html",
        "troubleshooting.html",
    ];
    for source in guide_names
        .iter()
        .map(|name| root.join("docs/guide").join(name))
        .chain([root.join("docs/schema/index.html"), root.join("docs/schema/system.html")])
    {
        let html = std::fs::read_to_string(&source).expect("read navigation source");
        let prefix = if source.parent().is_some_and(|parent| parent.ends_with("schema")) {
            "../guide/"
        } else {
            ""
        };
        for name in guide_names {
            assert!(
                html.contains(&format!("href=\"{prefix}{name}\"")),
                "{} does not link to guide page {name}",
                source.display()
            );
        }
    }
    let site = root.join("docs");
    for line in index.lines().filter(|line| line.trim_start().starts_with("['")) {
        let target =
            line.split('\'').nth(5).unwrap_or_else(|| panic!("malformed search index row: {line}"));
        let (path, anchor) = target.split_once('#').unwrap_or((target, ""));
        let destination = site
            .join(path)
            .canonicalize()
            .unwrap_or_else(|_| panic!("search index destination does not exist: {target}"));
        if !anchor.is_empty() {
            let html = std::fs::read_to_string(&destination).expect("read indexed page");
            assert!(
                html.contains(&format!("id=\"{anchor}\""))
                    || html.contains(&format!("name=\"{anchor}\"")),
                "search index points to missing anchor: {target}"
            );
        }
    }
}
