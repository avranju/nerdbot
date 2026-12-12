//! File I/O tools — read, write, append, list_directory.
//!
//! All file operations are sandboxed to the workspace root to prevent
//! path traversal attacks. Read and write size limits are enforced
//! via the workspace sandbox and are configurable.

use std::io::Write;

use serde_json::json;

use crate::config::FilesConfig;
use crate::error::AgentError;
use crate::tools::traits::{Tool, ToolContext, ToolOutput};
use crate::workspace::sandbox::WorkspaceSandbox;

use rustix::fs::{self, Mode, OFlags};
use std::{
    fs::File,
    io::Read,
    path::{Component, Path},
};

fn io_error(e: impl std::fmt::Display) -> AgentError {
    AgentError::FileIo(e.to_string())
}

// Each lookup is a single component relative to a pinned directory. Never
// follow a symlink, even when a name changes between mkdir and open.
fn open_entry(sandbox: &WorkspaceSandbox, path: &str, flags: OFlags) -> Result<File, AgentError> {
    let root = sandbox.root();
    let path = Path::new(path);
    let path = if path.is_absolute() {
        path.strip_prefix(root)
            .map_err(|_| AgentError::SandboxViolation)?
    } else {
        path
    };
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(AgentError::SandboxViolation);
    }
    let safe = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let dir = safe | OFlags::DIRECTORY | OFlags::RDONLY;
    if flags.contains(OFlags::CREATE) {
        std::fs::create_dir_all(root).map_err(io_error)?;
    }
    let mut current = fs::open(root, dir, Mode::empty()).map_err(io_error)?;
    let mut parts = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .peekable();
    while let Some(name) = parts.next() {
        if parts.peek().is_none() && !flags.contains(OFlags::DIRECTORY) {
            let file = File::from(
                fs::openat(&current, name, safe | flags, Mode::from_raw_mode(0o600))
                    .map_err(io_error)?,
            );
            let meta = file.metadata().map_err(io_error)?;
            if !meta.is_file() || std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                return Err(AgentError::SandboxViolation);
            }
            return Ok(file);
        }
        if flags.contains(OFlags::CREATE) {
            match fs::mkdirat(&current, name, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(io_error(e)),
            }
        }
        current = fs::openat(&current, name, dir, Mode::empty()).map_err(io_error)?;
    }
    if !flags.contains(OFlags::DIRECTORY) {
        return Err(AgentError::SandboxViolation);
    }
    Ok(current.into())
}

/// Shared configuration for all file I/O tools.
#[derive(Debug, Clone)]
pub struct FileConfig {
    /// Maximum size in bytes for read operations.
    pub max_read_bytes: usize,
    /// Maximum size in bytes for write operations.
    pub max_write_bytes: usize,
}

impl Default for FileConfig {
    fn default() -> Self {
        Self {
            max_read_bytes: 262_144,
            max_write_bytes: 262_144,
        }
    }
}

impl From<FilesConfig> for FileConfig {
    fn from(config: FilesConfig) -> Self {
        Self {
            max_read_bytes: config.max_read_bytes,
            max_write_bytes: config.max_write_bytes,
        }
    }
}

pub struct ReadFile {
    config: FileConfig,
}

impl ReadFile {
    pub fn new(config: FileConfig) -> Self {
        Self { config }
    }

    pub fn default_for_test() -> Self {
        Self {
            config: FileConfig::default(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read the contents of a text file from the workspace. The file path must be within the workspace root. Returns the file content as a string."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the file within the workspace."
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, AgentError> {
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let path_str = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                AgentError::InvalidToolArgs("missing or invalid 'path' field".into())
            })?;

            let sandbox = WorkspaceSandbox::new(
                ctx.workspace_root.clone(),
                config.max_read_bytes,
                config.max_write_bytes,
            );

            let file = open_entry(&sandbox, path_str, OFlags::RDONLY)?;
            sandbox.check_read_size(file.metadata().map_err(io_error)?.len() as usize)?;
            let mut content = String::new();
            file.take((config.max_read_bytes as u64).saturating_add(1))
                .read_to_string(&mut content)
                .map_err(io_error)?;
            sandbox.check_read_size(content.len())?;

            Ok(ToolOutput {
                success: true,
                data: json!({
                    "path": path_str,
                    "content": content,
                    "bytes": content.len(),
                }),
                summary: format!("Read {} bytes from {}", content.len(), path_str),
            })
        })
        .await
        .map_err(io_error)?
    }
}

pub struct WriteFile {
    config: FileConfig,
}

impl WriteFile {
    pub fn new(config: FileConfig) -> Self {
        Self { config }
    }

    pub fn default_for_test() -> Self {
        Self {
            config: FileConfig::default(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Write text content to a file in the workspace, overwriting any existing content. Creates parent directories if they do not exist. The file path must be within the workspace root."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the file within the workspace."
                },
                "content": {
                    "type": "string",
                    "description": "Text content to write to the file."
                }
            },
            "required": ["path", "content"]
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, AgentError> {
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let path_str = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                AgentError::InvalidToolArgs("missing or invalid 'path' field".into())
            })?;

            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    AgentError::InvalidToolArgs("missing or invalid 'content' field".into())
                })?;

            let sandbox = WorkspaceSandbox::new(
                ctx.workspace_root.clone(),
                config.max_read_bytes,
                config.max_write_bytes,
            );

            sandbox.check_write_size(content.len())?;

            let mut file = open_entry(&sandbox, path_str, OFlags::CREATE | OFlags::WRONLY)?;
            file.try_lock().map_err(io_error)?;
            file.set_len(0).map_err(io_error)?;
            file.write_all(content.as_bytes()).map_err(io_error)?;

            Ok(ToolOutput {
                success: true,
                data: json!({
                    "path": path_str,
                    "bytes_written": content.len(),
                }),
                summary: format!("Wrote {} bytes to {}", content.len(), path_str),
            })
        })
        .await
        .map_err(io_error)?
    }
}

pub struct AppendFile {
    config: FileConfig,
}

impl AppendFile {
    pub fn new(config: FileConfig) -> Self {
        Self { config }
    }

    pub fn default_for_test() -> Self {
        Self {
            config: FileConfig::default(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for AppendFile {
    fn name(&self) -> &'static str {
        "append_file"
    }

    fn description(&self) -> &'static str {
        "Append text content to the end of a file in the workspace. Creates the file if it does not exist. Creates parent directories if they do not exist. The file path must be within the workspace root."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the file within the workspace."
                },
                "content": {
                    "type": "string",
                    "description": "Text content to append to the file."
                }
            },
            "required": ["path", "content"]
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, AgentError> {
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let path_str = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                AgentError::InvalidToolArgs("missing or invalid 'path' field".into())
            })?;

            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    AgentError::InvalidToolArgs("missing or invalid 'content' field".into())
                })?;

            let sandbox = WorkspaceSandbox::new(
                ctx.workspace_root.clone(),
                config.max_read_bytes,
                config.max_write_bytes,
            );

            sandbox.check_write_size(content.len())?;

            let mut file = open_entry(
                &sandbox,
                path_str,
                OFlags::CREATE | OFlags::WRONLY | OFlags::APPEND,
            )?;
            file.try_lock().map_err(io_error)?;
            let existing = file.metadata().map_err(io_error)?.len() as usize;
            sandbox.check_write_size(existing.saturating_add(content.len()))?;
            file.write_all(content.as_bytes()).map_err(io_error)?;

            Ok(ToolOutput {
                success: true,
                data: json!({
                    "path": path_str,
                    "bytes_appended": content.len(),
                }),
                summary: format!("Appended {} bytes to {}", content.len(), path_str),
            })
        })
        .await
        .map_err(io_error)?
    }
}

pub struct ListDirectory {
    config: FileConfig,
}

impl ListDirectory {
    pub fn new(config: FileConfig) -> Self {
        Self { config }
    }

    pub fn default_for_test() -> Self {
        Self {
            config: FileConfig::default(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for ListDirectory {
    fn name(&self) -> &'static str {
        "list_directory"
    }

    fn description(&self) -> &'static str {
        "List files and directories within the workspace. Returns a list of entries with their names and types (file or directory). Defaults to the workspace root if no path is specified."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the directory within the workspace. Defaults to the workspace root."
                }
            },
            "required": []
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, AgentError> {
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or("");

            let sandbox = WorkspaceSandbox::new(
                ctx.workspace_root.clone(),
                config.max_read_bytes,
                config.max_write_bytes,
            );

            let directory = open_entry(&sandbox, path_str, OFlags::DIRECTORY)?;
            let entries = fs::Dir::read_from(&directory).map_err(io_error)?;
            let mut items = Vec::new();
            // Account for the encoded array, including escaped filenames.
            let mut remaining = config.max_read_bytes.saturating_sub(2);
            for entry in entries {
                let entry = entry.map_err(io_error)?;
                let file_name = entry.file_name().to_string_lossy();
                if file_name == "." || file_name == ".." {
                    continue;
                }
                let entry_type = if entry.file_type() == fs::FileType::Directory {
                    "directory"
                } else {
                    "file"
                };

                let item = json!({"name":file_name,"type":entry_type});
                let size = serde_json::to_vec(&item).map_err(io_error)?.len()
                    + usize::from(!items.is_empty());
                if items.len() >= 512 || size > remaining {
                    return Err(io_error("directory listing exceeds limit"));
                }
                remaining -= size;
                items.push(item);
            }

            // Sort entries by name for deterministic output
            items.sort_by(|a, b| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["name"].as_str().unwrap_or(""))
            });

            Ok(ToolOutput {
                success: true,
                data: json!({
                    "path": path_str,
                    "entries": items,
                    "count": items.len(),
                }),
                summary: format!("Listed {} items in {}", items.len(), path_str),
            })
        })
        .await
        .map_err(io_error)?
    }
}
