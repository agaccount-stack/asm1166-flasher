//! Backup files. Plain `create`, `write`, `fsync` only, so that a USB stick with a FAT file
//! system works too.

use crate::{error::Error, image::sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq, Eq)]
pub struct Saved {
    pub path: PathBuf,
    pub sha256: String,
    /// The file was there already, with the same content.
    pub reused: bool,
}

/// A PCI address as part of a file name: `0000_01_00_0`.
pub fn name_part(bdf: &str) -> String {
    bdf.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

/// Refuse a name that is taken, before the card is touched.
pub fn refuse_existing(path: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(Error::refused(format!(
            "{} exists already. This tool never overwrites a file. Choose another name",
            path.display()
        ))),
        Err(_) => Ok(()),
    }
}

/// Save under the name that the user chose.
pub fn save(content: &[u8], path: &Path) -> Result<Saved, Error> {
    refuse_existing(path)?;
    create(content, path)?;
    Ok(Saved {
        path: path.to_owned(),
        sha256: sha256(content),
        reused: false,
    })
}

/// Save under a name made from the card and the content.
pub fn save_by_content(content: &[u8], folder: &Path, bdf: &str) -> Result<Saved, Error> {
    let sha256 = sha256(content);
    let name = format!("asm1166-backup-{}-{}.rom", name_part(bdf), &sha256[..12]);
    let path = folder.join(name);
    let reused = match fs::read(&path) {
        Ok(present) if present == content => true,
        Ok(_) => {
            return Err(Error::refused(format!(
                "{} exists already, but its content is not what its name says. Move it away, or choose another name with --backup",
                path.display()
            )));
        }
        Err(_) => {
            create(content, &path)?;
            false
        }
    };
    Ok(Saved {
        path,
        sha256,
        reused,
    })
}

fn create(content: &[u8], path: &Path) -> Result<(), Error> {
    let cannot = |error: io::Error| {
        Error::failed(format!(
            "the backup file {} could not be written: {error}",
            path.display()
        ))
    };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(cannot)?;
    fill(file, content, path).map_err(cannot)
}

/// Fill the new file. If anything fails, remove it: half a backup is worse than none.
fn fill(mut file: File, content: &[u8], path: &Path) -> io::Result<()> {
    let written = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| {
        if fs::read(path)? == content {
            Ok(())
        } else {
            Err(io::Error::other("it does not hold what was written to it"))
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// An empty folder that is removed at the end of the test.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("asm1166-flasher-test-{}-{number}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub fn files(&self) -> Vec<PathBuf> {
            let entries = fs::read_dir(&self.0).unwrap();
            entries.map(|entry| entry.unwrap().path()).collect()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_existing_file_is_never_overwritten() {
        let folder = Folder::new();
        let path = folder.0.join("backup.rom");
        let saved = save(&[1, 2, 3], &path).unwrap();
        assert_eq!(
            saved.sha256,
            "039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81"
        );
        assert!(matches!(save(&[4], &path), Err(Error::Refused(_))));
        // Also if the file appears between the check and the creation.
        assert!(create(&[4], &path).is_err());
        assert_eq!(fs::read(&path).unwrap(), [1, 2, 3]);
    }

    #[test]
    fn the_name_by_content_is_used_again_only_for_the_same_content() {
        let folder = Folder::new();
        let first = save_by_content(&[1, 2, 3], &folder.0, "0000:01:00.0").unwrap();
        assert_eq!(
            first.path.file_name().unwrap(),
            "asm1166-backup-0000_01_00_0-039058c6f2c0.rom"
        );
        assert!(!first.reused);
        let second = save_by_content(&[1, 2, 3], &folder.0, "0000:01:00.0").unwrap();
        assert!(second.reused && second.path == first.path);
        fs::write(&first.path, [1, 2]).unwrap();
        let error = save_by_content(&[1, 2, 3], &folder.0, "0000:01:00.0").unwrap_err();
        assert!(matches!(error, Error::Refused(_)), "{error}");
        assert_eq!(fs::read(&first.path).unwrap(), [1, 2]);
    }

    #[test]
    fn a_file_that_could_not_be_filled_is_removed() {
        let folder = Folder::new();
        let path = folder.0.join("backup.rom");
        fs::write(&path, []).unwrap();
        // Opened for reading only, so writing fails.
        assert!(fill(File::open(&path).unwrap(), &[1], &path).is_err());
        assert_eq!(folder.files(), Vec::<PathBuf>::new());
    }
}
