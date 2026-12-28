pub mod limits;
pub mod manager;
pub mod metainfo;
pub mod mse;
pub mod portmap;
pub mod session;
#[cfg(test)]
pub(crate) mod test_net;
pub mod torrent_create;
pub mod torrentstatus;
pub mod v2;
pub mod webseed;

/// A fresh, empty folder for one test, unique to this process and `name`.
///
/// Every test in the crate shares the namespace and they run in parallel,
/// so each caller prefixes its module (`v2-`, `tc-`, ...).
#[cfg(test)]
pub fn scratch_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nt-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// [`scratch_dir`] that deletes itself when dropped - for a test that has no
/// other place to clean up, so it leaves nothing in the temp folder whether it
/// passes or fails (a failing assert unwinds through `Drop`).
#[cfg(test)]
pub struct ScratchDir(std::path::PathBuf);

#[cfg(test)]
impl ScratchDir {
    pub fn new(name: &str) -> Self {
        Self(scratch_dir(name))
    }
}

#[cfg(test)]
impl std::ops::Deref for ScratchDir {
    type Target = std::path::PathBuf;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl AsRef<std::path::Path> for ScratchDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
