//! Directories in which language servers keep what they know about a project.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::daemon::logger::default_log_dir;
use crate::error::Result;
use crate::lsp::uri::display_path;

/// They are deleted once they were not used for this long.
const KEEP_DATA: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Written at every start, because the directory itself keeps its time.
const USED_FILE: &str = "last-used";

/// Returns the directory of `server` for the project in `root`, which exists afterwards. Deletes
/// those of projects that were not used for a long time.
pub fn prepare_data_dir(server: &str, root: &Path) -> Result<PathBuf> {
    let logs = default_log_dir();
    let all = logs.parent().unwrap_or(&logs).join(server);
    let own = all.join(name_of(root));
    fs::create_dir_all(&own)?;
    fs::write(own.join(USED_FILE), "")?;
    delete_unused(&all, &own);
    Ok(own)
}

fn name_of(root: &Path) -> String {
    let digest = Sha256::digest(display_path(root).as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Deletes the data of projects that were not used for a long time, except for `current`.
fn delete_unused(dir: &Path, current: &Path) {
    let oldest = SystemTime::now().checked_sub(KEEP_DATA);
    for entry in fs::read_dir(dir).ok().into_iter().flatten().flatten() {
        let path = entry.path();
        let used = fs::metadata(path.join(USED_FILE)).and_then(|file| file.modified());
        if path != current && used.is_ok_and(|used| Some(used) < oldest) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unused_data_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, days) in [("old", 31), ("recent", 29), ("current", 99)] {
            let dir = tmp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            let file = fs::File::create(dir.join(USED_FILE)).unwrap();
            let used = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            file.set_modified(used).unwrap();
        }
        // Not made by this program, for all it knows.
        fs::create_dir_all(tmp.path().join("other")).unwrap();
        delete_unused(tmp.path(), &tmp.path().join("current"));
        let left = |name: &str| tmp.path().join(name).exists();
        assert_eq!(
            ["old", "recent", "current", "other"].map(left),
            [false, true, true, true]
        );
        assert_ne!(name_of(Path::new("/a")), name_of(Path::new("/b")));
    }
}
