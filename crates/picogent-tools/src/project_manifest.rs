//! Bounded, deterministic workspace metadata used by Picogent's project tools.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const MAX_TREE_ENTRIES: usize = 240;

/// A deterministic, bounded summary of a workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProjectManifest {
    pub schema: String,
    pub workspace: String,
    pub files: Vec<String>,
    pub languages: Vec<String>,
    pub instruction_files: Vec<String>,
    pub project_files: Vec<String>,
    pub build_entry_points: Vec<String>,
    pub test_entry_points: Vec<String>,
    pub ignored_roots: Vec<String>,
    pub capped: bool,
}

/// Scans a workspace without executing project code or following symlinks.
pub fn scan_manifest(root: &Path) -> Result<ProjectManifest, String> {
    let mut file_paths = Vec::new();
    collect_files(root, root, 0, &mut file_paths)?;
    file_paths.sort();
    let capped = file_paths.len() >= MAX_TREE_ENTRIES;
    file_paths.truncate(MAX_TREE_ENTRIES);
    let files =
        file_paths.iter().map(|path| path.to_string_lossy().replace('\\', "/")).collect::<Vec<_>>();

    let mut languages = BTreeSet::new();
    for file in &files {
        if let Some(extension) = Path::new(file).extension().and_then(|value| value.to_str()) {
            let language = match extension {
                "rs" => Some("rust"),
                "py" | "pyi" => Some("python"),
                "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
                "ts" | "tsx" | "mts" | "cts" => Some("typescript"),
                "go" => Some("go"),
                "c" | "h" => Some("c"),
                "cc" | "cpp" | "cxx" | "hpp" => Some("cpp"),
                "java" => Some("java"),
                "sh" | "bash" | "zsh" | "fish" => Some("shell"),
                "md" | "markdown" => Some("markdown"),
                _ => None,
            };
            if let Some(language) = language {
                languages.insert(language.to_owned());
            }
        }
    }

    const INSTRUCTIONS: &[&str] = &["AGENTS.md", "CLAUDE.md", "PICOGENT.md", "GEMINI.md"];
    let instruction_files = INSTRUCTIONS
        .iter()
        .filter(|name| root.join(name).is_file())
        .map(|name| (*name).to_owned())
        .collect();
    const PROJECT_FILES: &[&str] = &[
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
        "Makefile",
        "justfile",
        "tsconfig.json",
        "rust-toolchain.toml",
        "Dockerfile",
    ];
    let project_files = PROJECT_FILES
        .iter()
        .filter(|name| root.join(name).is_file())
        .map(|name| (*name).to_owned())
        .collect();
    let build_entry_points = [
        ("Cargo.toml", "cargo build"),
        ("package.json", "npm run build"),
        ("pyproject.toml", "python -m build"),
        ("go.mod", "go build ./..."),
        ("Makefile", "make"),
        ("justfile", "just build"),
    ]
    .iter()
    .filter(|(file, _)| root.join(file).is_file())
    .map(|(_, command)| (*command).to_owned())
    .collect::<Vec<_>>();
    let test_entry_points = [
        ("Cargo.toml", "cargo test"),
        ("package.json", "npm test"),
        ("pyproject.toml", "pytest"),
        ("go.mod", "go test ./..."),
        ("Makefile", "make test"),
        ("justfile", "just test"),
    ]
    .iter()
    .filter(|(file, _)| root.join(file).is_file())
    .map(|(_, command)| (*command).to_owned())
    .collect::<Vec<_>>();
    let ignored_roots = [".git", "target", "node_modules", "dist", "build", "vendor", ".venv"]
        .iter()
        .filter(|name| root.join(name).is_dir())
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();

    Ok(ProjectManifest {
        schema: "picogent.project-manifest.v1".to_owned(),
        workspace: root.to_string_lossy().replace('\\', "/"),
        files,
        languages: languages.into_iter().collect(),
        instruction_files,
        project_files,
        build_entry_points,
        test_entry_points,
        ignored_roots,
        capped,
    })
}

fn collect_files(
    root: &Path,
    directory: &Path,
    depth: usize,
    files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > 3 || files.len() >= MAX_TREE_ENTRIES {
        return Ok(());
    }
    let entries = std::fs::read_dir(directory).map_err(|error| {
        format!("cannot inspect project directory {}: {error}", directory.display())
    })?;
    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        if files.len() >= MAX_TREE_ENTRIES {
            break;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name != ".github" {
            continue;
        }
        if matches!(
            name.as_ref(),
            "target" | "node_modules" | "dist" | "build" | "vendor" | ".venv"
        ) {
            continue;
        }
        let file_type =
            entry.file_type().map_err(|error| format!("cannot inspect project entry: {error}"))?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_files(root, &path, depth + 1, files)?;
        } else if file_type.is_file()
            && let Ok(relative) = path.strip_prefix(root)
        {
            files.push(relative.to_path_buf());
        }
    }
    Ok(())
}
