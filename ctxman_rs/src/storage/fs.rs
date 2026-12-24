use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::{content_key, is_blob_key, BlobInfo, BlobStore};
use crate::domain::BlobRef;
use crate::error::CtxmanError;

/// Publish a complete blob or snapshot. Each writer owns its sibling
/// file, including when multiple threads write the same destination. On Unix
/// only the user can read it: it holds the conversation.
pub(crate) fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let temp = path.with_file_name(format!(".ctxman-{}.tmp", ulid::Ulid::new()));
    let mut options = private_options();
    let mut file = options.write(true).create_new(true).open(&temp)?;
    let write = || {
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Options for a file that only the user can read once it is created. Windows
/// takes the rights from the directory.
pub(crate) fn private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Takes the rights of other users on Unix from a file or directory of ctxman
/// itself. Without success it stays as it is: the content is still correct.
#[cfg_attr(not(unix), allow(unused_variables))]
pub(crate) fn make_private(path: &Path, mode: u32) {
    #[cfg(unix)]
    let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
}

/// A previous write may have left a truncated or corrupt blob under this
/// key. Compare in bounded chunks instead of allocating a second copy.
fn matches_content(path: &Path, content: &[u8]) -> io::Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if file.metadata()?.len() != content.len() as u64 {
        return Ok(false);
    }
    let mut buffer = [0; 8192];
    for chunk in content.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..chunk.len()])?;
        if &buffer[..chunk.len()] != chunk {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Content-adressierter Filesystem-Store (Port von `FileSystemBlobStore.cs`, ohne
/// Tenant-Präfix): Key = sha256 (lowercase hex) des Inhalts, Ablage unter `{root}/{key}`.
/// Nur 64-stellige lowercase-hex-Keys sind adressierbar — schützt gegen Path-Traversal über
/// einen manipulierten Key (Spec §10). Dedup: gleicher Inhalt ⇒ gleicher Key ⇒ kein erneutes
/// Schreiben (Spec §7.1, immutable).
pub struct FileSystemBlobStore {
    root: PathBuf,
}

impl FileSystemBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        // An older version created it readable for others.
        make_private(&root, 0o700);
        FileSystemBlobStore { root }
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }
}

impl BlobStore for FileSystemBlobStore {
    fn put(&self, content: &[u8], content_type: &str) -> Result<BlobRef, CtxmanError> {
        std::fs::create_dir_all(&self.root)?;
        make_private(&self.root, 0o700);
        let key = content_key(content);
        let target = self.path_for(&key);

        if !matches_content(&target, content)? {
            write_atomic(&target, content)?;
        }

        Ok(BlobRef {
            store: "fs".to_string(),
            key,
            size_bytes: content.len() as u64,
            content_type: content_type.to_string(),
        })
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, CtxmanError> {
        // Spec §10: nur content-addressed Keys (sha256) sind adressierbar.
        if !is_blob_key(key) {
            return Err(CtxmanError::BlobNotFound {
                key: key.to_string(),
            });
        }
        match std::fs::read(self.path_for(key)) {
            Ok(content) => Ok(content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Err(CtxmanError::BlobNotFound {
                    key: key.to_string(),
                })
            }
            Err(err) => Err(err.into()),
        }
    }

    fn exists(&self, key: &str) -> Result<bool, CtxmanError> {
        // Spec §10: ein Nicht-sha256-Key adressiert per Definition keinen Blob ⇒ false statt
        // Pfad-Auflösung (Path-Traversal-Schutz).
        if !is_blob_key(key) {
            return Ok(false);
        }
        Ok(self.path_for(key).exists())
    }

    fn list(&self) -> Result<Vec<BlobInfo>, CtxmanError> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut infos = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // Temp-Dateien des Put-Pfads überspringen — ein Blob-Key ist immer der
            // 64-stellige lowercase-hex sha256.
            if !is_blob_key(name) {
                continue;
            }
            let meta = entry.metadata()?;
            infos.push(BlobInfo {
                key: name.to_string(),
                size_bytes: meta.len(),
                last_modified: modified_millis(&meta, entry.path().as_path()),
            });
        }
        infos.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(infos)
    }

    fn delete(&self, key: &str) -> Result<(), CtxmanError> {
        // Spec §10: nur content-addressed Keys löschen — niemals einen traversierenden Pfad.
        if !is_blob_key(key) {
            return Ok(());
        }
        // Idempotent: kein Fehler, wenn die Datei nicht existiert.
        match std::fs::remove_file(self.path_for(key)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

fn modified_millis(meta: &std::fs::Metadata, _path: &Path) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_repairs_truncated_and_same_length_corruption() {
        let dir = std::env::temp_dir().join(format!("ctxman-{}", ulid::Ulid::new()));
        let store = FileSystemBlobStore::new(&dir);
        let content = vec![42; 9000];
        let key = store.put(&content, "test").unwrap().key;
        let path = dir.join(&key);
        let mut damaged = content.clone();
        damaged[8999] = 0;
        for bad in [&damaged[..10], &damaged[..]] {
            fs::write(&path, bad).unwrap();
            assert_eq!(store.put(&content, "test").unwrap().key, key);
            assert_eq!(store.get(&key).unwrap(), content);
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
