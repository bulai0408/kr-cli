//! Test products somebody else built, for `kr run --only --xctestrun` (ADR 0035 §4). The
//! project answers for them: how they are signed, whether they are current. kr answers for
//! running the same ones from the first part to the last.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use kr_xcode::XcTestRun;

#[derive(Debug)]
pub(crate) struct Given {
    /// The `.xctestrun`, absolute.
    pub(super) file: PathBuf,
    /// Of the content of everything the file runs.
    pub(super) hash: String,
    /// What each file looked like when its content was last known to be that.
    seen: Mutex<BTreeMap<PathBuf, Stamp>>,
}

/// Enough to notice that a file was written again without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    bytes: u64,
    modified: SystemTime,
}

impl Given {
    pub(super) fn read(file: &Path) -> Result<Self> {
        let seen = stamps(file)?;
        let hash = hash(file, &seen)?;
        if stamps(file)? != seen {
            bail!(
                "the test products of {} are being written; wait for their build to end, then run again",
                file.display()
            );
        }
        Ok(Self {
            file: file.to_owned(),
            hash,
            seen: Mutex::new(seen),
        })
    }

    /// Fails, with what happened, unless the products are still the ones kr started with.
    /// A build that wrote the same again is no change.
    pub(super) fn check(&self) -> Result<(), String> {
        let mut seen = self.seen.lock().unwrap();
        let now = stamps(&self.file).map_err(|e| {
            format!("the test products changed during the run: {e:#}; build them, then run again")
        })?;
        if now == *seen {
            return Ok(());
        }
        let name = |path: &Path| {
            let dir = self.file.parent().unwrap_or(Path::new(""));
            path.strip_prefix(dir).unwrap_or(path).display().to_string()
        };
        let same = hash(&self.file, &now).is_ok_and(|hash| hash == self.hash);
        // Read while being written, it may only look the same.
        if same && stamps(&self.file).is_ok_and(|again| again == now) {
            *seen = now;
            return Ok(());
        }
        let gone = seen.keys().find(|path| !now.contains_key(*path));
        let written = now
            .iter()
            .find(|(path, stamp)| seen.get(*path) != Some(stamp));
        let what = match (gone, written) {
            (Some(path), _) => format!("{} is gone", name(path)),
            (None, Some((path, _))) => format!("{} was written again", name(path)),
            (None, None) => "they were written again".to_owned(),
        };
        Err(format!(
            "the test products changed during the run: {what}; let their build end, then run again"
        ))
    }
}

/// Every file the `.xctestrun` runs, itself included.
fn stamps(file: &Path) -> Result<BTreeMap<PathBuf, Stamp>> {
    let mut all = BTreeMap::new();
    add(file, &mut all)?;
    let dir = file.parent().unwrap_or(Path::new(""));
    for product in XcTestRun::read(file)?.products() {
        add(&dir.join(product), &mut all)?;
    }
    Ok(all)
}

fn add(path: &Path, all: &mut BTreeMap<PathBuf, Stamp>) -> Result<()> {
    let data = || format!("cannot read {}", path.display());
    let meta = std::fs::symlink_metadata(path).with_context(data)?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).with_context(data)? {
            add(&entry.with_context(data)?.path(), all)?;
        }
    } else {
        let stamp = Stamp {
            bytes: meta.len(),
            modified: meta.modified()?,
        };
        all.insert(path.to_owned(), stamp);
    }
    Ok(())
}

/// Of the files' paths next to the `.xctestrun` and their content, so a copy of the
/// products elsewhere has the same.
fn hash(file: &Path, files: &BTreeMap<PathBuf, Stamp>) -> Result<String> {
    let dir = file.parent().unwrap_or(Path::new(""));
    let mut hasher = blake3::Hasher::new();
    for path in files.keys() {
        let name = path.strip_prefix(dir).unwrap_or(path);
        hasher.update(name.as_os_str().as_encoded_bytes());
        hasher.update(&[0]);
        let mut content = blake3::Hasher::new();
        if path.is_symlink() {
            content.update(std::fs::read_link(path)?.as_os_str().as_encoded_bytes());
        } else {
            let open = std::fs::File::open(path);
            content
                .update_reader(open.with_context(|| format!("cannot read {}", path.display()))?)?;
        }
        hasher.update(content.finalize().as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "Debug-iphonesimulator/KrSample.app/KrSample";

    /// A copy of the sample's recorded products.
    fn products() -> (tempfile::TempDir, PathBuf) {
        let from =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/xcode/products");
        let dir = tempfile::tempdir().unwrap();
        let copy = std::process::Command::new("cp")
            .arg("-R")
            .arg(from.join("."))
            .arg(dir.path())
            .status();
        assert!(copy.unwrap().success());
        let file = dir
            .path()
            .join("KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun");
        // Not recorded: the executables, one of them what a rebuild changes.
        let runner = "Debug-iphonesimulator/KrSampleUITests-Runner.app";
        for app in [Path::new(APP).parent().unwrap(), Path::new(runner)] {
            std::fs::create_dir_all(dir.path().join(app)).unwrap();
        }
        std::fs::write(dir.path().join(APP), "one").unwrap();
        (dir, file)
    }

    #[test]
    fn a_copy_elsewhere_has_the_same_hash_and_other_content_another() {
        let (_a, one) = products();
        let (b, two) = products();
        let hash = |file: &Path| Given::read(file).unwrap().hash;
        assert_eq!(hash(&one), hash(&two));
        std::fs::write(b.path().join(APP), "two").unwrap();
        assert_ne!(hash(&one), hash(&two));
    }

    #[test]
    fn a_rebuild_is_noticed_unless_it_wrote_the_same() {
        let (dir, file) = products();
        let given = Given::read(&file).unwrap();
        assert_eq!(given.check(), Ok(()));
        // As an incremental build that had nothing to do.
        for path in [file.clone(), dir.path().join(APP)] {
            let content = std::fs::read(&path).unwrap();
            std::fs::write(&path, content).unwrap();
            let later = SystemTime::now() + std::time::Duration::from_secs(5);
            let open = std::fs::File::options().write(true).open(&path).unwrap();
            open.set_modified(later).unwrap();
        }
        assert_eq!(given.check(), Ok(()));

        std::fs::write(dir.path().join(APP), "two").unwrap();
        let changed = given.check().unwrap_err();
        assert!(
            changed.contains(&format!("{APP} was written again")),
            "{changed}"
        );
        std::fs::write(dir.path().join(APP), "one").unwrap();
        assert_eq!(given.check(), Ok(()), "and back");

        std::fs::remove_file(dir.path().join(APP)).unwrap();
        let gone = given.check().unwrap_err();
        assert!(gone.contains(&format!("{APP} is gone")), "{gone}");
        std::fs::remove_file(&file).unwrap();
        assert!(
            given
                .check()
                .unwrap_err()
                .contains("changed during the run")
        );
    }
}
