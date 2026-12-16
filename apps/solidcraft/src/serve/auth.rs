//! The remote HTTP credential belongs to the workspace, not the native control channel.

use std::io::{self, ErrorKind};
use std::path::Path;

#[cfg(any(unix, test))]
const HEX_LEN: usize = 64;
pub(super) const TOKEN_FILE_NAME: &str = "http.token";

// Intentionally no Debug or Serialize: this value must never enter logs or the wire schema.
pub(super) struct BearerToken(String);

impl BearerToken {
    #[cfg(any(unix, test))]
    pub(super) fn parse(bytes: &[u8]) -> io::Result<Self> {
        let token = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let valid = token.len() == HEX_LEN && token.iter().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        if !valid {
            return Err(io::Error::new(ErrorKind::InvalidData, "expected a 32-byte bearer token encoded as 64 lowercase hex characters"));
        }
        let token = std::str::from_utf8(token).map_err(|_| io::Error::new(ErrorKind::InvalidData, "token file is not ASCII"))?;
        Ok(Self(token.to_owned()))
    }

    pub(super) fn matches(&self, authorization: &[u8]) -> bool {
        let Ok(value) = std::str::from_utf8(authorization) else { return false };
        let Some((scheme, token)) = value.split_at_checked("Bearer ".len()) else { return false };
        scheme.eq_ignore_ascii_case("Bearer ") && solidcraft_control::auth::tokens_match(&self.0, token)
    }

    #[cfg(unix)]
    pub(super) fn load(path: &Path, create: bool) -> io::Result<Self> {
        match read_private(path) {
            Err(error) if create && error.kind() == ErrorKind::NotFound => create_private(path),
            result => result,
        }
    }

    #[cfg(not(unix))]
    pub(super) fn load(_path: &Path, _create: bool) -> io::Result<Self> {
        Err(io::Error::new(ErrorKind::Unsupported, "private HTTP token files are not supported on this platform"))
    }
}

#[cfg(unix)]
fn read_private(path: &Path) -> io::Result<BearerToken> {
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // Nonblocking open prevents a FIFO supplied as the token file from stalling startup.
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != rustix::process::geteuid().as_raw() || !matches!(meta.mode() & 0o777, 0o400 | 0o600) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "token file must be a regular file owned by the current user, with mode 0400 or 0600",
        ));
    }
    let mut bytes = Vec::with_capacity(HEX_LEN + 2);
    file.take((HEX_LEN + 2) as u64).read_to_end(&mut bytes)?;
    BearerToken::parse(&bytes)
}

#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<BearerToken> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let parent = path.parent().ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "missing token directory"))?;
    let token = solidcraft_control::server::new_token().ok_or_else(|| io::Error::other("could not generate a random HTTP bearer token"))?;
    let mut file = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o600)).tempfile_in(parent)?;
    // Set the final private mode even when the caller's umask masks owner access.
    file.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
    writeln!(file, "{token}")?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(BearerToken(token)),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => read_private(path),
        Err(error) => Err(error.error),
    }
}
