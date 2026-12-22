use anyhow::{Context, Result};
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A name that no other file has.
pub fn temporary_name() -> Result<String> {
    let mut hasher = std::hash::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos());
    Ok(format!(".codexify-tmp-{:016x}", hasher.finish()))
}

pub fn read_or_empty(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(value),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

pub fn backup_before_write(path: &Path, state_dir: &Path) -> Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let backup_dir = state_dir.join("backups");
    fs::create_dir_all(&backup_dir)
        .with_context(|| format!("failed to create {}", backup_dir.display()))?;
    let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("file");
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?;
    let stamp = format!("{:010}.{:09}", elapsed.as_secs(), elapsed.subsec_nanos());
    let target = backup_dir.join(format!("{name}.{stamp}.bak"));
    // Backup files may contain private configuration. Create them with the
    // private permissions of a temporary file, then persist without clobbering.
    let mut temp = tempfile::NamedTempFile::new_in(&backup_dir)?;
    std::io::copy(&mut fs::File::open(path)?, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&target)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to back up {}", path.display()))?;
    sync_parent(&backup_dir)?;
    Ok(Some(target))
}

/// The metadata of a file `atomic_write` may replace, or an error. Callers that
/// record state before they write check first: a refused write must not leave
/// the state saying otherwise.
pub fn ensure_replaceable(path: &Path) -> Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!("refusing to replace a non-regular file: {}", path.display());
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8], state_dir: &Path) -> Result<()> {
    atomic_write_through(path, bytes, state_dir, None)
}

/// `atomic_write` through the file `temporary`, for a caller that must know what
/// is left when it is killed.
pub fn atomic_write_through(
    path: &Path,
    bytes: &[u8],
    state_dir: &Path,
    temporary: Option<&Path>,
) -> Result<()> {
    if path.is_file() && fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let metadata = ensure_replaceable(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    backup_before_write(path, state_dir)?;
    let parent = path.parent().context("target has no parent directory")?;
    let mut builder = tempfile::Builder::new();
    let temp = match temporary {
        Some(file) => builder
            .prefix(file.file_name().context("no name for a temporary file")?)
            .rand_bytes(0)
            .tempfile_in(file.parent().unwrap_or(parent)),
        None => builder.prefix(".codexify-tmp-").tempfile_in(parent),
    };
    let mut temp =
        temp.with_context(|| format!("failed to create temporary file in {}", parent.display()))?;
    temp.as_file_mut().write_all(bytes)?;
    if let Some(metadata) = metadata {
        temp.as_file().set_permissions(metadata.permissions())?;
    }
    temp.as_file_mut().sync_all()?;
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to replace {} atomically", path.display()))?;
    sync_parent(parent)?;
    Ok(())
}

fn sync_parent(parent: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        OpenOptions::new().read(true).open(parent)?.sync_all()?;
    }
    Ok(())
}

pub fn copy_file_atomic(source: &Path, target: &Path, state_dir: &Path) -> Result<()> {
    let bytes = fs::read(source).with_context(|| format!("failed to read {}", source.display()))?;
    atomic_write(target, &bytes, state_dir)
}
