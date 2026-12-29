// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-project state layout.
//!
//! By default state lives in `<root>/.mindctx/`. Hosts that treat the project root as
//! read-only can redirect it with the CLI flag or environment variable exposed by the
//! binary. This module stays environment-free: callers resolve the source and inject the
//! resulting [`StateDir`].

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};

/// Environment variable selecting a project state directory.
pub const STATE_DIR_ENV_VAR: &str = "MINDCTX_STATE_DIR";

/// Where the effective state directory came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateDirSource {
    Flag,
    Env,
    Default,
}

impl StateDirSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Env => "env",
            Self::Default => "default",
        }
    }
}

impl fmt::Display for StateDirSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved per-project state directory plus the source that selected it.
///
/// The path is kept exactly as supplied (or as `<root>/.mindctx` for the default). No
/// root joining, hashing, or canonicalization is applied: hosts that partition state by
/// project pass one directory per root. Directory creation is lazy and happens only when
/// [`StateDir::ensure`] is called on an actual write path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir {
    path: PathBuf,
    source: StateDirSource,
}

impl StateDir {
    /// The backward-compatible default `<root>/.mindctx/`.
    pub fn default_for(root: &Path) -> Self {
        Self {
            path: project_dir(root),
            source: StateDirSource::Default,
        }
    }

    /// The effective directory, exactly as selected by the caller/environment/default.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Which precedence source selected this directory.
    pub fn source(&self) -> StateDirSource {
        self.source
    }

    /// Per-project configuration override file.
    pub fn config_path(&self) -> PathBuf {
        self.path.join("config.toml")
    }

    /// On-disk index database.
    pub fn index_db_path(&self) -> PathBuf {
        self.path.join("index.db")
    }

    /// Path for a future per-project state artifact (cache, journal, etc.).
    pub fn artifact_path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.path.join(name)
    }

    /// Create the directory just before an actual state write. On Unix, newly created
    /// directories use mode 0700; Windows keeps its native ACL model.
    pub fn ensure(&self) -> Result<()> {
        ensure_state_dir(&self.path)
    }
}

/// Resolve state-directory precedence: explicit flag > environment > `<root>/.mindctx`.
/// Empty explicit/environment paths are rejected instead of silently falling through.
pub fn resolve_state_dir(
    root: &Path,
    explicit: Option<&Path>,
    env: Option<&OsStr>,
) -> Result<StateDir> {
    if let Some(path) = explicit {
        if path.as_os_str().is_empty() {
            return Err(Error::StateDir(
                "--state-dir must not be empty. Pass a writable directory path.".to_string(),
            ));
        }
        return Ok(StateDir {
            path: path.to_path_buf(),
            source: StateDirSource::Flag,
        });
    }
    if let Some(path) = env {
        if path.is_empty() {
            return Err(Error::StateDir(format!(
                "{STATE_DIR_ENV_VAR} must not be empty. Set it to a writable directory path or unset it."
            )));
        }
        return Ok(StateDir {
            path: PathBuf::from(path),
            source: StateDirSource::Env,
        });
    }
    Ok(StateDir::default_for(root))
}

/// Default project state directory `<root>/.mindctx/`: config overrides + index.db.
pub fn project_dir(root: &Path) -> PathBuf {
    root.join(".mindctx")
}

/// Lazily create a state directory with owner-only permissions on Unix.
pub fn ensure_state_dir(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Error::StateDir(
            "state directory path must not be empty. Pass a writable directory path.".to_string(),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        // Preserve an existing directory's permissions: callers may intentionally pass a
        // pre-provisioned host directory. Only directories created here receive 0700.
        if path.exists() {
            return path.is_dir().then_some(()).ok_or_else(|| {
                Error::StateDir(format!(
                    "cannot use state directory {}: path exists and is not a directory. Set --state-dir or {STATE_DIR_ENV_VAR} to a writable directory.",
                    path.display()
                ))
            });
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path).map_err(|err| create_error(path, &err))
    }

    #[cfg(not(unix))]
    {
        if path.exists() {
            return path.is_dir().then_some(()).ok_or_else(|| {
                Error::StateDir(format!(
                    "cannot use state directory {}: path exists and is not a directory. Set --state-dir or {STATE_DIR_ENV_VAR} to a writable directory.",
                    path.display()
                ))
            });
        }
        fs::create_dir_all(path).map_err(|err| create_error(path, &err))
    }
}

fn create_error(path: &Path, err: &std::io::Error) -> Error {
    Error::StateDir(format!(
        "cannot create state directory {}: {err}. Set --state-dir or {STATE_DIR_ENV_VAR} to a writable directory.",
        path.display()
    ))
}

/// Whether `path` is `dir` itself or lies below it. The comparison resolves symlinks in
/// the longest existing prefix while still allowing either path not to exist yet.
pub(crate) fn path_is_within(path: &Path, dir: &Path) -> bool {
    let path = comparable_path(path);
    let dir = comparable_path(dir);
    path == dir || path.starts_with(dir)
}

/// The subtree of a traversal root that must be pruned because it contains the state dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StateExclusion {
    None,
    All,
    Subtree(PathBuf),
}

impl StateExclusion {
    /// Whether `entry` (walked under `walk_root`) belongs to the excluded state subtree.
    pub(crate) fn excludes(&self, walk_root: &Path, entry: &Path) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Subtree(relative) => entry
                .strip_prefix(walk_root)
                .is_ok_and(|rel| rel == relative || rel.starts_with(relative)),
        }
    }
}

/// Compute how `state_dir` relates to `walk_root` so walkers can prune the exact state
/// subtree without touching unrelated dotfiles.
pub(crate) fn state_exclusion(walk_root: &Path, state_dir: &Path) -> StateExclusion {
    let root = comparable_path(walk_root);
    let state = comparable_path(state_dir);
    if root == state || root.starts_with(&state) {
        StateExclusion::All
    } else if let Ok(relative) = state.strip_prefix(&root) {
        StateExclusion::Subtree(relative.to_path_buf())
    } else {
        StateExclusion::None
    }
}

/// Absolute, lexically normalized path with the longest existing ancestor canonicalized.
/// Used only for comparisons; the original supplied path remains the state path.
fn comparable_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let normalized = normalize_lexical(&absolute);

    let mut existing = normalized.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut resolved = canonical;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = existing.file_name().map(ToOwned::to_owned) else {
            return normalized;
        };
        tail.push(name);
        if !existing.pop() {
            return normalized;
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}
