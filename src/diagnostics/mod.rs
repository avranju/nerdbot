//! Local diagnostics transport for live NerdBot administration.

pub mod client;
pub mod protocol;
pub mod server;

fn private_parent(path: &std::path::Path) -> Result<(), crate::error::AgentError> {
    use std::os::unix::fs::MetadataExt;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| crate::error::AgentError::Diagnostics(e.to_string()))?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(crate::error::AgentError::Diagnostics(
            "diagnostics requires an owned private directory (0700)".into(),
        ));
    }
    Ok(())
}

fn owner_peer(stream: &tokio::net::UnixStream) -> bool {
    stream
        .peer_cred()
        .is_ok_and(|cred| cred.uid() == rustix::process::geteuid().as_raw())
}
