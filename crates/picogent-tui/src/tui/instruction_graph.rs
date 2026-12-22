//! Bounded diagnostics for the instruction import graph.

use neurust::config::Config;
use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const MAX_GRAPH_NODES: usize = 1_024;
pub const MAX_GRAPH_DEPTH: usize = 16;
pub const MAX_GRAPH_DIAGNOSTICS: usize = 2_000;
pub const MAX_INSTRUCTION_BYTES: usize = 4 * 1024 * 1024;

const IMPORT_PREFIX: &str = "<!-- instruction: import ";
const IMPORT_SUFFIX: &str = " -->";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportStatus {
    Loaded,
    Cycle,
    Duplicate,
    DepthLimit,
    FileLimit,
    Missing,
    OutsideRoot,
    InvalidPath,
    NotFile,
    TooLarge,
    InvalidUtf8,
}

impl fmt::Display for ImportStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Loaded => "loaded",
            Self::Cycle => "cycle",
            Self::Duplicate => "duplicate",
            Self::DepthLimit => "depth limit",
            Self::FileLimit => "file limit",
            Self::Missing => "missing",
            Self::OutsideRoot => "outside approved roots",
            Self::InvalidPath => "invalid path",
            Self::NotFile => "not a regular file",
            Self::TooLarge => "file too large",
            Self::InvalidUtf8 => "invalid UTF-8",
        };
        formatter.write_str(label)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionImport {
    pub requested: String,
    pub target: Option<String>,
    pub status: ImportStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionNode {
    pub path: String,
    pub depth: usize,
    pub imports: Vec<InstructionImport>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionDiagnostic {
    pub source: String,
    pub requested: Option<String>,
    pub status: ImportStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstructionGraph {
    pub nodes: Vec<InstructionNode>,
    pub diagnostics: Vec<InstructionDiagnostic>,
    pub capped: bool,
}

struct Scanner {
    workspace_root: PathBuf,
    roots: Vec<PathBuf>,
    graph: InstructionGraph,
    seen: HashSet<PathBuf>,
    visiting: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
enum VisitResult {
    Loaded,
    Cycle,
    Duplicate,
    DepthLimit,
    FileLimit,
    Missing,
    OutsideRoot,
    InvalidPath,
    NotFile,
    TooLarge,
    InvalidUtf8,
}

impl VisitResult {
    const fn status(self) -> ImportStatus {
        match self {
            Self::Loaded => ImportStatus::Loaded,
            Self::Cycle => ImportStatus::Cycle,
            Self::Duplicate => ImportStatus::Duplicate,
            Self::DepthLimit => ImportStatus::DepthLimit,
            Self::FileLimit => ImportStatus::FileLimit,
            Self::Missing => ImportStatus::Missing,
            Self::OutsideRoot => ImportStatus::OutsideRoot,
            Self::InvalidPath => ImportStatus::InvalidPath,
            Self::NotFile => ImportStatus::NotFile,
            Self::TooLarge => ImportStatus::TooLarge,
            Self::InvalidUtf8 => ImportStatus::InvalidUtf8,
        }
    }
}

/// Inspects the same convention and configured instruction files used by the
/// engine, without returning their contents. Imports are resolved relative to
/// their source and only within the configured instruction roots.
#[must_use]
pub fn inspect(
    workspace_root: &Path,
    identity: &Arc<neurust::Identity>,
    config: &Config,
) -> InstructionGraph {
    let workspace_root =
        workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf());
    // Keep the same precedence as the runner: configured asset roots first,
    // then the session workspace as the closest root.
    let mut roots = config.dirs.clone();
    roots.push(workspace_root.clone());
    roots = roots.into_iter().filter_map(|root| root.canonicalize().ok()).fold(
        Vec::new(),
        |mut roots, root| {
            if !roots.contains(&root) {
                roots.push(root);
            }
            roots
        },
    );

    let mut starts = neurust::instructions::from_config_with_roots(config, &roots)
        .into_iter()
        .map(|instruction| instruction.path)
        .collect::<Vec<_>>();
    for name in neurust::instructions::file_names(identity) {
        let path = workspace_root.join(name);
        let is_regular_file = std::fs::symlink_metadata(&path)
            .map(|metadata| !metadata.file_type().is_symlink() && metadata.is_file())
            .unwrap_or(false);
        if is_regular_file {
            starts.push(path);
            break;
        }
    }

    let mut scanner = Scanner {
        workspace_root,
        roots,
        graph: InstructionGraph::default(),
        seen: HashSet::new(),
        visiting: Vec::new(),
    };
    for path in starts {
        let source = scanner.label(&path);
        let result = scanner.visit(path, 0);
        if result.status() != ImportStatus::Loaded {
            scanner.record(Some(&source), None, result);
        }
        if scanner.graph.capped {
            break;
        }
    }
    scanner.graph
}

impl Scanner {
    fn visit(&mut self, path: PathBuf, depth: usize) -> VisitResult {
        if depth > MAX_GRAPH_DEPTH {
            return VisitResult::DepthLimit;
        }
        let canonical = match path.canonicalize() {
            Ok(path) => path,
            Err(_) => return VisitResult::Missing,
        };
        if !self.is_approved(&canonical) {
            return VisitResult::OutsideRoot;
        }
        if self.visiting.contains(&canonical) {
            return VisitResult::Cycle;
        }
        if self.seen.contains(&canonical) {
            return VisitResult::Duplicate;
        }
        if self.graph.nodes.len() >= MAX_GRAPH_NODES {
            self.graph.capped = true;
            return VisitResult::FileLimit;
        }
        let metadata = match std::fs::metadata(&canonical) {
            Ok(metadata) => metadata,
            Err(_) => return VisitResult::Missing,
        };
        if !metadata.is_file() {
            return VisitResult::NotFile;
        }
        if metadata.len() > MAX_INSTRUCTION_BYTES as u64 {
            return VisitResult::TooLarge;
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        if std::fs::File::open(&canonical)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .is_err()
        {
            return VisitResult::Missing;
        }
        if bytes.len() > MAX_INSTRUCTION_BYTES {
            return VisitResult::TooLarge;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            return VisitResult::InvalidUtf8;
        };
        let content = neurust::util::bom::split(content.trim()).text;

        let label = self.label(&canonical);
        let node_index = self.graph.nodes.len();
        self.graph.nodes.push(InstructionNode { path: label, depth, imports: Vec::new() });
        self.seen.insert(canonical.clone());
        self.visiting.push(canonical.clone());
        for requested in parse_imports(&content) {
            let import = self.resolve_import(&canonical, &requested, depth);
            self.graph.nodes[node_index].imports.push(import);
        }
        self.visiting.pop();
        VisitResult::Loaded
    }

    fn resolve_import(
        &mut self,
        source: &Path,
        requested: &str,
        depth: usize,
    ) -> InstructionImport {
        let source_label = self.label(source);
        let relative = Path::new(requested);
        if relative.is_absolute()
            || relative.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return self.failed_import(source_label, requested, None, VisitResult::InvalidPath);
        }
        let candidate = source.parent().map(|parent| parent.join(relative));
        let Some(candidate) = candidate else {
            return self.failed_import(source_label, requested, None, VisitResult::Missing);
        };
        let target = match candidate.canonicalize() {
            Ok(target) => target,
            Err(_) => {
                return self.failed_import(source_label, requested, None, VisitResult::Missing);
            }
        };
        if !self.is_approved(&target) {
            return self.failed_import(
                source_label,
                requested,
                Some(self.label(&target)),
                VisitResult::OutsideRoot,
            );
        }
        let target_label = self.label(&target);
        let result = self.visit(target, depth.saturating_add(1));
        if result.status() == ImportStatus::Loaded {
            InstructionImport {
                requested: requested.to_owned(),
                target: Some(target_label),
                status: ImportStatus::Loaded,
            }
        } else {
            self.failed_import(source_label, requested, Some(target_label), result)
        }
    }

    fn failed_import(
        &mut self,
        source: String,
        requested: &str,
        target: Option<String>,
        result: VisitResult,
    ) -> InstructionImport {
        self.record(Some(&source), Some(requested), result);
        InstructionImport { requested: requested.to_owned(), target, status: result.status() }
    }

    fn record(
        &mut self,
        source: Option<&str>,
        requested: Option<&str>,
        result: VisitResult,
    ) -> VisitResult {
        if let Some(source) = source
            && self.graph.diagnostics.len() < MAX_GRAPH_DIAGNOSTICS
        {
            self.graph.diagnostics.push(InstructionDiagnostic {
                source: source.to_owned(),
                requested: requested.map(str::to_owned),
                status: result.status(),
            });
        }
        if self.graph.diagnostics.len() >= MAX_GRAPH_DIAGNOSTICS {
            self.graph.capped = true;
        }
        result
    }

    fn is_approved(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }

    fn label(&self, path: &Path) -> String {
        path.strip_prefix(&self.workspace_root)
            .map(|relative| {
                if relative.as_os_str().is_empty() {
                    ".".to_owned()
                } else {
                    relative.to_string_lossy().replace('\\', "/")
                }
            })
            .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
    }
}

fn parse_imports(content: &str) -> Vec<String> {
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix(IMPORT_PREFIX)?.strip_suffix(IMPORT_SUFFIX)?;
            let requested = rest.trim().trim_matches(['\'', '"']);
            (!requested.is_empty()).then(|| requested.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn identity() -> Arc<neurust::Identity> {
        Arc::new(neurust::Identity::under("picogent", "test", ".", "."))
    }

    fn config() -> Config {
        Config::default()
    }

    #[test]
    fn graph_expands_imports_depth_first() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "root\n<!-- instruction: import one.md -->\nend",
        )
        .unwrap();
        std::fs::write(workspace.path().join("one.md"), "one\n<!-- instruction: import two.md -->")
            .unwrap();
        std::fs::write(workspace.path().join("two.md"), "two").unwrap();

        let graph = inspect(workspace.path(), &identity(), &config());

        assert_eq!(
            graph.nodes.iter().map(|node| node.path.as_str()).collect::<Vec<_>>(),
            vec!["AGENTS.md", "one.md", "two.md"]
        );
        assert!(graph.diagnostics.is_empty());
        assert_eq!(graph.nodes[0].imports[0].status, ImportStatus::Loaded);
    }

    #[test]
    fn graph_reports_traversal_missing_and_cycles() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "<!-- instruction: import child.md -->\n<!-- instruction: import ../outside.md -->\n<!-- instruction: import missing.md -->",
        )
        .unwrap();
        std::fs::write(workspace.path().join("child.md"), "<!-- instruction: import AGENTS.md -->")
            .unwrap();
        std::fs::write(workspace.path().join("outside.md"), "outside").unwrap();

        let graph = inspect(workspace.path(), &identity(), &config());

        assert!(graph.diagnostics.iter().any(|item| item.status == ImportStatus::Cycle));
        assert!(graph.diagnostics.iter().any(|item| item.status == ImportStatus::InvalidPath));
        assert!(graph.diagnostics.iter().any(|item| item.status == ImportStatus::Missing));
    }

    #[test]
    fn graph_rejects_oversized_and_invalid_utf8_imports() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "<!-- instruction: import large.md -->\n<!-- instruction: import bad.md -->",
        )
        .unwrap();
        std::fs::write(workspace.path().join("large.md"), vec![b'x'; MAX_INSTRUCTION_BYTES + 1])
            .unwrap();
        std::fs::write(workspace.path().join("bad.md"), [0xff, 0xfe]).unwrap();

        let graph = inspect(workspace.path(), &identity(), &config());

        assert!(graph.diagnostics.iter().any(|item| item.status == ImportStatus::TooLarge));
        assert!(graph.diagnostics.iter().any(|item| item.status == ImportStatus::InvalidUtf8));
    }

    #[test]
    fn graph_matches_configured_before_convention_order_and_bom_imports() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "convention\n<!-- instruction: import child.md -->",
        )
        .unwrap();
        std::fs::write(workspace.path().join("child.md"), "child").unwrap();
        std::fs::write(workspace.path().join("configured.md"), "configured").unwrap();

        let mut config = config();
        config.instructions.push("configured.md".to_owned());
        let graph = inspect(workspace.path(), &identity(), &config);

        assert_eq!(
            graph.nodes.iter().map(|node| node.path.as_str()).collect::<Vec<_>>(),
            vec!["configured.md", "AGENTS.md", "child.md"]
        );

        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "\u{feff}<!-- instruction: import child.md -->",
        )
        .unwrap();
        let graph = inspect(workspace.path(), &identity(), &config);
        assert_eq!(graph.nodes.len(), 3);
        assert!(graph.diagnostics.is_empty());
    }
}
