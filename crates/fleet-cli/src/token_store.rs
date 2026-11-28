//! Where the CLI keeps its sign-in token and how it picks one (ADR-0097).
//!
//! The precedence is `FLEET_CLIENT_TOKEN`, then the OS keychain, then the token file. With the
//! keychain opted out (`FLEET_NO_KEYCHAIN` or `fleet auth login --no-keychain`) it is the
//! variable, then the file, and only `fleet auth logout` still touches the keychain. A
//! [`TokenStore`] is one place a token can live; [`StoreSet`] holds the keychain and the file
//! and [`resolve_token`] and [`save_token`] apply the precedence and the fallbacks. Every
//! failure is a fixed [`StoreError`]: no path, platform detail or token reaches the terminal.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{EnvSnapshot, TOKEN_VAR, non_empty};

/// The keychain service name of every entry.
pub const KEYCHAIN_SERVICE: &str = "fleet";

/// The longest a keychain or file call may block before it counts as unavailable.
pub const STORE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where a token came from or went to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    /// The `FLEET_CLIENT_TOKEN` environment variable.
    Env,
    /// The OS keychain.
    Keychain,
    /// The token file.
    File,
}

impl TokenSource {
    /// The name `fleet auth status` prints.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Keychain => "keychain",
            Self::File => "file",
        }
    }
}

impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A failed store call. The text is fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    /// No keychain here, the keychain refused access, or the call timed out.
    Unavailable,
    /// The token file path is a symlink.
    Symlink,
    /// Reading or writing the token file failed.
    Io,
    /// The keychain returned a different value than it was given.
    Mismatch,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "the token store is not available",
            Self::Symlink => "the token file is a symlink",
            Self::Io => "the token file could not be read or written",
            Self::Mismatch => "the keychain returned a different value than it stored",
        })
    }
}

impl std::error::Error for StoreError {}

/// A token read from a store. `Debug` hides the token.
#[derive(Clone)]
pub struct StoredToken {
    token: String,
    source: TokenSource,
    warning: Option<String>,
}

impl StoredToken {
    /// A token from `source`.
    #[must_use]
    pub fn new(token: String, source: TokenSource, warning: Option<String>) -> Self {
        Self {
            token,
            source,
            warning,
        }
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// The store the token came from.
    #[must_use]
    pub const fn source(&self) -> TokenSource {
        self.source
    }

    pub(crate) fn into_warning(self) -> Option<String> {
        self.warning
    }
}

impl fmt::Debug for StoredToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredToken")
            .field("token", &"[REDACTED]")
            .field("source", &self.source)
            .field("warning", &self.warning)
            .finish()
    }
}

/// One place a token can live. Calls block, so callers run them through [`resolve_token`] and
/// [`save_token`], which time-box them.
pub trait TokenStore: Send + Sync {
    /// The token stored for `account`, or `None` when there is none.
    ///
    /// # Errors
    /// [`StoreError`] when the store cannot be read.
    fn load(&self, account: &str) -> Result<Option<String>, StoreError>;

    /// Stores `token` for `account`, replacing an older one.
    ///
    /// # Errors
    /// [`StoreError`] when the store cannot be written.
    fn store(&self, account: &str, token: &str) -> Result<(), StoreError>;

    /// Removes the token for `account`. Returns whether one was removed.
    ///
    /// # Errors
    /// [`StoreError`] when the store cannot be changed.
    fn delete(&self, account: &str) -> Result<bool, StoreError>;

    /// A warning to print when the token came from this store.
    fn warning(&self) -> Option<String> {
        None
    }
}

fn first_line(text: &str) -> Option<String> {
    non_empty(text.lines().next().map(|line| line.trim().to_owned()))
}

/// The token file. One file serves every account.
#[derive(Debug, Clone)]
pub struct FileStore {
    path: Option<PathBuf>,
}

impl FileStore {
    /// A store at `path`, made absolute once here. `None` is a store that is never available.
    #[must_use]
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: path.map(|p| std::path::absolute(&p).unwrap_or(p)),
        }
    }

    fn path(&self) -> Result<&Path, StoreError> {
        self.path.as_deref().ok_or(StoreError::Unavailable)
    }
}

impl TokenStore for FileStore {
    fn load(&self, _: &str) -> Result<Option<String>, StoreError> {
        match std::fs::read_to_string(self.path()?) {
            Ok(text) => Ok(first_line(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(StoreError::Io),
        }
    }

    fn store(&self, _: &str, token: &str) -> Result<(), StoreError> {
        write_file(self.path()?, token)
    }

    fn delete(&self, _: &str) -> Result<bool, StoreError> {
        match std::fs::remove_file(self.path()?) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(StoreError::Io),
        }
    }

    fn warning(&self) -> Option<String> {
        crate::config::permissive_mode_warning(self.path.as_deref()?)
    }
}

static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

fn write_temp(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = create_private(path)?;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

fn write_file(path: &Path, token: &str) -> Result<(), StoreError> {
    let dir = path.parent().ok_or(StoreError::Io)?;
    prepare_dir(dir).map_err(|_| StoreError::Io)?;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(StoreError::Symlink);
    }
    let serial = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = dir.join(format!(".token.tmp.{}.{serial}", std::process::id()));
    let placed = write_temp(&temp, token).and_then(|()| std::fs::rename(&temp, path));
    if placed.is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err(StoreError::Io);
    }
    sync_dir(dir).map_err(|_| StoreError::Io)
}

#[cfg(target_os = "linux")]
fn bus_missing(address: Option<&str>, runtime_bus_exists: bool) -> bool {
    address.is_none_or(|value| value.trim().is_empty()) && !runtime_bus_exists
}

#[cfg(target_os = "linux")]
fn headless() -> bool {
    let uid = rustix::process::getuid().as_raw();
    let bus = PathBuf::from(format!("/run/user/{uid}/bus"));
    bus_missing(
        std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
        bus.exists(),
    )
}

#[cfg(not(target_os = "linux"))]
const fn headless() -> bool {
    false
}

/// The OS keychain: Keychain Services on macOS, the Secret Service on Linux. Any other target
/// has none.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeychainStore;

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl KeychainStore {
    fn entry(account: &str) -> Result<keyring::Entry, StoreError> {
        if headless() {
            return Err(StoreError::Unavailable);
        }
        keyring::Entry::new(KEYCHAIN_SERVICE, account).map_err(|_| StoreError::Unavailable)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl TokenStore for KeychainStore {
    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        match Self::entry(account)?.get_password() {
            Ok(text) => Ok(first_line(&text)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(StoreError::Unavailable),
        }
    }

    fn store(&self, account: &str, token: &str) -> Result<(), StoreError> {
        Self::entry(account)?
            .set_password(token)
            .map_err(|_| StoreError::Unavailable)
    }

    fn delete(&self, account: &str) -> Result<bool, StoreError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(_) => Err(StoreError::Unavailable),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl TokenStore for KeychainStore {
    fn load(&self, _: &str) -> Result<Option<String>, StoreError> {
        Err(StoreError::Unavailable)
    }

    fn store(&self, _: &str, _: &str) -> Result<(), StoreError> {
        Err(StoreError::Unavailable)
    }

    fn delete(&self, _: &str) -> Result<bool, StoreError> {
        Err(StoreError::Unavailable)
    }
}

/// How a [`MemoryStore`] behaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryMode {
    /// Stores and returns what it was given.
    Works,
    /// Every call fails as unavailable.
    Down,
    /// Accepts a write but returns this value on every read.
    ReadsBack(String),
}

/// An in-memory [`TokenStore`] for tests. `Debug` hides the token.
pub struct MemoryStore {
    state: Mutex<(MemoryMode, Option<String>)>,
}

impl MemoryStore {
    /// An empty store in `mode`.
    #[must_use]
    pub fn new(mode: MemoryMode) -> Self {
        Self {
            state: Mutex::new((mode, None)),
        }
    }

    /// A working store that holds `token`.
    #[must_use]
    pub fn holding(token: &str) -> Self {
        Self {
            state: Mutex::new((MemoryMode::Works, Some(token.to_owned()))),
        }
    }

    /// The token held now, whatever the mode.
    #[must_use]
    pub fn held(&self) -> Option<String> {
        self.state
            .lock()
            .map_or_else(|poisoned| poisoned.into_inner().1.clone(), |s| s.1.clone())
    }

    fn with<T>(&self, f: impl FnOnce(&mut (MemoryMode, Option<String>)) -> T) -> T {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }
}

impl fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryStore")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl TokenStore for MemoryStore {
    fn load(&self, _: &str) -> Result<Option<String>, StoreError> {
        self.with(|(mode, held)| match mode {
            MemoryMode::Down => Err(StoreError::Unavailable),
            MemoryMode::ReadsBack(value) => Ok(Some(value.clone())),
            MemoryMode::Works => Ok(held.clone()),
        })
    }

    fn store(&self, _: &str, token: &str) -> Result<(), StoreError> {
        self.with(|(mode, held)| {
            if *mode == MemoryMode::Down {
                return Err(StoreError::Unavailable);
            }
            *held = Some(token.to_owned());
            Ok(())
        })
    }

    fn delete(&self, _: &str) -> Result<bool, StoreError> {
        self.with(|(mode, held)| {
            if *mode == MemoryMode::Down {
                return Err(StoreError::Unavailable);
            }
            Ok(held.take().is_some())
        })
    }
}

/// The keychain and the file, in precedence order.
#[derive(Clone)]
pub struct StoreSet {
    keychain: Arc<dyn TokenStore>,
    file: Arc<dyn TokenStore>,
    keychain_enabled: bool,
}

impl StoreSet {
    /// A set of the given stores.
    #[must_use]
    pub fn new(keychain: Arc<dyn TokenStore>, file: Arc<dyn TokenStore>) -> Self {
        Self {
            keychain,
            file,
            keychain_enabled: true,
        }
    }

    pub(crate) fn keychain_enabled(&self) -> bool {
        self.keychain_enabled
    }

    /// This set with the keychain left unused: reads and saves go to the file only.
    #[must_use]
    pub fn without_keychain(mut self) -> Self {
        self.keychain_enabled = false;
        self
    }

    /// The OS keychain and the token file at `file_path`.
    #[must_use]
    pub fn system(file_path: Option<PathBuf>) -> Self {
        Self::new(Arc::new(KeychainStore), Arc::new(FileStore::new(file_path)))
    }
}

impl fmt::Debug for StoreSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoreSet")
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    match tokio::time::timeout(STORE_TIMEOUT, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) | Err(_) => Err(StoreError::Unavailable),
    }
}

async fn load_from(store: &Arc<dyn TokenStore>, account: &str) -> Option<String> {
    let (store, account) = (Arc::clone(store), account.to_owned());
    blocking(move || store.load(&account)).await.ok().flatten()
}

async fn warning_of(store: &Arc<dyn TokenStore>) -> Option<String> {
    let store = Arc::clone(store);
    blocking(move || Ok(store.warning())).await.ok().flatten()
}

/// The stored token for `account`, only when `FLEET_CLIENT_TOKEN` is unset in `env`.
///
/// Tries the keychain first, then the file. A store that fails counts as empty.
pub async fn resolve_token(
    stores: &StoreSet,
    env: &EnvSnapshot,
    account: &str,
) -> Option<StoredToken> {
    if non_empty(env.get(TOKEN_VAR)).is_some() {
        return None;
    }
    stored_token(stores, account).await
}

async fn stored_token(stores: &StoreSet, account: &str) -> Option<StoredToken> {
    if stores.keychain_enabled
        && let Some(token) = load_from(&stores.keychain, account).await
    {
        return Some(StoredToken::new(token, TokenSource::Keychain, None));
    }
    let token = load_from(&stores.file, account).await?;
    let warning = warning_of(&stores.file).await;
    Some(StoredToken::new(token, TokenSource::File, warning))
}

/// Whether a stored login exists in the token file.
///
/// Backs the warning that the environment variable overrides it. The keychain is left
/// unread: an unsigned dev build prompts on every read, and a token from the environment
/// must never trigger that prompt.
pub async fn has_stored_login(stores: &StoreSet, account: &str) -> bool {
    load_from(&stores.file, account).await.is_some()
}

/// Every distinct token held in the keychain or the file, whatever the environment says.
///
/// The keychain is read only when `keychain` is true. A login passes
/// [`StoreSet::keychain_enabled`]; logout passes `true` to find every token it deletes.
pub(crate) async fn stored_tokens(stores: &StoreSet, account: &str, keychain: bool) -> Vec<String> {
    let mut tokens = Vec::new();
    for (store, wanted) in [(&stores.keychain, keychain), (&stores.file, true)] {
        if wanted
            && let Some(token) = load_from(store, account).await
            && !tokens.contains(&token)
        {
            tokens.push(token);
        }
    }
    tokens
}

/// Deletes the keychain entry and the token file. Returns what each store reported.
pub(crate) async fn delete_stored(
    stores: &StoreSet,
    account: &str,
) -> (Result<bool, StoreError>, Result<bool, StoreError>) {
    let keychain = delete_from(&stores.keychain, account).await;
    let file = delete_from(&stores.file, account).await;
    (keychain, file)
}

async fn delete_from(store: &Arc<dyn TokenStore>, account: &str) -> Result<bool, StoreError> {
    let (store, account) = (Arc::clone(store), account.to_owned());
    blocking(move || store.delete(&account)).await
}

async fn keychain_round_trip(
    stores: &StoreSet,
    account: &str,
    token: &str,
) -> Result<(), StoreError> {
    let (store, name, value) = (
        Arc::clone(&stores.keychain),
        account.to_owned(),
        token.to_owned(),
    );
    blocking(move || {
        store.store(&name, &value)?;
        match store.load(&name)? {
            Some(back) if back == value => Ok(()),
            _ => Err(StoreError::Mismatch),
        }
    })
    .await
}

/// Saves `token` for `account` in the keychain, else in the file. A set without the keychain
/// writes the file only.
///
/// The keychain counts only when a write then a read back returns the same value. A keychain
/// entry that failed the check is deleted so it cannot shadow the file. Returns where the
/// token went.
///
/// # Errors
/// The file's [`StoreError`] when the keychain is unusable and the file write fails.
pub async fn save_token(
    stores: &StoreSet,
    account: &str,
    token: &str,
) -> Result<TokenSource, StoreError> {
    if stores.keychain_enabled {
        if keychain_round_trip(stores, account, token).await.is_ok() {
            return Ok(TokenSource::Keychain);
        }
        let _ = delete_from(&stores.keychain, account).await;
    }
    let (store, name, value) = (
        Arc::clone(&stores.file),
        account.to_owned(),
        token.to_owned(),
    );
    blocking(move || store.store(&name, &value)).await?;
    Ok(TokenSource::File)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn no_env() -> EnvSnapshot {
        EnvSnapshot::capture(&|_: &str| None)
    }

    fn set(
        keychain: MemoryStore,
        file: MemoryStore,
    ) -> (StoreSet, Arc<MemoryStore>, Arc<MemoryStore>) {
        let (keychain, file) = (Arc::new(keychain), Arc::new(file));
        (
            StoreSet::new(keychain.clone(), file.clone()),
            keychain,
            file,
        )
    }

    #[cfg(unix)]
    #[test]
    fn file_is_0600_and_dir_0700_under_a_relative_xdg_root() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir_in(".")?;
        let relative = scratch
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("utf8")?
            .to_owned();
        assert!(!Path::new(&relative).is_absolute());
        let lookup = |name: &str| (name == crate::config::XDG_VAR).then(|| relative.clone());
        let path = crate::config::token_path(&lookup).ok_or("no path")?;
        assert!(path.is_absolute());
        assert!(path.starts_with(scratch.path()));
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::set_permissions(
            path.parent().ok_or("parent")?,
            std::fs::Permissions::from_mode(0o755),
        )?;
        FileStore::new(Some(path.clone())).store("acct", "tok-1")?;
        let dir_mode = std::fs::metadata(path.parent().ok_or("parent")?)?
            .permissions()
            .mode();
        let file_mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        assert_eq!(file_mode & 0o777, 0o600);
        assert_eq!(
            FileStore::new(Some(path)).load("acct")?,
            Some("tok-1".into())
        );
        Ok(())
    }

    #[test]
    fn a_failed_write_keeps_the_old_file_and_leaves_no_temp() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fleet").join("token");
        let store = FileStore::new(Some(path));
        store.store("a", "old")?;
        let blocked = dir.path().join("blocked");
        std::fs::create_dir_all(blocked.join("token"))?;
        let failing = FileStore::new(Some(blocked.join("token")));
        assert_eq!(failing.store("a", "new"), Err(StoreError::Io));
        let names = |d: &Path| -> Result<Vec<String>, std::io::Error> {
            std::fs::read_dir(d)?
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect()
        };
        assert_eq!(names(&blocked)?, vec!["token".to_owned()]);
        assert_eq!(store.load("a")?, Some("old".into()));
        store.store("a", "new")?;
        assert_eq!(names(&dir.path().join("fleet"))?, vec!["token".to_owned()]);
        assert_eq!(store.load("a")?, Some("new".into()));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_token_file_is_refused() -> TestResult {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "keep")?;
        let fleet = dir.path().join("fleet");
        std::fs::create_dir_all(&fleet)?;
        std::os::unix::fs::symlink(&target, fleet.join("token"))?;
        let store = FileStore::new(Some(fleet.join("token")));
        assert_eq!(store.store("a", "new"), Err(StoreError::Symlink));
        assert_eq!(std::fs::read_to_string(&target)?, "keep");
        Ok(())
    }

    #[tokio::test]
    async fn env_beats_keychain_beats_file() {
        let (stores, _, _) = set(
            MemoryStore::holding("from-keychain"),
            MemoryStore::holding("from-file"),
        );
        let with_env =
            EnvSnapshot::capture(&|name: &str| (name == TOKEN_VAR).then(|| "from-env".to_owned()));
        assert!(resolve_token(&stores, &with_env, "acct").await.is_none());
        let found = resolve_token(&stores, &no_env(), "acct").await;
        assert_eq!(
            found.as_ref().map(StoredToken::source),
            Some(TokenSource::Keychain)
        );
        assert_eq!(
            found.as_ref().map(StoredToken::token),
            Some("from-keychain")
        );
        let (stores, _, _) = set(
            MemoryStore::new(MemoryMode::Works),
            MemoryStore::holding("from-file"),
        );
        let found = resolve_token(&stores, &no_env(), "acct").await;
        assert_eq!(
            found.as_ref().map(StoredToken::source),
            Some(TokenSource::File)
        );
        assert_eq!(found.as_ref().map(StoredToken::token), Some("from-file"));
    }

    #[tokio::test]
    async fn a_failing_keychain_falls_back_to_the_file_on_read_and_write() {
        let (stores, keychain, file) = set(
            MemoryStore::new(MemoryMode::Down),
            MemoryStore::holding("from-file"),
        );
        let found = resolve_token(&stores, &no_env(), "acct").await;
        assert_eq!(
            found.as_ref().map(StoredToken::source),
            Some(TokenSource::File)
        );
        let saved = save_token(&stores, "acct", "fresh").await;
        assert_eq!(saved, Ok(TokenSource::File));
        assert_eq!(file.held().as_deref(), Some("fresh"));
        assert_eq!(keychain.held(), None);
    }

    #[tokio::test]
    async fn a_keychain_that_reads_back_another_value_falls_back_and_is_cleared() {
        let (stores, keychain, file) = set(
            MemoryStore::new(MemoryMode::ReadsBack("other".into())),
            MemoryStore::new(MemoryMode::Works),
        );
        let saved = save_token(&stores, "acct", "fresh").await;
        assert_eq!(saved, Ok(TokenSource::File));
        assert_eq!(file.held().as_deref(), Some("fresh"));
        assert_eq!(keychain.held(), None);
    }

    #[tokio::test]
    async fn a_working_keychain_takes_the_token() {
        let (stores, keychain, file) = set(
            MemoryStore::new(MemoryMode::Works),
            MemoryStore::new(MemoryMode::Works),
        );
        assert_eq!(
            save_token(&stores, "acct", "fresh").await,
            Ok(TokenSource::Keychain)
        );
        assert_eq!(keychain.held().as_deref(), Some("fresh"));
        assert_eq!(file.held(), None);
    }

    #[test]
    fn debug_never_prints_the_token() {
        let stored = StoredToken::new("tok-super-secret".into(), TokenSource::Keychain, None);
        let memory = MemoryStore::holding("tok-super-secret");
        let shown = format!("{stored:?} {memory:?}");
        assert!(!shown.contains("tok-super-secret"), "{shown}");
        assert!(shown.contains("[REDACTED]"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_headless_check_needs_neither_an_address_nor_a_runtime_bus() {
        assert!(bus_missing(None, false));
        assert!(bus_missing(Some(""), false));
        assert!(bus_missing(Some("  "), false));
        assert!(!bus_missing(Some("unix:path=/x"), false));
        assert!(!bus_missing(None, true));
    }
}
