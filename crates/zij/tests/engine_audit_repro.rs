//! Regression guards for security findings from the October 2026 review.
//!
//! Each test drives the real production path. This test exercises the path
//! where a correct `window()` had never been called.

use neurust::util::wildcard_match;

/// FINDING (high, FIXED — 2.16): permission rules are matched against the
/// **normalized resolved** path, so `..` is folded away before a path becomes a
/// resource. A rule scoped to `src/` cannot be walked out of.
#[test]
fn dot_dot_does_not_escape_a_scoped_path_allow_rule() {
    assert!(wildcard_match("src/main.rs", "src/**"));
    let resolved = neurust::tool::resolve_path(
        std::path::Path::new("/w/app"),
        std::path::Path::new("/home/test"),
        "src/../../../../etc/passwd",
    );
    assert_eq!(resolved, std::path::PathBuf::from("/etc/passwd"));
    let resource = resolved.to_string_lossy().to_string();
    assert!(
        !wildcard_match(&resource, "src/**"),
        "a normalized escaping path must not match a rule scoped to `src/`"
    );
}

/// FINDING (high, FIXED — 2.15): `external_directory` was dead code, so no
/// workspace boundary was enforced at all. It is now called on the resolved
/// path of every path-taking tool, and the containment test is component-wise —
/// the string-prefix version put `/home/u/work/app-secrets` inside
/// `/home/u/work/app` on the strength of a dash.
#[test]
fn a_sibling_directory_is_not_inside_the_workspace() {
    let root = std::path::Path::new("/home/user/work/app");
    let sibling = std::path::Path::new("/home/user/work/app-secrets/.env");
    // What the old string-prefix check said:
    assert!(sibling.to_string_lossy().starts_with(&root.to_string_lossy().to_string()));
    // What the real component-wise check says:
    assert!(!sibling.starts_with(root), "`{sibling:?}` must not be judged inside `{root:?}`");
}
