use crate::{Code, Error, Result};
use std::path::Path;
use tokio::fs;

fn is_link(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT, including directory junctions.
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

pub async fn safe_file(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match fs::symlink_metadata(path).await {
        Ok(meta) if !meta.is_file() || is_link(&meta) => {
            Err(Error::new(Code::Storage, "Expected a regular storage file"))
        }
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub async fn ensure_dir(path: &Path) -> Result<()> {
    match fs::create_dir(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    if !safe_dir_exists(path).await? {
        return Err(Error::new(Code::Storage, "Storage directory disappeared"));
    }
    Ok(())
}

pub async fn safe_dir_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path).await {
        Ok(meta) if !meta.is_dir() || is_link(&meta) => Err(Error::new(
            Code::Storage,
            "Expected a regular storage directory",
        )),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub async fn remove_dir(path: &Path) -> Result<()> {
    if safe_dir_exists(path).await? {
        fs::remove_dir_all(path).await?;
    }
    Ok(())
}

pub async fn remove_file(path: &Path) -> Result<()> {
    if safe_file(path).await?.is_some() {
        fs::remove_file(path).await?;
    }
    Ok(())
}
