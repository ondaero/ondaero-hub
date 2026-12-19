// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the bytes of files are: in folders of the data folder (the default), or in a bucket of an S3-compatible
//! service (a cloud hub, `ONDAERO_HUB_FILES=s3`). Who may read what is in the database and asked by the callers
//! (`http::files`, `attachments`, `transfers`); here a file is only a kind and an id the hub made.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower_http::services::ServeFile;

mod s3;

pub use s3::{Bucket, S3Config};

/// What a file is; also its folder's name, or the first part of its key in the bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// On a task, until taken off it.
    Attachment,
    /// From one device of a person to another, for a day.
    Sent,
    /// Offered to another person.
    Transfer,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Attachment, Kind::Sent, Kind::Transfer];

    pub fn folder(self) -> &'static str {
        match self {
            Kind::Attachment => "attachments",
            Kind::Sent => "files",
            Kind::Transfer => "transfers",
        }
    }
}

/// A file as the storage lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub id: String,
    pub size: u64,
    pub at: SystemTime,
}

pub struct Storage {
    /// The data folder: what is uploaded comes in here, wherever it goes then.
    data: PathBuf,
    bucket: Option<Bucket>,
}

/// Only ids the hub makes (letters, digits, `-`, `_`): nothing reaches out of the folder.
pub fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn strange() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file's id")
}

impl Storage {
    pub fn new(data: PathBuf, bucket: Option<Bucket>) -> Storage {
        Storage { data, bucket }
    }

    pub fn is_remote(&self) -> bool {
        self.bucket.is_some()
    }

    /// The data folder: its disk is what uploads fill first.
    pub fn data(&self) -> &Path {
        &self.data
    }

    fn path(&self, kind: Kind, id: &str) -> std::io::Result<PathBuf> {
        if !plain(id) {
            return Err(strange());
        }
        Ok(self.data.join(kind.folder()).join(id))
    }

    /// Where an upload is written as it comes in: on the same disk as its place, so it is moved there at once.
    pub async fn incoming(&self, kind: Kind, id: &str) -> std::io::Result<PathBuf> {
        let mut path = self.path(kind, id)?.into_os_string();
        path.push(".part");
        let path = PathBuf::from(path);
        if let Some(folder) = path.parent() {
            tokio::fs::create_dir_all(folder).await?;
        }
        Ok(path)
    }

    /// Keeps what came in at `part`; `sha256` (hex) is of its bytes.
    pub async fn keep(&self, kind: Kind, id: &str, part: &Path, size: u64, sha256: &str) -> std::io::Result<()> {
        let path = self.path(kind, id)?;
        match &self.bucket {
            None => {
                // On the disk before the database says it is there.
                let file = tokio::fs::OpenOptions::new().write(true).open(part).await?;
                file.sync_all().await?;
                drop(file);
                tokio::fs::rename(part, path).await
            }
            Some(bucket) => {
                bucket
                    .put(&format!("{}/{id}", kind.folder()), part, size, sha256)
                    .await?;
                let _ = tokio::fs::remove_file(part).await;
                Ok(())
            }
        }
    }

    /// The file as an answer, whole or the range asked for; `None` if it is not there.
    pub async fn serve(&self, kind: Kind, id: &str, headers: HeaderMap, uri: Uri) -> std::io::Result<Option<Response>> {
        let path = self.path(kind, id)?;
        if tokio::fs::metadata(&path).await.is_ok_and(|meta| meta.is_file()) {
            // Also with a bucket: a file from before it was set up, not moved yet.
            return Ok(Some(served(path, headers, uri).await));
        }
        match &self.bucket {
            Some(bucket) => bucket.get(&format!("{}/{id}", kind.folder()), &headers).await,
            None => Ok(None),
        }
    }

    /// How big it is, if it is there.
    pub async fn size(&self, kind: Kind, id: &str) -> std::io::Result<Option<u64>> {
        if let Ok(meta) = tokio::fs::metadata(self.path(kind, id)?).await {
            return Ok(Some(meta.len()));
        }
        match &self.bucket {
            Some(bucket) => bucket.size(&format!("{}/{id}", kind.folder())).await,
            None => Ok(None),
        }
    }

    /// One that is not there is fine.
    pub async fn remove(&self, kind: Kind, id: &str) -> std::io::Result<()> {
        match tokio::fs::remove_file(self.path(kind, id)?).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        match &self.bucket {
            Some(bucket) => bucket.delete(&format!("{}/{id}", kind.folder())).await,
            None => Ok(()),
        }
    }

    /// Every file of a kind. Names the hub did not make are left out (and so never removed).
    pub async fn list(&self, kind: Kind) -> std::io::Result<Vec<Kept>> {
        let mut kept = self.list_here(kind).await?;
        if let Some(bucket) = &self.bucket {
            kept.extend(bucket.list(&format!("{}/", kind.folder())).await?);
        }
        kept.retain(|file| plain(&file.id));
        Ok(kept)
    }

    /// Those in the data folder, whatever they are called.
    pub async fn list_here(&self, kind: Kind) -> std::io::Result<Vec<Kept>> {
        let folder = self.data.join(kind.folder());
        tokio::task::spawn_blocking(move || {
            let mut kept = Vec::new();
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(kept),
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                let (Ok(id), Ok(meta)) = (entry.file_name().into_string(), entry.metadata()) else {
                    continue;
                };
                if meta.is_file() {
                    let at = meta.modified().unwrap_or_else(|_| SystemTime::now());
                    let size = meta.len();
                    kept.push(Kept { id, size, at });
                }
            }
            Ok(kept)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Uploads cut off so that nothing removed them (the hub was killed): gone a day after.
    pub async fn clean_incoming(&self) -> std::io::Result<()> {
        let old = SystemTime::now() - Duration::from_secs(24 * 3600);
        for kind in Kind::ALL {
            for file in self.list_here(kind).await? {
                if file.at < old
                    && let Some(id) = file.id.strip_suffix(".part")
                    && plain(id)
                {
                    let _ = tokio::fs::remove_file(self.data.join(kind.folder()).join(&file.id)).await;
                }
            }
        }
        Ok(())
    }

    /// Moves the files of the data folder to the bucket (`ondaero-hub files move`), each removed here once the bucket
    /// has it (it checks the SHA-256, the size is asked back). How many, and how many bytes. May be stopped and run
    /// again.
    pub async fn move_to_bucket(&self) -> std::io::Result<(usize, u64)> {
        let Some(bucket) = &self.bucket else {
            return Err(std::io::Error::other(
                "files are kept in folders (ONDAERO_HUB_FILES is not s3)",
            ));
        };
        let (mut files, mut bytes) = (0, 0);
        for kind in Kind::ALL {
            for file in self.list_here(kind).await? {
                if !plain(&file.id) {
                    continue;
                }
                let path = self.path(kind, &file.id)?;
                let sha256 = sha256_of(&path).await?;
                let key = format!("{}/{}", kind.folder(), file.id);
                bucket.put(&key, &path, file.size, &sha256).await?;
                if bucket.size(&key).await? != Some(file.size) {
                    return Err(std::io::Error::other("the bucket does not have what was put there"));
                }
                tokio::fs::remove_file(&path).await?;
                files += 1;
                bytes += file.size;
            }
        }
        Ok((files, bytes))
    }
}

/// The SHA-256 of a file, in hex.
pub async fn sha256_of(path: &Path) -> std::io::Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = vec![0; 256 * 1024];
        loop {
            match file.read(&mut buffer)? {
                0 => return Ok(hex::encode(hash.finish())),
                read => hash.update(&buffer[..read]),
            }
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

/// A file of this computer served whole or in ranges, as aiohttp's `FileResponse` did.
pub async fn served(path: PathBuf, headers: HeaderMap, uri: Uri) -> Response {
    let mut request = axum::http::Request::new(Body::empty());
    *request.uri_mut() = uri;
    *request.headers_mut() = headers;
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// How a file someone put here is given: under its name, and never run as a page of the hub.
pub fn as_download(response: &mut Response, name: &str, mime: &str) {
    let headers = response.headers_mut();
    let disposition = format!("attachment; filename*=UTF-8''{}", crate::py::quote(name));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_folder_keeps_lists_and_removes() {
        let folder = tempfile::tempdir().unwrap();
        let storage = Storage::new(folder.path().to_path_buf(), None);
        let part = storage.incoming(Kind::Attachment, "abc-1").await.unwrap();
        tokio::fs::write(&part, b"hello").await.unwrap();
        let sha256 = sha256_of(&part).await.unwrap();
        storage
            .keep(Kind::Attachment, "abc-1", &part, 5, &sha256)
            .await
            .unwrap();
        assert_eq!(storage.size(Kind::Attachment, "abc-1").await.unwrap(), Some(5));
        // What the hub did not name is not its to list.
        tokio::fs::write(folder.path().join("attachments/a name.txt"), b"x")
            .await
            .unwrap();
        let listed = storage.list(Kind::Attachment).await.unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|file| (file.id.as_str(), file.size))
                .collect::<Vec<_>>(),
            [("abc-1", 5)]
        );
        storage.remove(Kind::Attachment, "abc-1").await.unwrap();
        storage.remove(Kind::Attachment, "abc-1").await.unwrap();
        assert_eq!(storage.size(Kind::Attachment, "abc-1").await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_id_never_reaches_out_of_the_folder() {
        let folder = tempfile::tempdir().unwrap();
        let storage = Storage::new(folder.path().to_path_buf(), None);
        for id in ["", "..", "../sync.db", "a/b", "a\\b", "C:x", "a.part"] {
            assert!(storage.size(Kind::Sent, id).await.is_err(), "{id}");
            assert!(storage.remove(Kind::Sent, id).await.is_err(), "{id}");
        }
    }
}
