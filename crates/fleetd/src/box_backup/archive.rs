//! The login archive of the managed box backup (ADR-0131): a gzip-compressed ustar of the
//! `.claude*` entries of the box home.
//!
//! [`collect`] writes the archive and [`extract`] unpacks one into an empty staging directory.
//! Both run as the box user, never as fleetd, so a hostile archive cannot reach anything the box
//! user cannot. The format is a small subset written by hand: regular files, directories and
//! symlinks to a descendant. Every refusal is a [`BackupError`] with a fixed message that names
//! no path and no byte of the archive.

#![expect(
    clippy::indexing_slicing,
    reason = "ustar headers are fixed 512-byte blocks with constant field offsets"
)]

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use fleet_core::box_backup::MAX_BOX_BACKUP_ARCHIVE_BYTES;

/// Prefix every top-level entry of a backup carries.
pub const SCOPE_PREFIX: &str = ".claude";

/// Largest single file in a backup, 16 MiB.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Largest sum of file sizes in a backup, 128 MiB.
pub const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Most entries in a backup.
pub const MAX_ENTRIES: usize = 8192;

const BLOCK: usize = 512;

/// The size limits of one collect or extract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of gzip output a collect may produce and an extract may read.
    pub archive_bytes: usize,
    /// Bytes of one file.
    pub file_bytes: u64,
    /// Bytes of all files together.
    pub total_bytes: u64,
    /// Entries of any kind.
    pub entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            archive_bytes: MAX_BOX_BACKUP_ARCHIVE_BYTES,
            file_bytes: MAX_FILE_BYTES,
            total_bytes: MAX_TOTAL_BYTES,
            entries: MAX_ENTRIES,
        }
    }
}

/// Why a collect or an extract stopped. The messages are fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackupError {
    /// A size limit was exceeded.
    TooLarge,
    /// An entry path is absolute.
    Absolute,
    /// An entry path holds a `..` component.
    Traversal,
    /// A symlink target leaves the entry's directory tree, or an entry path runs through a
    /// symlink.
    Symlink,
    /// An entry is a hardlink.
    Hardlink,
    /// An entry is a device node, fifo or other special file.
    Special,
    /// A top-level entry does not start with [`SCOPE_PREFIX`].
    OutOfScope,
    /// The archive is not a valid archive of the supported subset.
    Malformed,
    /// A filesystem or stream call failed with this kind of error.
    Io(io::ErrorKind),
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "backup is too large",
            Self::Absolute => "archive entry path is absolute",
            Self::Traversal => "archive entry path leaves the home",
            Self::Symlink => "archive symlink is refused",
            Self::Hardlink => "archive hardlink is refused",
            Self::Special => "archive special file is refused",
            Self::OutOfScope => "archive entry is outside the login files",
            Self::Malformed => "archive is malformed",
            Self::Io(_) => "backup file operation failed",
        })
    }
}

impl std::error::Error for BackupError {}

impl From<io::Error> for BackupError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::FileTooLarge => Self::TooLarge,
            io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::UnexpectedEof => Self::Malformed,
            kind => Self::Io(kind),
        }
    }
}

struct Capped<W> {
    inner: W,
    left: usize,
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.left {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.inner.write(buf)?;
        self.left -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct Writer<W: Write> {
    out: GzEncoder<Capped<W>>,
    limits: Limits,
    entries: usize,
    total: u64,
    skipped: usize,
    place: Option<Place>,
    dev: u64,
}

/// The class of the top-level entry a collect failed on. It names no file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Under `.claude-logins`.
    Logins,
    /// Under `.claude`.
    ClaudeDir,
    /// The `.claude.json` account file.
    ClaudeJson,
    /// Any other `.claude*` entry or the home itself.
    Other,
}

impl Place {
    /// The fixed word the collect child prints and fleetd logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logins => "logins",
            Self::ClaudeDir => "claude_dir",
            Self::ClaudeJson => "claude_json",
            Self::Other => "other",
        }
    }

    /// The class a [`Self::as_str`] word names.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Logins, Self::ClaudeDir, Self::ClaudeJson, Self::Other]
            .into_iter()
            .find(|place| place.as_str() == word)
    }

    /// The class of `name`, a path relative to the home.
    #[must_use]
    pub fn of(name: &str) -> Self {
        match name.split('/').next() {
            Some(".claude-logins") => Self::Logins,
            Some(".claude") => Self::ClaudeDir,
            Some(".claude.json") => Self::ClaudeJson,
            _ => Self::Other,
        }
    }
}

/// The stage of a restore that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Making the staging directory.
    Staging,
    /// Unpacking the archive into staging.
    Unpack,
    /// Moving the entries into the home.
    Install,
}

impl Step {
    /// The fixed word the restore child prints and fleetd logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Staging => "staging",
            Self::Unpack => "unpack",
            Self::Install => "install",
        }
    }
}

/// A failed collect or restore and the class of the entry it stopped on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    /// Why it stopped.
    pub error: BackupError,
    /// Where it stopped, when an entry caused it.
    pub place: Option<Place>,
    /// The restore stage that failed. Always `None` for a collect.
    pub step: Option<Step>,
    /// Owner and mode of the directory the failing restore step worked in. Always `None` for a
    /// collect.
    pub dir: Option<DirStat>,
}

/// Numeric owner and mode of a directory. It holds no name and no path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirStat {
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// Permission bits including setuid, setgid and sticky.
    pub mode: u32,
}

impl DirStat {
    /// The numbers of `dir`, or `None` when it cannot be read.
    #[must_use]
    pub fn of(dir: &Path) -> Option<Self> {
        let meta = fs::metadata(dir).ok()?;
        Some(Self {
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o7777,
        })
    }
}

/// Writes the archive of the `.claude*` entries of `home` to `out`.
///
/// Symlinks, sockets and other special files are left out, and so is an entry whose path does not
/// fit a ustar header. `out` receives at most [`Limits::archive_bytes`] bytes of gzip.
///
/// # Errors
///
/// [`BackupError::TooLarge`] when the output, a file, the file total or the entry count passes its
/// limit, [`BackupError::Io`] when a read or write fails.
///
/// A denied entry is left out and counted only when [`skippable`]: a top-level entry, a login
/// directory and a credential (see [`credential`]) fail the collect. Returns the number of entries left out that way.
pub fn collect(home: &Path, limits: &Limits, out: impl Write) -> Result<usize, BackupError> {
    collect_placed(home, limits, out).map_err(|failure| failure.error)
}

/// Like [`collect`], and a failure also names the [`Place`] of the entry that denied the read.
///
/// # Errors
///
/// The [`Failure`] of the entry or write that stopped the collect.
pub fn collect_placed(home: &Path, limits: &Limits, out: impl Write) -> Result<usize, Failure> {
    let mut writer = Writer {
        out: GzEncoder::new(
            Capped {
                inner: out,
                left: limits.archive_bytes,
            },
            Compression::default(),
        ),
        limits: *limits,
        entries: 0,
        total: 0,
        skipped: 0,
        place: None,
        dev: 0,
    };
    let walked = collect_into(&mut writer, home);
    let place = writer.place;
    walked
        .and_then(|()| finish(writer))
        .map_err(|error| Failure {
            error,
            place,
            step: None,
            dir: None,
        })
}

fn collect_into<W: Write>(writer: &mut Writer<W>, home: &Path) -> Result<(), BackupError> {
    let home_fd = open_dir(home).inspect_err(|_| writer.place = Some(Place::Other))?;
    writer.dev = home_fd.metadata()?.dev();
    let names = child_names(&home_fd).inspect_err(|_| writer.place = Some(Place::Other))?;
    for name in names.iter().filter(|name| name.starts_with(SCOPE_PREFIX)) {
        writer.add(&home_fd, name, name)?;
    }
    Ok(())
}

fn open_dir(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(File::from(rustix::fs::open(path, flags, Mode::empty())?))
}

fn finish<W: Write>(mut writer: Writer<W>) -> Result<usize, BackupError> {
    writer.out.write_all(&[0; 2 * BLOCK])?;
    let mut capped = writer.out.finish()?;
    capped.flush()?;
    Ok(writer.skipped)
}

/// Whether a denied entry may be left out: it lies strictly below a top-level `.claude*`
/// directory and is no credential.
#[must_use]
pub fn skippable(name: &str) -> bool {
    name.contains('/') && !credential(name)
}

/// Whether `name`, relative to the home, holds login credentials: anything under
/// `.claude-logins`, a `.credentials.json` or the `.claude.json` account file.
#[must_use]
pub fn credential(name: &str) -> bool {
    let first = name.split('/').next();
    let last = name.rsplit('/').next();
    first == Some(".claude-logins") || matches!(last, Some(".credentials.json" | ".claude.json"))
}

/// Whether a backup leaves out `path`, relative to the home.
///
/// Left out are the `projects`, `shell-snapshots`, `plugins` and `todos` directories and every
/// `history*` entry of a config directory. A config directory is `.claude` or a login directory
/// under `.claude-logins`. Also left out is a restore staging directory directly under
/// `.claude-logins`.
#[must_use]
pub fn excluded(path: &Path) -> bool {
    let mut parts = path.components().map(|part| part.as_os_str().to_str());
    let depth = match parts.next() {
        Some(Some(".claude")) => 0,
        Some(Some(".claude-logins")) => 1,
        _ => return false,
    };
    let mut rest = parts.map(Option::unwrap_or_default);
    if depth == 1
        && rest
            .next()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX))
    {
        return true;
    }
    rest.next().is_some_and(|name| {
        EXCLUDED_NAMES.contains(&name) || name.starts_with(EXCLUDED_HISTORY_PREFIX)
    })
}

/// Prefix of the staging directory a restore makes.
pub const STAGING_PREFIX: &str = ".fleet-restore-";

const EXCLUDED_NAMES: [&str; 4] = ["projects", "shell-snapshots", "plugins", "todos"];
const EXCLUDED_HISTORY_PREFIX: &str = "history";

fn vanished(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
}

fn open_at(parent: impl AsFd, name: &str) -> io::Result<Option<File>> {
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(Errno::NOENT | Errno::LOOP | Errno::NXIO) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

fn child_names(dir: &File) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().to_str()
            && name != "."
            && name != ".."
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

impl<W: Write> Writer<W> {
    fn tolerate(&mut self, err: io::Error, name: &str) -> Result<(), BackupError> {
        if err.kind() == io::ErrorKind::PermissionDenied && skippable(name) {
            self.skipped += 1;
            return Ok(());
        }
        self.place = Some(Place::of(name));
        Err(err.into())
    }

    fn add(&mut self, parent: &File, leaf: &str, name: &str) -> Result<(), BackupError> {
        if excluded(Path::new(name)) {
            return Ok(());
        }
        let file = match open_at(parent, leaf) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(()),
            Err(err) if vanished(&err) => return Ok(()),
            Err(err) => return self.tolerate(err, name),
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(err) => return self.tolerate(err, name),
        };
        if meta.dev() != self.dev {
            return Ok(());
        }
        if meta.is_dir() {
            let names = match child_names(&file) {
                Ok(names) => names,
                Err(err) if vanished(&err) => return Ok(()),
                Err(err) => return self.tolerate(err, name),
            };
            let Some(header) = Header::new(&format!("{name}/"), b'5', 0, &meta) else {
                return Ok(());
            };
            self.count()?;
            self.out.write_all(&header.0)?;
            for child in names {
                self.add(&file, &child, &format!("{name}/{child}"))?;
            }
        } else if meta.is_file() {
            self.add_file(file, &meta, name)?;
        }
        Ok(())
    }

    fn add_file(
        &mut self,
        mut file: File,
        meta: &fs::Metadata,
        name: &str,
    ) -> Result<(), BackupError> {
        let size = meta.len();
        if size > self.limits.file_bytes {
            return Err(BackupError::TooLarge);
        }
        let Some(header) = Header::new(name, b'0', size, meta) else {
            return Ok(());
        };
        let mut data = Vec::new();
        match (&mut file).take(size).read_to_end(&mut data) {
            Ok(read) if read as u64 == size => {}
            Ok(_) => return Ok(()),
            Err(err) if vanished(&err) => return Ok(()),
            Err(err) => return Err(err.into()),
        }
        self.count()?;
        self.total += size;
        if self.total > self.limits.total_bytes {
            return Err(BackupError::TooLarge);
        }
        self.out.write_all(&header.0)?;
        self.out.write_all(&data)?;
        let pad = (BLOCK - usize::try_from(size % BLOCK as u64).unwrap_or(0)) % BLOCK;
        self.out.write_all(&[0; BLOCK][..pad])?;
        Ok(())
    }

    fn count(&mut self) -> Result<(), BackupError> {
        self.entries += 1;
        if self.entries > self.limits.entries {
            return Err(BackupError::TooLarge);
        }
        Ok(())
    }
}

struct Header([u8; BLOCK]);

impl Header {
    fn new(name: &str, kind: u8, size: u64, meta: &fs::Metadata) -> Option<Self> {
        let mut block = [0_u8; BLOCK];
        let (prefix, short) = split_name(name)?;
        block[..short.len()].copy_from_slice(short.as_bytes());
        block[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        octal(
            &mut block[100..108],
            u64::from(meta.permissions().mode() & 0o777),
        );
        octal(&mut block[108..116], 0);
        octal(&mut block[116..124], 0);
        octal(&mut block[124..136], size);
        octal(
            &mut block[136..148],
            u64::try_from(meta.mtime()).unwrap_or(0),
        );
        block[156] = kind;
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        let sum = checksum(&block);
        let digits = format!("{sum:06o}\0 ");
        block[148..156].copy_from_slice(digits.as_bytes());
        Some(Self(block))
    }
}

fn split_name(name: &str) -> Option<(&str, &str)> {
    if name.len() <= 100 {
        return Some(("", name));
    }
    name.match_indices('/')
        .map(|(at, _)| (&name[..at], &name[at + 1..]))
        .find(|(prefix, short)| prefix.len() <= 155 && !short.is_empty() && short.len() <= 100)
}

fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    let bytes = text.as_bytes();
    field[..width].copy_from_slice(&bytes[bytes.len().saturating_sub(width)..]);
}

fn checksum(block: &[u8; BLOCK]) -> u32 {
    block
        .iter()
        .enumerate()
        .map(|(at, byte)| {
            u32::from(if (148..156).contains(&at) {
                b' '
            } else {
                *byte
            })
        })
        .sum()
}

fn field(block: &[u8], range: std::ops::Range<usize>) -> &[u8] {
    let bytes = &block[range];
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    &bytes[..end]
}

fn parse_octal(bytes: &[u8]) -> Result<u64, BackupError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| BackupError::Malformed)?
        .trim_matches([' ', '\0']);
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| BackupError::Malformed)
}

fn entry_path(block: &[u8]) -> Result<PathBuf, BackupError> {
    let name = field(block, 0..100);
    let prefix = if &block[257..262] == b"ustar" {
        field(block, 345..500)
    } else {
        &[]
    };
    let mut joined = Vec::with_capacity(prefix.len() + name.len() + 1);
    joined.extend_from_slice(prefix);
    if !prefix.is_empty() {
        joined.push(b'/');
    }
    joined.extend_from_slice(name);
    let text = std::str::from_utf8(&joined).map_err(|_| BackupError::Malformed)?;
    relative(text)
}

fn relative(text: &str) -> Result<PathBuf, BackupError> {
    let mut path = PathBuf::new();
    for component in Path::new(text).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(BackupError::Traversal),
            Component::RootDir | Component::Prefix(_) => return Err(BackupError::Absolute),
        }
    }
    if path.as_os_str().is_empty() {
        return Err(BackupError::Malformed);
    }
    Ok(path)
}

/// What [`extract`] does to the unpacked entries beyond writing them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unpack {
    /// Group given to every entry under `.claude-logins`, so the login reporter's ownership check
    /// holds after a restore.
    pub login_gid: Option<u32>,
}

/// Unpacks the gzip archive `input` into the existing, empty directory `dest`.
///
/// # Errors
///
/// The [`BackupError`] of the first entry that breaks a rule. Entries
/// already written stay in `dest`; the caller discards it.
pub fn extract(
    input: impl Read,
    dest: &Path,
    limits: &Limits,
    unpack: Unpack,
) -> Result<(), BackupError> {
    let bounded = input.take(limits.archive_bytes as u64 + 1);
    let decode_cap =
        limits.total_bytes + limits.entries as u64 * (2 * BLOCK as u64) + 2 * BLOCK as u64;
    let mut stream = GzDecoder::new(bounded).take(decode_cap);
    let result = unpack_entries(&mut stream, dest, limits).and_then(|()| {
        io::copy(&mut stream, &mut io::sink())
            .map(drop)
            .map_err(Into::into)
    });
    if stream.limit() == 0 || stream.get_ref().get_ref().limit() == 0 {
        return Err(BackupError::TooLarge);
    }
    result?;
    if let Some(gid) = unpack.login_gid {
        chown_logins(&dest.join(".claude-logins"), gid)?;
    }
    Ok(())
}

fn unpack_entries(stream: &mut impl Read, dest: &Path, limits: &Limits) -> Result<(), BackupError> {
    let mut seen = Seen::default();
    loop {
        let mut block = [0_u8; BLOCK];
        if !read_block(stream, &mut block)? {
            return Err(BackupError::Malformed);
        }
        if block.iter().all(|byte| *byte == 0) {
            return Ok(());
        }
        seen.entries += 1;
        if seen.entries > limits.entries {
            return Err(BackupError::TooLarge);
        }
        if u64::from(checksum(&block)) != parse_octal(&block[148..156])? {
            return Err(BackupError::Malformed);
        }
        seen.entry(stream, &block, dest, limits)?;
    }
}

fn read_block(stream: &mut impl Read, block: &mut [u8; BLOCK]) -> Result<bool, BackupError> {
    let mut filled = 0;
    while filled < BLOCK {
        let read = stream.read(&mut block[filled..])?;
        if read == 0 {
            return if filled == 0 {
                Ok(false)
            } else {
                Err(BackupError::Malformed)
            };
        }
        filled += read;
    }
    Ok(true)
}

#[derive(Default)]
struct Seen {
    entries: usize,
    total: u64,
}

impl Seen {
    fn entry(
        &mut self,
        stream: &mut impl Read,
        block: &[u8; BLOCK],
        dest: &Path,
        limits: &Limits,
    ) -> Result<(), BackupError> {
        let path = entry_path(block)?;
        let in_scope = path.components().next().is_some_and(|first| {
            first
                .as_os_str()
                .as_encoded_bytes()
                .starts_with(SCOPE_PREFIX.as_bytes())
        });
        match block[156] {
            b'1' => return Err(BackupError::Hardlink),
            b'3' | b'4' | b'6' | b'7' => return Err(BackupError::Special),
            b'2' => return Err(BackupError::Symlink),
            b'0' | 0 | b'5' => {}
            _ => return Err(BackupError::Malformed),
        }
        if !in_scope || excluded(&path) {
            return Err(BackupError::OutOfScope);
        }
        let target = dest.join(&path);
        match block[156] {
            b'5' => make_dir(&target, parse_octal(&block[100..108])?),
            _ => self.file(stream, block, &target, limits),
        }
    }

    fn file(
        &mut self,
        stream: &mut impl Read,
        block: &[u8; BLOCK],
        target: &Path,
        limits: &Limits,
    ) -> Result<(), BackupError> {
        let size = parse_octal(&block[124..136])?;
        if size > limits.file_bytes {
            return Err(BackupError::TooLarge);
        }
        self.total += size;
        if self.total > limits.total_bytes {
            return Err(BackupError::TooLarge);
        }
        make_parent(target)?;
        let mode = u32::try_from(parse_octal(&block[100..108])? & 0o777).unwrap_or(0o600) | 0o600;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(target)?;
        let copied = io::copy(&mut stream.take(size), &mut file)?;
        if copied != size {
            return Err(BackupError::Malformed);
        }
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        let pad = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        io::copy(&mut stream.take(pad), &mut io::sink())?;
        Ok(())
    }
}

fn make_parent(target: &Path) -> Result<(), BackupError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn make_dir(target: &Path, mode: u64) -> Result<(), BackupError> {
    fs::create_dir_all(target)?;
    let mode = u32::try_from(mode & 0o777).unwrap_or(0o700) | 0o700;
    fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn chown_logins(dir: &Path, gid: u32) -> Result<(), BackupError> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(());
    };
    std::os::unix::fs::lchown(dir, None, Some(gid))?;
    if meta.is_dir() {
        for entry in fs::read_dir(dir)? {
            chown_logins(&entry?.path(), gid)?;
        }
    }
    Ok(())
}

/// Directory of a staging directory that holds the unpacked entries.
pub const NEW: &str = "new";
/// Directory of a staging directory that holds the entries moved out of the home.
pub const OLD: &str = "old";
/// Directory of a staging directory that holds, per entry, the identity of the new entry.
pub const IDS: &str = "ids";
/// Directory of a staging directory that receives new entries a rollback moves out of the home.
pub const DISCARD: &str = "discard";

fn identity(meta: &fs::Metadata) -> String {
    format!("{} {}", meta.dev(), meta.ino())
}

/// Directory of a staging directory that holds the old, id, discard and added sets of the login
/// merge.
pub const LOGINS: &str = "logins";
/// Directory of a staging directory that holds, per entry, a marker for a new entry that had no old
/// one.
pub const ADDED: &str = "added";
/// Name of the login directory in the home.
pub const LOGINS_DIR: &str = ".claude-logins";

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn mkdir700(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

/// The metadata of `path` when it is a directory, not a symlink, owned by the effective user with
/// mode 0700. The check runs on the opened descriptor.
fn own_dir(path: &Path) -> Option<fs::Metadata> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).ok()?;
    let meta = File::from(fd).metadata().ok()?;
    (meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o7777 == 0o700).then_some(meta)
}

/// A restore staging directory this process created or found owned by the effective user.
///
/// Every later use re-checks it through [`Staging::verify`]: the directory and its set directories
/// are plain directories of the effective user with mode 0700, and the root is still the directory
/// that was recorded. Residual race: the check and the rename that follows resolve the path in two
/// steps, so a member of the group of `.claude-logins` who can rename entries there could swap the
/// root between them. Closing it needs `openat` and `renameat` on the root descriptor throughout.
#[derive(Debug)]
pub struct Staging {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Staging {
    const REQUIRED: [&'static str; 4] = [NEW, OLD, IDS, DISCARD];
    const OPTIONAL: [&'static str; 6] = [
        ADDED,
        LOGINS,
        "logins/old",
        "logins/ids",
        "logins/discard",
        "logins/added",
    ];

    /// Creates the staging root `name` in `parent`, mode 0700.
    ///
    /// # Errors
    ///
    /// The error of the failed `mkdir`.
    pub fn create_root(parent: &Path, name: &str) -> io::Result<Self> {
        let path = parent.join(name);
        mkdir700(&path)?;
        let meta = fs::symlink_metadata(&path)?;
        Ok(Self {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    /// Creates the set directories inside the root, mode 0700.
    ///
    /// # Errors
    ///
    /// The error of the failed `mkdir`.
    pub fn make_dirs(&self) -> io::Result<()> {
        [
            NEW,
            OLD,
            IDS,
            DISCARD,
            ADDED,
            LOGINS,
            "logins/old",
            "logins/ids",
            "logins/discard",
            "logins/added",
        ]
        .iter()
        .try_for_each(|dir| mkdir700(&self.path.join(dir)))
    }

    /// Creates the root and its set directories.
    ///
    /// # Errors
    ///
    /// The error of the failed `mkdir`.
    pub fn create(parent: &Path, name: &str) -> io::Result<Self> {
        let staging = Self::create_root(parent, name)?;
        staging.make_dirs()?;
        Ok(staging)
    }

    /// Takes over a staging directory that is already there, only when it passes the checks of
    /// [`Staging::verify`]. `None` for a directory of another user, a symlink or a look-alike.
    #[must_use]
    pub fn adopt(path: &Path) -> Option<Self> {
        let meta = own_dir(path)?;
        let staging = Self {
            path: path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
        };
        staging.verify().then_some(staging)
    }

    /// The root directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the root is still the recorded directory and every set directory is a plain
    /// directory of the effective user with mode 0700. Optional set directories are checked when
    /// present.
    #[must_use]
    pub fn verify(&self) -> bool {
        let root = own_dir(&self.path)
            .is_some_and(|meta| meta.dev() == self.dev && meta.ino() == self.ino);
        root && Self::REQUIRED
            .iter()
            .all(|dir| own_dir(&self.path.join(dir)).is_some())
            && Self::OPTIONAL.iter().all(|dir| {
                let path = self.path.join(dir);
                fs::symlink_metadata(&path).is_err() || own_dir(&path).is_some()
            })
    }
}

/// One set of entries an install moves: where they come from, where the replaced ones go and which
/// directory they land in.
struct Set {
    new: PathBuf,
    old: PathBuf,
    ids: PathBuf,
    discard: PathBuf,
    added: PathBuf,
    target: PathBuf,
    place: Option<Place>,
}

impl Set {
    fn top(staging: &Path, home: &Path) -> Self {
        Self {
            new: staging.join(NEW),
            old: staging.join(OLD),
            ids: staging.join(IDS),
            discard: staging.join(DISCARD),
            added: staging.join(ADDED),
            target: home.to_path_buf(),
            place: None,
        }
    }

    fn logins(staging: &Path, home: &Path) -> Self {
        let base = staging.join(LOGINS);
        Self {
            new: staging.join(NEW).join(LOGINS_DIR),
            old: base.join(OLD),
            ids: base.join(IDS),
            discard: base.join(DISCARD),
            added: base.join(ADDED),
            target: home.join(LOGINS_DIR),
            place: Some(Place::Logins),
        }
    }

    fn failure(&self, err: &io::Error, name: &std::ffi::OsStr) -> Failure {
        Failure {
            error: BackupError::Io(err.kind()),
            place: self
                .place
                .or_else(|| Some(Place::of(&name.to_string_lossy()))),
            step: Some(Step::Install),
            dir: DirStat::of(&self.target),
        }
    }

    fn names(&self) -> io::Result<Vec<std::ffi::OsString>> {
        let mut names: Vec<std::ffi::OsString> = fs::read_dir(&self.new)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        Ok(names)
    }

    fn record(&self, names: &[std::ffi::OsString]) -> Result<(), Failure> {
        for name in names {
            fs::symlink_metadata(self.new.join(name))
                .and_then(|meta| fs::write(self.ids.join(name), identity(&meta)))
                .map_err(|err| self.failure(&err, name))?;
        }
        Ok(())
    }

    fn name_ok(&self, name: &std::ffi::OsStr) -> bool {
        name.to_str().is_some_and(|name| {
            !name.starts_with(STAGING_PREFIX)
                && if self.place.is_some() {
                    !name.is_empty()
                } else {
                    name.starts_with(SCOPE_PREFIX)
                }
        })
    }

    /// Moves one entry in. Returns `false` when a login child of another account refused the move
    /// aside and was left as it was.
    fn move_in(&self, name: &std::ffi::OsStr) -> io::Result<bool> {
        let target = self.target.join(name);
        if fs::symlink_metadata(&target).is_ok() {
            match fs::rename(&target, self.old.join(name)) {
                Err(err)
                    if self.place.is_some() && err.kind() == io::ErrorKind::PermissionDenied =>
                {
                    return Ok(false);
                }
                other => other?,
            }
        } else {
            fs::write(self.added.join(name), b"")?;
        }
        fs::rename(self.new.join(name), target)?;
        Ok(true)
    }

    fn ours(&self, target: &Path, name: &std::ffi::OsStr) -> bool {
        fs::symlink_metadata(target)
            .ok()
            .zip(fs::read_to_string(self.ids.join(name)).ok())
            .is_some_and(|(meta, id)| id == identity(&meta))
    }

    fn rollback(&self) -> bool {
        let mut clean = true;
        if let Ok(entries) = fs::read_dir(&self.added) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let target = self.target.join(&name);
                let gone = !self.name_ok(&name)
                    || fs::symlink_metadata(&target).is_err()
                    || !self.ours(&target, &name)
                    || fs::rename(&target, self.discard.join(&name)).is_ok();
                clean &= gone;
            }
        }
        let Ok(entries) = fs::read_dir(&self.old) else {
            return clean;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !self.name_ok(&name) {
                clean = false;
                continue;
            }
            let target = self.target.join(&name);
            let free = match fs::symlink_metadata(&target) {
                Err(err) => vanished(&err),
                Ok(_) => {
                    self.ours(&target, &name)
                        && fs::rename(&target, self.discard.join(&name)).is_ok()
                }
            };
            if !free || fs::rename(entry.path(), &target).is_err() {
                clean = false;
            }
        }
        clean
    }
}

fn writable(dir: &Path) -> bool {
    use rustix::fs::{Access, AtFlags, CWD};
    rustix::fs::accessat(
        CWD,
        dir,
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .is_ok()
}

/// Whether `dir` is a real directory of the home. A symlink does not count: a symlinked
/// `.claude-logins` is unsupported and treated as absent.
#[must_use]
pub fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Whether the box user can create entries in `home`.
#[must_use]
pub fn home_writable(home: &Path) -> bool {
    writable(home)
}

/// Replaces the `.claude*` entries of `home` with those under `staging/new`, all or nothing.
///
/// `staging` is a [`Staging`] directory on the filesystem of `home`. The identity of each new entry
/// is written to `ids` first. Each existing entry then moves into `old` and the new one moves in;
/// a new entry with no old one leaves a marker in `added`. When a rename fails, [`rollback`] puts
/// the old entries back, moves the added ones out, and `home` keeps its content.
///
/// A home the box user cannot write installs only a `.claude-logins` directory that exists in both
/// the archive and the home, child by child, and leaves every other top-level entry out. A login
/// child its owner does not let the box user move is left as it was.
///
/// # Errors
///
/// [`BackupError::Io`] when a rename or a write fails, or when `staging` fails its checks.
pub fn install(staging: &Path, home: &Path) -> Result<(), BackupError> {
    install_placed(staging, home)
        .map(drop)
        .map_err(|failure| failure.error)
}

/// Like [`install`], and a failure also names the [`Place`] of the entry whose rename failed. On
/// success it returns the classes of the entries left out.
///
/// # Errors
///
/// The [`Failure`] of the rename or write that stopped the install.
pub fn install_placed(staging: &Path, home: &Path) -> Result<Vec<Place>, Failure> {
    let refused = || Failure {
        error: BackupError::Io(io::ErrorKind::PermissionDenied),
        place: None,
        step: Some(Step::Install),
        dir: DirStat::of(staging),
    };
    let staging = Staging::adopt(staging).ok_or_else(refused)?;
    install_staged(&staging, home)
}

/// Installs from a [`Staging`] directory this process holds.
///
/// # Errors
///
/// The [`Failure`] of the rename or write that stopped the install.
pub fn install_staged(staging: &Staging, home: &Path) -> Result<Vec<Place>, Failure> {
    let refused = || Failure {
        error: BackupError::Io(io::ErrorKind::PermissionDenied),
        place: None,
        step: Some(Step::Install),
        dir: DirStat::of(staging.path()),
    };
    let top = Set::top(staging.path(), home);
    let logins = Set::logins(staging.path(), home);
    let other = |err: &io::Error| Failure {
        error: BackupError::Io(err.kind()),
        place: None,
        step: Some(Step::Install),
        dir: DirStat::of(home),
    };
    if !staging.verify() {
        return Err(refused());
    }
    let mut names = top.names().map_err(|err| other(&err))?;
    let can_write = writable(home);
    let merged = !can_write && is_real_dir(&logins.new) && is_real_dir(&logins.target);
    let mut skipped = Vec::new();
    if merged {
        names.retain(|name| name != LOGINS_DIR);
    }
    if !can_write {
        for name in &names {
            skipped.push(Place::of(&name.to_string_lossy()));
        }
        names.clear();
    }
    let login_names = if merged {
        logins
            .names()
            .map_err(|err| logins.failure(&err, "".as_ref()))?
    } else {
        Vec::new()
    };
    top.record(&names)?;
    logins.record(&login_names)?;
    for (set, entries) in [(&top, &names), (&logins, &login_names)] {
        if !staging.verify() {
            rollback_staged(staging, home);
            return Err(refused());
        }
        for name in entries {
            match set.move_in(name) {
                Ok(true) => {}
                Ok(false) => skipped.push(Place::Logins),
                Err(err) => {
                    rollback_staged(staging, home);
                    return Err(set.failure(&err, name));
                }
            }
        }
    }
    skipped.sort_by_key(|place| place.as_str());
    skipped.dedup();
    Ok(skipped)
}

/// Puts back every entry an install or an interrupted install moved into `old` and
/// `logins/old`, and moves out every entry it added.
///
/// For each old entry, the target entry of that name must be absent or be the new entry recorded in
/// `ids`; the new entry moves to `discard` and the old one moves back. A target entry of another
/// identity is left alone. Returns `true` when every old entry is back, which is the only case
/// where `staging` may be deleted. A `staging` that fails the checks of [`Staging::adopt`] is not
/// touched and returns `false`.
pub fn rollback(staging: &Path, home: &Path) -> bool {
    Staging::adopt(staging).is_some_and(|staging| rollback_staged(&staging, home))
}

/// Like [`rollback`] for a [`Staging`] directory this process holds.
pub fn rollback_staged(staging: &Staging, home: &Path) -> bool {
    if !staging.verify() {
        return false;
    }
    let top = Set::top(staging.path(), home).rollback();
    let logins = Set::logins(staging.path(), home).rollback();
    top && logins
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn raw(name: &str, kind: u8, link: &str, data: &[u8]) -> Vec<u8> {
        let mut block = [0_u8; BLOCK];
        block[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut block[100..108], 0o644);
        octal(&mut block[124..136], data.len() as u64);
        block[156] = kind;
        block[157..157 + link.len()].copy_from_slice(link.as_bytes());
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        let digits = format!("{:06o}\0 ", checksum(&block));
        block[148..156].copy_from_slice(digits.as_bytes());
        let mut out = block.to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
        out
    }

    fn gzip(entries: &[Vec<u8>]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        for entry in entries {
            encoder.write_all(entry)?;
        }
        encoder.write_all(&[0; 2 * BLOCK])?;
        Ok(encoder.finish()?)
    }

    struct Rig {
        dir: tempfile::TempDir,
    }

    impl Rig {
        fn new() -> Result<Self, io::Error> {
            let dir = tempfile::tempdir()?;
            fs::create_dir(dir.path().join("dest"))?;
            Ok(Self { dir })
        }

        fn dest(&self) -> PathBuf {
            self.dir.path().join("dest")
        }

        fn run(&self, entries: &[Vec<u8>], limits: &Limits) -> Result<(), BackupError> {
            let archive = gzip(entries).map_err(|_| BackupError::Io(io::ErrorKind::Other))?;
            extract(
                Cursor::new(archive),
                &self.dest(),
                limits,
                Unpack::default(),
            )
        }

        fn refused(&self, entries: &[Vec<u8>]) -> Option<BackupError> {
            self.run(entries, &Limits::default()).err()
        }

        fn written(&self) -> Result<usize, io::Error> {
            fs::read_dir(self.dest())?.try_fold(0, |count, entry| entry.map(|_| count + 1))
        }
    }

    fn file(name: &str, data: &[u8]) -> Vec<u8> {
        raw(name, b'0', "", data)
    }

    #[test]
    fn a_collected_archive_extracts_to_the_same_login_files() -> TestResult {
        let home = tempfile::tempdir()?;
        let root = home.path();
        fs::create_dir_all(root.join(".claude/sub"))?;
        fs::create_dir_all(root.join(".claude-logins/work"))?;
        fs::write(root.join(".claude.json"), b"{\"a\":1}")?;
        fs::write(root.join(".claude/sub/deep.txt"), vec![7_u8; 1500])?;
        fs::write(root.join(".claude-logins/work/.credentials.json"), b"token")?;
        fs::write(root.join("notes.txt"), b"private")?;
        fs::create_dir(root.join(".ssh"))?;
        fs::write(root.join(".ssh/id"), b"key")?;
        std::os::unix::fs::symlink("/etc/passwd", root.join(".claude/link"))?;
        let mut archive = Vec::new();
        collect(root, &Limits::default(), &mut archive)?;
        let rig = Rig::new()?;
        extract(
            Cursor::new(archive),
            &rig.dest(),
            &Limits::default(),
            Unpack::default(),
        )?;
        let dest = rig.dest();
        assert_eq!(fs::read(dest.join(".claude.json"))?, b"{\"a\":1}");
        assert_eq!(
            fs::read(dest.join(".claude/sub/deep.txt"))?,
            vec![7_u8; 1500]
        );
        assert_eq!(
            fs::read(dest.join(".claude-logins/work/.credentials.json"))?,
            b"token"
        );
        assert_eq!(rig.written()?, 3);
        assert!(fs::symlink_metadata(dest.join(".claude/link")).is_err());
        Ok(())
    }

    #[test]
    fn an_absolute_path_is_refused() -> TestResult {
        let rig = Rig::new()?;
        assert_eq!(
            rig.refused(&[file("/tmp/.claude-planted", b"x")]),
            Some(BackupError::Absolute)
        );
        assert_eq!(rig.written()?, 0);
        Ok(())
    }

    #[test]
    fn a_dot_dot_component_is_refused() -> TestResult {
        let rig = Rig::new()?;
        assert_eq!(
            rig.refused(&[file(".claude/../../.claude-planted", b"x")]),
            Some(BackupError::Traversal)
        );
        assert_eq!(rig.written()?, 0);
        Ok(())
    }

    #[test]
    fn every_symlink_is_refused() -> TestResult {
        let rig = Rig::new()?;
        for target in ["../../etc", "/etc", "sub", ""] {
            assert_eq!(
                rig.refused(&[raw(".claude/link", b'2', target, b"")]),
                Some(BackupError::Symlink),
                "{target}"
            );
        }
        assert!(fs::symlink_metadata(rig.dest().join(".claude/link")).is_err());
        Ok(())
    }

    #[test]
    fn a_hardlink_is_refused() -> TestResult {
        let rig = Rig::new()?;
        assert_eq!(
            rig.refused(&[raw(".claude/hard", b'1', ".claude.json", b"")]),
            Some(BackupError::Hardlink)
        );
        assert_eq!(rig.written()?, 0);
        Ok(())
    }

    #[test]
    fn device_nodes_and_fifos_are_refused() -> TestResult {
        let rig = Rig::new()?;
        for kind in *b"346" {
            assert_eq!(
                rig.refused(&[raw(".claude/node", kind, "", b"")]),
                Some(BackupError::Special)
            );
        }
        assert_eq!(rig.written()?, 0);
        Ok(())
    }

    #[test]
    fn an_entry_outside_the_login_files_is_refused() -> TestResult {
        let rig = Rig::new()?;
        assert_eq!(
            rig.refused(&[file(".ssh/authorized_keys", b"x")]),
            Some(BackupError::OutOfScope)
        );
        assert_eq!(rig.written()?, 0);
        Ok(())
    }

    #[test]
    fn a_file_over_the_file_cap_is_refused_and_one_at_the_cap_is_kept() -> TestResult {
        let limits = Limits {
            file_bytes: 10,
            ..Limits::default()
        };
        let rig = Rig::new()?;
        rig.run(&[file(".claude/ok", &[1; 10])], &limits)?;
        let err = rig.run(&[file(".claude/big", &[1; 11])], &limits);
        assert_eq!(err, Err(BackupError::TooLarge));
        assert!(fs::symlink_metadata(rig.dest().join(".claude/big")).is_err());
        Ok(())
    }

    #[test]
    fn files_over_the_total_cap_are_refused() -> TestResult {
        let limits = Limits {
            total_bytes: 15,
            ..Limits::default()
        };
        let rig = Rig::new()?;
        let err = rig.run(
            &[file(".claude/a", &[1; 8]), file(".claude/b", &[1; 8])],
            &limits,
        );
        assert_eq!(err, Err(BackupError::TooLarge));
        assert!(fs::symlink_metadata(rig.dest().join(".claude/b")).is_err());
        Ok(())
    }

    #[test]
    fn an_archive_over_the_byte_cap_is_refused() -> TestResult {
        let noise: Vec<u8> = (0_u32..4096)
            .map(|n| u8::try_from(n.wrapping_mul(2_654_435_761) >> 24).unwrap_or(0))
            .collect();
        let limits = Limits {
            archive_bytes: 1024,
            ..Limits::default()
        };
        let rig = Rig::new()?;
        let err = rig.run(&[file(".claude/noise", &noise)], &limits);
        assert_eq!(err, Err(BackupError::TooLarge));
        Ok(())
    }

    fn lock(path: &Path) -> Result<bool, io::Error> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
        let enforced = fs::symlink_metadata(path).is_ok_and(|meta| {
            if meta.is_dir() {
                fs::read_dir(path).is_err()
            } else {
                fs::read(path).is_err()
            }
        });
        if !enforced {
            eprintln!("skipped: mode 000 is not enforced for this user (running as root)");
        }
        Ok(enforced)
    }

    fn unlock(path: &Path) -> Result<(), io::Error> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }

    #[test]
    fn a_locked_top_level_login_directory_holding_credentials_fails_unless_root() -> TestResult {
        let home = tempfile::tempdir()?;
        let dir = home.path().join(".claude-a");
        fs::create_dir(&dir)?;
        fs::write(dir.join(".credentials.json"), b"x")?;
        if !lock(&dir)? {
            return Ok(());
        }
        let result = collect(home.path(), &Limits::default(), Vec::new());
        unlock(&dir)?;
        assert_eq!(
            result,
            Err(BackupError::Io(io::ErrorKind::PermissionDenied))
        );
        Ok(())
    }

    #[test]
    fn a_denied_collect_names_the_class_of_the_entry_and_never_its_name() -> TestResult {
        let home = tempfile::tempdir()?;
        let dir = home.path().join(".claude-logins/work");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(".credentials.json"), b"x")?;
        if !lock(&dir)? {
            return Ok(());
        }
        let result = collect_placed(home.path(), &Limits::default(), Vec::new());
        unlock(&dir)?;
        assert_eq!(
            result,
            Err(Failure {
                error: BackupError::Io(io::ErrorKind::PermissionDenied),
                place: Some(Place::Logins),
                step: None,
                dir: None,
            })
        );
        assert_eq!(Place::of(".claude.json").as_str(), "claude_json");
        assert_eq!(Place::of(".claude/cache/x").as_str(), "claude_dir");
        assert_eq!(Place::of(".claude-other").as_str(), "other");
        Ok(())
    }

    #[test]
    fn a_locked_nested_directory_is_skipped_and_counted_unless_root() -> TestResult {
        let home = tempfile::tempdir()?;
        let nested = home.path().join(".claude/cache");
        fs::create_dir_all(&nested)?;
        fs::write(home.path().join(".claude/ok"), b"x")?;
        if !lock(&nested)? {
            return Ok(());
        }
        let result = collect(home.path(), &Limits::default(), Vec::new());
        unlock(&nested)?;
        assert_eq!(result, Ok(1));
        Ok(())
    }

    #[test]
    fn a_collect_past_the_byte_cap_aborts() -> TestResult {
        let home = tempfile::tempdir()?;
        let noise: Vec<u8> = (0_u32..4096)
            .map(|n| u8::try_from(n.wrapping_mul(2_654_435_761) >> 24).unwrap_or(0))
            .collect();
        fs::write(home.path().join(".claude.json"), noise)?;
        let limits = Limits {
            archive_bytes: 1024,
            ..Limits::default()
        };
        let mut out = Vec::new();
        assert_eq!(
            collect(home.path(), &limits, &mut out),
            Err(BackupError::TooLarge)
        );
        assert!(out.len() <= 1024);
        Ok(())
    }

    fn staging(root: &Path) -> Result<(PathBuf, PathBuf), io::Error> {
        let home = root.join("home");
        fs::create_dir(&home)?;
        let staging = Staging::create(root, "staging")?;
        Ok((home, staging.path().to_path_buf()))
    }

    #[test]
    fn a_failed_install_leaves_the_home_unchanged() -> TestResult {
        let root = tempfile::tempdir()?;
        let (home, staging) = staging(root.path())?;
        let (new, old) = (staging.join(NEW), staging.join(OLD));
        fs::write(home.join(".claude.json"), b"old")?;
        fs::write(home.join(".claude-a"), b"old-a")?;
        fs::write(new.join(".claude.json"), b"new")?;
        fs::write(new.join(".claude-a"), b"new-a")?;
        fs::write(new.join(".claude-b"), b"new-b")?;
        fs::create_dir(home.join(".claude-b"))?;
        fs::write(home.join(".claude-b/keep"), b"old-b")?;
        fs::create_dir(old.join(".claude-b"))?;
        fs::write(old.join(".claude-b/blocks"), b"x")?;
        assert_eq!(
            install(&staging, &home),
            Err(BackupError::Io(io::ErrorKind::DirectoryNotEmpty))
        );
        assert_eq!(fs::read(home.join(".claude.json"))?, b"old");
        assert_eq!(fs::read(home.join(".claude-a"))?, b"old-a");
        assert_eq!(fs::read(home.join(".claude-b/keep"))?, b"old-b");
        Ok(())
    }

    #[test]
    fn a_failed_install_removes_the_entries_it_added() -> TestResult {
        let root = tempfile::tempdir()?;
        let (home, staging) = staging(root.path())?;
        let (new, old) = (staging.join(NEW), staging.join(OLD));
        fs::write(new.join(".claude-a"), b"new-a")?;
        fs::write(new.join(".claude-b"), b"new-b")?;
        fs::create_dir(home.join(".claude-b"))?;
        fs::write(home.join(".claude-b/keep"), b"old-b")?;
        fs::create_dir(old.join(".claude-b"))?;
        fs::write(old.join(".claude-b/blocks"), b"x")?;
        assert_eq!(
            install(&staging, &home),
            Err(BackupError::Io(io::ErrorKind::DirectoryNotEmpty))
        );
        assert!(!home.join(".claude-a").exists());
        assert_eq!(fs::read(home.join(".claude-b/keep"))?, b"old-b");
        Ok(())
    }

    #[test]
    fn a_swapped_staging_directory_is_refused() -> TestResult {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        fs::create_dir(&home)?;
        let staging = Staging::create(root.path(), "staging")?;
        fs::write(staging.path().join(NEW).join(".claude.json"), b"new")?;
        fs::rename(staging.path(), root.path().join("moved"))?;
        let twin = Staging::create(root.path(), "staging")?;
        fs::write(twin.path().join(NEW).join(".claude.json"), b"evil")?;
        let failure = install_staged(&staging, &home).err();
        assert_eq!(
            failure.map(|failure| failure.error),
            Some(BackupError::Io(io::ErrorKind::PermissionDenied))
        );
        assert!(!home.join(".claude.json").exists());
        Ok(())
    }

    #[test]
    fn install_replaces_the_login_entries_and_keeps_other_files() -> TestResult {
        let root = tempfile::tempdir()?;
        let (home, staging) = staging(root.path())?;
        fs::write(home.join(".claude.json"), b"old")?;
        fs::write(home.join("notes.txt"), b"mine")?;
        fs::write(staging.join(NEW).join(".claude.json"), b"new")?;
        install(&staging, &home)?;
        assert_eq!(fs::read(home.join(".claude.json"))?, b"new");
        assert_eq!(fs::read(home.join("notes.txt"))?, b"mine");
        assert_eq!(fs::read(staging.join(OLD).join(".claude.json"))?, b"old");
        Ok(())
    }

    #[test]
    fn a_backup_leaves_out_and_a_restore_refuses_the_excluded_paths() -> TestResult {
        let home = tempfile::tempdir()?;
        let root = home.path();
        for dir in [
            ".claude/projects",
            ".claude/plugins",
            ".claude/todos",
            ".claude/shell-snapshots",
            ".claude-logins/work/projects",
            ".claude/keep",
        ] {
            fs::create_dir_all(root.join(dir))?;
            fs::write(root.join(dir).join("f"), b"x")?;
        }
        fs::write(root.join(".claude/history.jsonl"), b"x")?;
        fs::write(root.join(".claude/settings.json"), b"x")?;
        let mut archive = Vec::new();
        collect(root, &Limits::default(), &mut archive)?;
        let rig = Rig::new()?;
        extract(
            Cursor::new(archive),
            &rig.dest(),
            &Limits::default(),
            Unpack::default(),
        )?;
        let dest = rig.dest();
        assert!(dest.join(".claude/keep/f").exists());
        assert!(dest.join(".claude/settings.json").exists());
        for gone in [
            ".claude/projects",
            ".claude/plugins",
            ".claude/todos",
            ".claude/shell-snapshots",
            ".claude/history.jsonl",
            ".claude-logins/work/projects",
        ] {
            assert!(!dest.join(gone).exists(), "{gone}");
        }
        for name in [
            ".claude/projects/x",
            ".claude/history.jsonl",
            ".claude-logins/w/todos/x",
            ".claude-logins/.fleet-restore-1-1/x",
        ] {
            assert_eq!(
                rig.refused(&[file(name, b"x")]),
                Some(BackupError::OutOfScope)
            );
        }
        Ok(())
    }

    #[test]
    fn a_missing_or_symlinked_entry_opens_as_none_and_a_swap_is_never_followed() -> TestResult {
        let dir = tempfile::tempdir()?;
        let parent = open_dir(dir.path())?;
        fs::write(dir.path().join("real"), b"x")?;
        fs::create_dir(dir.path().join("sub"))?;
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("secret"), b"s")?;
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link"))?;
        assert!(open_at(&parent, "real")?.is_some());
        assert!(open_at(&parent, "gone")?.is_none());
        assert!(open_at(&parent, "link")?.is_none());
        fs::remove_dir(dir.path().join("sub"))?;
        std::os::unix::fs::symlink(outside.path(), dir.path().join("sub"))?;
        assert!(open_at(&parent, "sub")?.is_none());
        Ok(())
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_mid_walk_leaks_nothing() -> TestResult {
        let home = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("secret"), b"LEAK")?;
        fs::create_dir_all(home.path().join(".claude/inner"))?;
        fs::write(home.path().join(".claude/inner/own"), b"mine")?;
        let held = open_dir(&home.path().join(".claude"))?;
        fs::remove_dir_all(home.path().join(".claude/inner"))?;
        std::os::unix::fs::symlink(outside.path(), home.path().join(".claude/inner"))?;
        let mut writer = Writer {
            out: GzEncoder::new(
                Capped {
                    inner: Vec::new(),
                    left: usize::MAX,
                },
                Compression::default(),
            ),
            limits: Limits::default(),
            entries: 0,
            total: 0,
            skipped: 0,
            place: None,
            dev: held.metadata()?.dev(),
        };
        writer.add(&held, "inner", ".claude/inner")?;
        let bytes = writer.out.finish()?.inner;
        let mut plain = Vec::new();
        GzDecoder::new(&bytes[..]).read_to_end(&mut plain)?;
        assert_eq!(plain.len(), 0);
        assert_eq!(writer.entries, 0);
        Ok(())
    }

    #[test]
    fn an_archive_without_an_end_marker_or_with_a_bad_crc_is_refused() -> TestResult {
        let rig = Rig::new()?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&file(".claude/a", b"x"))?;
        let unmarked = encoder.finish()?;
        let err = extract(
            Cursor::new(unmarked),
            &rig.dest(),
            &Limits::default(),
            Unpack::default(),
        );
        assert_eq!(err, Err(BackupError::Malformed));
        let mut corrupt = gzip(&[file(".claude/b", b"x")])?;
        let at = corrupt.len() - 8;
        corrupt[at] ^= 0xff;
        let err = extract(
            Cursor::new(corrupt),
            &rig.dest(),
            &Limits::default(),
            Unpack::default(),
        );
        assert_eq!(err, Err(BackupError::Malformed));
        Ok(())
    }
}
