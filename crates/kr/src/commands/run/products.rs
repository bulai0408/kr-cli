//! Test products somebody else built, for `kr run --only --xctestrun` (ADR 0035 §4). The
//! project answers for them: how they are signed, whether they are current. kr answers for
//! running the same ones from the first part to the last.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use kr_xcode::XcTestRun;

#[derive(Debug)]
pub(crate) struct Given {
    /// The `.xctestrun`, absolute.
    pub(super) file: PathBuf,
    /// Of the content of everything the tests may use of its directory.
    pub(super) hash: String,
    /// Each of those files as it was when its content was last known to be that.
    seen: Mutex<Files>,
}

type Files = BTreeMap<PathBuf, File>;

#[derive(Debug, Clone, Copy)]
struct File {
    stamp: Stamp,
    content: blake3::Hash,
}

/// Enough to notice that a file was written again without reading it. The time it was
/// changed says so even when the writer set the time it was modified back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Given {
    pub(super) fn read(file: &Path) -> Result<Self> {
        Self::read_while(file, || {})
    }

    /// `meanwhile` happens while the files are read.
    fn read_while(file: &Path, meanwhile: impl FnOnce()) -> Result<Self> {
        let stamps = stamps(file)?;
        let seen = read(&stamps, &Files::new())?;
        meanwhile();
        if self::stamps(file)? != stamps {
            bail!(
                "the test products of {} are being written; wait for their build to end, then run again",
                file.display()
            );
        }
        Ok(Self {
            file: file.to_owned(),
            hash: hash(file, &seen),
            seen: Mutex::new(seen),
        })
    }

    /// Fails, with what happened and what to do, unless the products are still the ones kr
    /// started with. A build that wrote the same again is no change.
    pub(super) fn check(&self) -> Result<(), String> {
        self.check_while(|| {})
    }

    /// `meanwhile` happens while the files that were written again are read.
    fn check_while(&self, meanwhile: impl FnOnce()) -> Result<(), String> {
        let mut seen = self.seen.lock().unwrap();
        let missing = |e: anyhow::Error| format!("{e:#}; build them, then run again");
        let stamps = stamps(&self.file).map_err(missing)?;
        let stamped = seen.iter().map(|(path, file)| (path, &file.stamp));
        if stamped.eq(&stamps) {
            return Ok(());
        }
        let now = read(&stamps, &seen).map_err(missing)?;
        meanwhile();
        // Read while being written, it may only look the same.
        let again = self::stamps(&self.file).map_err(missing)?;
        let other =
            |path: &&PathBuf| seen.get(*path).map(|f| f.content) != Some(now[*path].content);
        let what = if let Some(path) = now.keys().filter(|p| seen.contains_key(*p)).find(other) {
            Some((path, "was written again"))
        } else if let Some(path) = seen.keys().find(|path| !now.contains_key(*path)) {
            Some((path, "is gone"))
        } else if let Some(path) = now.keys().find(other) {
            Some((path, "is new"))
        } else {
            let differs = |path: &&PathBuf| again.get(*path) != stamps.get(*path);
            let path = stamps.keys().chain(again.keys()).find(differs);
            path.map(|path| (path, "is being written"))
        };
        if let Some((path, what)) = what {
            return Err(format!(
                "{} {what}; let their build end, then run again",
                name(&self.file, path).display()
            ));
        }
        *seen = now;
        Ok(())
    }
}

/// `path` next to the `.xctestrun`.
fn name<'a>(file: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(file.parent().unwrap_or(Path::new("")))
        .unwrap_or(path)
}

/// Every file next to the `.xctestrun` that its tests may use, itself included: the products
/// it lists, and the frameworks and dynamic libraries where it tells dyld to look. Whatever
/// else a build leaves there is for building (ADR 0035 §4).
fn stamps(file: &Path) -> Result<BTreeMap<PathBuf, Stamp>> {
    let mut all = BTreeMap::new();
    let mut within = Vec::new();
    add(file, &mut within, &mut all)?;
    let run = XcTestRun::read(file)?;
    let dir = file.parent().unwrap_or(Path::new(""));
    for product in run.products() {
        add(&dir.join(product), &mut within, &mut all)?;
    }
    for path in run.searched.iter().map(|path| dir.join(path)) {
        if path.is_dir() {
            for entry in entries(&path)? {
                let loaded = |x: &std::ffi::OsStr| x == "framework" || x == "dylib";
                if entry.extension().is_some_and(loaded) {
                    add(&entry, &mut within, &mut all)?;
                }
            }
        } else if path.exists() {
            add(&path, &mut within, &mut all)?;
        }
    }
    Ok(all)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let read = || -> std::io::Result<Vec<PathBuf>> {
        let entries = std::fs::read_dir(dir)?;
        entries.map(|entry| Ok(entry?.path())).collect()
    };
    read().with_context(|| format!("cannot read {}", dir.display()))
}

/// Adds the file or all files under the directory `path`. A symbolic link counts as what it
/// points to. `within`: the directories it is in, so that a link to one of them ends.
fn add(path: &Path, within: &mut Vec<PathBuf>, all: &mut BTreeMap<PathBuf, Stamp>) -> Result<()> {
    if path.extension().is_some_and(|x| x == "swiftmodule") {
        return Ok(()); // for whoever builds against a framework
    }
    let meta = match std::fs::metadata(path) {
        // A link to nothing is what it says.
        Err(_) if path.is_symlink() => std::fs::symlink_metadata(path),
        meta => meta,
    };
    let meta = meta.with_context(|| format!("cannot read {}", path.display()))?;
    if meta.is_dir() {
        let real = path.canonicalize()?;
        if !within.contains(&real) {
            within.push(real);
            for entry in entries(path)? {
                add(&entry, within, all)?;
            }
            within.pop();
        }
    } else {
        let stamp = Stamp {
            bytes: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        };
        all.insert(path.to_owned(), stamp);
    }
    Ok(())
}

/// The files of `stamps` with their content, which is not read again for one that is
/// stamped as in `known`.
fn read(stamps: &BTreeMap<PathBuf, Stamp>, known: &Files) -> Result<Files> {
    let content = |path: &Path| -> std::io::Result<blake3::Hash> {
        let mut hasher = blake3::Hasher::new();
        if path.exists() {
            hasher.update_reader(std::fs::File::open(path)?)?;
        } else {
            hasher.update(std::fs::read_link(path)?.as_os_str().as_encoded_bytes());
        }
        Ok(hasher.finalize())
    };
    stamps
        .iter()
        .map(|(path, stamp)| {
            let file = match known.get(path).filter(|file| file.stamp == *stamp) {
                Some(file) => *file,
                None => File {
                    stamp: *stamp,
                    content: content(path)
                        .with_context(|| format!("cannot read {}", path.display()))?,
                },
            };
            Ok((path.clone(), file))
        })
        .collect()
}

/// Of the files' paths next to the `.xctestrun` and their content, so a copy of the
/// products elsewhere has the same.
fn hash(file: &Path, files: &Files) -> String {
    let mut hasher = blake3::Hasher::new();
    for (path, of) in files {
        hasher.update(name(file, path).as_os_str().as_encoded_bytes());
        hasher.update(&[0]);
        hasher.update(of.content.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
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
        #[expect(clippy::disallowed_methods, reason = "a test copies files")]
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

    const BUILT: &str = "Debug-iphonesimulator";

    /// Writes `path` in the products with its directories.
    fn put(dir: &Path, path: &str, content: &str) {
        let file = dir.join(BUILT).join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }

    #[test]
    fn what_dyld_is_told_to_look_for_counts_though_it_is_not_listed() {
        let (dir, file) = products();
        put(dir.path(), "Extra.framework/Extra", "one");
        put(dir.path(), "libextra.dylib", "one");
        for loaded in ["Extra.framework/Extra", "libextra.dylib"] {
            let given = Given::read(&file).unwrap();
            put(dir.path(), loaded, "two");
            let changed = given.check().unwrap_err();
            let says = format!("{BUILT}/{loaded} was written again;");
            assert!(changed.starts_with(&says), "{changed}");
            assert_ne!(Given::read(&file).unwrap().hash, given.hash);
        }
        // One that comes before another place dyld would look.
        let given = Given::read(&file).unwrap();
        put(dir.path(), "New.framework/New", "one");
        let changed = given.check().unwrap_err();
        assert!(changed.contains("New.framework/New is new;"), "{changed}");
    }

    #[test]
    fn what_only_a_build_uses_does_not_count() {
        let (dir, file) = products();
        put(dir.path(), "Extra.framework/Extra", "one");
        let given = Given::read(&file).unwrap();
        for path in [
            "Kit.o",
            "libKit.a",
            "Kit.swiftmodule/arm64.swiftmodule",
            "Extra.framework/Modules/Extra.swiftmodule/arm64.swiftmodule",
            "Extra.framework.dSYM/Contents/Info.plist",
        ] {
            put(dir.path(), path, "other");
        }
        assert_eq!(given.check(), Ok(()));
        assert_eq!(Given::read(&file).unwrap().hash, given.hash);
    }

    #[test]
    fn a_link_counts_as_what_it_points_to() {
        let (dir, file) = products();
        let elsewhere = tempfile::tempdir().unwrap();
        let real = elsewhere.path().join("Extra.framework");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("Extra"), "one").unwrap();
        // Back to where it is: that must end.
        std::os::unix::fs::symlink(&real, real.join("Loop")).unwrap();
        std::os::unix::fs::symlink("nowhere", real.join("Dangling")).unwrap();
        let link = dir.path().join(BUILT).join("Extra.framework");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let given = Given::read(&file).unwrap();
        assert_eq!(given.check(), Ok(()));

        std::fs::write(real.join("Extra"), "two").unwrap();
        let changed = given.check().unwrap_err();
        assert!(
            changed.contains("Extra.framework/Extra was written again"),
            "{changed}"
        );
        // As a copy of what it points to.
        let linked = Given::read(&file).unwrap().hash;
        std::fs::remove_file(&link).unwrap();
        put(dir.path(), "Extra.framework/Extra", "two");
        std::os::unix::fs::symlink(".", link.join("Loop")).unwrap();
        std::os::unix::fs::symlink("nowhere", link.join("Dangling")).unwrap();
        assert_eq!(Given::read(&file).unwrap().hash, linked);
    }

    #[test]
    fn products_that_are_written_while_kr_reads_them_are_refused() {
        let (dir, file) = products();
        let write = || std::fs::write(dir.path().join(APP), "two").unwrap();
        let refused = Given::read_while(&file, write).unwrap_err().to_string();
        assert!(refused.contains("are being written; wait"), "{refused}");
        assert!(Given::read(&file).is_ok());
    }

    #[test]
    fn products_that_are_written_while_kr_checks_them_are_no_more_the_same() {
        let (dir, file) = products();
        let app = dir.path().join(APP);
        let given = Given::read(&file).unwrap();
        // The same again so far, and then something else.
        std::fs::write(&app, "one").unwrap();
        let write = || std::fs::write(&app, "two").unwrap();
        let changed = given.check_while(write).unwrap_err();
        assert!(
            changed.contains(&format!("{APP} is being written;")),
            "{changed}"
        );
        std::fs::write(&app, "one").unwrap();
        assert_eq!(given.check(), Ok(()));
    }

    #[test]
    fn every_place_dyld_is_told_to_look_counts() {
        let (dir, file) = products();
        let text = std::fs::read_to_string(&file).unwrap();
        let place = "__TESTROOT__/Debug-iphonesimulator";
        let two = text.replace(
            &format!("{place}:"),
            &format!("{place}:{place}/PackageFrameworks:"),
        );
        assert_ne!(two, text);
        std::fs::write(&file, two).unwrap();
        put(dir.path(), "PackageFrameworks/Kit.framework/Kit", "one");
        let given = Given::read(&file).unwrap();
        put(dir.path(), "PackageFrameworks/Kit.framework/Kit", "two");
        let changed = given.check().unwrap_err();
        assert!(
            changed.contains("PackageFrameworks/Kit.framework/Kit"),
            "{changed}"
        );
    }

    #[test]
    fn the_file_named_is_the_one_that_is_not_the_same() {
        let (dir, file) = products();
        put(dir.path(), "A.framework/A", "one");
        put(dir.path(), "Z.framework/Z", "one");
        let given = Given::read(&file).unwrap();
        // A rebuild writes all of them, and only the last differs.
        put(dir.path(), "A.framework/A", "one");
        std::fs::write(dir.path().join(APP), "one").unwrap();
        put(dir.path(), "Z.framework/Z", "two");
        let changed = given.check().unwrap_err();
        assert!(
            changed.contains("Z.framework/Z was written again"),
            "{changed}"
        );
    }

    #[test]
    fn a_file_with_its_old_size_and_time_is_still_read() {
        let (dir, file) = products();
        let app = dir.path().join(APP);
        let modified = std::fs::metadata(&app).unwrap().modified().unwrap();
        let given = Given::read(&file).unwrap();
        std::fs::write(&app, "two").unwrap();
        let open = std::fs::File::options().write(true).open(&app).unwrap();
        open.set_modified(modified).unwrap();
        assert!(given.check().is_err());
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
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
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
        assert!(given.check().unwrap_err().contains("cannot read"));
    }
}
