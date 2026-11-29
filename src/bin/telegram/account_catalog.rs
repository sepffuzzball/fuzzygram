//! Account-scoped catalog: ties a validated Telegram identity to a local catalog
//! directory owned by the application, so an offline catalog never leaks into (or
//! is confused with) the session/TDLib cache.
//!
//! This module has no network and no transport/key dependencies: it only needs the
//! absolute session directory, a validated [`AccountId`], and a verified [`TdlEnv`].
//! It opens a catalog at `<session>/local-media/<env>/account-<id>/catalog.sqlite3`.
//!
//! On Unix the owned directories are created with mode `0o700` (private). The caller
//! must supply a trusted, already-private plaintext SQLite directory; the symlink
//! and file-type checks here are best-effort (not race-safe), and Windows ACL setup
//! is left to the caller.
//!
//! Errors never include the raw `getMe` reply text.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use fuzzygram::{Catalog, Error as CatalogError};

/// Largest positive integer that is exactly representable as an IEEE-754 safe
/// integer (int53). TDLib emits int53 ids as JSON numbers.
pub const MAX_SAFE_INT53: i64 = (1 << 53) - 1;

/// The Telegram API environment, verified by the caller before it is passed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TdlEnv {
    Production,
    /// Kept for tests and future environments. The connected slice runs in
    /// Production (pinned clients config has `use_test_dc: false`), so this variant
    /// is only constructed by the account_catalog unit tests today.
    #[allow(dead_code)]
    Test,
}

impl TdlEnv {
    /// Stable directory segment for this environment. Production is the only one
    /// used by the connected slice; Test is kept for tests.
    pub fn as_str(self) -> &'static str {
        match self {
            TdlEnv::Production => "production",
            TdlEnv::Test => "test",
        }
    }
}

/// A validated positive int53 Telegram account id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(i64);

impl AccountId {
    /// Construct from a positive int53 value; returns `None` for zero/negative or
    /// values that exceed the safe-int53 range.
    pub fn new(id: i64) -> Option<Self> {
        if id > 0 && id <= MAX_SAFE_INT53 {
            Some(AccountId(id))
        } else {
            None
        }
    }

    pub fn as_i64(self) -> i64 {
        self.0
    }
}

/// Errors produced while resolving the account identity or opening its catalog.
/// Never embeds the raw reply JSON.
#[derive(Debug)]
pub enum AccountError {
    /// The session directory must be absolute.
    SessionDirNotAbsolute,
    /// The `getMe` reply failed structural validation (a field was missing or of
    /// the wrong shape). The description is a fixed, static string.
    MalformedIdentity(&'static str),
    /// The reply's `@extra` did not match the request's expected value.
    ExtraMismatch,
    /// The user's `type` is not `userTypeRegular`.
    NotRegularUser,
    /// The user id was not strictly positive.
    IdNotPositive,
    /// The user id exceeded the int53 safe-integer range.
    IdTooLarge,
    /// An owned path is a symbolic link (best-effort check, not race-safe).
    Symlink { what: &'static str, path: PathBuf },
    /// An owned path exists but is not a directory.
    NotADirectory { path: PathBuf },
    /// The catalog file exists but is not a regular file (e.g. a directory, fifo).
    NotAFile { path: PathBuf },
    /// Filesystem error.
    Io(io::Error),
    /// Catalog open/migration failure.
    Catalog(CatalogError),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountError::SessionDirNotAbsolute => {
                write!(f, "the session directory must be an absolute path")
            }
            AccountError::MalformedIdentity(desc) => write!(f, "getMe identity invalid: {desc}"),
            AccountError::ExtraMismatch => {
                write!(f, "getMe reply @extra did not match the request")
            }
            AccountError::NotRegularUser => {
                write!(f, "getMe user is not a regular user (userTypeRegular)")
            }
            AccountError::IdNotPositive => write!(f, "account id must be positive"),
            AccountError::IdTooLarge => {
                write!(f, "account id exceeds the int53 safe-integer range")
            }
            AccountError::Symlink { what, path } => {
                write!(f, "{what} is a symbolic link: {}", path.display())
            }
            AccountError::NotADirectory { path } => {
                write!(f, "expected a directory at {}", path.display())
            }
            AccountError::NotAFile { path } => {
                write!(f, "catalog path is not a regular file: {}", path.display())
            }
            AccountError::Io(err) => write!(f, "filesystem error: {err}"),
            AccountError::Catalog(err) => write!(f, "catalog error: {err}"),
        }
    }
}

impl std::error::Error for AccountError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AccountError::Io(err) => Some(err),
            AccountError::Catalog(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for AccountError {
    fn from(err: io::Error) -> Self {
        AccountError::Io(err)
    }
}

impl From<CatalogError> for AccountError {
    fn from(err: CatalogError) -> Self {
        AccountError::Catalog(err)
    }
}

/// Validate a `user` object as a viable account identity and extract the id.
///
/// Accepts only `@type` == `user`, a `type` of `userTypeRegular`, and an `id` that is
/// a positive integer JSON number within the int53 safe-integer range. Does not
/// inspect `@extra`.
pub fn parse_valid_account_id(value: &Value) -> Result<AccountId, AccountError> {
    if value.get("@type").and_then(Value::as_str) != Some("user") {
        return Err(AccountError::MalformedIdentity("@type is not \"user\""));
    }

    let is_regular = value
        .get("type")
        .and_then(|t| t.get("@type"))
        .and_then(Value::as_str)
        == Some("userTypeRegular");
    if !is_regular {
        return Err(AccountError::NotRegularUser);
    }

    let id = value
        .get("id")
        .ok_or(AccountError::MalformedIdentity("missing id"))?;
    let id = match id {
        Value::Number(number) => number
            .as_i64()
            .ok_or(AccountError::MalformedIdentity("id is not a safe integer"))?,
        _ => return Err(AccountError::MalformedIdentity("id is not a JSON number")),
    };

    if id <= 0 {
        return Err(AccountError::IdNotPositive);
    }
    if id > MAX_SAFE_INT53 {
        return Err(AccountError::IdTooLarge);
    }

    AccountId::new(id).ok_or(AccountError::MalformedIdentity("id out of int53 range"))
}

/// Validate a `user` object AND verify its `@extra` exactly equals `expected_extra`.
pub fn parse_account_id(value: &Value, expected_extra: &str) -> Result<AccountId, AccountError> {
    match value.get("@extra").and_then(Value::as_str) {
        Some(extra) if extra == expected_extra => {}
        _ => return Err(AccountError::ExtraMismatch),
    }
    parse_valid_account_id(value)
}

/// Extract the `@extra` a `user` object reply carried, if any.
pub fn reply_extra(value: &Value) -> Option<&str> {
    value.get("@extra").and_then(Value::as_str)
}

/// The application-owned catalog path for an account: distinct from the offline
/// catalog paths and the TDLib cache under the session root.
pub fn catalog_path(session_dir: &Path, env: TdlEnv, id: AccountId) -> PathBuf {
    session_dir
        .join("local-media")
        .join(env.as_str())
        .join(format!("account-{}", id.as_i64()))
        .join("catalog.sqlite3")
}

/// An account-scoped, application-owned catalog location. It resolves and prepares
/// the private catalog directory but never holds a `Catalog` handle: the catalog is
/// owned by the caller (the session hands it to a `FilingCoordinator`), so there is
/// never a second open handle to the same file.
pub struct AccountCatalog {
    /// The absolute path of the catalog file this identity owns.
    pub path: PathBuf,
}

impl AccountCatalog {
    /// Resolve (and, if needed, create) the private catalog directory for a validated
    /// account. `session_dir` must be trusted and absolute. No directory is created if
    /// the identity is invalid (the caller must pass a validated `AccountId`).
    pub fn open(session_dir: &Path, env: TdlEnv, account: AccountId) -> Result<Self, AccountError> {
        if !session_dir.is_absolute() {
            return Err(AccountError::SessionDirNotAbsolute);
        }
        let path = catalog_path(session_dir, env, account);

        let base = session_dir.join("local-media");
        let env_dir = base.join(env.as_str());
        let account_dir = env_dir.join(format!("account-{}", account.as_i64()));

        // Order matters: we reject a symlink on an owned directory before creating
        // anything beneath it.
        ensure_owned_dir(&base, "local-media")?;
        ensure_owned_dir(&env_dir, "local-media/<env>")?;
        ensure_owned_dir(&account_dir, "account directory")?;
        ensure_regular_leaf_file(&path)?;

        Ok(Self { path })
    }

    /// Opens the catalog database at the resolved path. The caller owns the resulting
    /// connection (a `FilingCoordinator` takes ownership); this account resource never
    /// holds a second handle.
    pub fn open_catalog(&self) -> Result<Catalog, AccountError> {
        Catalog::open(&self.path).map_err(AccountError::from)
    }
}

/// Best-effort check (not race-safe) that an owned directory exists as a real
/// directory and is not a symlink; creates it with private 0700 permissions on Unix.
fn ensure_owned_dir(path: &Path, what: &'static str) -> Result<(), AccountError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AccountError::Symlink {
                    what,
                    path: path.to_path_buf(),
                });
            }
            if !meta.file_type().is_dir() {
                return Err(AccountError::NotADirectory {
                    path: path.to_path_buf(),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => create_private_dir(path),
        Err(err) => Err(AccountError::Io(err)),
    }
}

fn create_private_dir(path: &Path) -> Result<(), AccountError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(AccountError::Io)
}

/// Best-effort, fail-closed catalog file check: reject a symbolic link or any
/// non-regular file (directory, fifo, device) that occupies the target path.
fn ensure_regular_leaf_file(path: &Path) -> Result<(), AccountError> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(AccountError::Symlink {
                what: "catalog.sqlite3",
                path: path.to_path_buf(),
            });
        }
        if !meta.file_type().is_file() {
            return Err(AccountError::NotAFile {
                path: path.to_path_buf(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuzzygram::FolderKind;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("fz-account-catalog-{}-{}", std::process::id(), n))
    }

    fn regular_value(id: i64, extra: &str) -> Value {
        serde_json::json!({
            "@type": "user",
            "@extra": extra,
            "id": id,
            "first_name": "A",
            "type": { "@type": "userTypeRegular" },
        })
    }

    // ------------------------------------------------------------ identity parsing

    #[test]
    fn parses_regular_identity() {
        let id = parse_account_id(&regular_value(123, "e1"), "e1").unwrap();
        assert_eq!(id.as_i64(), 123);
    }

    #[test]
    fn parse_valid_ignores_extra() {
        // @extra is only checked by parse_account_id, not the valid-id parser.
        assert_eq!(
            parse_valid_account_id(&regular_value(5, "whatever"))
                .unwrap()
                .as_i64(),
            5
        );
    }

    #[test]
    fn rejects_wrong_type() {
        let value = serde_json::json!({
            "@type": "chat", "@extra": "e", "id": 1,
            "type": { "@type": "userTypeRegular" }
        });
        assert!(matches!(
            parse_account_id(&value, "e"),
            Err(AccountError::MalformedIdentity(_))
        ));
    }

    #[test]
    fn rejects_extra_mismatch() {
        let value = regular_value(1, "expected");
        assert!(matches!(
            parse_account_id(&value, "other"),
            Err(AccountError::ExtraMismatch)
        ));
    }

    #[test]
    fn rejects_non_regular_user() {
        let value = serde_json::json!({
            "@type": "user", "@extra": "e", "id": 1,
            "type": { "@type": "userTypeBot" }
        });
        assert!(matches!(
            parse_account_id(&value, "e"),
            Err(AccountError::NotRegularUser)
        ));
    }

    #[test]
    fn rejects_missing_id() {
        let value = serde_json::json!({
            "@type": "user", "@extra": "e", "type": { "@type": "userTypeRegular" }
        });
        assert!(matches!(
            parse_account_id(&value, "e"),
            Err(AccountError::MalformedIdentity(_))
        ));
    }

    #[test]
    fn rejects_string_id() {
        let value = serde_json::json!({
            "@type": "user", "@extra": "e", "id": "7",
            "type": { "@type": "userTypeRegular" }
        });
        assert!(matches!(
            parse_account_id(&value, "e"),
            Err(AccountError::MalformedIdentity(_))
        ));
    }

    #[test]
    fn rejects_zero_and_negative() {
        assert!(parse_account_id(&regular_value(0, "e"), "e").is_err());
        assert!(parse_account_id(&regular_value(-5, "e"), "e").is_err());
    }

    #[test]
    fn rejects_oversized_id() {
        assert!(parse_account_id(&regular_value(MAX_SAFE_INT53 + 1, "e"), "e").is_err());
    }

    #[test]
    fn account_id_new_enforces_bounds() {
        assert_eq!(AccountId::new(0), None);
        assert_eq!(AccountId::new(-1), None);
        assert_eq!(AccountId::new(MAX_SAFE_INT53 + 1), None);
        assert_eq!(AccountId::new(7), Some(AccountId(7)));
    }

    // ------------------------------------------------------------ path separation

    #[test]
    fn separates_account_and_env_even_with_same_base() {
        let root = temp_root();
        let prod7a = catalog_path(&root, TdlEnv::Production, AccountId(7));
        let prod8 = catalog_path(&root, TdlEnv::Production, AccountId(8));
        let test7 = catalog_path(&root, TdlEnv::Test, AccountId(7));
        assert_ne!(prod7a, prod8, "account must separate");
        assert_ne!(prod7a, test7, "environment must separate");
        assert!(prod7a.starts_with(root.join("local-media").join("production")));
        assert!(test7.starts_with(root.join("local-media").join("test")));
    }

    #[test]
    fn requires_absolute_session_dir() {
        let err = AccountCatalog::open(Path::new("relative"), TdlEnv::Production, AccountId(1));
        assert!(matches!(err, Err(AccountError::SessionDirNotAbsolute)));
    }

    #[test]
    fn no_files_created_for_an_unopened_catalog() {
        let root = temp_root();
        // We deliberately never call open(), so nothing under local-media exists.
        assert!(!root.join("local-media").exists());
    }

    // ------------------------------------------------------------ open / reopen

    #[test]
    fn reopens_same_account_root() {
        let root = temp_root();
        {
            let ac = AccountCatalog::open(&root, TdlEnv::Production, AccountId(7)).unwrap();
            let cat = ac.open_catalog().unwrap();
            cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
            assert_eq!(
                ac.path,
                catalog_path(&root, TdlEnv::Production, AccountId(7))
            );
        }
        {
            let ac = AccountCatalog::open(&root, TdlEnv::Production, AccountId(7)).unwrap();
            let cat = ac.open_catalog().unwrap();
            let roots = cat.list_root_folders(FolderKind::Gif).unwrap();
            assert_eq!(
                roots.len(),
                1,
                "same account root must reopen with persisted data"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_account_leaf_directory() {
        let root = temp_root();
        let env_dir = root.join("local-media").join("production");
        let account_dir = env_dir.join("account-1");
        std::fs::create_dir_all(&env_dir).unwrap();
        let real = root.join("real-account");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &account_dir).unwrap();

        let err = AccountCatalog::open(&root, TdlEnv::Production, AccountId(1));
        assert!(matches!(err, Err(AccountError::Symlink { .. })));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_catalog_file() {
        let root = temp_root();
        let account_dir = root
            .join("local-media")
            .join("production")
            .join("account-1");
        std::fs::create_dir_all(&account_dir).unwrap();
        let real = root.join("real-file");
        std::fs::write(&real, b"").unwrap();
        std::os::unix::fs::symlink(&real, account_dir.join("catalog.sqlite3")).unwrap();

        let err = AccountCatalog::open(&root, TdlEnv::Production, AccountId(1));
        assert!(matches!(err, Err(AccountError::Symlink { .. })));
    }

    #[test]
    fn rejects_non_regular_catalog_file() {
        let root = temp_root();
        let account_dir = root
            .join("local-media")
            .join("production")
            .join("account-1");
        std::fs::create_dir_all(&account_dir).unwrap();
        // A directory sitting where the sqlite file should be is fail-closed rejected.
        std::fs::create_dir_all(account_dir.join("catalog.sqlite3")).unwrap();

        let err = AccountCatalog::open(&root, TdlEnv::Production, AccountId(1));
        assert!(matches!(err, Err(AccountError::NotAFile { .. })));
    }
}
