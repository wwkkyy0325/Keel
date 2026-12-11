use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use keel_core::{
    resolve_path, AccessKind, ArgValue, ErrorCode, ParamKind, ParamSpec, PermissionRequest,
    RiskLevel, TodoError, TodoList, TodoState, TodoStatus, Tool, ToolArgs, ToolCtx, ToolError,
    ToolResult, ToolSchema,
};
use tokio::io::AsyncReadExt;

use crate::background::BackgroundTasks;
use crate::command::{self, CommandSpec};
use crate::read_ledger::ReadLedger;
use crate::trash::{TrashEntry, TrashStore};

/// Returns the argument text unchanged. Used to exercise the tool loop.
pub struct EchoTool;

impl EchoTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for EchoTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "echo".to_owned(),
            description: "Return the provided text unchanged.".to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![ParamSpec {
                name: "text".to_owned(),
                kind: ParamKind::String,
                required: true,
            }],
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "echo", ToolError::cancelled());
        }
        match args.require_str("text") {
            Ok(text) => ToolResult::success(ctx.call_id, "echo", text),
            Err(error) => ToolResult::failure(ctx.call_id, "echo", error),
        }
    }
}

/// Files above this size are refused instead of being read into memory.
const MAX_READ_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// A default read stops at this many lines. A long file would otherwise fill
/// the working set in one call; the marker says how to read the rest.
const MAX_READ_LINES: usize = 1000;

/// Reads a UTF-8 text file from the workspace.
pub struct ReadFileTool {
    ledger: Option<ReadLedger>,
}

impl ReadFileTool {
    pub fn new() -> Self {
        Self { ledger: None }
    }

    /// Records every successful read so a later write can refuse a blind
    /// overwrite or a stale read (ADR 0020).
    pub fn with_ledger(mut self, ledger: ReadLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }
}

impl Default for ReadFileTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "read_file".to_owned(),
            description: "Read a UTF-8 text file from the workspace. `offset` is a 1-based line \
                          number; `limit` is a line count. `line_numbers` prefixes each line \
                          with its number; the numbers are not part of the file. A read without \
                          `offset` returns at most 1000 lines and names the range; a ranged read \
                          starts with a `[file: N lines; showing a-b]` header. The header and the \
                          numbers are not part of the file."
                .to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "offset".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
                ParamSpec {
                    name: "limit".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
                ParamSpec {
                    name: "line_numbers".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "read_file".to_owned(),
            access: AccessKind::Read,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "read_file", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "read_file", error),
        };
        let offset = match args.get("offset") {
            Some(keel_core::ArgValue::Integer(value)) if *value >= 1 => Some(*value as usize),
            Some(keel_core::ArgValue::Integer(_)) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "read_file",
                    ToolError::invalid_arguments("argument `offset` must be at least 1"),
                )
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "read_file",
                    ToolError::invalid_arguments("argument `offset` must be integer"),
                )
            }
            None => None,
        };
        let limit = match args.get("limit") {
            Some(keel_core::ArgValue::Integer(value)) if *value >= 1 => Some(*value as usize),
            Some(keel_core::ArgValue::Integer(_)) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "read_file",
                    ToolError::invalid_arguments("argument `limit` must be at least 1"),
                )
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "read_file",
                    ToolError::invalid_arguments("argument `limit` must be integer"),
                )
            }
            None => None,
        };
        let line_numbers = match args.get("line_numbers") {
            Some(keel_core::ArgValue::Boolean(value)) => *value,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "read_file",
                    ToolError::invalid_arguments("argument `line_numbers` must be boolean"),
                )
            }
            None => false,
        };
        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));
        // Bounded read: a log or archive larger than the limit yields its head
        // and a marker instead of an error, so the model can still work with
        // it without reading gigabytes into memory.
        let metadata = tokio::fs::metadata(&resolved).await;
        if metadata.as_ref().is_ok_and(|metadata| metadata.is_dir()) {
            return ToolResult::failure(
                ctx.call_id,
                "read_file",
                ToolError::invalid_arguments(format!(
                    "`{path}` is a directory; use list_dir to list it"
                )),
            );
        }
        let len = metadata.map(|metadata| metadata.len()).unwrap_or(0);
        let truncated = len > MAX_READ_FILE_BYTES;
        let mut file = match tokio::fs::File::open(&resolved).await {
            Ok(file) => file,
            Err(error) => {
                return ToolResult::failure(ctx.call_id, "read_file", io_error(&error));
            }
        };
        let mut buffer = Vec::with_capacity(len.min(MAX_READ_FILE_BYTES) as usize);
        if let Err(error) = (&mut file)
            .take(MAX_READ_FILE_BYTES)
            .read_to_end(&mut buffer)
            .await
        {
            return ToolResult::failure(ctx.call_id, "read_file", io_error(&error));
        }
        let (mut content, lossy) = match String::from_utf8(buffer) {
            Ok(text) => (text, false),
            Err(error) if truncated => {
                // The cut may land inside a character; keep the valid prefix.
                let valid = error.utf8_error().valid_up_to();
                (
                    String::from_utf8_lossy(&error.as_bytes()[..valid]).into_owned(),
                    true,
                )
            }
            Err(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "read_file",
                    ToolError::io(format!("`{path}` is not valid UTF-8")),
                );
            }
        };
        // A default read is capped by lines as well as bytes. The whole loaded
        // text is still what the ledger records: the coverage flag, not the
        // digest, is what marks the read as partial.
        let loaded_lines = content.split_inclusive('\n').count();
        let ranged = offset.is_some() || limit.is_some();
        let line_truncated = !ranged && loaded_lines > MAX_READ_LINES;
        if let Some(ledger) = &self.ledger {
            if !lossy && !ranged {
                if truncated {
                    ledger.record(&resolved, content.as_bytes(), false);
                } else if line_truncated {
                    ledger.record_range(
                        &resolved,
                        content.as_bytes(),
                        1,
                        MAX_READ_LINES,
                        loaded_lines,
                    );
                } else {
                    ledger.record(&resolved, content.as_bytes(), true);
                }
            }
        }
        if line_truncated {
            let kept: usize = content
                .split_inclusive('\n')
                .take(MAX_READ_LINES)
                .map(str::len)
                .sum();
            content.truncate(kept);
        }
        let mut marker = String::new();
        if truncated {
            marker.push_str(&format!(
                "\n\n[truncated: the file is {len} bytes; showing the first \
                 {MAX_READ_FILE_BYTES} bytes]"
            ));
        }
        if line_truncated {
            let total = if truncated {
                format!("at least {loaded_lines}")
            } else {
                loaded_lines.to_string()
            };
            marker.push_str(&format!(
                "\n\n[showing lines 1-{MAX_READ_LINES} of {total}; use offset={} to continue]",
                MAX_READ_LINES + 1
            ));
        }
        let mut header = String::new();
        if ranged {
            let start_line = offset.unwrap_or(1);
            let total = content.split_inclusive('\n').count();
            if start_line > total && !content.is_empty() {
                return ToolResult::success(
                    ctx.call_id,
                    "read_file",
                    format!("no lines at offset {start_line}; the file has {total} lines"),
                );
            }
            let mut start = 0usize;
            for segment in content.split_inclusive('\n').take(start_line - 1) {
                start += segment.len();
            }
            let mut end = start;
            let mut taken_lines = 0usize;
            // The cap is a guard, not a suggestion: a range with no `limit`, or
            // one that asks for more, stops at the same 1000 lines.
            for (taken, segment) in content[start..].split_inclusive('\n').enumerate() {
                if taken >= MAX_READ_LINES || limit.is_some_and(|max| taken >= max) {
                    break;
                }
                end += segment.len();
                taken_lines += 1;
            }
            let cut = taken_lines == MAX_READ_LINES && start_line + taken_lines - 1 < total;
            if let Some(ledger) = &self.ledger {
                if !lossy && !truncated && taken_lines > 0 {
                    ledger.record_range(
                        &resolved,
                        content.as_bytes(),
                        start_line,
                        start_line + taken_lines - 1,
                        total,
                    );
                } else {
                    ledger.record(&resolved, content.as_bytes(), false);
                }
            }
            content = content[start..end].to_owned();
            if cut {
                marker.push_str(&format!(
                    "\n\n[stopped after {MAX_READ_LINES} lines; use offset={} to continue]",
                    start_line + taken_lines
                ));
            }
            if taken_lines > 0 {
                let total = if truncated {
                    format!("at least {total}")
                } else {
                    total.to_string()
                };
                header = format!(
                    "[file: {total} lines; showing {start_line}-{}]\n",
                    start_line + taken_lines - 1
                );
            }
        }
        if line_numbers {
            let first = offset.unwrap_or(1);
            let ends_with_newline = content.ends_with('\n');
            let rendered = content
                .lines()
                .enumerate()
                .map(|(index, line)| format!("{:>5} | {line}", first + index))
                .collect::<Vec<_>>()
                .join("\n");
            content = if ends_with_newline && !rendered.is_empty() {
                format!("{rendered}\n")
            } else {
                rendered
            };
        }
        if !header.is_empty() {
            content.insert_str(0, &header);
        }
        content.push_str(&marker);
        ToolResult::success(ctx.call_id, "read_file", content)
    }
}

/// Creates a directory and any missing parents.
pub struct MakeDirTool;

impl MakeDirTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MakeDirTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for MakeDirTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "make_dir".to_owned(),
            description: "Create a directory and any missing parents.".to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![ParamSpec {
                name: "path".to_owned(),
                kind: ParamKind::String,
                required: true,
            }],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "make_dir".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "make_dir", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "make_dir", error),
        };
        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));

        match tokio::fs::metadata(&resolved).await {
            Ok(metadata) if metadata.is_dir() => ToolResult::success(
                ctx.call_id,
                "make_dir",
                format!("{} already exists", resolved.display()),
            ),
            Ok(_) => ToolResult::failure(
                ctx.call_id,
                "make_dir",
                ToolError::invalid_arguments(format!(
                    "`{}` exists and is not a directory",
                    resolved.display()
                )),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match tokio::fs::create_dir_all(&resolved).await {
                    Ok(()) => ToolResult::success(
                        ctx.call_id,
                        "make_dir",
                        format!("created {}", resolved.display()),
                    ),
                    Err(error) => ToolResult::failure(ctx.call_id, "make_dir", io_error(&error)),
                }
            }
            Err(error) => ToolResult::failure(ctx.call_id, "make_dir", io_error(&error)),
        }
    }
}

/// Deletes one regular file after copying it into the trash.
pub struct DeleteFileTool {
    trash: Arc<dyn TrashStore>,
}

impl DeleteFileTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self { trash }
    }
}

#[async_trait]
impl Tool for DeleteFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "delete_file".to_owned(),
            description: "Delete one regular file; it is moved into the trash first.".to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![ParamSpec {
                name: "path".to_owned(),
                kind: ParamKind::String,
                required: true,
            }],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "delete_file".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "delete_file", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "delete_file", error),
        };
        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));

        let metadata = match tokio::fs::symlink_metadata(&resolved).await {
            Ok(metadata) => metadata,
            Err(error) => return ToolResult::failure(ctx.call_id, "delete_file", io_error(&error)),
        };
        if metadata.file_type().is_symlink() {
            return ToolResult::failure(
                ctx.call_id,
                "delete_file",
                ToolError::invalid_arguments(format!(
                    "`{}` is a symlink; delete its target explicitly",
                    resolved.display()
                )),
            );
        }
        if metadata.is_dir() {
            return ToolResult::failure(
                ctx.call_id,
                "delete_file",
                ToolError::invalid_arguments(format!(
                    "`{}` is a directory; delete_file removes regular files only",
                    resolved.display()
                )),
            );
        }

        match self.trash.discard(&resolved).await {
            Ok(entry) => ToolResult::success(
                ctx.call_id,
                "delete_file",
                format!("deleted {} (trash entry {})", resolved.display(), entry.id),
            ),
            Err(error) => ToolResult::failure(ctx.call_id, "delete_file", error),
        }
    }
}

/// Moves one file or directory on the same volume.
pub struct MoveFileTool {
    trash: Arc<dyn TrashStore>,
}

impl MoveFileTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self { trash }
    }
}

#[async_trait]
impl Tool for MoveFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "move_file".to_owned(),
            description: "Move a file or directory; an existing destination file is backed up \
                          first. Moves stay on one volume."
                .to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![
                ParamSpec {
                    name: "from".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "to".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let from = args.require_str("from")?;
        let to = args.require_str("to")?;
        Ok(vec![
            PermissionRequest {
                tool: "move_file".to_owned(),
                access: AccessKind::Write,
                path: Some(PathBuf::from(from)),
                detail: Some("source".to_owned()),
            },
            PermissionRequest {
                tool: "move_file".to_owned(),
                access: AccessKind::Write,
                path: Some(PathBuf::from(to)),
                detail: Some("destination".to_owned()),
            },
        ])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "move_file", ToolError::cancelled());
        }
        let from = match args.require_str("from") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "move_file", error),
        };
        let to = match args.require_str("to") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "move_file", error),
        };
        let source = resolve_path(&ctx.workspace_root, Path::new(from));
        let destination = resolve_path(&ctx.workspace_root, Path::new(to));

        let source_meta = match tokio::fs::symlink_metadata(&source).await {
            Ok(metadata) => metadata,
            Err(error) => return ToolResult::failure(ctx.call_id, "move_file", io_error(&error)),
        };
        if source_meta.file_type().is_symlink() {
            return ToolResult::failure(
                ctx.call_id,
                "move_file",
                ToolError::invalid_arguments(format!(
                    "`{}` is a symlink; move its target explicitly",
                    source.display()
                )),
            );
        }

        let backup = match tokio::fs::symlink_metadata(&destination).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return ToolResult::failure(
                    ctx.call_id,
                    "move_file",
                    ToolError::invalid_arguments(format!(
                        "`{}` is a symlink; choose another destination",
                        destination.display()
                    )),
                )
            }
            Ok(metadata) if metadata.is_dir() => {
                return ToolResult::failure(
                    ctx.call_id,
                    "move_file",
                    ToolError::invalid_arguments(format!(
                        "`{}` is a directory; refusing to overwrite it",
                        destination.display()
                    )),
                )
            }
            Ok(_) => match self.trash.backup(&destination).await {
                Ok(entry) => Some(entry),
                Err(error) => return ToolResult::failure(ctx.call_id, "move_file", error),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return ToolResult::failure(ctx.call_id, "move_file", io_error(&error));
            }
        };

        if let Some(parent) = destination.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                return ToolResult::failure(ctx.call_id, "move_file", io_error(&error));
            }
        }

        match tokio::fs::rename(&source, &destination).await {
            Ok(()) => {
                let note = backup
                    .map(|entry| format!(" (previous destination in trash as {})", entry.id))
                    .unwrap_or_default();
                ToolResult::success(
                    ctx.call_id,
                    "move_file",
                    format!(
                        "moved {} to {}{note}",
                        source.display(),
                        destination.display()
                    ),
                )
            }
            Err(error) => ToolResult::failure(ctx.call_id, "move_file", io_error(&error)),
        }
    }
}

/// Lists one directory without following symlinks.
pub struct ListDirTool;

impl ListDirTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ListDirTool {
    fn default() -> Self {
        Self::new()
    }
}

const DEFAULT_DIR_ENTRIES: i64 = 200;
const MAX_DIR_ENTRIES: i64 = 1000;
const MAX_DIR_OUTPUT_BYTES: usize = 32 * 1024;
const DEFAULT_SEARCH_RESULTS: i64 = 100;
const MAX_SEARCH_RESULTS: i64 = 500;
/// Same ceiling as `read_file`: a file that cannot be read cannot be
/// searched, and a skipped file is named in the output instead of vanishing.
const MAX_SEARCH_FILE_BYTES: u64 = MAX_READ_FILE_BYTES;
const MAX_SEARCH_DEPTH: usize = 32;
const MAX_SEARCH_LINE_CHARS: usize = 240;
const MAX_SEARCH_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_SEARCH_CONTEXT: usize = 5;

/// How much work one workspace walk may do before it gives up.
///
/// A result cap does not bound work: a pattern with no match visits the whole
/// tree, and a root outside the project visits the home directory. Two hundred
/// thousand entries is more than any project's source tree and five seconds is
/// longer than a search should take, so hitting either means the root is not a
/// project. The walk says so instead of returning silently.
const MAX_VISITED_ENTRIES: usize = 200_000;
const MAX_WALK_TIME: Duration = Duration::from_secs(5);

/// What one walk did before it stopped.
#[derive(Debug, Clone, Copy, Default)]
struct WalkOutcome {
    visited: usize,
    exhausted: bool,
}

/// Counts the entries one walk touches, across all of its threads.
struct WalkBudget {
    entries: usize,
    time: Duration,
    started: Instant,
    visited: AtomicUsize,
    spent: AtomicBool,
}

impl WalkBudget {
    fn new(entries: usize, time: Duration) -> Self {
        Self {
            entries,
            time,
            started: Instant::now(),
            visited: AtomicUsize::new(0),
            spent: AtomicBool::new(false),
        }
    }

    /// Counts one entry. False once the walk must stop, here and everywhere
    /// else: the parallel walker asks this from several threads.
    fn spend(&self) -> bool {
        if self.spent.load(Ordering::Relaxed) {
            return false;
        }
        let visited = self.visited.fetch_add(1, Ordering::Relaxed) + 1;
        if visited > self.entries || self.started.elapsed() > self.time {
            self.spent.store(true, Ordering::Relaxed);
            return false;
        }
        true
    }

    fn outcome(&self) -> WalkOutcome {
        WalkOutcome {
            visited: self.visited.load(Ordering::Relaxed).min(self.entries),
            exhausted: self.spent.load(Ordering::Relaxed),
        }
    }
}

impl Default for WalkBudget {
    fn default() -> Self {
        Self::new(MAX_VISITED_ENTRIES, MAX_WALK_TIME)
    }
}

struct SearchMatch {
    path: String,
    line: usize,
    text: String,
    before: Vec<(usize, String)>,
    after: Vec<(usize, String)>,
}

/// Renders matches with context, merging overlapping ranges so a line is
/// printed once. A line that is both context and a match keeps the match
/// marker.
fn render_context(matches: &[SearchMatch]) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut index = 0;
    while index < matches.len() {
        let path = matches[index].path.clone();
        let mut lines: BTreeMap<usize, (String, bool)> = BTreeMap::new();
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        while index < matches.len() && matches[index].path == path {
            let found = &matches[index];
            for (line, text) in &found.before {
                lines.entry(*line).or_insert((text.clone(), false));
            }
            lines.insert(found.line, (found.text.clone(), true));
            for (line, text) in &found.after {
                lines.entry(*line).or_insert((text.clone(), false));
            }
            let start = found
                .before
                .first()
                .map(|(line, _)| *line)
                .unwrap_or(found.line);
            let end = found
                .after
                .last()
                .map(|(line, _)| *line)
                .unwrap_or(found.line);
            ranges.push((start, end));
            index += 1;
        }
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 + 1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        for (start, end) in merged {
            let block: Vec<String> = (start..=end)
                .filter_map(|line| {
                    lines.get(&line).map(|(text, matched)| {
                        if *matched {
                            format!("{path}:{line}: {text}")
                        } else {
                            format!("{path}:{line}- {text}")
                        }
                    })
                })
                .collect();
            blocks.push(block.join("\n"));
        }
    }
    blocks.join("\n--\n")
}

#[async_trait]
impl Tool for ListDirTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_dir".to_owned(),
            description: "List entries in a workspace directory, without following symlinks."
                .to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "max_entries".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "list_dir".to_owned(),
            access: AccessKind::Read,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "list_dir", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "list_dir", error),
        };
        let limit = match args.get("max_entries") {
            Some(keel_core::ArgValue::Integer(value)) => {
                (*value).clamp(1, MAX_DIR_ENTRIES) as usize
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "list_dir",
                    ToolError::invalid_arguments("argument `max_entries` must be integer"),
                )
            }
            None => DEFAULT_DIR_ENTRIES as usize,
        };
        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));

        let mut entries = match tokio::fs::read_dir(&resolved).await {
            Ok(entries) => entries,
            Err(error) => return ToolResult::failure(ctx.call_id, "list_dir", io_error(&error)),
        };
        let mut names = Vec::new();
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(error) => {
                    return ToolResult::failure(ctx.call_id, "list_dir", io_error(&error))
                }
            };
            let kind = match entry.file_type().await {
                Ok(file_type) if file_type.is_symlink() => "l",
                Ok(file_type) if file_type.is_dir() => "d",
                Ok(_) => "f",
                Err(_) => "?",
            };
            names.push(format!("{kind} {}", entry.file_name().to_string_lossy()));
            if names.len() >= limit {
                break;
            }
        }
        names.sort();

        let mut output = String::new();
        for name in &names {
            if output.len() + name.len() + 1 > MAX_DIR_OUTPUT_BYTES {
                output.push_str("... output truncated\n");
                break;
            }
            output.push_str(name);
            output.push('\n');
        }
        if output.is_empty() {
            output.push_str("(empty directory)\n");
        }
        ToolResult::success(ctx.call_id, "list_dir", output)
    }
}

/// Searches UTF-8 files for a case-insensitive substring.
pub struct CodeSearchTool;

impl CodeSearchTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for CodeSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for CodeSearchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "code_search".to_owned(),
            description: "Search UTF-8 files for a substring or regex, optionally case-sensitive \
                          and filtered by a file-name glob. `.gitignore` and common build \
                          directories are skipped. A file above 8 MiB is not searched and is \
                          named in the output, like `read_file`."
                .to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![
                ParamSpec {
                    name: "query".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "max_results".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
                ParamSpec {
                    name: "case_sensitive".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
                ParamSpec {
                    name: "glob".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "regex".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
                ParamSpec {
                    name: "context".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = match args.get("path") {
            Some(keel_core::ArgValue::String(value)) => value.as_str(),
            Some(_) => {
                return Err(ToolError::invalid_arguments(
                    "argument `path` must be string",
                ))
            }
            None => ".",
        };
        Ok(vec![PermissionRequest {
            tool: "code_search".to_owned(),
            access: AccessKind::Read,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "code_search", ToolError::cancelled());
        }
        let query = match args.require_str("query") {
            Ok(query) if !query.is_empty() => query,
            Ok(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `query` must not be empty"),
                )
            }
            Err(error) => return ToolResult::failure(ctx.call_id, "code_search", error),
        };
        let case_sensitive = match args.get("case_sensitive") {
            Some(keel_core::ArgValue::Boolean(value)) => *value,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `case_sensitive` must be boolean"),
                )
            }
            None => false,
        };
        let use_regex = match args.get("regex") {
            Some(keel_core::ArgValue::Boolean(value)) => *value,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `regex` must be boolean"),
                )
            }
            None => false,
        };
        let pattern = if use_regex {
            match regex::RegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .build()
            {
                Ok(pattern) => Some(pattern),
                Err(error) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "code_search",
                        ToolError::invalid_arguments(format!("invalid regex: {error}")),
                    )
                }
            }
        } else {
            None
        };
        let needle = if case_sensitive {
            query.to_owned()
        } else {
            query.to_lowercase()
        };
        let glob = match args.get("glob") {
            Some(keel_core::ArgValue::String(value)) if !value.is_empty() => Some(value.as_str()),
            Some(keel_core::ArgValue::String(_)) | None => None,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `glob` must be string"),
                )
            }
        };
        let path = match args.get("path") {
            Some(keel_core::ArgValue::String(value)) => value.as_str(),
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `path` must be string"),
                )
            }
            None => ".",
        };
        let limit = match args.get("max_results") {
            Some(keel_core::ArgValue::Integer(value)) => {
                (*value).clamp(1, MAX_SEARCH_RESULTS) as usize
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `max_results` must be integer"),
                )
            }
            None => DEFAULT_SEARCH_RESULTS as usize,
        };
        let context = match args.get("context") {
            Some(keel_core::ArgValue::Integer(value)) => {
                (*value).clamp(0, MAX_SEARCH_CONTEXT as i64) as usize
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::invalid_arguments("argument `context` must be integer"),
                )
            }
            None => 0,
        };
        let root = resolve_path(&ctx.workspace_root, Path::new(path));
        let workspace_root = ctx.workspace_root.clone();
        let query = query.to_owned();
        let needle = needle.clone();
        let glob = glob.map(str::to_owned);
        let cancel = ctx.cancel.clone();
        let search = tokio::task::spawn_blocking(move || {
            let matches = std::sync::Mutex::new(Vec::<SearchMatch>::new());
            let skipped = std::sync::Mutex::new(Vec::<String>::new());
            let scanned = std::sync::atomic::AtomicUsize::new(0);
            let truncated = std::sync::atomic::AtomicBool::new(false);
            let cancelled = std::sync::atomic::AtomicBool::new(false);
            let walked = walk_workspace_parallel(&root, &|entry_path: &Path| {
                if cancel.is_cancelled() {
                    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                if scanned.load(std::sync::atomic::Ordering::Relaxed) >= limit {
                    truncated.store(true, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                let relative = entry_path
                    .strip_prefix(&workspace_root)
                    .unwrap_or(entry_path);
                if let Some(glob) = &glob {
                    if !glob_matches(glob, relative) {
                        return true;
                    }
                }
                let Ok(metadata) = std::fs::metadata(entry_path) else {
                    return true;
                };
                if metadata.len() > MAX_SEARCH_FILE_BYTES {
                    if let Ok(mut skipped) = skipped.lock() {
                        skipped.push(display_relative(relative).to_owned());
                    }
                    return true;
                }
                let Ok(bytes) = std::fs::read(entry_path) else {
                    return true;
                };
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    return true;
                };
                if text.contains('\0') {
                    return true;
                }
                let lines: Vec<&str> = text.lines().collect();
                let mut found: Vec<SearchMatch> = Vec::new();
                for (index, line) in lines.iter().enumerate() {
                    let taken = scanned.load(std::sync::atomic::Ordering::Relaxed);
                    if taken + found.len() >= limit {
                        truncated.store(true, std::sync::atomic::Ordering::Relaxed);
                        break;
                    }
                    let matched = match &pattern {
                        Some(pattern) => pattern.is_match(line),
                        None => {
                            if case_sensitive {
                                line.contains(query.as_str())
                            } else {
                                line.to_lowercase().contains(&needle)
                            }
                        }
                    };
                    if matched {
                        let text = truncate_chars(line.trim(), MAX_SEARCH_LINE_CHARS);
                        let before = if context == 0 {
                            Vec::new()
                        } else {
                            let start = index.saturating_sub(context);
                            (start..index)
                                .map(|line| {
                                    (
                                        line + 1,
                                        truncate_chars(lines[line].trim(), MAX_SEARCH_LINE_CHARS),
                                    )
                                })
                                .collect()
                        };
                        let after = if context == 0 {
                            Vec::new()
                        } else {
                            let end = (index + context + 1).min(lines.len());
                            (index + 1..end)
                                .map(|line| {
                                    (
                                        line + 1,
                                        truncate_chars(lines[line].trim(), MAX_SEARCH_LINE_CHARS),
                                    )
                                })
                                .collect()
                        };
                        found.push(SearchMatch {
                            path: display_relative(relative).to_owned(),
                            line: index + 1,
                            text,
                            before,
                            after,
                        });
                    }
                }
                if !found.is_empty() {
                    scanned.fetch_add(found.len(), std::sync::atomic::Ordering::Relaxed);
                    if let Ok(mut matches) = matches.lock() {
                        matches.extend(found);
                    }
                }
                true
            });
            // Threads finish in any order, so the caller sorts by path and
            // line before rendering; the skip list is sorted to stay stable.
            let matches = matches
                .into_inner()
                .unwrap_or_else(|error| error.into_inner());
            let mut skipped = skipped
                .into_inner()
                .unwrap_or_else(|error| error.into_inner());
            skipped.sort();
            skipped.dedup();
            (
                matches,
                truncated.load(std::sync::atomic::Ordering::Relaxed),
                cancelled.load(std::sync::atomic::Ordering::Relaxed),
                skipped,
                walked,
            )
        })
        .await;
        let (mut matches, truncated, cancelled, skipped, walked) = match search {
            Ok(result) => result,
            Err(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "code_search",
                    ToolError::new(ErrorCode::Internal, "the search task failed", false),
                )
            }
        };
        if cancelled {
            return ToolResult::failure(ctx.call_id, "code_search", ToolError::cancelled());
        }

        matches.sort_by(|left, right| left.path.cmp(&right.path).then(left.line.cmp(&right.line)));
        // Parallel visitors can each overshoot the cap by one file; trimming
        // after the sort keeps the reported count exact and the order stable.
        let truncated = truncated || matches.len() > limit;
        matches.truncate(limit);
        let mut output_truncated = false;
        let mut output = if context == 0 {
            matches
                .iter()
                .map(|found| format!("{}:{}: {}", found.path, found.line, found.text))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            render_context(&matches)
        };
        if output.len() > MAX_SEARCH_OUTPUT_BYTES {
            output.truncate(char_boundary(&output, MAX_SEARCH_OUTPUT_BYTES));
            output_truncated = true;
        }
        if output.is_empty() {
            output.push_str("no matches");
        }
        if truncated {
            output.push_str(&format!("\n... stopped after {limit} matches"));
        }
        if walked.exhausted {
            output.push_str(&format!(
                "\n... stopped after {} entries visited",
                walked.visited
            ));
        } else if output_truncated {
            output.push_str("\n... output truncated at the byte limit");
        }
        if !skipped.is_empty() {
            let named: Vec<&str> = skipped.iter().take(3).map(String::as_str).collect();
            output.push_str(&format!(
                "\n... {} files above {MAX_SEARCH_FILE_BYTES} bytes were not searched: {}{}",
                skipped.len(),
                named.join(", "),
                if skipped.len() > named.len() {
                    ", ..."
                } else {
                    ""
                }
            ));
        }
        ToolResult::success(ctx.call_id, "code_search", output)
    }
}

/// Finds files by a path pattern.
///
/// `*` matches within one path segment, `**` matches any number of segments.
/// A pattern without a separator matches the file name at any depth. Results
/// are newest first.
pub struct GlobTool;

impl GlobTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for GlobTool {
    fn default() -> Self {
        Self::new()
    }
}

const DEFAULT_GLOB_LIMIT: usize = 100;
const MAX_GLOB_LIMIT: usize = 500;
const MAX_GLOB_COLLECTED: usize = 1000;

#[async_trait]
impl Tool for GlobTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "glob".to_owned(),
            description: "Find files by a path pattern. `*` matches within one segment, `**` \
                          across segments; a pattern without `/` matches the file name at any \
                          depth. Results are newest first. `.gitignore` and common build \
                          directories are skipped."
                .to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![
                ParamSpec {
                    name: "pattern".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "limit".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = match args.get("path") {
            Some(ArgValue::String(value)) => value.as_str(),
            Some(_) => {
                return Err(ToolError::invalid_arguments(
                    "argument `path` must be string",
                ))
            }
            None => ".",
        };
        Ok(vec![PermissionRequest {
            tool: "glob".to_owned(),
            access: AccessKind::Read,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "glob", ToolError::cancelled());
        }
        let pattern = match args.require_str("pattern") {
            Ok(pattern) if !pattern.trim().is_empty() => pattern.replace('\\', "/"),
            Ok(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "glob",
                    ToolError::invalid_arguments("argument `pattern` must not be empty"),
                )
            }
            Err(error) => return ToolResult::failure(ctx.call_id, "glob", error),
        };
        let pattern = pattern.strip_prefix("./").unwrap_or(&pattern).to_owned();
        let path = match args.get("path") {
            Some(ArgValue::String(value)) => value.as_str(),
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "glob",
                    ToolError::invalid_arguments("argument `path` must be string"),
                )
            }
            None => ".",
        };
        let limit = match args.get("limit") {
            Some(ArgValue::Integer(value)) => (*value).clamp(1, MAX_GLOB_LIMIT as i64) as usize,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "glob",
                    ToolError::invalid_arguments("argument `limit` must be integer"),
                )
            }
            None => DEFAULT_GLOB_LIMIT,
        };
        let root = resolve_path(&ctx.workspace_root, Path::new(path));
        let workspace_root = ctx.workspace_root.clone();
        let cancel = ctx.cancel.clone();
        let pattern_for_walk = pattern.clone();
        let walk = tokio::task::spawn_blocking(move || {
            let mut found: Vec<(std::time::SystemTime, String)> = Vec::new();
            let mut overflow = false;
            let mut cancelled = false;
            let walked = walk_workspace(&root, |entry_path| {
                if cancel.is_cancelled() {
                    cancelled = true;
                    return false;
                }
                let relative = entry_path
                    .strip_prefix(&workspace_root)
                    .unwrap_or(entry_path);
                let relative_text = relative.to_string_lossy().replace('\\', "/");
                let matched = if pattern_for_walk.contains('/') {
                    glob_path_match(&pattern_for_walk, &relative_text)
                } else {
                    relative
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| wildcard_match(&pattern_for_walk, name))
                };
                if !matched {
                    return true;
                }
                let modified = std::fs::metadata(entry_path)
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                found.push((modified, relative_text));
                if found.len() >= MAX_GLOB_COLLECTED {
                    overflow = true;
                    return false;
                }
                true
            });
            (found, overflow, cancelled, walked)
        })
        .await;
        let (mut found, overflow, cancelled, walked) = match walk {
            Ok(result) => result,
            Err(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "glob",
                    ToolError::new(ErrorCode::Internal, "the glob task failed", false),
                )
            }
        };
        if cancelled {
            return ToolResult::failure(ctx.call_id, "glob", ToolError::cancelled());
        }

        found.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
        let truncated = overflow || found.len() > limit;
        found.truncate(limit);
        let mut output = found
            .into_iter()
            .map(|(_, path)| path)
            .collect::<Vec<_>>()
            .join("\n");
        if output.is_empty() {
            output.push_str("no files match");
        }
        if truncated {
            output.push_str(&format!("\n... stopped after {limit} files"));
        }
        if walked.exhausted {
            output.push_str(&format!(
                "\n... stopped after {} entries visited",
                walked.visited
            ));
        }
        ToolResult::success(ctx.call_id, "glob", output)
    }
}

fn glob_path_match(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').filter(|part| !part.is_empty()).collect();
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    match_segments(&pattern, &parts)
}

fn match_segments(pattern: &[&str], parts: &[&str]) -> bool {
    let Some((head, rest)) = pattern.split_first() else {
        return parts.is_empty();
    };
    if *head == "**" {
        return match_segments(rest, parts)
            || (!parts.is_empty() && match_segments(pattern, &parts[1..]));
    }
    !parts.is_empty() && wildcard_match(head, parts[0]) && match_segments(rest, &parts[1..])
}

/// Directory names a workspace walk never descends into.
///
/// This is the single owner of "build output, cache, or somebody else's
/// dependency". `.gitignore`, `.ignore` and the global git excludes already
/// cover most of these inside a repository; the list is the fallback for a
/// workspace without one. A project that keeps `vendor/` under version
/// control still reads it with `read_file`; only the walk skips it.
pub fn is_skipped_directory(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(
            ".git"
                | ".keel"
                | "target"
                | "node_modules"
                | "dist"
                | "build"
                | "out"
                | "coverage"
                | "vendor"
                | ".venv"
                | "venv"
                | "site-packages"
                | "__pypackages__"
                | "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
                | ".cache"
                | ".svelte-kit"
                | ".next"
                | ".turbo"
                | ".idea"
                | ".vscode"
        )
    )
}

/// The walk configuration shared by the serial and the parallel visitors.
fn workspace_walk(root: &Path) -> ignore::WalkBuilder {
    let root_for_filter = root.to_path_buf();
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .require_git(false)
        .max_depth(Some(MAX_SEARCH_DEPTH))
        .sort_by_file_name(|left, right| left.cmp(right))
        .filter_entry(move |entry| {
            entry.path() == root_for_filter || !is_skipped_directory(entry.path())
        });
    builder
}

/// Visits each regular file under `root`, skipping build directories and
/// honouring `.gitignore`, `.ignore` and global git excludes. The visitor
/// returns false to stop the walk.
fn walk_workspace<F>(root: &Path, visit: F) -> WalkOutcome
where
    F: FnMut(&Path) -> bool,
{
    walk_workspace_with(root, WalkBudget::default(), visit)
}

/// `walk_workspace` with an explicit budget, so a test can run out of one
/// without creating two hundred thousand files.
fn walk_workspace_with<F>(root: &Path, budget: WalkBudget, mut visit: F) -> WalkOutcome
where
    F: FnMut(&Path) -> bool,
{
    for result in workspace_walk(root).build() {
        let Ok(entry) = result else {
            continue;
        };
        if !budget.spend() {
            break;
        }
        if entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
            && !visit(entry.path())
        {
            break;
        }
    }
    budget.outcome()
}

/// The same walk spread over every available core. The visitor runs on several
/// threads, so it must be `Sync` and must not assume visit order; returning
/// false stops the thread that made that call, and the others stop on their
/// next file. A whole-tree search was the one operation that pinned a single
/// core for the length of the scan.
fn walk_workspace_parallel<F>(root: &Path, visit: &F) -> WalkOutcome
where
    F: Fn(&Path) -> bool + Sync,
{
    let budget = Arc::new(WalkBudget::default());
    workspace_walk(root).build_parallel().run(|| {
        let budget = Arc::clone(&budget);
        Box::new(move |result: Result<ignore::DirEntry, ignore::Error>| {
            let Ok(entry) = result else {
                return ignore::WalkState::Continue;
            };
            if !budget.spend() {
                return ignore::WalkState::Quit;
            }
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_file())
            {
                return ignore::WalkState::Continue;
            }
            if visit(entry.path()) {
                ignore::WalkState::Continue
            } else {
                ignore::WalkState::Quit
            }
        })
    });
    budget.outcome()
}

/// A glob without a separator matches the file name; one with a separator
/// matches the workspace-relative path. `*` and `?` are supported.
fn glob_matches(pattern: &str, relative: &Path) -> bool {
    let normalized = pattern.replace('\\', "/");
    if normalized.contains('/') {
        wildcard_match(&normalized, &relative.to_string_lossy().replace('\\', "/"))
    } else {
        relative
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| wildcard_match(&normalized, name))
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut resume) = (None, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            resume = t;
            p += 1;
        } else if let Some(index) = star {
            p = index + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(limit).collect();
    truncated.push_str("...");
    truncated
}

fn char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn display_relative(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Runs an allowlisted program without a shell.
/// Upper bound for a per-call `timeout_ms`, so a model cannot ask for an
/// unbounded command.
const MAX_TOOL_DURATION: Duration = Duration::from_secs(2 * 60 * 60);

pub struct ShellTool {
    allowlist: Vec<String>,
    idle_window: Duration,
    background: Option<Arc<dyn BackgroundTasks>>,
}

impl ShellTool {
    pub fn new(allowlist: Vec<String>) -> Self {
        Self {
            allowlist,
            idle_window: Duration::from_secs(60),
            background: None,
        }
    }

    /// Developer programs useful for a coding profile. Shells are excluded so
    /// the tool cannot be turned into an interpolating command string.
    pub fn coding_defaults() -> Self {
        Self::new(command::coding_allowlist())
    }

    /// How long the command may go without printing anything. The dispatcher's
    /// `call_deadline` still caps the call as a whole, so this is not a second
    /// wall-clock limit.
    pub fn with_idle_window(mut self, idle_window: Duration) -> Self {
        self.idle_window = idle_window;
        self
    }

    /// Enables `background: true`; the host owns the process registry.
    pub fn with_background(mut self, tasks: Arc<dyn BackgroundTasks>) -> Self {
        self.background = Some(tasks);
        self
    }
}

#[async_trait]
impl Tool for ShellTool {
    /// A command that only reads can answer twice from one run; a command that
    /// writes cannot (ADR 0070).
    ///
    /// The model's own `mutates` flag is honoured first, then the program and
    /// its subcommand. See [`command::read_only`] for what counts as reading.
    fn repeatable(&self, args: &ToolArgs) -> bool {
        if matches!(
            args.get("mutates"),
            Some(keel_core::ArgValue::Boolean(true))
        ) {
            return false;
        }
        // A background call starts something that outlives the answer.
        if matches!(
            args.get("background"),
            Some(keel_core::ArgValue::String(value)) if value == "true"
        ) {
            return false;
        }
        let Ok(program) = args.require_str("program") else {
            return false;
        };
        let list: Vec<&str> = match args.get("args") {
            Some(keel_core::ArgValue::StringList(values)) => {
                values.iter().map(String::as_str).collect()
            }
            _ => Vec::new(),
        };
        command::read_only(program, &list)
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "shell".to_owned(),
            description: "Run a program with a fixed argument list; no shell. Common developer \
                          programs are standard; any other program still runs after the user \
                          confirms it. Set `mutates` to true when the command writes to the \
                          workspace, so the turn is verified. `background: \"true\"` starts the \
                          command and returns at once; its result arrives before the next model \
                          call. `timeout_ms` caps the whole run (at most two hours); without it a \
                          silent hang is stopped after the inactivity window."
                .to_owned(),
            risk: RiskLevel::Dangerous,
            params: vec![
                ParamSpec {
                    name: "program".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "args".to_owned(),
                    kind: ParamKind::StringList,
                    required: false,
                },
                ParamSpec {
                    name: "cwd".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "background".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "mutates".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
                ParamSpec {
                    name: "timeout_ms".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = match args.get("cwd") {
            Some(keel_core::ArgValue::String(value)) => value.as_str(),
            Some(_) => {
                return Err(ToolError::invalid_arguments(
                    "argument `cwd` must be string",
                ))
            }
            None => ".",
        };
        let program = args.require_str("program")?;
        let mut detail = match args.get("args") {
            Some(keel_core::ArgValue::StringList(values)) if !values.is_empty() => {
                format!("{program} {}", values.join(" "))
            }
            _ => program.to_owned(),
        };
        // The list labels a program, it does not veto it: an unknown binary
        // still runs, but the confirmation says why it stands out.
        if !command::is_allowed(program, &self.allowlist) {
            detail.push_str(" (not in the standard program list)");
        }
        Ok(vec![PermissionRequest {
            tool: "shell".to_owned(),
            access: AccessKind::Execute,
            path: Some(PathBuf::from(path)),
            detail: Some(detail),
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "shell", ToolError::cancelled());
        }
        let program = match args.require_str("program") {
            Ok(program) => program,
            Err(error) => return ToolResult::failure(ctx.call_id, "shell", error),
        };
        let command_args = match args.get("args") {
            Some(keel_core::ArgValue::StringList(values)) => values.clone(),
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "shell",
                    ToolError::invalid_arguments("argument `args` must be a string list"),
                )
            }
            None => Vec::new(),
        };
        let cwd = match args.get("cwd") {
            Some(keel_core::ArgValue::String(value)) => {
                resolve_path(&ctx.workspace_root, Path::new(value))
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "shell",
                    ToolError::invalid_arguments("argument `cwd` must be string"),
                )
            }
            None => ctx.workspace_root.clone(),
        };
        let max_duration = match args.get("timeout_ms") {
            Some(keel_core::ArgValue::Integer(ms)) => {
                let ms = u64::try_from(*ms).unwrap_or(0);
                if ms == 0 {
                    None
                } else {
                    Some(Duration::from_millis(ms).min(MAX_TOOL_DURATION))
                }
            }
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "shell",
                    ToolError::invalid_arguments("argument `timeout_ms` must be an integer"),
                )
            }
            None => None,
        };
        let spec = CommandSpec {
            program,
            args: &command_args,
            cwd: &cwd,
            idle_window: self.idle_window,
            max_duration,
        };
        let background = matches!(
            args.get("background"),
            Some(keel_core::ArgValue::String(value)) if value.eq_ignore_ascii_case("true")
        );
        if background {
            let Some(tasks) = &self.background else {
                return ToolResult::failure(
                    ctx.call_id,
                    "shell",
                    ToolError::invalid_arguments("background execution is not available here"),
                );
            };
            return match tasks.start(ctx.turn_id, &spec) {
                Ok(message) => ToolResult::success(
                    ctx.call_id,
                    "shell",
                    format!(
                        "{message}
the command continues in the background; its result arrives before the next model call"
                    ),
                ),
                Err(error) => ToolResult::failure(ctx.call_id, "shell", error),
            };
        }
        match command::run(spec, &ctx.cancel).await {
            Ok(output) => ToolResult::success(ctx.call_id, "shell", output.output),
            Err(error) => ToolResult::failure(ctx.call_id, "shell", error),
        }
    }
}

/// Writes a UTF-8 text file inside the workspace.
///
/// When the target already exists, the previous version is copied into the
/// trash first. A failed backup aborts the write; there is no hard-delete
/// fallback. A uniformly CRLF file keeps CRLF when the new content has plain
/// LF newlines (ADR 0045).
pub struct WriteFileTool {
    trash: Arc<dyn TrashStore>,
    ledger: Option<ReadLedger>,
}

impl WriteFileTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self {
            trash,
            ledger: None,
        }
    }

    /// Refuses an existing file that was not read, or changed since it was
    /// read (ADR 0020). A new file needs no read.
    pub fn with_ledger(mut self, ledger: ReadLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "write_file".to_owned(),
            description: "Write a UTF-8 text file in the workspace.".to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "content".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "write_file".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    /// A whole-file write has no hunk, so the card says how the file changes
    /// shape and where the first difference is.
    fn change_preview(&self, args: &ToolArgs, path: &Path) -> Option<String> {
        let content = args.require_str("content").ok()?;
        let existing = std::fs::read_to_string(path).ok();
        Some(rewrite_preview(existing.as_deref(), content))
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "write_file", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "write_file", error),
        };
        let content = match args.require_str("content") {
            Ok(content) => content,
            Err(error) => return ToolResult::failure(ctx.call_id, "write_file", error),
        };
        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));

        if let Some(ledger) = &self.ledger {
            match tokio::fs::metadata(&resolved).await {
                Ok(metadata) if metadata.is_file() => {
                    let existing = match tokio::fs::File::open(&resolved).await {
                        Ok(mut file) => {
                            let mut buffer = Vec::new();
                            if let Err(error) = (&mut file)
                                .take(MAX_READ_FILE_BYTES)
                                .read_to_end(&mut buffer)
                                .await
                            {
                                return ToolResult::failure(
                                    ctx.call_id,
                                    "write_file",
                                    io_error(&error),
                                );
                            }
                            buffer
                        }
                        Err(error) => {
                            return ToolResult::failure(ctx.call_id, "write_file", io_error(&error))
                        }
                    };
                    if let Err(reason) = ledger.check_full(&resolved, &existing) {
                        return ToolResult::failure(
                            ctx.call_id,
                            "write_file",
                            ToolError::new(
                                ErrorCode::InvalidArguments,
                                format!("{}: {reason}", resolved.display()),
                                true,
                            ),
                        );
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return ToolResult::failure(ctx.call_id, "write_file", io_error(&error));
                }
            }
        }

        let backup = match tokio::fs::metadata(&resolved).await {
            Ok(metadata) if metadata.is_file() => match self.trash.backup(&resolved).await {
                Ok(entry) => Some(entry),
                Err(error) => return ToolResult::failure(ctx.call_id, "write_file", error),
            },
            Ok(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "write_file",
                    ToolError::invalid_arguments(format!(
                        "`{}` is not a regular file",
                        resolved.display()
                    )),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return ToolResult::failure(ctx.call_id, "write_file", io_error(&error));
            }
        };

        if let Some(parent) = resolved.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                return ToolResult::failure(ctx.call_id, "write_file", io_error(&error));
            }
        }

        // A rewrite of a CRLF file keeps CRLF, so the diff shows the lines
        // that changed instead of the whole file.
        let content = match tokio::fs::read(&resolved).await {
            Ok(existing)
                if existing
                    .windows(2)
                    .any(|pair| pair[0] == b'\r' && pair[1] == b'\n') =>
            {
                with_line_ending(content, "\r\n")
            }
            _ => content.to_owned(),
        };

        match tokio::fs::write(&resolved, &content).await {
            Ok(()) => {
                if let Some(ledger) = &self.ledger {
                    ledger.record(&resolved, content.as_bytes(), true);
                }
                let message = match backup {
                    Some(entry) => format!(
                        "wrote {} bytes to {} (previous version in trash as {})",
                        content.len(),
                        resolved.display(),
                        entry.id
                    ),
                    None => format!("wrote {} bytes to {}", content.len(), resolved.display()),
                };
                ToolResult::success(ctx.call_id, "write_file", message)
            }
            Err(error) => ToolResult::failure(ctx.call_id, "write_file", io_error(&error)),
        }
    }
}

/// Replaces an exact snippet in a UTF-8 text file.
///
/// The match is literal, not a pattern. Unless `replace_all` is set, the
/// snippet must occur exactly once; zero or multiple matches fail without
/// writing. The previous version is backed up before the write.
pub struct EditFileTool {
    trash: Arc<dyn TrashStore>,
    ledger: Option<ReadLedger>,
}

impl EditFileTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self {
            trash,
            ledger: None,
        }
    }

    /// Requires a current read of the file before the edit (ADR 0020).
    pub fn with_ledger(mut self, ledger: ReadLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "edit_file".to_owned(),
            description: "Replace an exact snippet in a UTF-8 text file. The match is literal; \
                          by default the snippet must occur exactly once. Set replace_all to \
                          replace every occurrence. If the file already contains the target \
                          text, the call succeeds and writes nothing. The result names the line \
                          every replacement landed on, so a replacement that went to the wrong \
                          region of a long file is visible instead of silent."
                .to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "old".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "new".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "replace_all".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "edit_file".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    /// The card answers "allow this edit?", so it shows the lines the
    /// replacement moves, not only the file it moves them in.
    fn change_preview(&self, args: &ToolArgs, path: &Path) -> Option<String> {
        let old = args.require_str("old").ok()?;
        let new = args.require_str("new").ok()?;
        let replace_all = matches!(args.get("replace_all"), Some(ArgValue::Boolean(true)));
        let content = read_for_preview(path)?;
        Some(replacement_preview(&content, old, new, replace_all))
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "edit_file", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "edit_file", error),
        };
        let old = match args.require_str("old") {
            Ok(old) => old,
            Err(error) => return ToolResult::failure(ctx.call_id, "edit_file", error),
        };
        let new = match args.require_str("new") {
            Ok(new) => new,
            Err(error) => return ToolResult::failure(ctx.call_id, "edit_file", error),
        };
        if old.is_empty() {
            return ToolResult::failure(
                ctx.call_id,
                "edit_file",
                ToolError::invalid_arguments("`old` must not be empty"),
            );
        }
        let replace_all = match args.get("replace_all") {
            None => false,
            Some(ArgValue::Boolean(value)) => *value,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "edit_file",
                    ToolError::invalid_arguments("argument `replace_all` must be boolean"),
                )
            }
        };

        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));
        let content = match read_editable(ctx, "edit_file", &resolved).await {
            Ok(content) => content,
            Err(result) => return result,
        };
        if let Some(ledger) = &self.ledger {
            if let Err(reason) = ledger.check(&resolved, content.as_bytes()) {
                return ToolResult::failure(
                    ctx.call_id,
                    "edit_file",
                    ToolError::new(
                        ErrorCode::InvalidArguments,
                        format!("{}: {reason}", resolved.display()),
                        true,
                    ),
                );
            }
        }

        let applied = match apply_edit(&content, old, new, replace_all) {
            Ok(applied) => applied,
            Err(EditError::Empty) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "edit_file",
                    ToolError::invalid_arguments("`old` must not be empty"),
                )
            }
            Err(EditError::Unchanged) => {
                return ToolResult::success(
                    ctx.call_id,
                    "edit_file",
                    format!(
                        "{} already contains the target text; nothing was written",
                        resolved.display()
                    ),
                )
            }
            Err(EditError::Missing) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "edit_file",
                    ToolError::not_found(format!(
                        "snippet not found in `{}`{}",
                        resolved.display(),
                        near_miss(&content, old)
                    )),
                )
            }
            Err(EditError::Ambiguous(count)) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "edit_file",
                    ToolError::invalid_arguments(format!(
                    "snippet occurs {count} times in `{}`; pass replace_all or a longer snippet",
                    resolved.display()
                )),
                )
            }
        };

        let Applied {
            text: edited,
            replacements: replaced,
            normalized,
            lines,
        } = applied;

        let entry = match self.trash.backup(&resolved).await {
            Ok(entry) => entry,
            Err(error) => return ToolResult::failure(ctx.call_id, "edit_file", error),
        };
        match tokio::fs::write(&resolved, &edited).await {
            Ok(()) => {
                if let Some(ledger) = &self.ledger {
                    ledger.record_edit(&resolved, edited.as_bytes());
                }
                let note = if normalized {
                    " (line endings normalized)"
                } else {
                    ""
                };
                ToolResult::success(
                    ctx.call_id,
                    "edit_file",
                    format!(
                        "edited {}: {replaced} replacement(s){}{note} (previous version in trash \
                         as {})",
                        resolved.display(),
                        at_lines(&lines),
                        entry.id
                    ),
                )
            }
            Err(error) => ToolResult::failure(ctx.call_id, "edit_file", io_error(&error)),
        }
    }
}

enum EditError {
    Empty,
    /// The snippet is in the file and `new` asks for what is already there.
    /// The caller may treat this as success: the target state is reached.
    Unchanged,
    Missing,
    Ambiguous(usize),
}

/// One replacement applied to a file, with the lines it landed on.
struct Applied {
    text: String,
    replacements: usize,
    normalized: bool,
    /// 1-based start line of every replacement, in the text that was replaced.
    lines: Vec<usize>,
}

/// Applies one literal replacement to `content`. Exact match wins; a
/// line-ending-normalized match is the fallback. Returns the new content, the
/// number of replacements, whether the fallback was used, and the lines the
/// replacements start on.
fn apply_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<Applied, EditError> {
    if old.is_empty() {
        return Err(EditError::Empty);
    }
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut needle = std::borrow::Cow::Borrowed(old);
    let mut offsets: Vec<usize> = content
        .match_indices(needle.as_ref())
        .map(|(at, _)| at)
        .collect();
    let mut normalized = false;
    if offsets.is_empty() {
        let candidate = with_line_ending(old, eol);
        if candidate != old {
            let fallback: Vec<usize> = content
                .match_indices(&candidate)
                .map(|(at, _)| at)
                .collect();
            if !fallback.is_empty() {
                needle = std::borrow::Cow::Owned(candidate);
                offsets = fallback;
                normalized = true;
            }
        }
    }
    if offsets.is_empty() {
        return Err(EditError::Missing);
    }
    // A snippet that is present and whose replacement is itself is a no-op,
    // whatever the match count: the target state is reached. This is checked
    // before ambiguity for that reason.
    let replacement = with_line_ending(new, eol);
    if needle.as_ref() == replacement {
        return Err(EditError::Unchanged);
    }
    if offsets.len() > 1 && !replace_all {
        return Err(EditError::Ambiguous(offsets.len()));
    }
    let taken = if replace_all { offsets.len() } else { 1 };
    let lines = offsets
        .iter()
        .take(taken)
        .map(|at| line_of(content, *at))
        .collect();
    let edited = if replace_all {
        content.replace(needle.as_ref(), &replacement)
    } else {
        content.replacen(needle.as_ref(), &replacement, 1)
    };
    Ok(Applied {
        text: edited,
        replacements: taken,
        normalized,
        lines,
    })
}

/// The 1-based line number of a byte offset in `content`.
fn line_of(content: &str, offset: usize) -> usize {
    content[..offset].matches('\n').count() + 1
}

/// Names the lines a set of replacements landed on: ` at line 12`,
/// ` at lines 12, 40`, or nothing when nothing was replaced.
///
/// A result that says only how many replacements happened cannot be checked
/// against where they were meant to go; a line number can (ADR 0090).
fn at_lines(lines: &[usize]) -> String {
    match lines.len() {
        0 => String::new(),
        1 => format!(" at line {}", lines[0]),
        _ => format!(" at lines {}", joined_names(lines)),
    }
}

/// How many lines of each side a confirmation preview shows.
const PREVIEW_SIDE_LINES: usize = 12;

/// How many replacements of one call a confirmation preview shows.
const PREVIEW_EDITS: usize = 3;

/// Reads the target of a write for the confirmation prompt.
///
/// This runs only when the gate is about to ask the user, so the read is not
/// on the path an allowed write takes. A missing, oversized or non-UTF-8 file
/// yields no preview: the call will fail on its own terms, and the card is
/// better off saying less than something untrue.
fn read_for_preview(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_READ_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// One side of a preview: each line, numbered with the line it sits on.
fn preview_side(text: &str, first_line: usize, sign: char) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    if lines.is_empty() {
        return format!("{sign} (nothing)\n");
    }
    let mut out = String::new();
    for (index, line) in lines.iter().take(PREVIEW_SIDE_LINES).enumerate() {
        out.push_str(&format!("{sign} {} {line}\n", first_line + index));
    }
    if lines.len() > PREVIEW_SIDE_LINES {
        out.push_str(&format!(
            "{sign} … {} more line(s)\n",
            lines.len() - PREVIEW_SIDE_LINES
        ));
    }
    out
}

/// The lines a replacement touches, as a preview for a confirmation card.
///
/// "Allow this edit?" is not answerable from a path alone: the user wants to
/// know which lines move, and a model that is about to land a snippet in the
/// wrong region is exactly the case worth catching before the write. The
/// numbers are the ones in the file as it is on disk now, which is what is
/// being approved. A snippet that no longer matches says so instead of showing
/// a diff of nothing — the edit would fail, and the card is the cheapest place
/// to find out.
fn replacement_preview(content: &str, old: &str, new: &str, replace_all: bool) -> String {
    if old.is_empty() {
        return "the snippet is empty; this edit would fail".to_owned();
    }
    // `apply_edit` falls back to a line-ending-normalized match, so the
    // preview follows the same fallback: the two must not disagree about
    // whether the edit will apply.
    let needle = if content.contains(old) {
        old.to_owned()
    } else {
        let eol = if content.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        with_line_ending(old, eol)
    };
    let Some(at) = content.find(&needle) else {
        return "the snippet is not in the file as it is now; this edit would fail".to_owned();
    };
    let start = line_of(content, at);
    let places = content.matches(needle.as_str()).count();
    let mut out = String::new();
    if places > 1 {
        out.push_str(&format!(
            "{places} places match; {} is replaced\n",
            if replace_all {
                "every one"
            } else {
                "the first"
            }
        ));
    }
    out.push_str(&format!("line {start}:\n"));
    out.push_str(&preview_side(&needle, start, '-'));
    out.push_str(&preview_side(new, start, '+'));
    out
}

/// A preview for a whole-file write: how the line count moves, and the first
/// line that differs. A real diff of two unrelated files is the file.
fn rewrite_preview(existing: Option<&str>, content: &str) -> String {
    let lines = content.lines().count();
    let Some(existing) = existing else {
        return format!("creates a new file with {lines} line(s)");
    };
    let before = existing.lines().count();
    let at = existing
        .lines()
        .zip(content.lines())
        .position(|(current, wanted)| current != wanted);
    match at {
        Some(index) => format!(
            "rewrites {before} line(s) as {lines}; first change at line {}:\n{}{}",
            index + 1,
            preview_side(existing.lines().nth(index).unwrap_or(""), index + 1, '-'),
            preview_side(content.lines().nth(index).unwrap_or(""), index + 1, '+')
        ),
        None if before == lines => {
            format!("writes the same {lines} line(s) the file already has")
        }
        None => format!("appends: {before} line(s) become {lines}"),
    }
}

/// The confirmation preview for one or more exact replacements in one file.
fn replacements_preview(
    content: &str,
    olds: &[String],
    news: &[String],
    replace_all: bool,
) -> String {
    let mut out = String::new();
    for (index, old) in olds.iter().enumerate() {
        if index == PREVIEW_EDITS {
            out.push_str(&format!("… {} more edit(s)\n", olds.len() - PREVIEW_EDITS));
            break;
        }
        if olds.len() > 1 {
            out.push_str(&format!("edit {} of {}:\n", index + 1, olds.len()));
        }
        let new = news.get(index).map(String::as_str).unwrap_or("");
        out.push_str(&replacement_preview(content, old, new, replace_all));
    }
    out.trim_end().to_owned()
}

/// Joins names for a result line. A `replace_all` over forty places is one
/// fact, not forty, so the list is capped.
fn joined_names<T: ToString>(names: &[T]) -> String {
    const SHOWN: usize = 6;
    let mut text = names
        .iter()
        .take(SHOWN)
        .map(|name| name.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        text.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    text
}

/// Points at the line where a snippet that did not match would have gone.
///
/// A model whose snippet stops matching shortens it, and a shorter snippet
/// matches a different place: that is how an edit lands in the wrong region of
/// a long file with nobody noticing. Naming the line whose text starts the
/// snippet gives the model something to re-read instead of something to guess
/// at (ADR 0090).
fn near_miss(content: &str, old: &str) -> String {
    let first = match old.lines().find(|line| !line.trim().is_empty()) {
        Some(line) => line.trim(),
        None => return String::new(),
    };
    // A short opener (`}`, `foo(`) starts half the file and would be noise.
    if first.chars().count() < 6 {
        return String::new();
    }
    let mut hits: Vec<usize> = Vec::new();
    for (index, line) in content.lines().enumerate() {
        if line.trim_start().starts_with(first) {
            hits.push(index + 1);
            if hits.len() == 4 {
                break;
            }
        }
    }
    if hits.is_empty() {
        return String::new();
    }
    format!(
        "; its first line matches{} — read that range and retry with the text as it is there",
        at_lines(&hits)
    )
}

/// Reads an editable UTF-8 file, refusing a missing path, a non-file, a file
/// over the edit limit and invalid UTF-8. The failure is already enveloped
/// for the tool named by `tool`.
async fn read_editable(ctx: &ToolCtx, tool: &str, resolved: &Path) -> Result<String, ToolResult> {
    let metadata = match tokio::fs::metadata(resolved).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolResult::failure(
                ctx.call_id,
                tool,
                ToolError::not_found(format!("`{}` does not exist", resolved.display())),
            ))
        }
        Err(error) => return Err(ToolResult::failure(ctx.call_id, tool, io_error(&error))),
    };
    if !metadata.is_file() {
        return Err(ToolResult::failure(
            ctx.call_id,
            tool,
            ToolError::invalid_arguments(format!("`{}` is not a regular file", resolved.display())),
        ));
    }
    if metadata.len() > MAX_READ_FILE_BYTES {
        return Err(ToolResult::failure(
            ctx.call_id,
            tool,
            ToolError::invalid_arguments(format!(
                "`{}` is larger than the edit limit",
                resolved.display()
            )),
        ));
    }
    match tokio::fs::read_to_string(resolved).await {
        Ok(content) => Ok(content),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(ToolResult::failure(
            ctx.call_id,
            tool,
            ToolError::invalid_arguments(format!("`{}` is not UTF-8 text", resolved.display())),
        )),
        Err(error) => Err(ToolResult::failure(ctx.call_id, tool, io_error(&error))),
    }
}

/// Converts every line ending in `text` to `eol`'s style.
fn with_line_ending(text: &str, eol: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    if eol == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    }
}

/// Applies several exact replacements to one file atomically.
///
/// Every replacement is validated against the evolving text in memory; a
/// missing or ambiguous snippet fails the whole call without writing. The
/// previous version is backed up once.
pub struct MultiEditTool {
    trash: Arc<dyn TrashStore>,
    ledger: Option<ReadLedger>,
}

impl MultiEditTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self {
            trash,
            ledger: None,
        }
    }

    /// Requires a current read of the file before the edit (ADR 0022).
    pub fn with_ledger(mut self, ledger: ReadLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }
}

#[async_trait]
impl Tool for MultiEditTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "multi_edit".to_owned(),
            description: "Apply several exact replacements to one UTF-8 file atomically. `old` \
                          and `new` are parallel lists; every edit is validated before the single \
                          write. The result names the line every replacement landed on."
                .to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "old".to_owned(),
                    kind: ParamKind::StringList,
                    required: true,
                },
                ParamSpec {
                    name: "new".to_owned(),
                    kind: ParamKind::StringList,
                    required: true,
                },
                ParamSpec {
                    name: "replace_all".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "multi_edit".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    /// Every replacement in this call is applied to one file before the write,
    /// so the card shows the hunks in the order they will land.
    fn change_preview(&self, args: &ToolArgs, path: &Path) -> Option<String> {
        let olds = match args.get("old") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            _ => return None,
        };
        let news = match args.get("new") {
            Some(ArgValue::StringList(values)) => values,
            _ => return None,
        };
        let replace_all = matches!(args.get("replace_all"), Some(ArgValue::Boolean(true)));
        let content = read_for_preview(path)?;
        Some(replacements_preview(&content, olds, news, replace_all))
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "multi_edit", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "multi_edit", error),
        };
        let olds = match args.get("old") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "multi_edit",
                    ToolError::invalid_arguments("argument `old` must be a non-empty string list"),
                )
            }
            None => {
                return ToolResult::failure(
                    ctx.call_id,
                    "multi_edit",
                    ToolError::invalid_arguments("argument `old` is required"),
                )
            }
        };
        let news = match args.get("new") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "multi_edit",
                    ToolError::invalid_arguments("argument `new` must be a non-empty string list"),
                )
            }
            None => {
                return ToolResult::failure(
                    ctx.call_id,
                    "multi_edit",
                    ToolError::invalid_arguments("argument `new` is required"),
                )
            }
        };
        if olds.len() != news.len() {
            return ToolResult::failure(
                ctx.call_id,
                "multi_edit",
                ToolError::invalid_arguments(format!(
                    "`old` and `new` must have the same length ({} vs {})",
                    olds.len(),
                    news.len()
                )),
            );
        }
        let replace_all = match args.get("replace_all") {
            None => false,
            Some(ArgValue::Boolean(value)) => *value,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "multi_edit",
                    ToolError::invalid_arguments("argument `replace_all` must be boolean"),
                )
            }
        };

        let resolved = resolve_path(&ctx.workspace_root, Path::new(path));
        let content = match read_editable(ctx, "multi_edit", &resolved).await {
            Ok(content) => content,
            Err(result) => return result,
        };
        if let Some(ledger) = &self.ledger {
            if let Err(reason) = ledger.check(&resolved, content.as_bytes()) {
                return ToolResult::failure(
                    ctx.call_id,
                    "multi_edit",
                    ToolError::new(
                        ErrorCode::InvalidArguments,
                        format!("{}: {reason}", resolved.display()),
                        true,
                    ),
                );
            }
        }

        let mut edited = content;
        let mut replaced = 0usize;
        let mut normalized = false;
        let mut lines: Vec<usize> = Vec::new();
        for (index, (old, new)) in olds.iter().zip(news.iter()).enumerate() {
            let position = index + 1;
            match apply_edit(&edited, old, new, replace_all) {
                Ok(applied) => {
                    edited = applied.text;
                    replaced = replaced.saturating_add(applied.replacements);
                    normalized |= applied.normalized;
                    lines.extend(applied.lines);
                }
                Err(EditError::Empty) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "multi_edit",
                        ToolError::invalid_arguments(format!(
                            "edit {position}: `old` must not be empty"
                        )),
                    )
                }
                Err(EditError::Unchanged) => continue,
                Err(EditError::Missing) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "multi_edit",
                        ToolError::not_found(format!(
                            "edit {position}: snippet not found in `{}`{}",
                            resolved.display(),
                            near_miss(&edited, old)
                        )),
                    )
                }
                Err(EditError::Ambiguous(count)) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "multi_edit",
                        ToolError::invalid_arguments(format!(
                            "edit {position}: snippet occurs {count} times in `{}`; pass \
                             replace_all or a longer snippet",
                            resolved.display()
                        )),
                    )
                }
            }
        }

        if replaced == 0 {
            return ToolResult::success(
                ctx.call_id,
                "multi_edit",
                format!(
                    "{} already contains every target text; nothing was written",
                    resolved.display()
                ),
            );
        }

        let entry = match self.trash.backup(&resolved).await {
            Ok(entry) => entry,
            Err(error) => return ToolResult::failure(ctx.call_id, "multi_edit", error),
        };
        match tokio::fs::write(&resolved, &edited).await {
            Ok(()) => {
                if let Some(ledger) = &self.ledger {
                    ledger.record_edit(&resolved, edited.as_bytes());
                }
                let note = if normalized {
                    " (line endings normalized)"
                } else {
                    ""
                };
                ToolResult::success(
                    ctx.call_id,
                    "multi_edit",
                    format!(
                        "edited {}: {replaced} replacement(s) across {} edit(s){}{note} \
                         (previous version in trash as {})",
                        resolved.display(),
                        olds.len(),
                        at_lines(&lines),
                        entry.id
                    ),
                )
            }
            Err(error) => ToolResult::failure(ctx.call_id, "multi_edit", io_error(&error)),
        }
    }
}

/// Applies exact replacements across several files after validating every
/// edit. No file is written until every replacement matches.
pub struct ApplyEditsTool {
    trash: Arc<dyn TrashStore>,
    ledger: Option<ReadLedger>,
}

impl ApplyEditsTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self {
            trash,
            ledger: None,
        }
    }

    /// Requires a current read of every file before the edit (ADR 0028).
    pub fn with_ledger(mut self, ledger: ReadLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }
}

#[async_trait]
impl Tool for ApplyEditsTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "apply_edits".to_owned(),
            description: "Apply exact replacements across one or more files atomically. `paths`, \
                          `old` and `new` are parallel lists; edit i replaces `old[i]` with \
                          `new[i]` in `paths[i]`. Every edit is validated before any file is \
                          written. The result names the file and line every replacement landed on."
                .to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![
                ParamSpec {
                    name: "paths".to_owned(),
                    kind: ParamKind::StringList,
                    required: true,
                },
                ParamSpec {
                    name: "old".to_owned(),
                    kind: ParamKind::StringList,
                    required: true,
                },
                ParamSpec {
                    name: "new".to_owned(),
                    kind: ParamKind::StringList,
                    required: true,
                },
                ParamSpec {
                    name: "replace_all".to_owned(),
                    kind: ParamKind::Boolean,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let paths = match args.get("paths") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            _ => {
                return Err(ToolError::invalid_arguments(
                    "argument `paths` must be a non-empty string list",
                ))
            }
        };
        let mut unique: Vec<&String> = Vec::new();
        for path in paths {
            if !unique.contains(&path) {
                unique.push(path);
            }
        }
        Ok(unique
            .into_iter()
            .map(|path| PermissionRequest {
                tool: "apply_edits".to_owned(),
                access: AccessKind::Write,
                path: Some(PathBuf::from(path)),
                detail: None,
            })
            .collect())
    }

    /// One request per file, so each card shows only the hunks that land in
    /// the file it names.
    fn change_preview(&self, args: &ToolArgs, path: &Path) -> Option<String> {
        let paths = match args.get("paths") {
            Some(ArgValue::StringList(values)) => values,
            _ => return None,
        };
        let olds = match args.get("old") {
            Some(ArgValue::StringList(values)) => values,
            _ => return None,
        };
        let news = match args.get("new") {
            Some(ArgValue::StringList(values)) => values,
            _ => return None,
        };
        let replace_all = matches!(args.get("replace_all"), Some(ArgValue::Boolean(true)));
        // The request path has been resolved and confined already; the
        // argument is whatever the model wrote, so compare by components.
        let (mut mine_olds, mut mine_news) = (Vec::new(), Vec::new());
        for (index, candidate) in paths.iter().enumerate() {
            if !path.ends_with(Path::new(candidate)) {
                continue;
            }
            let Some(old) = olds.get(index) else { continue };
            mine_olds.push(old.clone());
            mine_news.push(news.get(index).cloned().unwrap_or_default());
        }
        if mine_olds.is_empty() {
            return None;
        }
        let content = read_for_preview(path)?;
        Some(replacements_preview(
            &content,
            &mine_olds,
            &mine_news,
            replace_all,
        ))
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "apply_edits", ToolError::cancelled());
        }
        let paths = match args.get("paths") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            _ => {
                return ToolResult::failure(
                    ctx.call_id,
                    "apply_edits",
                    ToolError::invalid_arguments(
                        "argument `paths` must be a non-empty string list",
                    ),
                )
            }
        };
        let olds = match args.get("old") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            _ => {
                return ToolResult::failure(
                    ctx.call_id,
                    "apply_edits",
                    ToolError::invalid_arguments("argument `old` must be a non-empty string list"),
                )
            }
        };
        let news = match args.get("new") {
            Some(ArgValue::StringList(values)) if !values.is_empty() => values,
            _ => {
                return ToolResult::failure(
                    ctx.call_id,
                    "apply_edits",
                    ToolError::invalid_arguments("argument `new` must be a non-empty string list"),
                )
            }
        };
        if paths.len() != olds.len() || paths.len() != news.len() {
            return ToolResult::failure(
                ctx.call_id,
                "apply_edits",
                ToolError::invalid_arguments(format!(
                    "`paths`, `old` and `new` must have the same length ({} vs {} vs {})",
                    paths.len(),
                    olds.len(),
                    news.len()
                )),
            );
        }
        let replace_all = match args.get("replace_all") {
            None => false,
            Some(ArgValue::Boolean(value)) => *value,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "apply_edits",
                    ToolError::invalid_arguments("argument `replace_all` must be boolean"),
                )
            }
        };

        let resolved: Vec<PathBuf> = paths
            .iter()
            .map(|path| resolve_path(&ctx.workspace_root, Path::new(path)))
            .collect();
        let mut originals: BTreeMap<PathBuf, String> = BTreeMap::new();
        for path in &resolved {
            if originals.contains_key(path) {
                continue;
            }
            let content = match read_editable(ctx, "apply_edits", path).await {
                Ok(content) => content,
                Err(result) => return result,
            };
            if let Some(ledger) = &self.ledger {
                if let Err(reason) = ledger.check(path, content.as_bytes()) {
                    return ToolResult::failure(
                        ctx.call_id,
                        "apply_edits",
                        ToolError::new(
                            ErrorCode::InvalidArguments,
                            format!("{}: {reason}", path.display()),
                            true,
                        ),
                    );
                }
            }
            originals.insert(path.clone(), content);
        }

        let mut edited = originals.clone();
        let mut replaced = 0usize;
        let mut normalized = false;
        let mut landed: Vec<String> = Vec::new();
        for index in 0..resolved.len() {
            let path = &resolved[index];
            let content = edited.get_mut(path).expect("the file was read");
            match apply_edit(content, &olds[index], &news[index], replace_all) {
                Ok(applied) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    *content = applied.text;
                    replaced = replaced.saturating_add(applied.replacements);
                    normalized |= applied.normalized;
                    landed.extend(applied.lines.iter().map(|line| format!("{name}:{line}")));
                }
                Err(EditError::Empty) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "apply_edits",
                        ToolError::invalid_arguments(format!(
                            "edit {}: `old` must not be empty",
                            index + 1
                        )),
                    )
                }
                Err(EditError::Unchanged) => continue,
                Err(EditError::Missing) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "apply_edits",
                        ToolError::not_found(format!(
                            "edit {}: snippet not found in `{}`{}",
                            index + 1,
                            path.display(),
                            near_miss(content, &olds[index])
                        )),
                    )
                }
                Err(EditError::Ambiguous(count)) => {
                    return ToolResult::failure(
                        ctx.call_id,
                        "apply_edits",
                        ToolError::invalid_arguments(format!(
                            "edit {}: snippet occurs {count} times in `{}`; pass replace_all or a \
                             longer snippet",
                            index + 1,
                            path.display()
                        )),
                    )
                }
            }
        }

        let changed: Vec<PathBuf> = edited
            .iter()
            .filter(|(path, content)| originals.get(*path) != Some(*content))
            .map(|(path, _)| path.clone())
            .collect();
        let mut written: Vec<(PathBuf, TrashEntry)> = Vec::new();
        for path in &changed {
            let content = edited.get(path).expect("the file was edited");
            let entry = match self.trash.backup(path).await {
                Ok(entry) => entry,
                Err(error) => return ToolResult::failure(ctx.call_id, "apply_edits", error),
            };
            match tokio::fs::write(path, content).await {
                Ok(()) => {
                    if let Some(ledger) = &self.ledger {
                        ledger.record_edit(path, content.as_bytes());
                    }
                    written.push((path.clone(), entry));
                }
                Err(error) => {
                    for (path, entry) in written.iter().rev() {
                        let _ = tokio::fs::copy(&entry.stored, path).await;
                    }
                    return ToolResult::failure(ctx.call_id, "apply_edits", io_error(&error));
                }
            }
        }

        let note = if normalized {
            " (line endings normalized)"
        } else {
            ""
        };
        let at = if landed.is_empty() {
            String::new()
        } else {
            format!(" at {}", joined_names(&landed))
        };
        ToolResult::success(
            ctx.call_id,
            "apply_edits",
            format!(
                "edited {} file(s): {replaced} replacement(s) across {} edit(s){at}{note}",
                changed.len(),
                resolved.len()
            ),
        )
    }
}

/// Lists recoverable versions in the workspace trash, newest first.
pub struct ListTrashTool {
    trash: Arc<dyn TrashStore>,
}

impl ListTrashTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self { trash }
    }
}

#[async_trait]
impl Tool for ListTrashTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_trash".to_owned(),
            description: "List recoverable file versions in the workspace trash, newest first. \
                          Pass the path to restore_file, or the entry id for one version."
                .to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![ParamSpec {
                name: "limit".to_owned(),
                kind: ParamKind::Integer,
                required: false,
            }],
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "list_trash", ToolError::cancelled());
        }
        let limit = match args.get("limit") {
            Some(ArgValue::Integer(value)) => (*value).clamp(1, 100) as usize,
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "list_trash",
                    ToolError::invalid_arguments("argument `limit` must be integer"),
                )
            }
            None => 20,
        };
        match self.trash.list(limit).await {
            Ok(entries) if entries.is_empty() => {
                ToolResult::success(ctx.call_id, "list_trash", "no backups")
            }
            Ok(entries) => {
                let mut text = String::new();
                for entry in entries {
                    text.push_str(&format!("{} {}\n", entry.id, entry.original.display()));
                }
                ToolResult::success(ctx.call_id, "list_trash", text)
            }
            Err(error) => ToolResult::failure(ctx.call_id, "list_trash", error),
        }
    }
}

/// Restores one file version from the trash.
///
/// The current file is backed up before the copy, so a restore is itself
/// reversible. The target path is the one the permission gate approved; a
/// trash entry is only accepted when it was recorded for that same path.
pub struct RestoreFileTool {
    trash: Arc<dyn TrashStore>,
}

impl RestoreFileTool {
    pub fn new(trash: Arc<dyn TrashStore>) -> Self {
        Self { trash }
    }
}

#[async_trait]
impl Tool for RestoreFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "restore_file".to_owned(),
            description: "Restore a file from the workspace trash. Uses the newest backup for \
                          `path`, or the backup with the given `entry` id from list_trash. The \
                          current version is backed up first."
                .to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![
                ParamSpec {
                    name: "path".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "entry".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        let path = args.require_str("path")?;
        Ok(vec![PermissionRequest {
            tool: "restore_file".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from(path)),
            detail: None,
        }])
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "restore_file", ToolError::cancelled());
        }
        let path = match args.require_str("path") {
            Ok(path) => path,
            Err(error) => return ToolResult::failure(ctx.call_id, "restore_file", error),
        };
        let target = resolve_path(&ctx.workspace_root, Path::new(path));
        let entry = match args.get("entry") {
            Some(ArgValue::String(id)) => match self.trash.find(id).await {
                Ok(entry) => entry,
                Err(error) => return ToolResult::failure(ctx.call_id, "restore_file", error),
            },
            Some(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "restore_file",
                    ToolError::invalid_arguments("argument `entry` must be string"),
                )
            }
            // Restore needs the newest backup for this path, not merely one of
            // the newest entries, so do not cap the scan.
            None => match self.trash.list(usize::MAX).await {
                Ok(entries) => match entries
                    .into_iter()
                    .find(|entry| same_path(&entry.original, &target))
                {
                    Some(entry) => entry,
                    None => {
                        return ToolResult::failure(
                            ctx.call_id,
                            "restore_file",
                            ToolError::not_found(format!("no backup for `{path}`")),
                        )
                    }
                },
                Err(error) => return ToolResult::failure(ctx.call_id, "restore_file", error),
            },
        };
        if !same_path(&entry.original, &target) {
            return ToolResult::failure(
                ctx.call_id,
                "restore_file",
                ToolError::invalid_arguments(format!(
                    "trash entry `{}` belongs to `{}`, not `{path}`",
                    entry.id,
                    entry.original.display()
                )),
            );
        }

        let previous = match tokio::fs::metadata(&target).await {
            Ok(metadata) if metadata.is_file() => match self.trash.backup(&target).await {
                Ok(entry) => Some(entry),
                Err(error) => return ToolResult::failure(ctx.call_id, "restore_file", error),
            },
            Ok(_) => {
                return ToolResult::failure(
                    ctx.call_id,
                    "restore_file",
                    ToolError::invalid_arguments(format!(
                        "`{}` is not a regular file",
                        target.display()
                    )),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return ToolResult::failure(ctx.call_id, "restore_file", io_error(&error));
            }
        };

        match tokio::fs::copy(&entry.stored, &target).await {
            Ok(_) => {
                let message = match previous {
                    Some(previous) => format!(
                        "restored {} from backup {} (previous version in trash as {})",
                        target.display(),
                        entry.id,
                        previous.id
                    ),
                    None => format!("restored {} from backup {}", target.display(), entry.id),
                };
                ToolResult::success(ctx.call_id, "restore_file", message)
            }
            Err(error) => ToolResult::failure(ctx.call_id, "restore_file", io_error(&error)),
        }
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn io_error(error: &std::io::Error) -> ToolError {
    match error.kind() {
        std::io::ErrorKind::NotFound => ToolError::not_found(error.to_string()),
        std::io::ErrorKind::PermissionDenied => ToolError::permission_denied(error.to_string()),
        _ => ToolError::io(error.to_string()),
    }
}

/// Kernel-owned task list exposed to the model.
///
/// The tool is the only editing surface. The list itself lives in kernel state
/// and is rendered by the `task_state` context stage, so it cannot drift into
/// a prose file.
pub struct TodoTool {
    todos: Arc<Mutex<TodoList>>,
}

impl TodoTool {
    pub fn new(todos: Arc<Mutex<TodoList>>) -> Self {
        Self { todos }
    }

    fn apply(&self, args: &ToolArgs) -> Result<String, ToolError> {
        let op = args.require_str("op")?;
        let mut todos = self
            .todos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match op {
            "add" => {
                let text = args.require_str("text")?;
                todos.add_model(text).map_err(todo_error)?;
            }
            "update" => {
                let id = require_todo_id(args)?;
                let status = require_todo_status(args)?;
                todos.update_status(id, status).map_err(todo_error)?;
            }
            "remove" => {
                let id = require_todo_id(args)?;
                todos.remove(id).map_err(todo_error)?;
            }
            "close" => {
                let outcome = args.require_str("outcome")?;
                let state = match outcome {
                    "completed" => TodoState::Completed,
                    "failed" => TodoState::Failed,
                    "abandoned" => TodoState::Abandoned,
                    _ => {
                        return Err(ToolError::invalid_arguments(
                            "todo outcome must be completed, failed or abandoned",
                        ));
                    }
                };
                match todos.close(state) {
                    Ok(()) => {}
                    // The model cannot fix what it cannot see: name the items
                    // that still block a completed close.
                    Err(TodoError::NotComplete) => {
                        let open: Vec<String> = todos
                            .items
                            .iter()
                            .filter(|item| item.status != TodoStatus::Completed)
                            .map(|item| format!("#{} {}", item.id, item.text))
                            .collect();
                        return Err(ToolError::invalid_arguments(format!(
                            "not every item is completed: {}",
                            open.join(", ")
                        )));
                    }
                    Err(error) => return Err(todo_error(error)),
                }
            }
            "list" => {}
            other => {
                return Err(ToolError::invalid_arguments(format!(
                    "unknown todo op `{other}`"
                )));
            }
        }
        Ok(todos.render())
    }
}

fn require_todo_id(args: &ToolArgs) -> Result<u32, ToolError> {
    match args.get("id") {
        Some(ArgValue::Integer(value)) if *value >= 0 && *value <= i64::from(u32::MAX) => {
            Ok(*value as u32)
        }
        Some(ArgValue::Integer(_)) => Err(ToolError::invalid_arguments(
            "todo id must be a positive integer",
        )),
        Some(other) => Err(ToolError::invalid_arguments(format!(
            "argument `id` must be integer, got {}",
            other.kind().as_str()
        ))),
        None => Err(ToolError::invalid_arguments(
            "missing required argument `id`",
        )),
    }
}

fn require_todo_status(args: &ToolArgs) -> Result<TodoStatus, ToolError> {
    let value = args.require_str("status")?;
    TodoStatus::parse(value).ok_or_else(|| {
        ToolError::invalid_arguments(
            "todo status must be pending, in_progress, completed or failed",
        )
    })
}

fn todo_error(error: TodoError) -> ToolError {
    ToolError::invalid_arguments(error.to_string())
}

#[async_trait]
impl Tool for TodoTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "todo".to_owned(),
            description: "Read or update the session task list. Ops: list; add with text; \
                          update with id and status (pending, in_progress, completed, \
                          failed); remove with id; close with outcome (completed, failed, \
                          abandoned)."
                .to_owned(),
            risk: RiskLevel::ReadOnly,
            params: vec![
                ParamSpec {
                    name: "op".to_owned(),
                    kind: ParamKind::String,
                    required: true,
                },
                ParamSpec {
                    name: "id".to_owned(),
                    kind: ParamKind::Integer,
                    required: false,
                },
                ParamSpec {
                    name: "status".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "text".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
                ParamSpec {
                    name: "outcome".to_owned(),
                    kind: ParamKind::String,
                    required: false,
                },
            ],
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::failure(ctx.call_id, "todo", ToolError::cancelled());
        }
        match self.apply(&args) {
            Ok(content) => ToolResult::success(ctx.call_id, "todo", content),
            Err(error) => ToolResult::failure(ctx.call_id, "todo", error),
        }
    }
}

#[cfg(test)]
mod todo_tool_tests {
    use super::*;
    use keel_core::{CancelToken, ToolCallId, TurnId};

    fn ctx() -> ToolCtx {
        ToolCtx {
            turn_id: TurnId::new(1),
            call_id: ToolCallId::new(1),
            workspace_root: PathBuf::from("."),
            cancel: CancelToken::new(),
        }
    }

    fn content(result: &ToolResult) -> &str {
        match &result.outcome {
            keel_core::ToolOutcome::Success { content } => content,
            keel_core::ToolOutcome::Failure { error } => panic!("tool failed: {error}"),
        }
    }

    #[tokio::test]
    async fn update_moves_a_host_task_and_add_is_locked() {
        let todos = Arc::new(Mutex::new(TodoList::new()));
        let id = todos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .add_host("chapter 1")
            .unwrap();
        todos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .lock();
        let tool = TodoTool::new(todos);

        let mut update = ToolArgs::new();
        update.insert("op", ArgValue::String("update".to_owned()));
        update.insert("id", ArgValue::Integer(id as i64));
        update.insert("status", ArgValue::String("in_progress".to_owned()));
        let result = tool.call(update, &ctx()).await;
        assert!(content(&result).contains("#1 [>] chapter 1"));

        let mut add = ToolArgs::new();
        add.insert("op", ArgValue::String("add".to_owned()));
        add.insert("text", ArgValue::String("gap task".to_owned()));
        let result = tool.call(add, &ctx()).await;
        assert!(result.error().is_some());
    }

    #[tokio::test]
    async fn completing_the_last_item_closes_the_list() {
        let todos = Arc::new(Mutex::new(TodoList::new()));
        let id = todos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .add_host("chapter 1")
            .unwrap();
        let tool = TodoTool::new(todos);

        let mut update = ToolArgs::new();
        update.insert("op", ArgValue::String("update".to_owned()));
        update.insert("id", ArgValue::Integer(id as i64));
        update.insert("status", ArgValue::String("completed".to_owned()));
        let result = tool.call(update.clone(), &ctx()).await;
        assert!(content(&result).contains("[tasks] completed: 1/1"));

        // The list closed itself, so a further update is accepted (and closes
        // it again); only an explicit close is terminal.
        let result = tool.call(update, &ctx()).await;
        assert!(
            result.error().is_none(),
            "an inferred close accepts an update"
        );
        assert!(content(&result).contains("[tasks] completed: 1/1"));
    }

    #[tokio::test]
    async fn adding_after_the_list_closed_itself_reopens_it() {
        let todos = Arc::new(Mutex::new(TodoList::new()));
        let id = todos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .add_host("chapter 1")
            .unwrap();
        let tool = TodoTool::new(todos);

        let mut update = ToolArgs::new();
        update.insert("op", ArgValue::String("update".to_owned()));
        update.insert("id", ArgValue::Integer(id as i64));
        update.insert("status", ArgValue::String("completed".to_owned()));
        let _ = tool.call(update, &ctx()).await;

        let mut add = ToolArgs::new();
        add.insert("op", ArgValue::String("add".to_owned()));
        add.insert("text", ArgValue::String("deliver".to_owned()));
        let result = tool.call(add, &ctx()).await;
        assert!(
            result.error().is_none(),
            "the inferred close is not terminal"
        );
        assert!(content(&result).contains("deliver"));
    }

    #[tokio::test]
    async fn close_succeeds_when_the_list_closed_itself() {
        let todos = Arc::new(Mutex::new(TodoList::new()));
        let id = todos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .add_host("chapter 1")
            .unwrap();
        let tool = TodoTool::new(todos);

        let mut update = ToolArgs::new();
        update.insert("op", ArgValue::String("update".to_owned()));
        update.insert("id", ArgValue::Integer(id as i64));
        update.insert("status", ArgValue::String("completed".to_owned()));
        let _ = tool.call(update, &ctx()).await;

        let mut close = ToolArgs::new();
        close.insert("op", ArgValue::String("close".to_owned()));
        close.insert("outcome", ArgValue::String("completed".to_owned()));
        let result = tool.call(close, &ctx()).await;
        assert!(content(&result).contains("[tasks] completed: 1/1"));
    }

    #[tokio::test]
    async fn close_names_the_items_that_are_not_done() {
        let todos = Arc::new(Mutex::new(TodoList::new()));
        {
            let mut list = todos
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            list.add_model("one").unwrap();
            list.add_model("two").unwrap();
        }
        let tool = TodoTool::new(todos);

        let mut close = ToolArgs::new();
        close.insert("op", ArgValue::String("close".to_owned()));
        close.insert("outcome", ArgValue::String("completed".to_owned()));
        let result = tool.call(close, &ctx()).await;
        let error = result.error().expect("close is rejected");
        assert!(error.message.contains("#1 one"), "{}", error.message);
        assert!(error.message.contains("#2 two"), "{}", error.message);
    }
}

#[cfg(test)]
mod file_tool_tests {
    use super::*;
    use keel_core::{CancelToken, ToolCallId, TurnId};

    fn ctx(root: &Path) -> ToolCtx {
        ToolCtx {
            turn_id: TurnId::new(1),
            call_id: ToolCallId::new(1),
            workspace_root: root.to_path_buf(),
            cancel: CancelToken::new(),
        }
    }

    fn args(pairs: &[(&str, &str)]) -> ToolArgs {
        let mut args = ToolArgs::new();
        for (key, value) in pairs {
            args.insert(*key, ArgValue::String((*value).to_owned()));
        }
        args
    }

    fn content(result: &ToolResult) -> &str {
        match &result.outcome {
            keel_core::ToolOutcome::Success { content } => content,
            keel_core::ToolOutcome::Failure { error } => panic!("tool failed: {error}"),
        }
    }

    fn trash(root: &Path) -> Arc<dyn TrashStore> {
        Arc::new(crate::trash::LocalTrashStore::new(root.to_path_buf()))
    }

    #[tokio::test]
    async fn make_dir_is_idempotent_and_refuses_files() {
        let dir = tempfile::tempdir().unwrap();
        let tool = MakeDirTool::new();

        let result = tool.call(args(&[("path", "a/b")]), &ctx(dir.path())).await;
        assert!(content(&result).contains("created"));
        assert!(dir.path().join("a/b").is_dir());

        let result = tool.call(args(&[("path", "a/b")]), &ctx(dir.path())).await;
        assert!(content(&result).contains("already exists"));

        std::fs::write(dir.path().join("file"), "x").unwrap();
        let result = tool.call(args(&[("path", "file")]), &ctx(dir.path())).await;
        assert!(result.error().is_some());
    }

    #[tokio::test]
    async fn delete_file_moves_the_file_into_the_trash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("junk.txt"), "junk").unwrap();
        let trash = trash(dir.path());
        let tool = DeleteFileTool::new(trash.clone());

        let result = tool
            .call(args(&[("path", "junk.txt")]), &ctx(dir.path()))
            .await;

        assert!(content(&result).contains("trash entry"));
        assert!(!dir.path().join("junk.txt").exists());
        let entries = trash.list(10).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].original.ends_with("junk.txt"));
        assert!(entries[0].stored.is_file());
        assert_eq!(std::fs::read_to_string(&entries[0].stored).unwrap(), "junk");
    }

    #[tokio::test]
    async fn delete_file_refuses_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        let tool = DeleteFileTool::new(trash(dir.path()));

        let result = tool
            .call(args(&[("path", "nested")]), &ctx(dir.path()))
            .await;

        assert!(result.error().is_some());
        assert!(dir.path().join("nested").is_dir());
    }

    #[tokio::test]
    async fn move_file_backs_up_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("new.txt"), "new").unwrap();
        std::fs::write(dir.path().join("old.txt"), "old").unwrap();
        let tool = MoveFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[("from", "new.txt"), ("to", "old.txt")]),
                &ctx(dir.path()),
            )
            .await;

        assert!(content(&result).contains("moved"));
        assert!(!dir.path().join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("old.txt")).unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn move_file_creates_the_destination_parent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let tool = MoveFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[("from", "a.txt"), ("to", "nested/a.txt")]),
                &ctx(dir.path()),
            )
            .await;

        assert!(content(&result).contains("moved"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("nested/a.txt")).unwrap(),
            "a"
        );
    }

    #[tokio::test]
    async fn move_file_reports_a_missing_source() {
        let dir = tempfile::tempdir().unwrap();
        let tool = MoveFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[("from", "missing.txt"), ("to", "b.txt")]),
                &ctx(dir.path()),
            )
            .await;

        assert_eq!(
            result.error().map(|error| error.code),
            Some(keel_core::ErrorCode::NotFound)
        );
    }

    #[tokio::test]
    async fn edit_file_replaces_one_snippet_and_backs_it_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "let x = 1;\nlet y = 2;\n").unwrap();
        let trash = trash(dir.path());
        let tool = EditFileTool::new(trash.clone());

        let result = tool
            .call(
                args(&[
                    ("path", "lib.rs"),
                    ("old", "let x = 1;"),
                    ("new", "let x = 3;"),
                ]),
                &ctx(dir.path()),
            )
            .await;

        assert!(content(&result).contains("1 replacement"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "let x = 3;\nlet y = 2;\n"
        );
        let entries = trash.list(10).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&entries[0].stored).unwrap(),
            "let x = 1;\nlet y = 2;\n"
        );
    }

    #[tokio::test]
    async fn edit_file_refuses_ambiguous_matches_unless_replace_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "x\nx\n").unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[("path", "notes.txt"), ("old", "x"), ("new", "y")]),
                &ctx(dir.path()),
            )
            .await;
        assert!(result.error().is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x\nx\n");

        let mut replace_all = args(&[("path", "notes.txt"), ("old", "x"), ("new", "y")]);
        replace_all.insert("replace_all", ArgValue::Boolean(true));
        let result = tool.call(replace_all, &ctx(dir.path())).await;

        assert!(content(&result).contains("2 replacement"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y\ny\n");
    }

    #[tokio::test]
    async fn edit_file_refuses_missing_files_and_empty_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let missing = tool
            .call(
                args(&[("path", "missing.txt"), ("old", "a"), ("new", "b")]),
                &ctx(dir.path()),
            )
            .await;
        assert_eq!(
            missing.error().map(|error| error.code),
            Some(keel_core::ErrorCode::NotFound)
        );

        std::fs::write(dir.path().join("file.txt"), "abc").unwrap();
        let empty = tool
            .call(
                args(&[("path", "file.txt"), ("old", ""), ("new", "x")]),
                &ctx(dir.path()),
            )
            .await;
        assert!(empty.error().is_some());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("file.txt")).unwrap(),
            "abc"
        );
    }

    #[tokio::test]
    async fn write_file_requires_a_read_of_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "old").unwrap();
        let tool = WriteFileTool::new(trash(dir.path())).with_ledger(ReadLedger::new());

        let refused = tool
            .call(
                args(&[("path", "notes.txt"), ("content", "new")]),
                &ctx(dir.path()),
            )
            .await;
        assert_eq!(
            refused.error().map(|error| error.code),
            Some(keel_core::ErrorCode::InvalidArguments)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");

        let created = tool
            .call(
                args(&[("path", "fresh.txt"), ("content", "new")]),
                &ctx(dir.path()),
            )
            .await;
        assert!(content(&created).contains("wrote"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("fresh.txt")).unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn write_file_keeps_a_crlf_file_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\r\ntwo\r\n").unwrap();
        let tool = WriteFileTool::new(trash(dir.path()));

        let written = tool
            .call(
                args(&[("path", "notes.txt"), ("content", "one\ntwo\nthree\n")]),
                &ctx(dir.path()),
            )
            .await;
        assert!(content(&written).contains("wrote"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\r\ntwo\r\nthree\r\n"
        );
    }

    #[tokio::test]
    async fn write_file_leaves_an_lf_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let tool = WriteFileTool::new(trash(dir.path()));

        tool.call(
            args(&[("path", "notes.txt"), ("content", "one\ntwo\nthree\n")]),
            &ctx(dir.path()),
        )
        .await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn a_read_allows_a_write_and_a_stale_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "old").unwrap();
        let ledger = ReadLedger::new();
        let reader = ReadFileTool::new().with_ledger(ledger.clone());
        reader
            .call(args(&[("path", "notes.txt")]), &ctx(dir.path()))
            .await;
        let writer = WriteFileTool::new(trash(dir.path())).with_ledger(ledger);

        let written = writer
            .call(
                args(&[("path", "notes.txt"), ("content", "new")]),
                &ctx(dir.path()),
            )
            .await;
        assert!(content(&written).contains("wrote"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");

        std::fs::write(&path, "external").unwrap();
        let stale = writer
            .call(
                args(&[("path", "notes.txt"), ("content", "again")]),
                &ctx(dir.path()),
            )
            .await;
        assert_eq!(
            stale.error().map(|error| error.code),
            Some(keel_core::ErrorCode::InvalidArguments)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
    }

    #[tokio::test]
    async fn a_ranged_read_cannot_overwrite_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let ledger = ReadLedger::new();
        let reader = ReadFileTool::new().with_ledger(ledger.clone());
        let mut read_args = args(&[("path", "notes.txt")]);
        read_args.insert("offset", ArgValue::Integer(1));
        read_args.insert("limit", ArgValue::Integer(1));
        reader.call(read_args, &ctx(dir.path())).await;
        let writer = WriteFileTool::new(trash(dir.path())).with_ledger(ledger);

        let refused = writer
            .call(
                args(&[("path", "notes.txt"), ("content", "new")]),
                &ctx(dir.path()),
            )
            .await;

        let error = refused.error().expect("a refusal");
        assert_eq!(error.code, keel_core::ErrorCode::InvalidArguments);
        assert!(error.message.contains("whole file"), "{}", error.message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn edit_file_requires_a_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "abc").unwrap();
        let tool = EditFileTool::new(trash(dir.path())).with_ledger(ReadLedger::new());

        let refused = tool
            .call(
                args(&[("path", "notes.txt"), ("old", "a"), ("new", "z")]),
                &ctx(dir.path()),
            )
            .await;

        assert_eq!(
            refused.error().map(|error| error.code),
            Some(keel_core::ErrorCode::InvalidArguments)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "abc"
        );
    }

    #[tokio::test]
    async fn edit_file_matches_after_normalizing_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.txt");
        std::fs::write(&path, "one\r\ntwo\r\nthree\r\n").unwrap();
        let ledger = ReadLedger::new();
        let reader = ReadFileTool::new().with_ledger(ledger.clone());
        reader
            .call(args(&[("path", "crlf.txt")]), &ctx(dir.path()))
            .await;
        let tool = EditFileTool::new(trash(dir.path())).with_ledger(ledger);

        let result = tool
            .call(
                args(&[
                    ("path", "crlf.txt"),
                    ("old", "two\nthree"),
                    ("new", "TWO\nTHREE"),
                ]),
                &ctx(dir.path()),
            )
            .await;

        let text = content(&result);
        assert!(text.contains("line endings normalized"), "{text}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\r\nTWO\r\nTHREE\r\n"
        );
    }

    #[tokio::test]
    async fn edit_file_keeps_lf_for_a_crlf_snippet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lf.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let ledger = ReadLedger::new();
        let reader = ReadFileTool::new().with_ledger(ledger.clone());
        reader
            .call(args(&[("path", "lf.txt")]), &ctx(dir.path()))
            .await;
        let tool = EditFileTool::new(trash(dir.path())).with_ledger(ledger);

        let result = tool
            .call(
                args(&[("path", "lf.txt"), ("old", "two\r\n"), ("new", "TWO\r\n")]),
                &ctx(dir.path()),
            )
            .await;

        assert!(content(&result).contains("line endings normalized"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\nTWO\n");
    }

    #[tokio::test]
    async fn glob_matches_paths_and_skips_build_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("src/nested/lib.rs"), "pub fn f() {}\n").unwrap();
        std::fs::write(dir.path().join("target/generated.rs"), "generated\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "# demo\n").unwrap();
        let tool = GlobTool::new();

        let nested = tool
            .call(args(&[("pattern", "**/*.rs")]), &ctx(dir.path()))
            .await;
        let text = content(&nested);
        assert!(text.contains("src/main.rs"), "{text}");
        assert!(text.contains("src/nested/lib.rs"), "{text}");
        assert!(!text.contains("target/generated.rs"), "{text}");

        let direct = tool
            .call(args(&[("pattern", "src/*.rs")]), &ctx(dir.path()))
            .await;
        let text = content(&direct);
        assert!(text.contains("src/main.rs"), "{text}");
        assert!(!text.contains("src/nested/lib.rs"), "{text}");

        let by_name = tool
            .call(args(&[("pattern", "*.md")]), &ctx(dir.path()))
            .await;
        assert!(content(&by_name).contains("README.md"));
    }

    #[tokio::test]
    async fn an_edit_that_reached_its_target_already_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let store = trash(dir.path());
        let tool = EditFileTool::new(store.clone());

        let result = tool
            .call(
                args(&[("path", "notes.txt"), ("old", "two"), ("new", "two")]),
                &ctx(dir.path()),
            )
            .await;

        assert!(
            content(&result).contains("already contains the target text"),
            "{}",
            content(&result)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        assert!(
            store.list(10).await.unwrap().is_empty(),
            "a no-op edit takes no backup"
        );
    }

    #[tokio::test]
    async fn an_edit_of_a_snippet_that_is_absent_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[("path", "notes.txt"), ("old", "three"), ("new", "THREE")]),
                &ctx(dir.path()),
            )
            .await;

        let error = result.error().expect("a missing snippet is a failure");
        assert_eq!(error.code, keel_core::ErrorCode::NotFound);
        assert!(
            error.message.contains("snippet not found"),
            "{}",
            error.message
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    /// Drydock's `src/render.ts` held two layers in one 2,800-line file: the
    /// personal page (`HOME`) and the Keel product page (`PRODUCT`). The user
    /// asked for a change to one and got it in the other, twice (turns 42 and
    /// 57), and the result said only "1 replacement(s)" both times.
    ///
    /// The two snippets here are unique but alike, so the only thing that tells
    /// the layers apart is the line the replacement landed on.
    #[tokio::test]
    async fn an_edit_says_which_line_it_landed_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("render.ts");
        std::fs::write(
            &path,
            "const HOME = `\n  .kzhero{opacity:.9}\n  .kzline{color:#eee}\n`\n\n\
             const PRODUCT = `\n  .kzhero{opacity:.9}\n  .kzline{color:#fff}\n`\n",
        )
        .unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let personal = tool
            .call(
                args(&[
                    ("path", "render.ts"),
                    ("old", "  .kzhero{opacity:.9}\n  .kzline{color:#eee}"),
                    ("new", "  .kzhero{opacity:.5}\n  .kzline{color:#eee}"),
                ]),
                &ctx(dir.path()),
            )
            .await;
        assert!(
            content(&personal).contains("at line 2"),
            "{}",
            content(&personal)
        );

        let product = tool
            .call(
                args(&[
                    ("path", "render.ts"),
                    ("old", "  .kzhero{opacity:.9}\n  .kzline{color:#fff}"),
                    ("new", "  .kzhero{opacity:.3}\n  .kzline{color:#fff}"),
                ]),
                &ctx(dir.path()),
            )
            .await;
        assert!(
            content(&product).contains("at line 7"),
            "{}",
            content(&product)
        );

        // The two results differ only by that number, and the file shows the
        // two changes stayed in their own layers.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "const HOME = `\n  .kzhero{opacity:.5}\n  .kzline{color:#eee}\n`\n\n\
             const PRODUCT = `\n  .kzhero{opacity:.3}\n  .kzline{color:#fff}\n`\n"
        );
    }

    #[tokio::test]
    async fn replace_all_names_every_line_it_touched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "a\nx\nx\nx\n").unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let mut call = args(&[("path", "notes.txt"), ("old", "x"), ("new", "y")]);
        call.insert("replace_all", ArgValue::Boolean(true));
        let result = tool.call(call, &ctx(dir.path())).await;

        assert!(
            content(&result).contains("3 replacement(s) at lines 2, 3, 4"),
            "{}",
            content(&result)
        );
    }

    /// The snippet stops matching because the file moved under it. Naming the
    /// line its first line still starts is what stops the model from shortening
    /// the snippet until it matches somewhere else.
    #[tokio::test]
    async fn a_missing_snippet_names_the_line_its_first_line_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "const a = 1\n\nconst b = 3\nconst c = 4\n").unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[
                    ("path", "notes.txt"),
                    ("old", "const b = 3\nconst c = 5"),
                    ("new", "const b = 5"),
                ]),
                &ctx(dir.path()),
            )
            .await;

        let error = result.error().expect("a missing snippet is a failure");
        assert_eq!(error.code, keel_core::ErrorCode::NotFound);
        assert!(
            error.message.contains("snippet not found")
                && error.message.contains("its first line matches at line 3"),
            "{}",
            error.message
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "const a = 1\n\nconst b = 3\nconst c = 4\n"
        );
    }

    #[tokio::test]
    async fn a_short_opener_earns_no_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "{\n}\n}\n  x\n").unwrap();
        let tool = EditFileTool::new(trash(dir.path()));

        let result = tool
            .call(
                args(&[("path", "notes.txt"), ("old", "}\n  y"), ("new", "ok")]),
                &ctx(dir.path()),
            )
            .await;

        let error = result.error().expect("a missing snippet is a failure");
        assert!(
            !error.message.contains("its first line matches"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn multi_edit_names_the_line_of_every_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let tool = MultiEditTool::new(trash(dir.path()));

        let result = tool
            .call(
                list_args("notes.txt", &["one", "three"], &["ONE", "THREE"]),
                &ctx(dir.path()),
            )
            .await;

        assert!(
            content(&result).contains("2 replacement(s) across 2 edit(s) at lines 1, 3"),
            "{}",
            content(&result)
        );
    }

    #[tokio::test]
    async fn multi_edit_skips_an_edit_that_is_already_reached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let ledger = ReadLedger::new();
        let reader = ReadFileTool::new().with_ledger(ledger.clone());
        reader
            .call(args(&[("path", "notes.txt")]), &ctx(dir.path()))
            .await;
        let store = trash(dir.path());
        let tool = MultiEditTool::new(store.clone()).with_ledger(ledger);

        let mixed = tool
            .call(
                list_args("notes.txt", &["alpha", "beta"], &["ALPHA", "beta"]),
                &ctx(dir.path()),
            )
            .await;
        assert!(
            content(&mixed).contains("1 replacement(s) across 2 edit(s)"),
            "{}",
            content(&mixed)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ALPHA\nbeta\n");

        let unchanged = tool
            .call(
                list_args("notes.txt", &["ALPHA", "beta"], &["ALPHA", "beta"]),
                &ctx(dir.path()),
            )
            .await;
        assert!(
            content(&unchanged).contains("already contains every target text"),
            "{}",
            content(&unchanged)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ALPHA\nbeta\n");
        assert_eq!(
            store.list(10).await.unwrap().len(),
            1,
            "only the mixed edit took a backup"
        );
    }

    fn list_args(path: &str, olds: &[&str], news: &[&str]) -> ToolArgs {
        let mut args = ToolArgs::new();
        args.insert("path", ArgValue::String(path.to_owned()));
        args.insert(
            "old",
            ArgValue::StringList(olds.iter().map(|value| (*value).to_owned()).collect()),
        );
        args.insert(
            "new",
            ArgValue::StringList(news.iter().map(|value| (*value).to_owned()).collect()),
        );
        args
    }

    #[tokio::test]
    async fn read_file_names_a_directory_instead_of_a_bare_os_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();

        let result = ReadFileTool::new()
            .call(args(&[("path", "src")]), &ctx(dir.path()))
            .await;

        let message = result
            .error()
            .map(|error| error.message.clone())
            .unwrap_or_default();
        assert!(message.contains("is a directory"), "{message}");
        assert!(message.contains("list_dir"), "{message}");
    }

    #[tokio::test]
    async fn multi_edit_applies_all_edits_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let ledger = ReadLedger::new();
        ReadFileTool::new()
            .with_ledger(ledger.clone())
            .call(args(&[("path", "notes.txt")]), &ctx(dir.path()))
            .await;
        let store = Arc::new(crate::trash::LocalTrashStore::new(dir.path().join("trash")));
        let tool = MultiEditTool::new(store.clone()).with_ledger(ledger);

        let result = tool
            .call(
                list_args("notes.txt", &["one", "three"], &["ONE", "THREE"]),
                &ctx(dir.path()),
            )
            .await;

        let text = content(&result);
        assert!(text.contains("2 replacement"), "{text}");
        assert!(text.contains("2 edit"), "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE\ntwo\nTHREE\n");
        assert_eq!(store.list(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn multi_edit_writes_nothing_when_an_edit_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let ledger = ReadLedger::new();
        ReadFileTool::new()
            .with_ledger(ledger.clone())
            .call(args(&[("path", "notes.txt")]), &ctx(dir.path()))
            .await;
        let store = Arc::new(crate::trash::LocalTrashStore::new(dir.path().join("trash")));
        let tool = MultiEditTool::new(store.clone()).with_ledger(ledger);

        let result = tool
            .call(
                list_args("notes.txt", &["one", "missing"], &["ONE", "X"]),
                &ctx(dir.path()),
            )
            .await;

        assert_eq!(
            result.error().map(|error| error.code),
            Some(keel_core::ErrorCode::NotFound)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        assert!(store.list(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn multi_edit_rejects_unequal_lists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "a\n").unwrap();
        let tool = MultiEditTool::new(trash(dir.path()));

        let result = tool
            .call(
                list_args("notes.txt", &["a"], &["A", "B"]),
                &ctx(dir.path()),
            )
            .await;

        assert_eq!(
            result.error().map(|error| error.code),
            Some(keel_core::ErrorCode::InvalidArguments)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "a\n"
        );
    }

    #[tokio::test]
    async fn multi_edit_requires_a_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "abc").unwrap();
        let tool = MultiEditTool::new(trash(dir.path())).with_ledger(ReadLedger::new());

        let result = tool
            .call(list_args("notes.txt", &["a"], &["z"]), &ctx(dir.path()))
            .await;

        assert_eq!(
            result.error().map(|error| error.code),
            Some(keel_core::ErrorCode::InvalidArguments)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "abc"
        );
    }

    #[tokio::test]
    async fn multi_edit_normalizes_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.txt");
        std::fs::write(&path, "one\r\ntwo\r\nthree\r\n").unwrap();
        let ledger = ReadLedger::new();
        ReadFileTool::new()
            .with_ledger(ledger.clone())
            .call(args(&[("path", "crlf.txt")]), &ctx(dir.path()))
            .await;
        let tool = MultiEditTool::new(trash(dir.path())).with_ledger(ledger);

        let result = tool
            .call(
                list_args("crlf.txt", &["two\nthree"], &["TWO\nTHREE"]),
                &ctx(dir.path()),
            )
            .await;

        assert!(content(&result).contains("line endings normalized"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\r\nTWO\r\nTHREE\r\n"
        );
    }

    #[tokio::test]
    async fn multi_edit_can_replace_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "x\nx\n").unwrap();
        let tool = MultiEditTool::new(trash(dir.path()));

        let mut args = list_args("notes.txt", &["x"], &["y"]);
        args.insert("replace_all", ArgValue::Boolean(true));
        let result = tool.call(args, &ctx(dir.path())).await;

        assert!(content(&result).contains("2 replacement"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y\ny\n");
    }
}

#[cfg(test)]
mod walk_budget_tests {
    use super::*;

    #[test]
    fn a_budget_counts_entries_and_then_refuses_every_thread() {
        let budget = WalkBudget::new(2, Duration::from_secs(60));

        assert!(budget.spend(), "the first entry fits");
        assert!(budget.spend(), "the second entry fits");
        assert!(!budget.spend(), "the third entry is over budget");
        assert!(!budget.spend(), "and the budget stays spent");

        let outcome = budget.outcome();
        assert!(outcome.exhausted);
        assert_eq!(outcome.visited, 2);
    }

    #[test]
    fn a_walk_that_runs_out_of_time_visits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let mut visited = 0usize;

        let outcome =
            walk_workspace_with(dir.path(), WalkBudget::new(1_000, Duration::ZERO), |_| {
                visited += 1;
                true
            });

        assert!(outcome.exhausted, "a zero time budget is already spent");
        assert_eq!(visited, 0, "no file is read after the budget is gone");
    }

    #[test]
    fn a_walk_within_budget_reports_every_entry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        std::fs::write(dir.path().join("b.txt"), "x").unwrap();
        let mut visited = 0usize;

        let outcome = walk_workspace_with(dir.path(), WalkBudget::default(), |_| {
            visited += 1;
            true
        });

        assert!(!outcome.exhausted);
        assert_eq!(visited, 2);
        assert_eq!(outcome.visited, 2 + 1, "the directory itself is counted");
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    const FILE: &str = "fn main() {\n    let a = 1;\n    let b = 2;\n}\n";

    #[test]
    fn an_edit_preview_numbers_the_lines_it_moves() {
        let preview = replacement_preview(FILE, "    let a = 1;", "    let a = 42;", false);

        assert!(preview.contains("line 2:"), "{preview}");
        assert!(preview.contains("- 2     let a = 1;"), "{preview}");
        assert!(preview.contains("+ 2     let a = 42;"), "{preview}");
    }

    #[test]
    fn a_preview_says_when_the_snippet_is_gone() {
        let preview = replacement_preview(FILE, "let a = 7;", "let a = 9;", false);

        assert!(
            preview.contains("not in the file as it is now"),
            "{preview}"
        );
        assert!(!preview.contains("line "), "{preview}");
    }

    #[test]
    fn a_preview_counts_the_other_places_the_snippet_matches() {
        let preview = replacement_preview("x();\nx();\n", "x();", "y();", true);

        assert!(
            preview.contains("2 places match; every one is replaced"),
            "{preview}"
        );
    }

    #[test]
    fn a_long_snippet_is_capped_on_both_sides() {
        let old = (1..=20).map(|n| format!("old {n}\n")).collect::<String>();
        let new = (1..=20).map(|n| format!("new {n}\n")).collect::<String>();

        let preview = replacement_preview(&old, &old, &new, false);

        assert!(preview.contains("- … 8 more line(s)"), "{preview}");
        assert!(preview.contains("+ … 8 more line(s)"), "{preview}");
        assert!(!preview.contains("old 20"), "{preview}");
    }

    #[test]
    fn a_rewrite_names_the_first_line_that_differs() {
        let preview = rewrite_preview(Some("one\ntwo\nthree\n"), "one\nTWO\nthree\n");

        assert!(preview.contains("rewrites 3 line(s) as 3"), "{preview}");
        assert!(preview.contains("first change at line 2"), "{preview}");
        assert!(preview.contains("- 2 two"), "{preview}");
        assert!(preview.contains("+ 2 TWO"), "{preview}");
    }

    #[test]
    fn a_new_file_preview_counts_its_lines() {
        assert_eq!(
            rewrite_preview(None, "a\nb\n"),
            "creates a new file with 2 line(s)"
        );
    }

    #[test]
    fn several_replacements_are_numbered_in_order() {
        let olds = vec!["    let a = 1;".to_owned(), "    let b = 2;".to_owned()];
        let news = vec!["    let a = 10;".to_owned(), "    let b = 20;".to_owned()];

        let preview = replacements_preview(FILE, &olds, &news, false);

        assert!(preview.contains("edit 1 of 2:"), "{preview}");
        assert!(preview.contains("edit 2 of 2:"), "{preview}");
        assert!(preview.contains("- 3     let b = 2;"), "{preview}");
    }
}
