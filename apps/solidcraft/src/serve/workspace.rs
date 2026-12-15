//! Private workspace creation, ownership/privacy validation, exclusive OS process locking,
//! and `vfs::PathScope` confinement for `solidcraft --serve` (C08 / M1/T03).

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use solidcraft_engine::io::vfs::PathScope;

/// Private server-owned metadata directory reserved inside the workspace root.
pub const SERVER_META_DIR: &str = ".solidcraft-server";
/// Stable lock file inside [`SERVER_META_DIR`] held for the full runtime lifetime.
pub const LOCK_FILE_NAME: &str = "lock";
/// Explicit workspace-scoped import cache directory inside [`SERVER_META_DIR`].
pub const IMPORT_CACHE_DIR_NAME: &str = "import-cache";

/// Typed startup/validation errors for the hosted workspace and its process lock.
#[derive(Debug)]
pub enum WorkspaceError {
    InvalidPath(String),
    AlreadyLocked { workspace: PathBuf, lock_path: PathBuf },
    UnsuitableDirectory { path: PathBuf, reason: String },
    SymlinkRejected { path: PathBuf, reason: String },
    Io { path: PathBuf, action: &'static str, source: std::io::Error },
    ScopeRejected(String),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(reason) => write!(f, "invalid workspace path: {reason}"),
            Self::AlreadyLocked { workspace, lock_path } => write!(
                f,
                "workspace `{}` is already owned by another running SolidCraft server process (exclusive lock held on `{}`)",
                workspace.display(),
                lock_path.display()
            ),
            Self::UnsuitableDirectory { path, reason } => {
                write!(f, "workspace path `{}` is unsuitable: {reason}", path.display())
            }
            Self::SymlinkRejected { path, reason } => {
                write!(f, "refusing symlink at `{}`: {reason}", path.display())
            }
            Self::Io { path, action, source } => {
                write!(f, "could not {action} `{}`: {source}", path.display())
            }
            Self::ScopeRejected(reason) => write!(f, "could not confine workspace path scope: {reason}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}

/// Exclusive OS file lock handle held for the entire hosted runtime lifetime.
///
/// The lock file is deliberately left in place after shutdown (never unlinked/recreated) so
/// concurrent starters always contend on the same inode and `SIGKILL` recovery needs no stale-lock
/// heuristics.
pub struct WorkspaceLock {
    file: File,
    path: PathBuf,
}

impl WorkspaceLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Validated, locked, and confined hosted workspace.
pub struct HostedWorkspace {
    root: PathBuf,
    server_dir: PathBuf,
    import_cache_dir: PathBuf,
    path_scope: PathScope,
    lock: Arc<WorkspaceLock>,
}

impl HostedWorkspace {
    /// Resolve, create or validate, lock, and confine `raw_path` without altering the process
    /// working directory or existing user directory permissions.
    pub fn acquire(raw_path: &Path) -> Result<Self, WorkspaceError> {
        if raw_path.as_os_str().is_empty() {
            return Err(WorkspaceError::InvalidPath("path must not be empty".into()));
        }

        // Resolve relative paths once against the startup working directory without mutating CWD.
        let resolved = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            let cwd = std::env::current_dir().map_err(|source| WorkspaceError::Io {
                path: raw_path.to_path_buf(),
                action: "read current working directory for",
                source,
            })?;
            cwd.join(raw_path)
        };

        // 1. Create missing root privately, or validate an existing directory without mutating
        //    its permissions. An explicitly supplied root symlink may resolve to its canonical
        //    directory target; a dangling symlink fails clearly.
        let created_root = match fs::symlink_metadata(&resolved) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                create_private_dir(&resolved, true)?;
                true
            }
            Err(source) => {
                return Err(WorkspaceError::Io { path: resolved, action: "inspect workspace", source });
            }
            Ok(link_meta) => {
                let target_meta = fs::metadata(&resolved).map_err(|source| {
                    if link_meta.file_type().is_symlink() && source.kind() == ErrorKind::NotFound {
                        WorkspaceError::UnsuitableDirectory { path: resolved.clone(), reason: "workspace path is a broken symlink".into() }
                    } else {
                        WorkspaceError::Io { path: resolved.clone(), action: "inspect workspace target", source }
                    }
                })?;
                if !target_meta.is_dir() {
                    return Err(WorkspaceError::UnsuitableDirectory { path: resolved, reason: "path exists but is not a directory".into() });
                }
                false
            }
        };

        let root =
            fs::canonicalize(&resolved).map_err(|source| WorkspaceError::Io { path: resolved.clone(), action: "canonicalize workspace", source })?;
        let root_meta =
            fs::metadata(&root).map_err(|source| WorkspaceError::Io { path: root.clone(), action: "inspect canonical workspace", source })?;
        validate_private_dir_metadata(&root, &root_meta, "workspace root")?;
        let _ = created_root;

        // 2. Ensure internal `.solidcraft-server` directory exists without symlink redirection.
        let server_dir = root.join(SERVER_META_DIR);
        ensure_private_internal_dir(&root, &server_dir, SERVER_META_DIR)?;

        // 3. Acquire the exclusive workspace process lock BEFORE any cache or controller activity.
        let lock_path = server_dir.join(LOCK_FILE_NAME);
        let lock = acquire_exclusive_lock(&root, &server_dir, &lock_path)?;

        // 4. Only after the lock is held, prepare the workspace-scoped import cache directory.
        let import_cache_dir = server_dir.join(IMPORT_CACHE_DIR_NAME);
        ensure_private_internal_dir(&server_dir, &import_cache_dir, IMPORT_CACHE_DIR_NAME)?;

        // 5. Build the strict `vfs::PathScope` confined to the canonical workspace root with
        //    automatic "follow open design" expansion disabled.
        let (scope, rejected) = PathScope::new_strict([root.clone()]).map_err(|rej| {
            let detail = rej.into_iter().map(|r| format!("`{}`: {}", r.path.display(), r.reason)).collect::<Vec<_>>().join("; ");
            WorkspaceError::ScopeRejected(detail)
        })?;
        if !rejected.is_empty() {
            let detail = rejected.into_iter().map(|r| format!("`{}`: {}", r.path.display(), r.reason)).collect::<Vec<_>>().join("; ");
            return Err(WorkspaceError::ScopeRejected(detail));
        }
        let path_scope = scope.with_follow_open_design(false);

        Ok(Self { root, server_dir, import_cache_dir, path_scope, lock: Arc::new(lock) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn server_dir(&self) -> &Path {
        &self.server_dir
    }

    pub fn lock_path(&self) -> &Path {
        self.lock.path()
    }

    pub fn import_cache_dir(&self) -> &Path {
        &self.import_cache_dir
    }

    pub fn path_scope(&self) -> PathScope {
        self.path_scope.clone()
    }

    /// Share ownership of the exclusive OS workspace lock with the live controller owner thread so
    /// dropping a timed-out [`super::lifecycle::HostedRuntime`] never releases the lock while
    /// active work or the owner thread continues running.
    pub fn lock_arc(&self) -> Arc<WorkspaceLock> {
        Arc::clone(&self.lock)
    }

    /// Whether `path` lies inside or equals the reserved internal `.solidcraft-server` metadata
    /// subtree (never exposed as user design content by later file APIs).
    pub fn is_reserved_internal_path(&self, path: &Path) -> bool {
        let candidate = if path.is_absolute() { path.to_path_buf() } else { self.root.join(path) };
        if candidate.starts_with(&self.server_dir) {
            return true;
        }
        if let Ok(canon) = fs::canonicalize(&candidate)
            && canon.starts_with(&self.server_dir)
        {
            return true;
        }
        candidate.components().any(|c| matches!(c, std::path::Component::Normal(name) if name == SERVER_META_DIR))
    }
}

fn create_private_dir(path: &Path, recursive: bool) -> Result<(), WorkspaceError> {
    let mut builder = DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|source| WorkspaceError::Io { path: path.to_path_buf(), action: "create private directory", source })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| WorkspaceError::Io {
            path: path.to_path_buf(),
            action: "set 0700 permissions on newly created directory",
            source,
        })?;
    }
    Ok(())
}

fn ensure_private_internal_dir(expected_parent: &Path, path: &Path, expected_name: &str) -> Result<(), WorkspaceError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            create_private_dir(path, false)?;
        }
        Err(source) => {
            return Err(WorkspaceError::Io { path: path.to_path_buf(), action: "inspect internal server directory", source });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(WorkspaceError::SymlinkRejected {
                    path: path.to_path_buf(),
                    reason: "internal server metadata directory must not be a symlink".into(),
                });
            }
            if !meta.file_type().is_dir() {
                return Err(WorkspaceError::UnsuitableDirectory {
                    path: path.to_path_buf(),
                    reason: "internal server metadata path exists but is not a directory".into(),
                });
            }
        }
    }

    let meta = fs::symlink_metadata(path).map_err(|source| WorkspaceError::Io {
        path: path.to_path_buf(),
        action: "validate internal server directory",
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(WorkspaceError::SymlinkRejected {
            path: path.to_path_buf(),
            reason: "internal server metadata directory must not be a symlink".into(),
        });
    }
    validate_private_dir_metadata(path, &meta, "internal server directory")?;

    let canon = fs::canonicalize(path).map_err(|source| WorkspaceError::Io {
        path: path.to_path_buf(),
        action: "canonicalize internal server directory",
        source,
    })?;
    let expected = expected_parent.join(expected_name);
    if canon != expected {
        return Err(WorkspaceError::SymlinkRejected {
            path: path.to_path_buf(),
            reason: format!("resolved to `{}` outside expected `{}`", canon.display(), expected.display()),
        });
    }
    Ok(())
}

fn acquire_exclusive_lock(workspace_root: &Path, server_dir: &Path, lock_path: &Path) -> Result<WorkspaceLock, WorkspaceError> {
    match fs::symlink_metadata(lock_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(WorkspaceError::Io { path: lock_path.to_path_buf(), action: "inspect workspace lock file", source });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(WorkspaceError::SymlinkRejected {
                    path: lock_path.to_path_buf(),
                    reason: "workspace lock file must not be a symlink".into(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(WorkspaceError::UnsuitableDirectory {
                    path: lock_path.to_path_buf(),
                    reason: "workspace lock path exists and is not a regular file".into(),
                });
            }
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }

    let file = opts.open(lock_path).map_err(|source| {
        #[cfg(unix)]
        if source.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return WorkspaceError::SymlinkRejected { path: lock_path.to_path_buf(), reason: "workspace lock file must not be a symlink".into() };
        }
        WorkspaceError::Io { path: lock_path.to_path_buf(), action: "open workspace lock file", source }
    })?;

    let meta =
        file.metadata().map_err(|source| WorkspaceError::Io { path: lock_path.to_path_buf(), action: "inspect open workspace lock file", source })?;
    if !meta.is_file() {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: lock_path.to_path_buf(),
            reason: "opened workspace lock handle is not a regular file".into(),
        });
    }
    validate_private_file_metadata(lock_path, &meta)?;

    let canon = fs::canonicalize(lock_path).map_err(|source| WorkspaceError::Io {
        path: lock_path.to_path_buf(),
        action: "canonicalize workspace lock file",
        source,
    })?;
    let expected = server_dir.join(LOCK_FILE_NAME);
    if canon != expected {
        return Err(WorkspaceError::SymlinkRejected {
            path: lock_path.to_path_buf(),
            reason: format!("resolved to `{}` outside expected `{}`", canon.display(), expected.display()),
        });
    }

    match file.try_lock() {
        Ok(()) => Ok(WorkspaceLock { file, path: canon }),
        Err(TryLockError::WouldBlock) => Err(WorkspaceError::AlreadyLocked { workspace: workspace_root.to_path_buf(), lock_path: canon }),
        Err(TryLockError::Error(source)) => Err(WorkspaceError::Io { path: canon, action: "acquire exclusive lock on", source }),
    }
}

#[cfg(unix)]
fn validate_private_dir_metadata(path: &Path, meta: &fs::Metadata, label: &str) -> Result<(), WorkspaceError> {
    use std::os::unix::fs::MetadataExt;
    if !meta.is_dir() {
        return Err(WorkspaceError::UnsuitableDirectory { path: path.to_path_buf(), reason: format!("{label} is not a directory") });
    }
    let euid = rustix::process::geteuid().as_raw();
    let owner = meta.uid();
    if owner != euid {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: path.to_path_buf(),
            reason: format!("{label} is owned by uid {owner}, expected effective uid {euid}"),
        });
    }
    let mode = meta.mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: path.to_path_buf(),
            reason: format!(
                "{label} has permissions {mode:04o}, which allows group/other access (expected 0700); refusing to alter existing permissions"
            ),
        });
    }
    if (mode & 0o700) != 0o700 {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: path.to_path_buf(),
            reason: format!("{label} has permissions {mode:04o}, missing owner read/write/execute bits (expected 0700)"),
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_private_dir_metadata(path: &Path, meta: &fs::Metadata, label: &str) -> Result<(), WorkspaceError> {
    if !meta.is_dir() {
        return Err(WorkspaceError::UnsuitableDirectory { path: path.to_path_buf(), reason: format!("{label} is not a directory") });
    }
    Ok(())
}

#[cfg(unix)]
fn validate_private_file_metadata(path: &Path, meta: &fs::Metadata) -> Result<(), WorkspaceError> {
    use std::os::unix::fs::MetadataExt;
    let euid = rustix::process::geteuid().as_raw();
    let owner = meta.uid();
    if owner != euid {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: path.to_path_buf(),
            reason: format!("workspace lock file is owned by uid {owner}, expected effective uid {euid}"),
        });
    }
    let mode = meta.mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: path.to_path_buf(),
            reason: format!(
                "workspace lock file has permissions {mode:04o}, which allows group/other access (expected 0600); refusing to alter existing permissions"
            ),
        });
    }
    if (mode & 0o600) != 0o600 {
        return Err(WorkspaceError::UnsuitableDirectory {
            path: path.to_path_buf(),
            reason: format!("workspace lock file has permissions {mode:04o}, missing owner read/write bits (expected 0600)"),
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_private_file_metadata(_path: &Path, _meta: &fs::Metadata) -> Result<(), WorkspaceError> {
    Ok(())
}
