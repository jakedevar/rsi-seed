use crate::error::DaemonError;
use crate::store::Store;
use rsi_common::asset_fs::AssetDir;
use rsi_common::input_assets::base64_len_bound;
use rsi_common::media_metadata::{MediaError, strip_metadata};
use rsi_common::remote_manager_v2::{
    IDEMPOTENCY_PREFIX, MAX_ATTACHMENT_BYTES, MAX_MEDIA_DIR_BYTES, MAX_MEDIA_DIR_FILES,
    MEDIA_SUBDIR, REFUSAL_ATTACHMENT_NOT_FOUND, REFUSAL_IDEMPOTENCY_CONFLICT,
    REFUSAL_INVALID_MEDIA, REFUSAL_INVALID_MESSAGE, REFUSAL_SEAT_NOT_LIVE,
    REFUSAL_SEAT_OUT_OF_SCOPE, REFUSAL_STORAGE_FULL, REFUSAL_TOO_LARGE, REFUSAL_UNSUPPORTED_TYPE,
    SendMessageReceiptV2, SendMessageRequestV2, UploadAttachmentReceiptV2,
    UploadAttachmentRequestV2, media_extension, message_with_attachments, valid_attachment_id,
    valid_send,
};
use rsi_common::rpc::RpcRequest;
use rsid_store_dag::prelude::RemoteManagerStore;
use serde::Deserialize as _;
use sha2::{Digest, Sha256};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug)]
pub enum MediaStoreError {
    Refused(&'static str),
    Io(io::Error),
}

impl From<io::Error> for MediaStoreError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::StorageFull {
            return Self::Refused(REFUSAL_STORAGE_FULL);
        }
        Self::Io(error)
    }
}

#[must_use]
pub fn default_media_dir() -> PathBuf {
    rsi_common::identity::data_path("paste", "paste").join(MEDIA_SUBDIR)
}

#[must_use]
pub fn media_dir_beside(paste_upload_dir: &Path) -> PathBuf {
    paste_upload_dir.with_file_name(MEDIA_SUBDIR)
}

fn invalid_dir() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "media directory needs a paste parent",
    )
}

fn create_media_dir(dir: &Path) -> io::Result<AssetDir> {
    let paste = dir.parent().ok_or_else(invalid_dir)?;
    let data_root = paste.parent().ok_or_else(invalid_dir)?;
    let root = AssetDir::create_data_root(data_root)?;
    let paste = root.create_dir(Path::new(paste.file_name().ok_or_else(invalid_dir)?))?;
    paste.create_dir(Path::new(dir.file_name().ok_or_else(invalid_dir)?))
}

fn open_media_dir(dir: &Path) -> io::Result<AssetDir> {
    let paste = dir.parent().ok_or_else(invalid_dir)?;
    let data_root = paste.parent().ok_or_else(invalid_dir)?.canonicalize()?;
    AssetDir::open(&data_root)?.open_dir(Path::new(
        &Path::new(paste.file_name().ok_or_else(invalid_dir)?)
            .join(dir.file_name().ok_or_else(invalid_dir)?),
    ))
}

fn holds_exactly(dir: &AssetDir, name: &Path, bytes: &[u8]) -> bool {
    let Ok(file) = dir.read_file(name) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|meta| meta.len() == bytes.len() as u64)
    {
        return false;
    }
    let mut existing = Vec::new();
    let same = (&file)
        .take(bytes.len() as u64 + 1)
        .read_to_end(&mut existing)
        .is_ok_and(|_| existing == bytes);
    if same {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    same
}

fn usage(dir: &AssetDir) -> io::Result<(usize, u64)> {
    let names = dir.entries(MAX_MEDIA_DIR_FILES)?;
    let mut total = 0u64;
    for name in &names {
        if let Ok(file) = dir.read_file(Path::new(name)) {
            total = total.saturating_add(file.metadata()?.len());
        }
    }
    Ok((names.len(), total))
}

/// # Errors
/// `Refused` with a `REFUSAL_*` code for a type, size, structure or storage-bound refusal; `Io` when the directory cannot be written.
pub fn store_attachment(
    dir: &Path,
    mime: &str,
    bytes: &[u8],
) -> Result<UploadAttachmentReceiptV2, MediaStoreError> {
    let ext = media_extension(mime).ok_or(MediaStoreError::Refused(REFUSAL_UNSUPPORTED_TYPE))?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(MediaStoreError::Refused(REFUSAL_TOO_LARGE));
    }
    let cleaned = strip_metadata(mime, bytes).map_err(|error| {
        MediaStoreError::Refused(match error {
            MediaError::Unsupported => REFUSAL_UNSUPPORTED_TYPE,
            MediaError::Mismatch | MediaError::Malformed => REFUSAL_INVALID_MEDIA,
        })
    })?;
    let sha256 = hex::encode(Sha256::digest(&cleaned.bytes));
    let name = format!("{sha256}.{ext}");
    let receipt = |reused| UploadAttachmentReceiptV2 {
        attachment_id: name.clone(),
        mime: mime.to_owned(),
        bytes: cleaned.bytes.len() as u64,
        sha256: sha256.clone(),
        metadata_removed: cleaned.removed,
        reused,
    };
    let _guard = crate::paste_retention::lock();
    let handle = create_media_dir(dir)?;
    if holds_exactly(&handle, Path::new(&name), &cleaned.bytes) {
        return Ok(receipt(true));
    }
    let (files, total) = usage(&handle)?;
    if files >= MAX_MEDIA_DIR_FILES
        || total.saturating_add(cleaned.bytes.len() as u64) > MAX_MEDIA_DIR_BYTES
    {
        return Err(MediaStoreError::Refused(REFUSAL_STORAGE_FULL));
    }
    let temp = PathBuf::from(format!(".upload-{}.tmp", uuid::Uuid::new_v4()));
    let written = handle
        .create_file(&temp)
        .and_then(|mut file| {
            file.write_all(&cleaned.bytes)?;
            file.sync_all()
        })
        .and_then(|()| handle.rename(&temp, Path::new(&name)));
    if let Err(error) = written {
        let _ = handle.remove_file(&temp);
        return Err(error.into());
    }
    Ok(receipt(false))
}

#[must_use]
pub fn attachment_path(dir: &Path, id: &str) -> Option<PathBuf> {
    if !valid_attachment_id(id) {
        return None;
    }
    let handle = open_media_dir(dir).ok()?;
    let file = handle.read_file(Path::new(id)).ok()?;
    let _ = file.set_modified(std::time::SystemTime::now());
    Some(dir.join(id))
}

fn refusal(code: &str) -> DaemonError {
    DaemonError::PolicyDenied(code.to_owned())
}

// #2962: queued exactly as the TUI does; the namespaced key makes a gateway retry replay the row.
/// # Errors
/// `PolicyDenied` with a `REFUSAL_*` code for a bad request, a non-manager seat or a reused key.
pub fn send_message(
    store: &mut Store,
    request: &SendMessageRequestV2,
    attachment_paths: &[String],
) -> crate::error::Result<SendMessageReceiptV2> {
    if !valid_send(&request.text, &request.attachments)
        || attachment_paths.len() != request.attachments.len()
    {
        return Err(refusal(REFUSAL_INVALID_MESSAGE));
    }
    let content = message_with_attachments(&request.text, attachment_paths);
    if content.len() > rsi_common::remote_manager_v2::MAX_MESSAGE_BYTES {
        return Err(refusal(REFUSAL_INVALID_MESSAGE));
    }
    if store
        .remote_manager_seat_role(request.project_id, request.seat_session_id)?
        .is_none()
    {
        return Err(refusal(REFUSAL_SEAT_OUT_OF_SCOPE));
    }
    let key = format!("{IDEMPOTENCY_PREFIX}{}", request.idempotency_key);
    let started = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let message = store
        .queue_operator_message(request.seat_session_id, &content, &key)
        .map_err(|error| match error {
            DaemonError::InvalidParam(text) if text.contains("reused with different content") => {
                refusal(REFUSAL_IDEMPOTENCY_CONFLICT)
            }
            DaemonError::InvalidParam(_) => refusal(REFUSAL_SEAT_NOT_LIVE),
            other => other,
        })?;
    let value = serde_json::to_value(&message)?;
    let created_at = value["created_at"].as_str().unwrap_or_default().to_owned();
    Ok(SendMessageReceiptV2 {
        message_id: message.id,
        seat_session_id: request.seat_session_id,
        state: message.state,
        deduplicated: created_at.as_str() < started.as_str(),
        created_at,
    })
}

pub fn attachment_paths(
    media_dir: &std::path::Path,
    request: &SendMessageRequestV2,
) -> crate::error::Result<Vec<String>> {
    if !valid_send(&request.text, &request.attachments) {
        return Err(refusal(REFUSAL_INVALID_MESSAGE));
    }
    let _guard = crate::paste_retention::lock();
    request
        .attachments
        .iter()
        .map(|id| {
            attachment_path(media_dir, id)
                .map(|path| path.to_string_lossy().into_owned())
                .ok_or_else(|| refusal(REFUSAL_ATTACHMENT_NOT_FOUND))
        })
        .collect()
}

pub fn parse_upload(rpc: &RpcRequest) -> crate::error::Result<UploadAttachmentRequestV2> {
    let invalid = || DaemonError::InvalidParam("remote_upload_invalid".into());
    if rpc.session_token.is_some() || rpc.jsonrpc != "2.0" {
        return Err(invalid());
    }
    let request = UploadAttachmentRequestV2::deserialize(&rpc.params).map_err(|_| invalid())?;
    if request.data_base64.len() > base64_len_bound(MAX_ATTACHMENT_BYTES) {
        return Err(refusal(REFUSAL_TOO_LARGE));
    }
    Ok(request)
}

pub fn upload_seat_check(
    store: &Store,
    request: &UploadAttachmentRequestV2,
) -> crate::error::Result<()> {
    if store
        .remote_manager_seat_role(request.project_id, request.seat_session_id)?
        .is_none()
    {
        return Err(refusal(REFUSAL_SEAT_OUT_OF_SCOPE));
    }
    Ok(())
}

pub fn decode_upload(request: &UploadAttachmentRequestV2) -> crate::error::Result<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(request.data_base64.as_bytes())
        .map_err(|_| refusal(REFUSAL_INVALID_MEDIA))
}

fn media_refusal(error: MediaStoreError) -> DaemonError {
    match error {
        MediaStoreError::Refused(code) => refusal(code),
        MediaStoreError::Io(error) => DaemonError::Process(format!("remote media store: {error}")),
    }
}

// #2962: the write's params are tokenless, JSON-RPC 2.0 and strict.
pub fn parse_send(rpc: &RpcRequest) -> crate::error::Result<SendMessageRequestV2> {
    if rpc.session_token.is_some()
        || rpc.jsonrpc != "2.0"
        || serde_json::to_vec(&rpc.params)?.len() > rsi_common::remote_manager_v2::MAX_MESSAGE_BODY
    {
        return Err(DaemonError::InvalidParam("remote_message_invalid".into()));
    }
    serde_json::from_value(rpc.params.clone())
        .map_err(|_| DaemonError::InvalidParam("remote_message_invalid".into()))
}

pub async fn send_manager_message(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    paste_dir: &Path,
    request: &RpcRequest,
) -> crate::error::Result<serde_json::Value> {
    let params = parse_send(request)?;
    let media_dir = media_dir_beside(paste_dir);
    let mut held = Arc::clone(store).lock_owned().await;
    let receipt = tokio::task::spawn_blocking(move || {
        let paths = attachment_paths(&media_dir, &params)?;
        send_message(&mut held, &params, &paths)
    })
    .await
    .map_err(|e| DaemonError::Process(e.to_string()))??;
    Ok(serde_json::to_value(receipt)?)
}

pub async fn upload_attachment(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    paste_dir: &Path,
    request: &RpcRequest,
) -> crate::error::Result<serde_json::Value> {
    let params = parse_upload(request)?;
    {
        let store = store.lock().await;
        upload_seat_check(&store, &params)?;
    }
    let media_dir = media_dir_beside(paste_dir);
    let stored = {
        let dir = media_dir.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = decode_upload(&params)?;
            store_attachment(&dir, &params.mime, &bytes).map_err(media_refusal)
        })
        .await
        .map_err(|e| DaemonError::Process(e.to_string()))?
    };
    let full =
        matches!(&stored, Err(DaemonError::PolicyDenied(code)) if code == REFUSAL_STORAGE_FULL);
    if full || stored.is_ok() {
        let full_pass = full
            .then(|| crate::paste_retention::claim_storage_full_pass(store, media_dir.clone()))
            .flatten();
        let store = Arc::clone(store);
        tokio::spawn(async move {
            if let Some(pass) = full_pass {
                pass.await;
            } else if !full {
                crate::paste_retention::prune_after_upload(&store, media_dir.clone()).await;
            }
            reconcile_storage_notice_of(&store, &media_dir).await;
        });
    }
    Ok(serde_json::to_value(stored?)?)
}

pub const STORAGE_NOTICE_RAISE_PERCENT: u64 = 80;
pub const STORAGE_NOTICE_CLEAR_PERCENT: u64 = 70;
pub const STORAGE_NOTICE_SETTING_KEY: &str = "remote_media_storage_notice_todo_key";
pub const STORAGE_NOTICE_TODO_PREFIX: &str = "remote-media-storage-high:";
const STORAGE_NOTICE_PRIORITY: u8 = 2;
const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageNotice {
    Raised,
    Cleared,
    Unchanged,
}

#[must_use]
pub fn storage_percent(files: usize, bytes: u64) -> u64 {
    let by_bytes = bytes.saturating_mul(100) / MAX_MEDIA_DIR_BYTES;
    let by_files = (files as u64).saturating_mul(100) / MAX_MEDIA_DIR_FILES as u64;
    by_bytes.max(by_files)
}

/// # Errors
/// An I/O error other than a missing directory.
pub fn storage_usage(dir: &Path) -> io::Result<(usize, u64)> {
    let _guard = crate::paste_retention::lock();
    match open_media_dir(dir) {
        Ok(handle) => usage(&handle),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((0, 0)),
        Err(error) => Err(error),
    }
}

/// # Errors
/// A persistence error reading the crossing marker or writing the to-do.
pub fn reconcile_storage_notice(
    store: &Store,
    files: usize,
    bytes: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> crate::error::Result<StorageNotice> {
    reconcile_storage_notice_marked(store, files, bytes, now, &|store, key| {
        store.set_daemon_setting(STORAGE_NOTICE_SETTING_KEY, key)
    })
}

type MarkerWrite = dyn Fn(&Store, &str) -> crate::error::Result<()>;

fn reconcile_storage_notice_marked(
    store: &Store,
    files: usize,
    bytes: u64,
    now: chrono::DateTime<chrono::Utc>,
    write_marker: &MarkerWrite,
) -> crate::error::Result<StorageNotice> {
    let percent = storage_percent(files, bytes);
    store.with_notice_transaction(|store| {
        let open = store
            .get_daemon_setting(STORAGE_NOTICE_SETTING_KEY)?
            .filter(|key| !key.is_empty());
        match open {
            None if percent >= STORAGE_NOTICE_RAISE_PERCENT => {
                let key = format!(
                    "{STORAGE_NOTICE_TODO_PREFIX}{}",
                    now.format("%Y%m%dT%H%M%S%.9fZ")
                );
                let title = format!(
                    "RSI Remote media storage is {percent}% full: {} of {} MiB, {files} of {MAX_MEDIA_DIR_FILES} files",
                    bytes / MIB,
                    MAX_MEDIA_DIR_BYTES / MIB
                );
                let how = format!(
                    "New Remote uploads are refused storage_full once the bound is reached. Named media is never removed automatically; abandoned uploads go after 7 days. To free space, set Settings > Remote > Keep referenced Remote media (days) ({}), or remove files you no longer need from the Remote media directory. This item closes itself when usage falls below {STORAGE_NOTICE_CLEAR_PERCENT}%.",
                    rsid_core::remote_media_retention_setting::FIELD
                );
                store.operator_todo_system_notice(
                    &key,
                    None,
                    &title,
                    &how,
                    STORAGE_NOTICE_PRIORITY,
                )?;
                write_marker(store, &key)?;
                Ok(StorageNotice::Raised)
            }
            Some(key) if percent < STORAGE_NOTICE_CLEAR_PERCENT => {
                let note = format!("resolved: Remote media storage fell to {percent}% of its bound");
                if let Err(error) = store.operator_todo_system_resolve(&key, &note) {
                    if !error
                        .to_string()
                        .contains(rsi_common::operator_todos::OPERATOR_TODO_NOT_FOUND)
                    {
                        return Err(error);
                    }
                }
                write_marker(store, "")?;
                Ok(StorageNotice::Cleared)
            }
            _ => Ok(StorageNotice::Unchanged),
        }
    })
}

static STORAGE_NOTICE_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn reconcile_storage_notice_of(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    media_dir: &Path,
) -> Option<StorageNotice> {
    let dir = media_dir.to_path_buf();
    reconcile_storage_notice_sampled(store, move || storage_usage(&dir)).await
}

async fn reconcile_storage_notice_sampled(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    sample: impl FnOnce() -> io::Result<(usize, u64)> + Send + 'static,
) -> Option<StorageNotice> {
    let _serial = STORAGE_NOTICE_SERIAL.lock().await;
    let usage = match tokio::task::spawn_blocking(sample).await {
        Ok(Ok(usage)) => usage,
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "Remote media storage usage unreadable");
            return None;
        }
        Err(error) => {
            tracing::warn!(error = %error, "Remote media storage usage read panicked");
            return None;
        }
    };
    let store = store.lock().await;
    match reconcile_storage_notice(&store, usage.0, usage.1, chrono::Utc::now()) {
        Ok(change) => {
            if change != StorageNotice::Unchanged {
                tracing::info!(
                    ?change,
                    files = usage.0,
                    bytes = usage.1,
                    "Remote media storage notice"
                );
            }
            Some(change)
        }
        Err(error) => {
            tracing::warn!(error = %error, "Remote media storage notice not written");
            None
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rsi_common::operator_todos::OperatorTodoStatusV1;

    fn png(pixels: &[u8], text: &[u8]) -> Vec<u8> {
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut chunk = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
            chunk.extend_from_slice(kind);
            chunk.extend_from_slice(data);
            chunk.extend_from_slice(&[0; 4]);
            chunk
        };
        let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
        file.extend(chunk(b"IHDR", &[0; 13]));
        if !text.is_empty() {
            file.extend(chunk(b"tEXt", text));
        }
        file.extend(chunk(b"IDAT", pixels));
        file.extend(chunk(b"IEND", b""));
        file
    }

    fn media_dir(fixture: &tempfile::TempDir) -> PathBuf {
        fixture.path().join("home/.rsi/paste/remote")
    }

    #[test]
    fn an_upload_is_stored_cleaned_under_its_content_name_and_a_retry_reuses_it() {
        let fixture = tempfile::TempDir::new().unwrap();
        let dir = media_dir(&fixture);
        let dirty = png(b"pixels", b"GPS\0here");
        let first = store_attachment(&dir, "image/png", &dirty).unwrap();
        assert!(first.metadata_removed);
        assert!(!first.reused);
        assert_eq!(first.attachment_id, format!("{}.png", first.sha256));
        let stored = std::fs::read(dir.join(&first.attachment_id)).unwrap();
        assert_eq!(stored, png(b"pixels", b""));
        assert_eq!(first.bytes, stored.len() as u64);
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(&first.attachment_id)), 0o600);
        let again = store_attachment(&dir, "image/png", &dirty).unwrap();
        assert!(again.reused);
        assert_eq!(again.attachment_id, first.attachment_id);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(
            attachment_path(&dir, &first.attachment_id),
            Some(dir.join(&first.attachment_id))
        );
    }

    #[test]
    fn attachment_ids_resolve_inside_the_retention_lock() {
        let fixture = tempfile::TempDir::new().unwrap();
        let dir = media_dir(&fixture);
        let stored = store_attachment(&dir, "image/png", &png(b"p", b"")).unwrap();
        let request = SendMessageRequestV2 {
            project_id: uuid::Uuid::new_v4(),
            seat_session_id: uuid::Uuid::new_v4(),
            text: "see".into(),
            idempotency_key: uuid::Uuid::new_v4(),
            attachments: vec![stored.attachment_id.clone()],
        };
        let (sent, resolved) = std::sync::mpsc::channel();
        let held = crate::paste_retention::lock();
        let resolver = {
            let dir = dir.clone();
            std::thread::spawn(move || sent.send(attachment_paths(&dir, &request)).unwrap())
        };
        assert!(
            resolved
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        );
        drop(held);
        let paths = resolved
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
            .unwrap();
        resolver.join().unwrap();
        assert_eq!(
            paths,
            vec![
                dir.join(&stored.attachment_id)
                    .to_string_lossy()
                    .into_owned()
            ]
        );
    }

    #[test]
    fn wrong_type_oversize_and_malformed_uploads_store_nothing() {
        let fixture = tempfile::TempDir::new().unwrap();
        let dir = media_dir(&fixture);
        let refused = |mime: &str, bytes: &[u8]| match store_attachment(&dir, mime, bytes) {
            Err(MediaStoreError::Refused(code)) => code,
            other => panic!("{other:?}"),
        };
        let good = png(b"p", b"");
        assert_eq!(refused("image/heic", &good), REFUSAL_UNSUPPORTED_TYPE);
        assert_eq!(refused("image/jpeg", &good), REFUSAL_INVALID_MEDIA);
        assert_eq!(refused("image/png", b"not an image"), REFUSAL_INVALID_MEDIA);
        assert_eq!(
            refused("image/png", &good[..good.len() - 12]),
            REFUSAL_INVALID_MEDIA
        );
        let mut huge = good.clone();
        huge.resize(MAX_ATTACHMENT_BYTES + 1, 0);
        assert_eq!(refused("image/png", &huge), REFUSAL_TOO_LARGE);
        assert!(!dir.exists() || std::fs::read_dir(&dir).unwrap().count() == 0);
    }

    #[test]
    fn a_full_directory_refuses_new_uploads_and_removes_nothing() {
        let fixture = tempfile::TempDir::new().unwrap();
        let dir = media_dir(&fixture);
        let kept = store_attachment(&dir, "image/png", &png(b"first", b"")).unwrap();
        for i in 0..MAX_MEDIA_DIR_FILES - 1 {
            std::fs::write(dir.join(format!("filler-{i}")), b"x").unwrap();
        }
        match store_attachment(&dir, "image/png", &png(b"second", b"")) {
            Err(MediaStoreError::Refused(code)) => assert_eq!(code, REFUSAL_STORAGE_FULL),
            other => panic!("{other:?}"),
        }
        assert!(dir.join(&kept.attachment_id).is_file());
        let replay = store_attachment(&dir, "image/png", &png(b"first", b"")).unwrap();
        assert!(replay.reused);
    }

    #[test]
    fn a_disk_full_write_error_is_the_storage_full_refusal_and_other_io_stays_io() {
        let full = MediaStoreError::from(io::Error::from(io::ErrorKind::StorageFull));
        assert!(matches!(full, MediaStoreError::Refused(code) if code == REFUSAL_STORAGE_FULL));
        let denied = MediaStoreError::from(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(matches!(denied, MediaStoreError::Io(_)));
        assert!(matches!(
            media_refusal(MediaStoreError::from(io::Error::from(io::ErrorKind::StorageFull))),
            DaemonError::PolicyDenied(code) if code == REFUSAL_STORAGE_FULL
        ));
    }

    #[test]
    fn only_a_stored_regular_file_with_a_content_name_resolves() {
        let fixture = tempfile::TempDir::new().unwrap();
        let dir = media_dir(&fixture);
        let stored = store_attachment(&dir, "image/png", &png(b"p", b"")).unwrap();
        let outside = fixture.path().join("secret.png");
        std::fs::write(&outside, b"secret").unwrap();
        let linked = format!("{}.png", "a".repeat(64));
        std::os::unix::fs::symlink(&outside, dir.join(&linked)).unwrap();
        assert_eq!(attachment_path(&dir, &linked), None);
        assert_eq!(
            attachment_path(&dir, &format!("{}.png", "b".repeat(64))),
            None
        );
        assert_eq!(attachment_path(&dir, "../secret.png"), None);
        assert_eq!(
            attachment_path(&dir, &format!("../remote/{}", stored.attachment_id)),
            None
        );
        assert!(attachment_path(&dir, &stored.attachment_id).is_some());
    }

    fn open_notice_keys(store: &Store) -> Vec<String> {
        store
            .operator_todo_open_system_keys(STORAGE_NOTICE_TODO_PREFIX)
            .unwrap()
    }

    fn at_utc(stamp: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn bytes_at(percent: u64) -> u64 {
        (MAX_MEDIA_DIR_BYTES * percent).div_ceil(100)
    }

    #[test]
    fn storage_percent_is_the_fuller_of_bytes_and_files() {
        assert_eq!(storage_percent(0, 0), 0);
        assert_eq!(storage_percent(0, MAX_MEDIA_DIR_BYTES), 100);
        assert_eq!(storage_percent(MAX_MEDIA_DIR_FILES * 4 / 5, 0), 80);
        assert_eq!(storage_percent(1, bytes_at(81)), 81);
        assert_eq!(storage_percent(1, bytes_at(81) - 1), 80);
    }

    #[test]
    fn the_storage_notice_is_raised_once_per_crossing_and_cleared_with_hysteresis() {
        let store = Store::open_in_memory().unwrap();
        let now = at_utc("2000-01-01T00:00:00Z");
        let at = |percent| reconcile_storage_notice(&store, 1, bytes_at(percent), now).unwrap();

        assert_eq!(at(79), StorageNotice::Unchanged);
        assert!(open_notice_keys(&store).is_empty());

        assert_eq!(at(81), StorageNotice::Raised);
        let raised = open_notice_keys(&store);
        assert_eq!(raised.len(), 1);
        let todo = store.operator_todo_list(None).unwrap();
        let item = todo
            .open
            .iter()
            .find(|item| item.todo_key == raised[0])
            .unwrap();
        assert!(item.title.contains("81% full"), "{}", item.title);
        assert!(
            item.how
                .contains(rsid_core::remote_media_retention_setting::FIELD)
        );

        for percent in [81, 95, 100, 75, 70] {
            assert_eq!(at(percent), StorageNotice::Unchanged, "{percent}%");
        }
        assert_eq!(open_notice_keys(&store), raised, "one notice per crossing");

        assert_eq!(at(69), StorageNotice::Cleared);
        assert!(open_notice_keys(&store).is_empty());
        let closed = store.operator_todo_list(Some(now)).unwrap();
        assert!(
            closed
                .recently_closed
                .iter()
                .any(|item| item.todo_key == raised[0] && item.status == OperatorTodoStatusV1::Done)
        );
        assert_eq!(at(60), StorageNotice::Unchanged);

        let later = at_utc("2000-01-01T00:00:01Z");
        assert_eq!(
            reconcile_storage_notice(&store, 1, bytes_at(85), later).unwrap(),
            StorageNotice::Raised
        );
        let again = open_notice_keys(&store);
        assert_eq!(again.len(), 1);
        assert_ne!(again, raised, "a new crossing raises a new notice");
    }

    #[test]
    fn a_dismissed_storage_notice_stays_dismissed_until_usage_clears() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("seed.db");
        let now = at_utc("2000-01-01T00:00:00Z");
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(
                reconcile_storage_notice(&store, MAX_MEDIA_DIR_FILES * 9 / 10, 0, now).unwrap(),
                StorageNotice::Raised
            );
            let id = store.operator_todo_list(None).unwrap().open[0].id;
            store
                .operator_todo_operator_close(
                    &rsi_common::operator_todos::OperatorTodoCloseRequestV1 {
                        todo_id: id,
                        status: OperatorTodoStatusV1::Dismissed,
                        note: None,
                        observed: false,
                    },
                    None,
                )
                .unwrap();
        }
        let restarted = Store::open(&path).unwrap();
        assert_eq!(
            reconcile_storage_notice(&restarted, MAX_MEDIA_DIR_FILES * 9 / 10, 0, now).unwrap(),
            StorageNotice::Unchanged,
            "neither the dismissal nor a restart re-raises it"
        );
        assert!(open_notice_keys(&restarted).is_empty());
        assert_eq!(
            reconcile_storage_notice(&restarted, 0, 0, now).unwrap(),
            StorageNotice::Cleared
        );
        assert_eq!(
            reconcile_storage_notice(&restarted, 0, bytes_at(90), at_utc("2000-01-01T00:00:01Z"))
                .unwrap(),
            StorageNotice::Raised
        );
    }

    #[test]
    fn a_failed_marker_write_rolls_the_raised_notice_back() {
        let store = Store::open_in_memory().unwrap();
        let now = at_utc("2000-01-01T00:00:00Z");
        let refused = reconcile_storage_notice_marked(&store, 1, bytes_at(90), now, &|_, _| {
            Err(DaemonError::Store("injected marker write failure".into()))
        });
        assert!(refused.is_err());
        assert!(open_notice_keys(&store).is_empty(), "the to-do rolled back");
        assert_eq!(
            store
                .get_daemon_setting(STORAGE_NOTICE_SETTING_KEY)
                .unwrap(),
            None
        );

        assert_eq!(
            reconcile_storage_notice(&store, 1, bytes_at(90), now).unwrap(),
            StorageNotice::Raised
        );
        assert_eq!(
            open_notice_keys(&store).len(),
            1,
            "one notice after the retry"
        );

        let refused = reconcile_storage_notice_marked(&store, 1, 0, now, &|_, _| {
            Err(DaemonError::Store("injected marker write failure".into()))
        });
        assert!(refused.is_err());
        assert_eq!(open_notice_keys(&store).len(), 1, "the resolve rolled back");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interleaved_reconciliations_end_on_the_newest_sample() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let store = Arc::new(rsid_core::store_lock::Mutex::new(
            Store::open_in_memory().unwrap(),
        ));
        let (sampled_tx, sampled_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let older = {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                reconcile_storage_notice_sampled(&store, move || {
                    sampled_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok((1, bytes_at(90)))
                })
                .await
            })
        };
        tokio::task::spawn_blocking(move || sampled_rx.recv().unwrap())
            .await
            .unwrap();
        let newer_sampled = Arc::new(AtomicBool::new(false));
        let newer = {
            let store = Arc::clone(&store);
            let newer_sampled = Arc::clone(&newer_sampled);
            tokio::spawn(async move {
                reconcile_storage_notice_sampled(&store, move || {
                    newer_sampled.store(true, Ordering::SeqCst);
                    Ok((0, 0))
                })
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !newer_sampled.load(Ordering::SeqCst),
            "the newer sample waits for the older reconciliation"
        );
        release_tx.send(()).unwrap();
        assert_eq!(older.await.unwrap(), Some(StorageNotice::Raised));
        assert_eq!(newer.await.unwrap(), Some(StorageNotice::Cleared));
        let store = store.lock().await;
        assert!(open_notice_keys(&store).is_empty());
        assert_eq!(
            store
                .get_daemon_setting(STORAGE_NOTICE_SETTING_KEY)
                .unwrap()
                .as_deref(),
            Some("")
        );
    }

    #[test]
    fn storage_usage_counts_the_media_directory() {
        let fixture = tempfile::TempDir::new().unwrap();
        let dir = media_dir(&fixture);
        assert_eq!(storage_usage(&dir).unwrap(), (0, 0));
        let stored = store_attachment(&dir, "image/png", &png(b"usage", b"")).unwrap();
        assert_eq!(storage_usage(&dir).unwrap(), (1, stored.bytes));
    }
}
