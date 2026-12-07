//! Filesystem boundaries for the focused, headless MCP shooting workflow.

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use lightcraft_engine::{import, walk};

#[derive(Clone)]
pub(crate) struct ShootingScope {
    input: Root,
    output: Root,
}

#[derive(Clone)]
struct Root {
    /// Keep the configured spelling as well as the canonical directory. A caller may use either,
    /// for example `/var` or `/private/var` on macOS, or a drive path and its verbatim form on Windows.
    configured: PathBuf,
    canonical: PathBuf,
}

impl Root {
    fn new(path: &Path) -> Result<Self, String> {
        let configured = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let canonical = fs::canonicalize(&configured).map_err(|e| format!("{}: {e}", configured.display()))?;
        let root = Self { configured, canonical };
        root.checked_root()?;
        Ok(root)
    }

    fn checked_root(&self) -> Result<PathBuf, String> {
        let (current, metadata) = checked_entry(&self.canonical, &self.canonical)?;
        if current != self.canonical || !metadata.is_dir() {
            return Err(format!("{}: the configured root must be an existing directory", self.configured.display()));
        }
        Ok(current)
    }

    fn relative<'a>(&self, path: &'a Path) -> Result<&'a Path, String> {
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.canonical)
                .or_else(|_| path.strip_prefix(&self.configured))
                .map_err(|_| format!("{} is outside {}", path.display(), self.configured.display()))?
        } else {
            path
        };
        // A zero-component path explicitly selects the configured root.
        let relative = if relative == Path::new(".") { Path::new("") } else { relative };
        if relative.components().any(|component| !allowed_component(component)) {
            return Err(format!("{} must stay inside {} and use ordinary path components", path.display(), self.configured.display()));
        }
        Ok(relative)
    }

    fn existing(&self, name: &Path) -> Result<PathBuf, String> {
        let name = self.relative(name)?;
        let mut path = self.checked_root()?;
        for component in name.components() {
            let next = path.join(component.as_os_str());
            let (current, metadata) = checked_entry(&self.canonical, &next)?;
            if !metadata.is_file() && !metadata.is_dir() {
                return Err(format!("{} is not a regular file or directory", next.display()));
            }
            path = current;
        }
        Ok(path)
    }
}

impl ShootingScope {
    pub(crate) fn new(read_root: &Path, write_root: &Path) -> Result<Self, String> {
        let input = Root::new(read_root).map_err(|e| format!("read root {e}"))?;
        let output = Root::new(write_root).map_err(|e| format!("write root {e}"))?;
        if input.canonical.starts_with(&output.canonical) {
            return Err("the read root must be outside the write root".into());
        }
        Ok(Self { input, output })
    }

    /// Resolve an existing, regular file or directory in the read root without using any links
    /// below the root. The caller can use the returned absolute path for engine requests.
    pub(crate) fn read(&self, name: &Path) -> Result<PathBuf, String> {
        let path = self.input.existing(name)?;
        if path.starts_with(&self.output.canonical) {
            return Err(format!("{} is in the output folder", path.display()));
        }
        Ok(path)
    }

    /// Create missing output directories one level at a time. Check each existing component and
    /// the result of creation before descending, including when another writer created it first.
    pub(crate) fn write_dir(&self, name: &Path) -> Result<PathBuf, String> {
        let name = self.output.relative(name)?;
        let mut dir = self.output.checked_root()?;
        for component in name.components() {
            let next = dir.join(component.as_os_str());
            match fs::create_dir(&next) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", next.display())),
            }
            let (current, metadata) = checked_entry(&self.output.canonical, &next)?;
            if !metadata.is_dir() {
                return Err(format!("{} is not a directory", next.display()));
            }
            dir = current;
        }
        Ok(dir)
    }

    /// Report an incomplete scan as an error. Photo paths are sorted and retain their original
    /// names. Directory links (unlike the desktop's general walk) and the output subtree are skipped.
    pub(crate) fn scan(&self, name: &Path) -> Result<Vec<PathBuf>, String> {
        self.scan_with_limits(name, walk::Limits::default())
    }

    fn scan_with_limits(&self, name: &Path, limits: walk::Limits) -> Result<Vec<PathBuf>, String> {
        let dir = self.read(name)?;
        if dir.is_file() {
            return if import::is_supported(&dir) { Ok(vec![dir]) } else { Err(format!("{} is not a supported photo", dir.display())) };
        }
        let mut files = Vec::new();
        walk_checked(dir, &self.input.canonical, Some(&self.output.canonical), limits, |path| {
            if import::is_supported(&path) {
                files.push(path);
            }
        })?;
        files.sort_unstable();
        Ok(files)
    }

    /// A persistent MCP library lives under the write root. Refuse links or special files
    /// anywhere in the library before the catalog reads from it or writes to it.
    pub(crate) fn validate_library(&self, dir: &Path) -> Result<(), String> {
        let dir = self.output.existing(dir)?;
        walk_checked(dir, &self.output.canonical, None, walk::Limits::default(), |_| {})
    }
}

/// When a subtree is excluded this is a photo discovery walk, so links and special files are
/// simply skipped. Library validation has no exclusion and requires ordinary files throughout.
fn walk_checked(dir: PathBuf, root: &Path, exclude: Option<&Path>, limits: walk::Limits, mut file: impl FnMut(PathBuf)) -> Result<(), String> {
    let mut entries = 0;
    let mut pending = vec![(dir, 0)];
    while let Some((dir, depth)) = pending.pop() {
        if exclude.is_some_and(|out| dir.starts_with(out)) {
            continue;
        }
        if depth >= limits.max_depth {
            return Err(format!("{}: scan exceeds the limit of {} folder levels", dir.display(), limits.max_depth));
        }
        let (dir, metadata) = checked_entry(root, &dir)?;
        if !metadata.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            entries += 1;
            if entries > limits.max_entries {
                return Err(format!("{}: scan exceeds the limit of {} directory entries", dir.display(), limits.max_entries));
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if !link_or_reparse(&metadata) {
                if metadata.is_dir() {
                    pending.push((path, depth + 1));
                    continue;
                }
                if metadata.is_file() {
                    file(path);
                    continue;
                }
            }
            if exclude.is_none() {
                return Err(format!("{} is a link, reparse point, or special file", path.display()));
            }
        }
    }
    Ok(())
}

fn allowed_component(component: Component<'_>) -> bool {
    let Component::Normal(_name) = component else { return false };
    #[cfg(windows)]
    {
        let name = _name.to_string_lossy();
        // Disallow alternate streams and components Windows can normalize to a different spelling.
        if name.contains(':') || name.ends_with(['.', ' ']) {
            return false;
        }
    }
    true
}

fn link_or_reparse(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn checked_entry(root: &Path, path: &Path) -> Result<(PathBuf, Metadata), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if link_or_reparse(&metadata) {
        return Err(format!("{} is a symbolic link or reparse point", path.display()));
    }
    let current = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !current.starts_with(root) {
        return Err(format!("{} is outside {}", path.display(), root.display()));
    }
    Ok((current, metadata))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Dirs(PathBuf);

    impl Dirs {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("lightcraft-shooting-scope-{}-{nonce}-{id}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn roots_resolve_paths_and_refuse_cross_root_access() {
        let dirs = Dirs::new();
        let source = dirs.dir("input");
        let output = dirs.dir("output");
        let path = source.join("01.JPG");
        fs::write(&path, b"example photo").unwrap();
        let scope = ShootingScope::new(&source, &output).unwrap();
        let absolute = fs::canonicalize(&path).unwrap();
        assert_eq!(scope.read(Path::new("01.JPG")).unwrap(), absolute);
        assert_eq!(scope.read(&path).unwrap(), absolute);
        assert_eq!(scope.scan(&path).unwrap(), [absolute]);
        assert!(scope.read(&output).is_err());
        assert!(scope.read(Path::new("missing.jpg")).is_err());
        assert!(scope.read(Path::new("../output")).is_err());
        let export = scope.write_dir(&output.join("team").join("proofs")).unwrap();
        assert_eq!(export, fs::canonicalize(output.join("team/proofs")).unwrap());
        assert_eq!(scope.write_dir(Path::new("team/proofs")).unwrap(), export);
        assert!(scope.write_dir(Path::new("../input/rejected")).is_err());
        assert!(scope.write_dir(&source.join("rejected")).is_err());
        assert!(!source.join("rejected").exists());
        assert!(ShootingScope::new(&path, &output).is_err());
        assert!(ShootingScope::new(&source, &source).is_err());
    }

    #[test]
    fn scan_omits_outputs_and_reports_both_limits() {
        let dirs = Dirs::new();
        let source = dirs.dir("input");
        let output = dirs.dir("input/output");
        let cards = dirs.dir("input/card");
        let first = source.join("a.jpg");
        let second = cards.join("b.NEF");
        for path in [&first, &second, &output.join("proof.jpg"), &cards.join("readme.txt")] {
            fs::write(path, b"example photo").unwrap();
        }
        let scope = ShootingScope::new(&source, &output).unwrap();
        assert_eq!(scope.scan(Path::new(".")).unwrap(), [fs::canonicalize(first).unwrap(), fs::canonicalize(second).unwrap()]);
        let limit = walk::Limits { max_depth: 1, max_entries: 20 };
        assert!(scope.scan_with_limits(&source, limit).unwrap_err().contains("folder levels"));
        let limit = walk::Limits { max_depth: 5, max_entries: 1 };
        assert!(scope.scan_with_limits(&source, limit).unwrap_err().contains("directory entries"));
    }

    #[test]
    fn library_must_be_an_existing_directory_in_the_write_root() {
        let dirs = Dirs::new();
        let source = dirs.dir("input");
        let output = dirs.dir("output");
        let library = dirs.dir("output/library");
        fs::write(library.join("catalog.snap"), b"example catalog").unwrap();
        let scope = ShootingScope::new(&source, &output).unwrap();
        assert!(scope.validate_library(&library).is_ok());
        assert!(scope.validate_library(Path::new("library")).is_ok());
        assert!(scope.validate_library(Path::new("library/catalog.snap")).is_err());
        assert!(scope.validate_library(Path::new("missing")).is_err());
        assert!(scope.validate_library(&source).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_neither_traversed_nor_used_to_create_output() {
        use std::os::unix::fs::symlink;

        let dirs = Dirs::new();
        let source = dirs.dir("input");
        let output = dirs.dir("output");
        let unrelated = dirs.dir("elsewhere");
        fs::write(unrelated.join("outside.jpg"), b"example photo").unwrap();
        symlink(&unrelated, source.join("link")).unwrap();
        symlink(unrelated.join("outside.jpg"), source.join("alias.jpg")).unwrap();
        symlink(&unrelated, output.join("link")).unwrap();
        let scope = ShootingScope::new(&source, &output).unwrap();
        assert!(scope.scan(Path::new("")).unwrap().is_empty());
        assert!(scope.scan(Path::new("link")).is_err());
        assert!(scope.read(Path::new("alias.jpg")).is_err());
        assert!(scope.write_dir(Path::new("link/new")).is_err());
        assert!(!unrelated.join("new").exists());
        let library = dirs.dir("output/library");
        symlink(unrelated.join("outside.jpg"), library.join("catalog.log")).unwrap();
        assert!(scope.validate_library(&library).is_err());
    }
}
