use thiserror::Error;

pub const MAX_EDIT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SftpSafetyError {
    #[error("invalid remote path")]
    InvalidPath,
    #[error("remote path is outside the SFTP home directory")]
    OutsideHome,
    #[error("file exceeds the 1 MiB editing limit")]
    TooLarge,
    #[error("file is not UTF-8 text")]
    NotText,
}

/// Validate a client-supplied path relative to the SFTP home directory.
pub fn relative_path(path: &str) -> Result<&str, SftpSafetyError> {
    if path.starts_with('/')
        || path.contains(['\0', '\\', ':'])
        || path.split('/').any(|part| part == "..")
    {
        return Err(SftpSafetyError::InvalidPath);
    }
    Ok(path)
}

fn canonical_absolute(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\0')
        && (path == "/"
            || (!path.ends_with('/')
                && path[1..]
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != "..")))
}

/// Check server-canonicalized paths at a component boundary, not a string prefix.
/// SFTP cannot make this check atomic with a subsequent operation.
pub fn ensure_within_home(home: &str, path: &str) -> Result<(), SftpSafetyError> {
    if !canonical_absolute(home) || !canonical_absolute(path) {
        return Err(SftpSafetyError::InvalidPath);
    }
    if home == "/"
        || path == home
        || path
            .strip_prefix(home)
            .is_some_and(|suffix| suffix.starts_with('/'))
    {
        Ok(())
    } else {
        Err(SftpSafetyError::OutsideHome)
    }
}

/// Reject binary data and oversized files before putting them in an editor.
pub fn editor_text(bytes: &[u8]) -> Result<&str, SftpSafetyError> {
    if bytes.len() > MAX_EDIT_BYTES {
        return Err(SftpSafetyError::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| SftpSafetyError::NotText)?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(SftpSafetyError::NotText);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_absolute_parent_and_nul_components() {
        for path in [
            "/etc/passwd",
            "../secret",
            "a/../secret",
            "a\0b",
            r"..\secret",
            "C:secret",
            "file:stream",
        ] {
            assert_eq!(relative_path(path), Err(SftpSafetyError::InvalidPath));
        }
        for path in ["", ".", "docs/file.txt", "a/..safe"] {
            assert_eq!(relative_path(path), Ok(path));
        }
    }

    #[test]
    fn canonical_home_requires_a_real_component_boundary() {
        assert_eq!(ensure_within_home("/home/user", "/home/user"), Ok(()));
        assert_eq!(ensure_within_home("/home/user", "/home/user/file"), Ok(()));
        assert_eq!(
            ensure_within_home("/home/user", "/home/user2/file"),
            Err(SftpSafetyError::OutsideHome)
        );
        assert_eq!(
            ensure_within_home("/home/user", "/etc/passwd"),
            Err(SftpSafetyError::OutsideHome)
        );
        for path in ["/home/user/../etc", "/home/user//file", "/home/user/"] {
            assert_eq!(
                ensure_within_home("/home/user", path),
                Err(SftpSafetyError::InvalidPath)
            );
        }
        assert_eq!(ensure_within_home("/", "/etc/file"), Ok(()));
    }

    #[test]
    fn editor_accepts_only_bounded_utf8_text() {
        assert_eq!(
            editor_text("日本語\r\n\tok".as_bytes()),
            Ok("日本語\r\n\tok")
        );
        assert_eq!(editor_text(b"a\0b"), Err(SftpSafetyError::NotText));
        assert_eq!(editor_text(&[0xff]), Err(SftpSafetyError::NotText));
        assert_eq!(
            editor_text(&vec![b'a'; MAX_EDIT_BYTES]).unwrap().len(),
            MAX_EDIT_BYTES
        );
        assert_eq!(
            editor_text(&vec![b'a'; MAX_EDIT_BYTES + 1]),
            Err(SftpSafetyError::TooLarge)
        );
    }
}
