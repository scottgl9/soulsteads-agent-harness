//! Exact, operator-reviewed replacements across existing workspace files.
use crate::{beneath::Dir, private};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{File, Metadata, Permissions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const MAX_INPUT: usize = 8 * 1024;
pub const TOOL: &str = "edit_files";

pub(crate) struct Tool {
    workspace: std::sync::Arc<crate::tools::Workspace>,
    home: PathBuf,
    max_write: usize,
}

impl Tool {
    pub(crate) fn new(
        workspace: std::sync::Arc<crate::tools::Workspace>,
        home: PathBuf,
        max_write: usize,
    ) -> Self {
        Self {
            workspace,
            home,
            max_write,
        }
    }

    pub(crate) fn preview(
        &self,
        arguments: &str,
        cancel: &CancellationToken,
    ) -> io::Result<Review> {
        let review = preview(
            self.workspace.root(),
            read_edits(arguments.as_bytes())?,
            self.max_write,
            cancel,
        )?;
        if self.workspace.directory_identity()? != (review.directory.device, review.directory.inode)
        {
            return Err(refuse("granted workspace identity changed"));
        }
        Ok(review)
    }

    pub(crate) fn apply(&self, review: Review, cancel: &CancellationToken) -> io::Result<Report> {
        apply(&self.home, review, cancel)
    }
}

#[async_trait::async_trait]
impl crate::tools::Tool for Tool {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Propose up to eight exact replacements in existing UTF-8 workspace files for operator review. Read each file first. Repeat a path for multiple changes. Each old string must match once in the original file without overlapping another match."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"edits":{"type":"array","minItems":1,"maxItems":MAX_EDITS,"items":{
            "type":"object","properties":{"path":{"type":"string"},"old_string":{"type":"string","minLength":1},"new_string":{"type":"string"}},
            "required":["path","old_string","new_string"],"additionalProperties":false
        }}},"required":["edits"],"additionalProperties":false})
    }
    fn effect(&self) -> crate::tools::Effect {
        crate::tools::Effect::Mutating
    }
    async fn call(
        &self,
        _: &serde_json::Value,
        _: &CancellationToken,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        Err(crate::tools::ToolError::Denied(
            "edit_files needs a prepared and approved review".into(),
        ))
    }
}
const MAX_EDITS: usize = 8;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_RECORD: usize = MAX_TEXT * 12 + 32 * 1024;
const AREA: &str = "workspace-edits";
const TEMP: &str = ".harness-edit-";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edits {
    edits: Vec<Edit>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    old_string: String,
    new_string: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    len: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

impl Stamp {
    fn new(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            links: m.nlink(),
            len: m.len(),
            changed: (m.ctime(), m.ctime_nsec()),
            modified: (m.mtime(), m.mtime_nsec()),
        }
    }

    fn matches_displaced(&self, mut other: Self) -> bool {
        // Exchange may update the inode's change timestamp without changing data.
        other.changed = self.changed;
        *self == other
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Directory {
    device: u64,
    inode: u64,
}

impl Directory {
    fn new(dir: &Dir) -> io::Result<Self> {
        let meta = dir.metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Fragment {
    edit: Edit,
    line: usize,
    // Preserve input order in the confirmation even after grouping by path
    // and sorting the fragments into source order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_position: Option<usize>,
    // These display coordinates are only needed for fresh previews.
    #[serde(skip)]
    column: usize,
    #[serde(skip)]
    updated: (usize, usize),
}

#[derive(Deserialize, Serialize)]
struct FileEdit {
    // Keep the first fragment in the original v1 manifest fields. Each file
    // still has one stamp, one exchange and one recovery entry.
    #[serde(flatten)]
    first: Fragment,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additional: Vec<Fragment>,
    parent: Directory,
    stamp: Stamp,
    before: String,
    after: String,
}

#[derive(Deserialize, Serialize)]
pub struct Review {
    root: PathBuf,
    directory: Directory,
    files: Vec<FileEdit>,
}

/// The operator's selection belongs to the standalone confirmation only.
/// Neither profile data nor its fingerprint belongs in recovery manifests.
pub struct CliConfirmation {
    pub home: PathBuf,
    pub profile: PathBuf,
    pub code: String,
}

#[derive(Debug, Serialize)]
pub struct Change<'a> {
    pub path: &'a str,
    pub line: usize,
    pub column: usize,
    pub diff: String,
    pub old_string: &'a str,
    pub new_string: &'a str,
    pub before_sha256: String,
    pub after_sha256: String,
    #[serde(flatten)]
    pub position: Option<Part>,
}

#[derive(Debug, Serialize)]
pub struct Part {
    pub part: usize,
    pub parts: usize,
    pub updated_line: usize,
    pub updated_column: usize,
}

#[derive(Serialize)]
pub struct Report {
    pub recovery: String,
    pub status: &'static str,
    pub files: Vec<FileReport>,
}

#[derive(Serialize)]
pub struct FileReport {
    pub path: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    version: u8,
    review: Review,
}

fn refuse(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn read_edits(mut input: impl Read) -> io::Result<Edits> {
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_INPUT {
        return Err(refuse("edit request exceeds 8192 bytes"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::from)
}

fn approved_path(path: &str) -> io::Result<(&Path, &OsStr)> {
    if path.len() > 240
        || path.chars().any(char::is_control)
        || path.split('/').count() > 24
        || path.split('/').any(|name| {
            matches!(name, "" | "." | "..")
                || name.eq_ignore_ascii_case(".git")
                || name.starts_with(TEMP)
        })
    {
        return Err(refuse("choose a bounded relative file path outside .git"));
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Err(refuse("choose a workspace-relative file path"));
    }
    Ok((
        path.parent().ok_or_else(|| refuse("missing file path"))?,
        path.file_name()
            .ok_or_else(|| refuse("missing file name"))?,
    ))
}

fn attributes(file: &File) -> io::Result<bool> {
    // SAFETY: zero-sized query on a descriptor that is valid for this call.
    #[cfg(target_os = "linux")]
    let n = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    // SAFETY: zero-sized query on a descriptor that is valid for this call.
    #[cfg(target_os = "macos")]
    let n = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
    if n >= 0 {
        Ok(n > 0)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_owned(dir: &Dir, name: &OsStr, device: u64) -> io::Result<(File, Stamp)> {
    let file = dir.open_file(Path::new(name), libc::O_RDONLY, 0, None)?;
    let meta = file.metadata()?;
    let stamp = Stamp::new(&meta);
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file()
        || stamp.device != device
        || stamp.links != 1
        || stamp.uid != uid
        || stamp.mode & 0o7000 != 0
        || attributes(&file)?
    {
        return Err(refuse("expected an owned, single-link regular file on the workspace device with ordinary permissions and no extended attributes"));
    }
    Ok((file, stamp))
}

fn load_file(file: &File, stamp: &Stamp, cap: usize) -> io::Result<String> {
    if stamp.len > cap as u64 {
        return Err(refuse("file exceeds the edit budget"));
    }
    let mut text = String::new();
    file.take(cap as u64 + 1).read_to_string(&mut text)?;
    if text.len() > cap || Stamp::new(&file.metadata()?) != *stamp {
        return Err(refuse("file changed while it was being read"));
    }
    if text.contains('\0') {
        return Err(refuse("file contains binary data"));
    }
    Ok(text)
}

fn describe_path(path: &str, error: io::Error) -> io::Error {
    refuse(format!("{path}: {error}"))
}

struct FileRequest {
    path: String,
    edits: Vec<(usize, Edit)>,
}

fn group_edits(edits: Edits) -> io::Result<Vec<FileRequest>> {
    if !(1..=MAX_EDITS).contains(&edits.edits.len()) {
        return Err(refuse("choose one to eight replacements in existing files"));
    }
    // Preserve the first appearance of each file for approval and partial writes.
    let mut files = Vec::<FileRequest>::new();
    for (index, edit) in edits.edits.into_iter().enumerate() {
        if edit.old_string.is_empty()
            || edit.old_string == edit.new_string
            || edit.new_string.contains('\0')
            || edit.old_string.len() + edit.new_string.len() > MAX_INPUT
        {
            return Err(refuse(
                "each exact replacement needs different bounded old and new text",
            ));
        }
        if let Some(file) = files.iter_mut().find(|file| file.path == edit.path) {
            file.edits.push((index + 1, edit));
        } else {
            files.push(FileRequest {
                path: edit.path.clone(),
                edits: vec![(index + 1, edit)],
            });
        }
    }
    Ok(files)
}

fn position(prefix: &str) -> (usize, usize) {
    let line = 1 + prefix.bytes().filter(|b| *b == b'\n').count();
    let column = 1 + prefix.rsplit('\n').next().unwrap().chars().count();
    (line, column)
}

fn replacements(
    before: &str,
    edits: Vec<(usize, Edit)>,
    cap: usize,
) -> io::Result<(String, Vec<Fragment>)> {
    let mut matches = Vec::new();
    for (number, edit) in edits {
        let Some(index) = before.find(&edit.old_string) else {
            return Err(refuse("exact old text was not found"));
        };
        // A second occurrence can overlap the first, e.g. "aaa" in "aaaa".
        let next = index + edit.old_string.chars().next().unwrap().len_utf8();
        if before[next..].contains(&edit.old_string) {
            return Err(refuse("include more context to make the old text unique"));
        }
        matches.push((index, number, edit));
    }
    // Read only the original when locating matches. Copy source ranges in
    // order so previously inserted text cannot become another match.
    matches.sort_by_key(|m| m.0);
    let multiple = matches.len() > 1;
    let mut cursor = 0;
    let mut after = String::with_capacity(before.len());
    let mut fragments = Vec::new();
    for (index, number, edit) in matches {
        if index < cursor {
            return Err(refuse("replacements overlap in the original file"));
        }
        after.push_str(&before[cursor..index]);
        let (line, column) = position(&before[..index]);
        let updated = position(&after);
        after.push_str(&edit.new_string);
        cursor = index + edit.old_string.len();
        fragments.push(Fragment {
            edit,
            line,
            column,
            updated,
            request_position: multiple.then_some(number),
        });
    }
    after.push_str(&before[cursor..]);
    if after.len() > cap {
        return Err(refuse("edited file exceeds the edit budget"));
    }
    if after == before {
        return Err(refuse("combined replacements leave the file unchanged"));
    }
    Ok((after, fragments))
}

pub fn preview(
    root: &Path,
    edits: Edits,
    max_write: usize,
    cancel: &CancellationToken,
) -> io::Result<Review> {
    let requests = group_edits(edits)?;
    let root = root.canonicalize()?;
    let base = Dir::open_base(&root)?;
    let directory = Directory::new(&base)?;
    let mut inodes = BTreeSet::new();
    let mut files = Vec::new();
    let mut budget = 0;
    for FileRequest { path, edits } in requests {
        if cancel.is_cancelled() {
            return Err(refuse("edit review cancelled"));
        }
        let (parent, name) = approved_path(&path)?;
        let parent = base
            .walk(parent, None)
            .map_err(|e| describe_path(&path, e))?;
        let identity = Directory::new(&parent)?;
        if identity.device != directory.device {
            return Err(refuse("file path crosses a mount"));
        }
        let cap = max_write.min(MAX_TEXT - budget);
        let (file, stamp) =
            open_owned(&parent, name, directory.device).map_err(|e| describe_path(&path, e))?;
        if !inodes.insert((stamp.device, stamp.inode)) {
            return Err(refuse("two paths resolve to the same file"));
        }
        let before = load_file(&file, &stamp, cap).map_err(|e| describe_path(&path, e))?;
        let (after, mut fragments) =
            replacements(&before, edits, cap).map_err(|e| describe_path(&path, e))?;
        budget += before.len().max(after.len());
        files.push(FileEdit {
            first: fragments.remove(0),
            additional: fragments,
            parent: identity,
            stamp,
            before,
            after,
        });
    }
    Ok(Review {
        root,
        directory,
        files,
    })
}

impl FileEdit {
    fn path(&self) -> &str {
        &self.first.edit.path
    }

    fn current_version(&self, parent: &Dir, name: &OsStr) -> io::Result<&'static str> {
        let (current, stamp) = open_owned(parent, name, self.stamp.device)?;
        // A different length rules out both versions without reading an
        // arbitrarily large file that the user saved after applying the edit.
        if stamp.len != self.before.len() as u64 && stamp.len != self.after.len() as u64 {
            return Ok("changed");
        }
        let text = load_file(&current, &stamp, stamp.len as usize)?;
        Ok(if text == self.before {
            "original"
        } else if text == self.after {
            "proposed"
        } else {
            "changed"
        })
    }
}

impl Fragment {
    fn change(&self, part: usize, parts: usize, before: &str, after: &str) -> Change<'_> {
        use std::fmt::Write;
        let column = self.column;
        let (updated_line, updated_column) = self.updated;
        let mut diff = if parts == 1 {
            format!(
                "{:?} · line {}, column {column}\n",
                self.edit.path, self.line
            )
        } else {
            format!("{:?} · part {part} of {parts}\n", self.edit.path)
        };
        for (marker, fragment, line, col) in [
            ('-', &self.edit.old_string, self.line, column),
            ('+', &self.edit.new_string, updated_line, updated_column),
        ] {
            if parts > 1 {
                writeln!(diff, "{marker} line {line}, column {col}").unwrap();
            }
            if fragment.is_empty() {
                diff.push_str("+ (delete)\n");
                continue;
            }
            for (index, part) in fragment.split_inclusive('\n').enumerate() {
                // Quote every row separately. Tabs, control characters, line endings
                // and whitespace at either end must stay visible during approval.
                writeln!(diff, "{marker} {} | {part:?}", line + index).unwrap();
            }
        }
        Change {
            path: &self.edit.path,
            line: self.line,
            column,
            diff,
            old_string: &self.edit.old_string,
            new_string: &self.edit.new_string,
            before_sha256: before.to_owned(),
            after_sha256: after.to_owned(),
            position: (parts > 1).then_some(Part {
                part,
                parts,
                updated_line,
                updated_column,
            }),
        }
    }
}

impl Review {
    pub fn changes(&self) -> Vec<Change<'_>> {
        let mut changes = Vec::new();
        for file in &self.files {
            let before = digest(file.before.as_bytes());
            let after = digest(file.after.as_bytes());
            let parts = 1 + file.additional.len();
            for (index, fragment) in std::iter::once(&file.first)
                .chain(&file.additional)
                .enumerate()
            {
                changes.push(fragment.change(index + 1, parts, &before, &after));
            }
        }
        changes
    }

    pub fn receipt(&self) -> io::Result<String> {
        Ok(digest(&serde_json::to_vec(&("harness-edit-v1", self))?))
    }

    pub fn cli_confirmation(
        &self,
        loaded: &crate::config::Loaded,
        home: &Path,
    ) -> io::Result<CliConfirmation> {
        // Resolve operator aliases without creating a missing home at preview.
        // Bind both name and identity so moving or replacing an existing home
        // requires reviewing the recovery destination again.
        let home = crate::skills::canonical_or_projected(&std::path::absolute(home)?);
        if home
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(refuse(
                "cannot resolve '..' through a missing home component",
            ));
        }
        let identity = match std::fs::metadata(&home) {
            Ok(m) if m.is_dir() => Some((m.dev(), m.ino())),
            Ok(_) => return Err(refuse("the Harness home must be a directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let profile = loaded.config_file.canonicalize()?;
        let code = digest(&serde_json::to_vec(&(
            "harness-cli-edit-v2",
            &home,
            identity,
            &profile,
            &loaded.config.agent.id,
            &loaded.source_sha256,
            self.receipt()?,
        ))?);
        Ok(CliConfirmation {
            home,
            profile,
            code,
        })
    }

    fn current_base(&self) -> io::Result<Dir> {
        let base = Dir::open_base(&self.root)?;
        if Directory::new(&base)? != self.directory {
            return Err(refuse("workspace identity changed"));
        }
        Ok(base)
    }
}

fn check_file<'a>(base: &Dir, file: &'a FileEdit) -> io::Result<(Dir, &'a OsStr, File)> {
    let (relative, name) = approved_path(file.path())?;
    let parent = base.walk(relative, None)?;
    if Directory::new(&parent)? != file.parent {
        return Err(refuse("The parent directory changed. Review again."));
    }
    let (opened, stamp) = open_owned(&parent, name, file.stamp.device)?;
    if stamp != file.stamp || load_file(&opened, &stamp, file.before.len())? != file.before {
        return Err(refuse("The file changed. Review again."));
    }
    Ok((parent, name, opened))
}

fn state(home: &Path, id: Uuid) -> PathBuf {
    home.join(AREA).join(id.to_string())
}

fn save(home: &Path, directory: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let tmp = directory.join(Uuid::new_v4().to_string());
    let mut file = private::create_new(home, &tmp, false)?;
    let result = (|| {
        serde_json::to_writer(&mut file, value)?;
        file.sync_all()?;
        private::rename_new(home, &tmp, &directory.join(name))?;
        private::sync_dir(home, directory)
    })();
    if result.is_err() {
        private::remove_quiet(home, &tmp);
    }
    result
}

fn temporary(id: Uuid, index: usize) -> String {
    format!("{TEMP}{id}-{index}")
}

enum Replacement {
    Applied,
    Conflict(String),
    Uncertain(String),
}

fn stage_file(parent: &Dir, temporary: &OsStr, file: &FileEdit) -> io::Result<File> {
    let mut staged = parent.open_file(
        Path::new(temporary),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
        None,
    )?;
    staged.write_all(file.after.as_bytes())?;
    if staged.metadata()?.gid() != file.stamp.gid {
        // SAFETY: valid descriptor; -1 keeps the creator's uid.
        if unsafe { libc::fchown(staged.as_raw_fd(), !0, file.stamp.gid as libc::gid_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    staged.set_permissions(Permissions::from_mode(file.stamp.mode & 0o777))?;
    if attributes(&staged)? {
        return Err(refuse(
            "The temporary file inherited unsupported extended attributes",
        ));
    }
    staged.sync_all()?;
    Ok(staged)
}

fn swap_staged(
    review: &Review,
    file: &FileEdit,
    parent: &Dir,
    target: &OsStr,
    temporary: &OsStr,
    staged: &File,
    cancel: &CancellationToken,
) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(refuse("Cancelled before replacing this file"));
    }
    check_file(&review.current_base()?, file)?;
    let (current, stamp) = open_owned(parent, temporary, file.stamp.device)?;
    if Stamp::new(&staged.metadata()?) != stamp
        || load_file(&current, &stamp, file.after.len())? != file.after
    {
        return Err(refuse(
            "The staged file changed. Inspect the recovery copies before reviewing again.",
        ));
    }
    if cancel.is_cancelled() {
        return Err(refuse("Cancelled before replacing this file"));
    }
    parent.exchange(temporary, target)
}

fn apply_file(
    review: &Review,
    file: &FileEdit,
    name: &str,
    cancel: &CancellationToken,
) -> io::Result<Replacement> {
    let (parent, target, locked) = check_file(&review.current_base()?, file)?;
    // SAFETY: the open file remains live while the lock is held.
    if unsafe { libc::flock(locked.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(refuse("file is in use by another reviewed edit"));
    }
    let temporary = OsStr::new(name);
    // Preserve this recovery name on errors as well. A concurrent writer
    // may have replaced it, and unlink has no conditional-inode variant.
    let staged = stage_file(&parent, temporary, file)?;
    swap_staged(review, file, &parent, target, temporary, &staged, cancel)?;
    if let Err(error) = parent.sync(Path::new("")) {
        return Ok(Replacement::Uncertain(format!(
            "{error}. Inspect {name} in this file's directory."
        )));
    }
    // Any writer uncoordinated with flock may have reached the name in the
    // last window. Keep its inode at the recovery name instead of deleting it.
    let displaced = (|| {
        let (old, stamp) = open_owned(&parent, temporary, file.stamp.device)?;
        if !file.stamp.matches_displaced(stamp.clone())
            || load_file(&old, &stamp, file.before.len())? != file.before
        {
            return Err(refuse("another writer changed the displaced file"));
        }
        Ok::<_, io::Error>(())
    })();
    if displaced.is_err() {
        return Ok(Replacement::Conflict(format!(
            "Concurrent change preserved at {name} in this file's directory. Inspect both copies."
        )));
    }
    let checked = (|| {
        let (current, target_stamp) = open_owned(&parent, target, file.stamp.device)?;
        let staged_stamp = Stamp::new(&staged.metadata()?);
        if staged_stamp != target_stamp
            || load_file(&current, &target_stamp, file.after.len())? != file.after
            || Directory::new(
                &review
                    .current_base()?
                    .walk(approved_path(file.path())?.0, None)?,
            )? != file.parent
        {
            return Err(refuse("target changed immediately after replacement"));
        }
        Ok(())
    })();
    match checked {
        Ok(()) => Ok(Replacement::Applied),
        Err(error) => Ok(Replacement::Uncertain(format!(
            "{error}. Inspect {name} in this file's directory."
        ))),
    }
}

pub fn apply(home: &Path, review: Review, cancel: &CancellationToken) -> io::Result<Report> {
    let base = review.current_base()?;
    for file in &review.files {
        check_file(&base, file).map_err(|e| describe_path(file.path(), e))?;
    }
    if cancel.is_cancelled() {
        return Err(refuse("cancelled before writing files"));
    }
    let id = Uuid::new_v4();
    let directory = state(home, id);
    private::ensure_dirs(home, &directory)?;
    for path in [home.join(AREA), directory.clone()] {
        let metadata = std::fs::symlink_metadata(path)?;
        // SAFETY: geteuid has no preconditions.
        if !metadata.is_dir()
            || metadata.mode() & 0o7777 != 0o700
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(refuse("edit recovery needs a private mode-0700 directory"));
        }
    }
    let durable = directory.canonicalize()?;
    let relative = durable
        .strip_prefix("/")
        .map_err(|_| refuse("recovery directory must be absolute"))?;
    Dir::open_base(Path::new("/"))?.walk_durable(relative, private::DIR_MODE)?;
    let manifest = Manifest { version: 1, review };
    save(home, &directory, "review.json", &manifest)?;
    let mut report = Report {
        recovery: id.to_string(),
        status: "applied",
        files: Vec::new(),
    };
    for (index, file) in manifest.review.files.iter().enumerate() {
        let result = if report.status != "applied" || cancel.is_cancelled() {
            report.status = "incomplete";
            ("not_attempted", None)
        } else {
            match apply_file(&manifest.review, file, &temporary(id, index), cancel) {
                Ok(Replacement::Applied) => ("applied", None),
                Ok(Replacement::Conflict(error)) => ("conflict", Some(error)),
                Ok(Replacement::Uncertain(error)) => ("unconfirmed", Some(error)),
                Err(error) => ("refused", Some(error.to_string())),
            }
        };
        if result.0 != "applied" {
            report.status = "incomplete";
        }
        report.files.push(FileReport {
            path: file.path().to_owned(),
            status: result.0,
            detail: result.1,
        });
    }
    save(home, &directory, "result.json", &report).map_err(|error| {
        refuse(format!(
            "Could not save the edit result ({error}). Inspect recovery {}.",
            report.recovery
        ))
    })?;
    Ok(report)
}

pub fn inspect(home: &Path, id: &str, export: Option<&str>) -> io::Result<serde_json::Value> {
    let id = Uuid::parse_str(id).map_err(|_| refuse("invalid edit recovery ID"))?;
    let directory = state(home, id);
    let file = private::open_read(home, &directory.join("review.json"))?;
    if file.metadata()?.len() > MAX_RECORD as u64 {
        return Err(refuse("recovery record exceeds budget"));
    }
    let manifest: Manifest = serde_json::from_reader(file.take(MAX_RECORD as u64))?;
    if manifest.version != 1 {
        return Err(refuse("unsupported recovery record"));
    }
    if let Some(path) = export {
        let file = manifest
            .review
            .files
            .iter()
            .find(|file| file.path() == path)
            .ok_or_else(|| refuse("path is absent from the reviewed edit"))?;
        return Ok(serde_json::Value::String(file.before.clone()));
    }
    let base = manifest.review.current_base();
    let snapshot = |file: &FileEdit, index| {
        let base = base.as_ref().map_err(|error| refuse(error.to_string()))?;
        let (path, name) = approved_path(file.path())?;
        let parent = base.walk(path, None)?;
        if Directory::new(&parent)? != file.parent {
            return Ok(serde_json::json!({"current": "parent_changed"}));
        }
        // The displaced file may still be available after the user removes
        // the current file. Only look for it in the verified original parent.
        let artifact = temporary(id, index);
        let kept = parent.stat_nofollow(Path::new(&artifact)).is_ok();
        let mut observed = match file.current_version(&parent, name) {
            Ok(position) => serde_json::json!({"current": position}),
            Err(error) => serde_json::json!({"current":"unavailable","detail":error.to_string()}),
        };
        observed["preserved_name"] = serde_json::json!(kept.then_some(artifact));
        Ok::<_, io::Error>(observed)
    };
    let files: Vec<_> = manifest.review.files.iter().enumerate().map(|(index, file)| {
        serde_json::json!({
            "path": file.path(),
            "observed": snapshot(file, index).unwrap_or_else(|error| serde_json::json!({"current":"unavailable","detail":error.to_string()})),
        })
    }).collect();
    let outcome = match private::open_read(home, &directory.join("result.json")) {
        Ok(file) => serde_json::from_reader(file.take(32 * 1024))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => serde_json::Value::Null,
        Err(error) => return Err(error),
    };
    Ok(serde_json::json!({"recovery": id, "recorded": outcome, "files": files}))
}

pub fn list_recovery(home: &Path) -> io::Result<serde_json::Value> {
    let directory = home.join(AREA);
    let ids = match private::list_names_bounded(home, &directory, 1024) {
        Ok(mut names) => {
            names.retain(|name| Uuid::parse_str(name).is_ok());
            names.sort();
            names
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok(serde_json::json!({"recovery":ids}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("work");
        let home = temp.path().join("home");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "apple\n").unwrap();
        std::fs::write(root.join("b.txt"), "berry\n").unwrap();
        std::fs::write(root.join("outside.txt"), "keep\n").unwrap();
        (temp, root, home)
    }

    fn plan(root: &Path) -> Review {
        let request = br#"{"edits":[{"path":"a.txt","old_string":"apple","new_string":"pear"},{"path":"b.txt","old_string":"berry","new_string":"plum"}]}"#;
        preview(
            root,
            read_edits(request.as_slice()).unwrap(),
            4096,
            &CancellationToken::new(),
        )
        .unwrap()
    }

    #[test]
    fn review_numbers_exact_fragments_without_exposing_neighboring_text() {
        let (_temp, root, _home) = fixtures();
        std::fs::write(root.join("a.txt"), "private\nλ old\r\n\tend suffix").unwrap();
        let request = br#"{"edits":[{"path":"a.txt","old_string":"old\r\n\tend","new_string":"new\n\u001b[2J\n "},{"path":"b.txt","old_string":"berry","new_string":""}]}"#;
        let review = preview(
            &root,
            read_edits(request.as_slice()).unwrap(),
            4096,
            &CancellationToken::new(),
        )
        .unwrap();
        let changes = review.changes();
        assert_eq!((changes[0].line, changes[0].column), (2, 3));
        assert_eq!(
            changes[0].diff,
            r#""a.txt" · line 2, column 3
- 2 | "old\r\n"
- 3 | "\tend"
+ 2 | "new\n"
+ 3 | "\u{1b}[2J\n"
+ 4 | " "
"#
        );
        assert!(changes[1].diff.ends_with("- 1 | \"berry\"\n+ (delete)\n"));
    }

    #[test]
    fn overlapping_replacements_have_no_unique_review_position() {
        let (_temp, root, home) = fixtures();
        std::fs::write(root.join("a.txt"), "λλλ").unwrap();
        let request = r#"{"edits":[{"path":"a.txt","old_string":"λλ","new_string":"λ"}]}"#;
        let error = preview(
            &root,
            read_edits(request.as_bytes()).unwrap(),
            4096,
            &CancellationToken::new(),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("unique"));
        assert!(!home.exists());
    }

    #[test]
    fn stale_review_is_refused_before_any_replacement_or_recovery_write() {
        let (_temp, root, home) = fixtures();
        let review = plan(&root);
        std::fs::write(root.join("b.txt"), "editor update\n").unwrap();
        assert!(apply(&home, review, &CancellationToken::new()).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "apple\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "editor update\n"
        );
        assert!(!home.exists());
    }

    #[test]
    fn partial_edit_reports_every_file_and_keeps_the_originals() {
        let (_temp, root, home) = fixtures();
        let review = plan(&root);
        let locked = File::open(root.join("b.txt")).unwrap();
        // SAFETY: the descriptor remains live until after apply.
        assert_eq!(
            unsafe { libc::flock(locked.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let report = apply(&home, review, &CancellationToken::new()).unwrap();
        assert_eq!(report.status, "incomplete");
        assert_eq!(report.files[0].status, "applied");
        assert_eq!(report.files[1].status, "refused");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "pear\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "berry\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("outside.txt")).unwrap(),
            "keep\n"
        );
        let record = inspect(&home, &report.recovery, None).unwrap();
        assert_eq!(record["files"][0]["observed"]["current"], "proposed");
        assert_eq!(record["files"][1]["observed"]["current"], "original");
        let old = root.join(
            record["files"][0]["observed"]["preserved_name"]
                .as_str()
                .unwrap(),
        );
        assert_eq!(std::fs::read_to_string(old).unwrap(), "apple\n");
        assert_eq!(
            inspect(&home, &report.recovery, Some("a.txt")).unwrap(),
            "apple\n"
        );
    }

    #[test]
    fn pre_exchange_refusal_preserves_the_other_writers_temporary_file() {
        for stale_target in [false, true] {
            let (_temp, root, _) = fixtures();
            let review = plan(&root);
            let file = &review.files[0];
            let (parent, target, _opened) =
                check_file(&review.current_base().unwrap(), file).unwrap();
            let name = temporary(Uuid::new_v4(), 0);
            let temporary = OsStr::new(&name);
            let staged_path = root.join(&name);
            let moved = root.join("relocated-stage.txt");
            let staged = stage_file(&parent, temporary, file).unwrap();
            std::fs::rename(&staged_path, &moved).unwrap();
            std::fs::write(&staged_path, "a different writer's temporary contents").unwrap();
            if stale_target {
                std::fs::write(root.join(target), "another target version").unwrap();
            }
            let error = swap_staged(
                &review,
                file,
                &parent,
                target,
                temporary,
                &staged,
                &CancellationToken::new(),
            )
            .unwrap_err();
            assert!(error.to_string().contains(if stale_target {
                "The file changed"
            } else {
                "The staged file changed"
            }));
            assert_eq!(
                std::fs::read_to_string(staged_path).unwrap(),
                "a different writer's temporary contents"
            );
            assert_eq!(std::fs::read_to_string(moved).unwrap(), "pear\n");
            assert_eq!(
                std::fs::read_to_string(root.join(target)).unwrap(),
                if stale_target {
                    "another target version"
                } else {
                    "apple\n"
                }
            );
        }
    }

    #[test]
    fn symlinks_hard_links_and_unbounded_or_ambiguous_edits_are_refused() {
        let (_temp, root, home) = fixtures();
        let request = || {
            read_edits(
                br#"{"edits":[{"path":"a.txt","old_string":"apple","new_string":"pear"}]}"#
                    .as_slice(),
            )
            .unwrap()
        };
        std::fs::hard_link(root.join("a.txt"), root.join("alias")).unwrap();
        let cancel = CancellationToken::new();
        assert!(preview(&root, request(), 4096, &cancel).is_err());
        std::fs::remove_file(root.join("alias")).unwrap();
        assert!(preview(&root, request(), 3, &cancel).is_err());
        std::fs::write(root.join("a.txt"), "apple apple").unwrap();
        assert!(preview(&root, request(), 4096, &cancel).is_err());
        std::fs::remove_file(root.join("a.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("b.txt"), root.join("a.txt")).unwrap();
        assert!(preview(&root, request(), 4096, &cancel).is_err());
        assert!(!home.exists());
    }
}
