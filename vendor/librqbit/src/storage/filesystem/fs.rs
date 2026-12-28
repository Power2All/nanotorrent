use std::{
    fs::OpenOptions,
    io::IoSlice,
    path::{Path, PathBuf},
};

use anyhow::Context;
use tracing::warn;

use crate::{
    storage::{StorageFactoryExt, filesystem::opened_file::OurFileExt},
    torrent_state::{ManagedTorrentShared, TorrentMetadata},
};

use crate::storage::{StorageFactory, TorrentStorage};

use super::opened_file::OpenedFile;

#[derive(Default, Clone, Copy)]
pub struct FilesystemStorageFactory {
    /// NanoTorrent patch 0027: give files that are not complete yet
    /// [`INCOMPLETE_SUFFIX`] on the end of their name, as qBittorrent's
    /// "Append .!qB extension to incomplete files" does.
    pub incomplete_extension: bool,
}

/// NanoTorrent patch 0027: what an incomplete file's name ends in, when
/// [`FilesystemStorageFactory::incomplete_extension`] is on.
pub const INCOMPLETE_SUFFIX: &str = ".!nT";

/// `path` with [`INCOMPLETE_SUFFIX`] on the end.
pub fn incomplete_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(INCOMPLETE_SUFFIX);
    s.into()
}

impl StorageFactory for FilesystemStorageFactory {
    type Storage = FilesystemStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        _metadata: &TorrentMetadata,
    ) -> anyhow::Result<FilesystemStorage> {
        Ok(FilesystemStorage {
            output_folder: shared.options.output_folder.clone(),
            opened_files: Default::default(),
            incomplete_extension: self.incomplete_extension,
        })
    }

    fn clone_box(&self) -> crate::storage::BoxStorageFactory {
        self.boxed()
    }
}

pub struct FilesystemStorage {
    pub(crate) output_folder: PathBuf,
    pub(crate) opened_files: Vec<OpenedFile>,
    pub(crate) incomplete_extension: bool,
}

impl FilesystemStorage {
    #[allow(dead_code)]
    pub(crate) fn take_fs(&self) -> anyhow::Result<Self> {
        Ok(Self {
            opened_files: self
                .opened_files
                .iter()
                .map(|f| f.take_clone())
                .collect::<anyhow::Result<Vec<_>>>()?,
            output_folder: self.output_folder.clone(),
            incomplete_extension: self.incomplete_extension,
        })
    }
}

/// NanoTorrent patch 0032: what the embedding program says about a path a
/// torrent's file is about to be opened, created or deleted at - `Err` with
/// the reason to refuse it. Set once; none set means every path is fine.
///
/// The output folder is chosen by whoever adds or moves the torrent, and the
/// file names inside it by whoever made the torrent. Between them they can
/// name any path the account can write - a startup folder, a shell profile,
/// the program's own plugin folder. Which of those matter is the program's
/// business, not the engine's, so the engine only asks.
static WRITE_GUARD: std::sync::OnceLock<fn(&Path) -> Result<(), String>> = std::sync::OnceLock::new();

/// NanoTorrent patch 0032: install the check [`safe_join`] asks. The first
/// call wins; later ones are ignored.
pub fn set_write_guard(check: fn(&Path) -> Result<(), String>) {
    let _ = WRITE_GUARD.set(check);
}

/// NanoTorrent addition: join a torrent-supplied relative path onto the output
/// folder, refusing anything that would not stay underneath it.
///
/// `TorrentMetaV1Info::validate` already rejects `..` and any component holding
/// a `/` or `\`, which covers the classic traversal. It does **not** reject a
/// drive prefix, and on Windows `PathBuf::push` REPLACES the buffer when the
/// pushed path carries one - so a file named `C:evil.txt` survives validation
/// and then discards the output folder entirely, writing to whatever the
/// current directory of drive C happens to be. That is an arbitrary write
/// outside the download folder from nothing but a malicious `.torrent`, and
/// next to a portable install it is a DLL-planting primitive.
///
/// Requiring every component to be `Component::Normal` closes it: no prefix,
/// no root, no `.`, no `..`. Checked here because this is the last thing
/// between a torrent's idea of a filename and `OpenOptions::open`.
fn safe_join(base: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    use std::path::Component;

    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            anyhow::bail!(
                "refusing to use torrent path {relative:?}: {component:?} is not a plain name"
            )
        }
    }
    let joined = base.join(relative);
    // NanoTorrent patch 0032: and the program's own list of places no
    // torrent writes to, wherever the output folder points.
    if let Some(check) = WRITE_GUARD.get() {
        check(&joined).map_err(|why| anyhow::anyhow!("refusing to use torrent path {relative:?}: {why}"))?;
    }
    Ok(joined)
}

#[cfg(test)]
mod nanotorrent_safe_join_tests {
    use super::safe_join;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_plain_relative_path_lands_under_the_output_folder() {
        let got = safe_join(Path::new("/downloads"), Path::new("show/ep1.mkv")).unwrap();
        assert_eq!(got, PathBuf::from("/downloads").join("show/ep1.mkv"));
    }

    #[test]
    fn nothing_escapes_the_output_folder() {
        for evil in ["..", "../x", "/etc/passwd", "C:evil.txt", "C:/evil.txt"] {
            assert!(
                safe_join(Path::new("/downloads"), Path::new(evil)).is_err(),
                "{evil} was accepted"
            );
        }
    }
}

impl TorrentStorage for FilesystemStorage {
    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.opened_files
            .get(file_id)
            .context("no such file")?
            .lock_read()?
            .pread_exact(offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let of = self.opened_files.get(file_id).context("no such file")?;
        of.lock_for_write()?.pwrite_all(offset, buf)
    }

    fn pwrite_all_vectored(
        &self,
        file_id: usize,
        offset: u64,
        bufs: [IoSlice<'_>; 2],
    ) -> anyhow::Result<usize> {
        let of = self.opened_files.get(file_id).context("no such file")?;
        of.lock_for_write()?.pwrite_all_vectored(offset, bufs)
    }

    fn remove_file(&self, _file_id: usize, filename: &Path) -> anyhow::Result<()> {
        // NanoTorrent patch 0027: under either name - whether the extension is
        // on now says nothing about what it was when the file was written.
        let path = safe_join(&self.output_folder, filename)?;
        let part = incomplete_path(&path);
        if part.exists() {
            std::fs::remove_file(&part)?;
            if !path.exists() {
                return Ok(());
            }
        }
        Ok(std::fs::remove_file(path)?)
    }

    fn on_file_completeness(&self, file_id: usize, complete: bool) -> anyhow::Result<()> {
        let f = self.opened_files.get(file_id).context("no such file")?;
        let current = f.path();
        let stripped = current
            .as_os_str()
            .as_encoded_bytes()
            .strip_suffix(INCOMPLETE_SUFFIX.as_bytes())
            // SAFETY: cut just before an ASCII suffix, which is a boundary the
            // encoded-bytes contract allows splitting at.
            .map(|b| PathBuf::from(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(b) }));
        let full = stripped.unwrap_or(current);
        let wanted = if self.incomplete_extension && !complete {
            incomplete_path(&full)
        } else {
            full
        };
        f.rename(wanted)
    }

    fn ensure_file_length(&self, file_id: usize, len: u64) -> anyhow::Result<()> {
        let f = &self.opened_files.get(file_id).context("no such file")?;
        // set_len is a write: lock_for_write, not lock_read, or a file whose
        // write access was released would fail here instead of being reopened.
        Ok(f.lock_for_write()?.set_len(len)?)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Self {
            opened_files: self
                .opened_files
                .iter()
                .map(|f| f.take_clone())
                .collect::<anyhow::Result<Vec<_>>>()?,
            output_folder: self.output_folder.clone(),
            incomplete_extension: self.incomplete_extension,
        }))
    }

    fn release_write_access(&self, file: Option<usize>) -> anyhow::Result<()> {
        if let Some(id) = file {
            return self
                .opened_files
                .get(id)
                .context("no such file")?
                .release_write_access();
        }
        let mut last_err = None;
        for f in self.opened_files.iter() {
            // One unreadable path must not stop the rest from being released.
            if let Err(e) = f.release_write_access() {
                last_err = Some(e);
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        let path = safe_join(&self.output_folder, path)?;
        if !path.is_dir() {
            anyhow::bail!("cannot remove dir: {path:?} is not a directory")
        }
        if std::fs::read_dir(&path)?.count() == 0 {
            std::fs::remove_dir(&path).with_context(|| format!("error removing {path:?}"))
        } else {
            warn!("did not remove {path:?} as it was not empty");
            Ok(())
        }
    }

    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        let mut files = Vec::<OpenedFile>::new();
        for file_details in metadata.file_infos.iter() {
            let relative_path = &file_details.relative_filename;
            let full_path = safe_join(&self.output_folder, relative_path)?;

            if file_details.attrs.padding {
                files.push(OpenedFile::new_dummy());
                continue;
            };
            std::fs::create_dir_all(full_path.parent().context("bug: no parent")?)?;
            // NanoTorrent patch 0027: open the file under whichever name it has
            // on disk - the real one first - and create a new one under the
            // incomplete name when that is on. The initial check then renames
            // whatever is wrong (`on_file_completeness`).
            let part = incomplete_path(&full_path);
            let full_path = if !full_path.exists() && (part.exists() || self.incomplete_extension) {
                part
            } else {
                full_path
            };
            let f = if shared.options.allow_overwrite {
                OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&full_path)
                    .with_context(|| format!("error opening {full_path:?} in read/write mode"))?
            } else {
                // create_new does not seem to work with read(true), so calling this twice.
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&full_path)
                    .with_context(|| {
                        format!(
                            "error creating a new file (because allow_overwrite = false) {:?}",
                            full_path
                        )
                    })?;
                OpenOptions::new().read(true).write(true).open(&full_path)?
            };
            files.push(OpenedFile::new(full_path.clone(), f));
        }

        self.opened_files = files;
        Ok(())
    }
}

/// NanoTorrent patch 0027: a file renamed while open keeps working under the
/// new name - the write path, the read path and the reopen after its write
/// access is released - and the rename goes both ways.
#[cfg(test)]
mod nanotorrent_incomplete_extension_tests {
    use super::{FilesystemStorage, INCOMPLETE_SUFFIX, incomplete_path};
    use super::OpenedFile;
    use crate::storage::TorrentStorage;
    use std::fs::OpenOptions;

    fn storage(dir: &std::path::Path, extension: bool) -> FilesystemStorage {
        let part = incomplete_path(&dir.join("file.bin"));
        let f = OpenOptions::new().create(true).read(true).write(true).open(&part).unwrap();
        FilesystemStorage {
            output_folder: dir.to_path_buf(),
            opened_files: vec![OpenedFile::new(part, f)],
            incomplete_extension: extension,
        }
    }

    #[test]
    fn a_finished_file_gets_its_name_and_stays_usable() {
        let td = tempfile::TempDir::with_prefix("nt_partext").unwrap();
        let full = td.path().join("file.bin");
        let s = storage(td.path(), true);
        s.pwrite_all(0, 0, b"hello").unwrap();

        s.on_file_completeness(0, true).unwrap();
        assert!(full.exists() && !incomplete_path(&full).exists());

        // Still the same open file, now under the real name.
        s.pwrite_all(0, 5, b" world").unwrap();
        s.release_write_access(Some(0)).unwrap();
        let mut buf = [0u8; 11];
        s.pread_exact(0, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello world");
        // Reopened for writing by the new name, not the old one.
        s.pwrite_all(0, 0, b"H").unwrap();
        assert_eq!(std::fs::read(&full).unwrap(), b"Hello world");

        // Unfinished again - a recheck that found damage - and it goes back.
        s.on_file_completeness(0, false).unwrap();
        assert!(!full.exists() && incomplete_path(&full).exists());
        assert!(incomplete_path(&full).to_string_lossy().ends_with(INCOMPLETE_SUFFIX));
    }

    #[test]
    fn switched_off_an_unfinished_file_gets_its_name_back() {
        let td = tempfile::TempDir::with_prefix("nt_partext_off").unwrap();
        let s = storage(td.path(), false);
        s.on_file_completeness(0, false).unwrap();
        assert!(td.path().join("file.bin").exists());
    }

    #[test]
    fn a_name_already_taken_is_not_overwritten() {
        let td = tempfile::TempDir::with_prefix("nt_partext_taken").unwrap();
        let s = storage(td.path(), true);
        std::fs::write(td.path().join("file.bin"), b"someone else's").unwrap();
        assert!(s.on_file_completeness(0, true).is_err());
        assert_eq!(std::fs::read(td.path().join("file.bin")).unwrap(), b"someone else's");
    }
}
