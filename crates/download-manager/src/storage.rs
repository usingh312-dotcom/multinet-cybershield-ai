use crate::errors::{DownloadError, DownloadResult};
use std::path::Path;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};

/// Queries free bytes available at `dir` on Windows via `GetDiskFreeSpaceExW`.
#[cfg(windows)]
pub fn available_disk_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_bytes_available: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_bytes_available as *mut u64,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Some(free_bytes_available)
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn available_disk_space(_dir: &Path) -> Option<u64> {
    None
}

/// Validates free disk space (if known) and prepares/pre-allocates the `.part` file.
pub async fn prepare_part_file(part_path: &Path, total_bytes: Option<u64>) -> DownloadResult<()> {
    let parent = part_path.parent().ok_or_else(|| {
        DownloadError::DestinationInvalid(format!("invalid part path `{}`", part_path.display()))
    })?;
    tokio::fs::create_dir_all(parent).await?;

    if let Some(total) = total_bytes {
        if let Some(avail) = available_disk_space(parent) {
            if avail < total {
                return Err(DownloadError::DiskSpaceInsufficient {
                    needed_bytes: total,
                    available_bytes: avail,
                });
            }
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(part_path)
        .await?;

    if let Some(total) = total_bytes {
        let meta = file.metadata().await?;
        if meta.len() != total {
            file.set_len(total).await?;
        }
    }
    file.sync_all().await?;
    Ok(())
}

/// Opens an independent async file handle to the `.part` file so each worker owns
/// an isolated OS seek pointer on Windows without lock contention.
pub async fn open_part_writer(part_path: &Path) -> DownloadResult<tokio::fs::File> {
    let file = OpenOptions::new()
        .write(true)
        .read(true)
        .open(part_path)
        .await?;
    Ok(file)
}

/// Writes `data` at exact byte `offset` inside a worker's `.part` handle.
pub async fn write_part_at(
    file: &mut tokio::fs::File,
    offset: u64,
    data: &[u8],
) -> DownloadResult<()> {
    file.seek(SeekFrom::Start(offset)).await?;
    file.write_all(data).await?;
    Ok(())
}

/// Flushes, syncs, and atomically moves `.part` to final `dest_path`.
pub async fn finalize_part_file(
    part_path: &Path,
    dest_path: &Path,
    expected_len: Option<u64>,
) -> DownloadResult<()> {
    {
        let file = OpenOptions::new().read(true).write(true).open(part_path).await?;
        if let Some(len) = expected_len {
            let meta = file.metadata().await?;
            if meta.len() != len {
                file.set_len(len).await?;
            }
        }
        file.sync_all().await?;
    }

    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::rename(part_path, dest_path).await?;
    Ok(())
}

/// Removes `.part` file if present (used on user cancel with cleanup).
pub async fn remove_part_if_exists(part_path: &Path) -> DownloadResult<()> {
    match tokio::fs::remove_file(part_path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DownloadError::Io(e)),
    }
}
