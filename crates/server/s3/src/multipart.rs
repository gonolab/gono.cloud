//! Multipart uploads.
//!
//! - **Staging**: `CreateMultipartUpload` records the upload (`s3_uploads`) with the metadata of
//!   the object to create and a server-chosen id. Each part is received into `tmp/` like a
//!   `PutObject` body ([`crate::upload`]) and renamed into `s3-uploads/<upload id>/` under a name
//!   of its own (`<part>.<random>`), so a part uploaded twice at once never pairs one file with
//!   the other's ETag; the replaced file is removed.
//! - **Completion** checks the part list against what arrived (ascending part numbers, matching
//!   ETags, every part but the last at least 5 MiB, as in S3), then answers `200` right away and
//!   assembles the parts in `tmp/` while s3s keeps the connection alive with whitespace: the
//!   first part's file becomes the start of the object (renamed, not copied) and the others are
//!   appended, on Linux in the kernel (`copy_file_range`, which shares the data on file systems
//!   with reflinks such as XFS and btrfs). If the object is not installed after all, the first
//!   part is cut back and put back, so the upload can still be completed. The
//!   object is installed like a `PutObject` (WebDAV locks, conditions), its ETag is the MD5 of
//!   the part MD5s followed by `-<parts>`, and the upload ends. While one completion runs, the
//!   upload takes no parts and no second completion. `If-Match` and `If-None-Match` are checked
//!   before the answer starts, so a failed condition is a real `412` (the install checks them
//!   again).
//! - **Checksums** ([`crate::checksums`]): an upload created with a checksum algorithm gets
//!   every part's checksum in it (computed here, and compared with what the client sent), and
//!   its completion the object's checksum derived from the parts (`COMPOSITE` or
//!   `FULL_OBJECT`), compared with the one the completion names. The object keeps its parts'
//!   sizes and checksums, for `partNumber` reads and `GetObjectAttributes`.
//! - **Repeated completions**: a completed upload is kept, without parts, for
//!   [`COMPLETED_KEEP`], and a completion of it with the same parts answers as the first did,
//!   as in S3, so that a client retrying after a lost answer does not fail. Every other
//!   operation takes it for gone (`NoSuchUpload`).
//! - **Expiry**: an upload expires `s3.multipart_ttl_secs` after its last part (or its
//!   creation); [`purge`], run by a background task, removes it, and staging directories that
//!   belong to no upload.

use std::{
    io::{Read as _, Write as _},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gono_server_core::{
    db,
    meta::{Checksum, ObjectMeta, ObjectPart},
    s3::{self, Bucket, Upload, UploadPart},
};
use gono_server_dav::ObjectError;
use rand::RngExt as _;
use s3s::{
    S3Error, S3ErrorCode, S3Request, S3Response, S3Result,
    crypto::{Checksum as _, Md5},
    dto::{self, ETag, Timestamp},
    s3_error,
};
use serde_json::{Map, Value, json};

use crate::{
    access::{Authorized, Caller},
    checksums::UploadChecksum,
    error,
    keys::{self, Target},
    ops::GonoS3,
    state::S3State,
    upload,
};

/// Smallest part but the last, as in S3.
pub const MIN_PART_BYTES: u64 = 5 * 1024 * 1024;

/// Most parts of an upload.
const MAX_PARTS: i32 = 10_000;

/// Most parts or uploads in one listing.
const MAX_LISTED: usize = 1000;

/// How long a completed upload is kept for repeated completions.
const COMPLETED_KEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// Staging directories without an upload are left alone this long, so that a part that is
/// being renamed in is never taken for an orphan.
const ORPHAN_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

fn authorized<T>(req: &S3Request<T>) -> S3Result<Authorized> {
    req.extensions
        .get::<Authorized>()
        .cloned()
        .ok_or_else(|| s3_error!(InternalError, "the access check did not run"))
}

fn timestamp_from_secs(seconds: i64) -> Timestamp {
    Timestamp::from(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).unwrap_or(0)))
}

/// The metadata of the object to create and the upload's checksum, as stored with the upload.
fn meta_to_json(meta: &ObjectMeta, checksum: Option<UploadChecksum>) -> String {
    let user: Map<String, Value> = meta
        .user_meta
        .iter()
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();
    json!({
        "public_read": meta.public_read,
        "content_type": meta.content_type,
        "content_encoding": meta.content_encoding,
        "content_disposition": meta.content_disposition,
        "content_language": meta.content_language,
        "cache_control": meta.cache_control,
        "expires": meta.expires,
        "user_meta": user,
        "tags": meta.tags,
        "checksum_algorithm": checksum.map(|checksum| checksum.algorithm),
        "checksum_type": checksum.map(UploadChecksum::type_name),
    })
    .to_string()
}

/// The checksum algorithm and type stored with an upload, if it has one.
fn checksum_from_json(value: &str) -> Option<UploadChecksum> {
    let value: Value = serde_json::from_str(value).ok()?;
    UploadChecksum::stored(
        value.get("checksum_algorithm")?.as_str()?,
        value.get("checksum_type")?.as_str()?,
    )
}

fn meta_from_json(value: &str) -> ObjectMeta {
    let value: Value = serde_json::from_str(value).unwrap_or(Value::Null);
    let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
    ObjectMeta {
        s3_etag: None,
        public_read: value
            .get("public_read")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        content_type: text("content_type"),
        content_encoding: text("content_encoding"),
        content_disposition: text("content_disposition"),
        content_language: text("content_language"),
        cache_control: text("cache_control"),
        expires: text("expires"),
        user_meta: value
            .get("user_meta")
            .and_then(Value::as_object)
            .map(|user| {
                user.iter()
                    .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                    .collect()
            })
            .unwrap_or_default(),
        tags: value
            .get("tags")
            .and_then(|tags| serde_json::from_value(tags.clone()).ok())
            .unwrap_or_default(),
        checksum: None::<Checksum>,
        parts: Vec::new(),
    }
}

/// The upload `upload_id` of `key` in `bucket`, in progress or completed lately, or
/// `NoSuchUpload`.
async fn find_upload(
    state: &S3State,
    bucket: &Bucket,
    key: &str,
    upload_id: &str,
) -> S3Result<Upload> {
    let upload = s3::upload(state.pool(), upload_id)
        .await
        .map_err(error::database)?
        .filter(|upload| upload.bucket_id == bucket.id && upload.key == key)
        .ok_or_else(|| s3_error!(NoSuchUpload))?;
    Ok(upload)
}

/// The upload `upload_id` of `key` in `bucket` if it is in progress, or `NoSuchUpload`.
async fn find_open_upload(
    state: &S3State,
    bucket: &Bucket,
    key: &str,
    upload_id: &str,
) -> S3Result<Upload> {
    let upload = find_upload(state, bucket, key, upload_id).await?;
    if upload.completed_etag.is_some() {
        return Err(s3_error!(NoSuchUpload));
    }
    Ok(upload)
}

/// `CreateMultipartUpload`.
pub(crate) async fn create(
    state: &S3State,
    req: S3Request<dto::CreateMultipartUploadInput>,
) -> S3Result<S3Response<dto::CreateMultipartUploadOutput>> {
    let auth = authorized(&req)?;
    GonoS3::write_permission(&auth)?;
    let bucket = auth.bucket()?;
    let input = req.input;
    if input.server_side_encryption.is_some()
        || input.sse_customer_algorithm.is_some()
        || input.ssekms_key_id.is_some()
        || input.object_lock_mode.is_some()
    {
        return Err(s3_error!(NotImplemented));
    }
    if input.grant_full_control.is_some()
        || input.grant_read.is_some()
        || input.grant_read_acp.is_some()
        || input.grant_write_acp.is_some()
    {
        return Err(s3_error!(
            NotImplemented,
            "Explicit grants are not supported; use a canned ACL"
        ));
    }
    let public = match input.acl.as_ref().map(dto::ObjectCannedACL::as_str) {
        None | Some("private" | "bucket-owner-read" | "bucket-owner-full-control") => false,
        Some("public-read") => true,
        Some(other) => return Err(crate::ops::unsupported_acl(other)),
    };
    if public
        && crate::access::Public::of(bucket, state.settings().allow_anonymous).read
            == s3::Anonymous::Private
    {
        return Err(s3_error!(
            AccessControlListNotSupported,
            "The bucket does not publish objects; public-read objects would not be readable"
        ));
    }
    match keys::target(&bucket.name, &input.key) {
        Ok(Target::File(_)) => {}
        Ok(Target::Folder(_)) => {
            return Err(s3_error!(
                InvalidArgument,
                "A key ending in '/' names a folder and takes no content"
            ));
        }
        Err(err) => return Err(error::key(&err)),
    }
    let checksum = UploadChecksum::requested(
        input
            .checksum_algorithm
            .as_ref()
            .map(dto::ChecksumAlgorithm::as_str),
        input.checksum_type.as_ref().map(dto::ChecksumType::as_str),
    )?;
    let meta = ObjectMeta {
        public_read: public,
        content_type: input.content_type,
        content_encoding: upload::stored_content_encoding(input.content_encoding),
        content_disposition: input.content_disposition,
        content_language: input.content_language,
        cache_control: input.cache_control,
        expires: input.expires,
        user_meta: input
            .metadata
            .unwrap_or_default()
            .into_iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value))
            .collect(),
        tags: crate::tags::from_header(input.tagging.as_deref())?,
        ..ObjectMeta::default()
    };
    // An account over its quota starts no uploads.
    let room = state
        .fs()
        .room(bucket.owner_id)
        .await
        .map_err(|_| s3_error!(InternalError))?;
    if room.over() {
        return Err(error::quota_exceeded());
    }
    let now = db::unix_now();
    let ttl = i64::try_from(state.settings().multipart_ttl_secs).unwrap_or(i64::MAX);
    let upload_id = s3::create_upload(
        state.pool(),
        bucket.id,
        &input.key,
        &meta_to_json(&meta, checksum),
        now,
        now.saturating_add(ttl),
    )
    .await
    .map_err(error::database)?;
    let dir = state.fs().layout().s3_upload_dir(&upload_id);
    tokio::fs::create_dir(&dir).await.map_err(error::io)?;
    Ok(S3Response::new(dto::CreateMultipartUploadOutput {
        bucket: Some(bucket.name.clone()),
        key: Some(input.key),
        upload_id: Some(upload_id),
        checksum_algorithm: checksum
            .map(|checksum| dto::ChecksumAlgorithm::from(checksum.algorithm.to_owned())),
        checksum_type: checksum
            .map(|checksum| dto::ChecksumType::from(checksum.type_name().to_owned())),
        ..Default::default()
    }))
}

/// `UploadPart`.
pub(crate) async fn upload_part(
    state: &S3State,
    req: S3Request<dto::UploadPartInput>,
) -> S3Result<S3Response<dto::UploadPartOutput>> {
    let auth = authorized(&req)?;
    GonoS3::write_permission(&auth)?;
    let bucket = auth.bucket()?;
    let input = req.input;
    if !(1..=MAX_PARTS).contains(&input.part_number) {
        return Err(s3_error!(
            InvalidArgument,
            "Part numbers are between 1 and 10000"
        ));
    }
    if input.sse_customer_algorithm.is_some() {
        return Err(s3_error!(NotImplemented));
    }
    let upload = find_open_upload(state, bucket, &input.key, &input.upload_id).await?;
    if state.is_completing(&input.upload_id) {
        return Err(s3_error!(OperationAborted, "The upload is being completed"));
    }
    let upload_checksum = checksum_from_json(&upload.meta);
    let body = input.body.ok_or_else(|| s3_error!(IncompleteBody))?;
    let mut claimed = dto::Checksum {
        checksum_crc32: input.checksum_crc32,
        checksum_crc32c: input.checksum_crc32c,
        checksum_crc64nvme: input.checksum_crc64nvme,
        checksum_md5: input.checksum_md5,
        checksum_sha1: input.checksum_sha1,
        checksum_sha256: input.checksum_sha256,
        checksum_sha512: input.checksum_sha512,
        checksum_xxhash128: input.checksum_xxhash128,
        checksum_xxhash3: input.checksum_xxhash3,
        checksum_xxhash64: input.checksum_xxhash64,
        ..Default::default()
    };
    let mut algorithms = upload::announced(
        &claimed,
        input
            .checksum_algorithm
            .as_ref()
            .map(dto::ChecksumAlgorithm::as_str),
        &req.headers,
    );
    // The upload's algorithm, whether or not the client sent that checksum.
    if let Some(upload_checksum) = upload_checksum
        && !algorithms.contains(&upload_checksum.algorithm)
    {
        algorithms.push(upload_checksum.algorithm);
    }
    let allowance =
        part_allowance(state, bucket.owner_id, &input.upload_id, input.part_number).await?;
    let received =
        upload::receive(state, body, input.content_length, &algorithms, allowance).await?;
    let trailers = req
        .trailing_headers
        .as_ref()
        .and_then(s3s::TrailingHeaders::take);
    upload::apply_trailers(&mut claimed, trailers.as_ref())?;
    let content_md5 = upload::content_md5(&req.headers, input.content_md5.as_deref());
    let checksum = upload::verify(&received, content_md5, &claimed)?;
    let etag = received.etag();
    let part_checksum = upload_checksum.and_then(|upload_checksum| {
        upload::field(&received.computed, upload_checksum.algorithm).clone()
    });
    store_part(
        state,
        &input.upload_id,
        input.part_number,
        &received.temp,
        received.size,
        &etag,
        part_checksum.clone(),
    )
    .await?;
    // The part's checksum in the upload's algorithm, else the one the client sent.
    let checksum = match (upload_checksum, part_checksum) {
        (Some(upload_checksum), Some(value)) => Some(Checksum {
            algorithm: upload_checksum.algorithm.to_owned(),
            value,
            composite: false,
        }),
        _ => checksum,
    };
    let checksum = upload::stored_checksum(checksum.as_ref());
    Ok(S3Response::new(dto::UploadPartOutput {
        e_tag: Some(ETag::Strong(etag)),
        checksum_crc32: checksum.checksum_crc32,
        checksum_crc32c: checksum.checksum_crc32c,
        checksum_crc64nvme: checksum.checksum_crc64nvme,
        checksum_sha1: checksum.checksum_sha1,
        checksum_sha256: checksum.checksum_sha256,
        ..Default::default()
    }))
}

/// What part `part_number` of `upload_id` may hold under the quota of `owner`, who owns its
/// bucket: `None` without a limit, else what the quota leaves once the part it would replace is
/// credited (parts count while the upload is open). `QuotaExceeded` while `owner` is over its
/// quota.
async fn part_allowance(
    state: &S3State,
    owner: i64,
    upload_id: &str,
    part_number: i32,
) -> S3Result<Option<u64>> {
    let room = state
        .fs()
        .room(owner)
        .await
        .map_err(|_| s3_error!(InternalError))?;
    if room.over() {
        return Err(error::quota_exceeded());
    }
    if room.limit.is_none() {
        return Ok(None);
    }
    let part_number = u32::try_from(part_number).unwrap_or(0);
    let replaced = s3::parts(state.pool(), upload_id)
        .await
        .map_err(error::database)?
        .iter()
        .find(|part| part.part_number == part_number)
        .map_or(0, |part| part.size);
    Ok(room.allowance(replaced))
}

/// Moves the part file `temp` (`size` bytes, ETag `etag`, `checksum` in the upload's
/// algorithm) into the staging directory of `upload_id` under a name of its own and records
/// it, replacing an earlier part of the same number.
async fn store_part(
    state: &S3State,
    upload_id: &str,
    part_number: i32,
    temp: &upload::Temp,
    size: u64,
    etag: &str,
    checksum: Option<String>,
) -> S3Result<()> {
    let part_number = u32::try_from(part_number).unwrap_or(0);
    let file_name = format!("{part_number}.{:016x}", rand::rng().random::<u64>());
    let dir = state.fs().layout().s3_upload_dir(upload_id);
    tokio::fs::rename(temp.path(), dir.join(&file_name))
        .await
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                // The upload was aborted or completed meanwhile.
                s3_error!(NoSuchUpload)
            } else {
                error::io(err)
            }
        })?;
    let now = db::unix_now();
    let ttl = i64::try_from(state.settings().multipart_ttl_secs).unwrap_or(i64::MAX);
    let part = UploadPart {
        part_number,
        file_name: file_name.clone(),
        etag: etag.to_owned(),
        size,
        uploaded_at: now,
        checksum,
    };
    let recorded = s3::record_part(state.pool(), upload_id, &part, now.saturating_add(ttl))
        .await
        .map_err(error::database)?;
    let Some(replaced) = recorded else {
        let _ = tokio::fs::remove_file(dir.join(&file_name)).await;
        return Err(s3_error!(NoSuchUpload));
    };
    if let Some(replaced) = replaced {
        let _ = tokio::fs::remove_file(dir.join(replaced)).await;
    }
    Ok(())
}

/// The bytes `x-amz-copy-source-range` names in an object of `size` bytes: the offset of the
/// first and the number of bytes. Without a range, the whole object.
fn copy_range(range: Option<&str>, size: u64) -> S3Result<(u64, u64)> {
    let Some(range) = range else {
        return Ok((0, size));
    };
    let malformed = || {
        s3_error!(
            InvalidArgument,
            "The x-amz-copy-source-range value must be of the form bytes=first-last where first \
             and last are the zero-based offsets of the first and last bytes to copy"
        )
    };
    let (first, last) = range
        .trim()
        .strip_prefix("bytes=")
        .and_then(|bytes| bytes.split_once('-'))
        .ok_or_else(malformed)?;
    let first: u64 = first.trim().parse().map_err(|_| malformed())?;
    let last: u64 = last.trim().parse().map_err(|_| malformed())?;
    if first > last || last >= size {
        return Err(s3_error!(
            InvalidRange,
            "The range is not valid for a source object of {size} bytes"
        ));
    }
    Ok((first, last - first + 1))
}

/// Copies `length` bytes of `source` from `start` on into the new file `temp`, synced. Returns
/// their MD5 and their checksum in `algorithm` (base64), if one is named.
fn copy_part(
    mut source: std::fs::File,
    start: u64,
    length: u64,
    temp: &Path,
    algorithm: Option<&'static str>,
) -> std::io::Result<([u8; 16], Option<String>)> {
    use std::io::{Seek as _, SeekFrom};

    source.seek(SeekFrom::Start(start))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(temp)?;
    let mut md5 = Md5::new();
    let mut hasher = s3s::checksum::ChecksumHasher::default();
    if let Some(algorithm) = algorithm {
        upload::enable(&mut hasher, algorithm);
    }
    let mut buffer = vec![0; 1024 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let read = source.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the source object became shorter while it was copied",
            ));
        }
        md5.update(&buffer[..read]);
        hasher.update(&buffer[..read]);
        out.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    out.sync_all()?;
    let checksum =
        algorithm.and_then(|algorithm| upload::field(&hasher.finalize(), algorithm).clone());
    Ok((md5.finalize(), checksum))
}

/// `UploadPartCopy`: a part from (a range of) an object the key may read, in this or another
/// bucket of its account.
pub(crate) async fn upload_part_copy(
    s3: &GonoS3,
    req: S3Request<dto::UploadPartCopyInput>,
) -> S3Result<S3Response<dto::UploadPartCopyOutput>> {
    let state = s3.state();
    let auth = authorized(&req)?;
    GonoS3::write_permission(&auth)?;
    let key = match &auth.caller {
        Caller::Key(key) => key.clone(),
        Caller::Anonymous => return Err(s3_error!(AccessDenied)),
    };
    let destination = auth.bucket()?.clone();
    let input = req.input;
    if !(1..=MAX_PARTS).contains(&input.part_number) {
        return Err(s3_error!(
            InvalidArgument,
            "Part numbers are between 1 and 10000"
        ));
    }
    if input.sse_customer_algorithm.is_some() || input.copy_source_sse_customer_algorithm.is_some()
    {
        return Err(s3_error!(NotImplemented));
    }
    let dto::CopySource::Bucket {
        bucket: source_bucket,
        key: source_key,
        version_id,
    } = &input.copy_source
    else {
        return Err(s3_error!(
            NotImplemented,
            "Only bucket copy sources are supported"
        ));
    };
    if version_id
        .as_deref()
        .is_some_and(|id| id != crate::ops::NULL_VERSION)
    {
        return Err(s3_error!(NoSuchVersion));
    }
    let upload = find_open_upload(state, &destination, &input.key, &input.upload_id).await?;
    if state.is_completing(&input.upload_id) {
        return Err(s3_error!(OperationAborted, "The upload is being completed"));
    }
    let upload_checksum = checksum_from_json(&upload.meta);
    let (source, from) = s3
        .copy_source(&key, &destination, source_bucket, source_key)
        .await?;
    let identity = auth.identity(&[(&source, false)])?;
    let (entry, meta, file) =
        state
            .fs()
            .open_object(identity, &from)
            .await
            .map_err(|err| match err {
                ObjectError::IsFolder | ObjectError::NotFound => s3_error!(NoSuchKey),
                other => error::object(other, false),
            })?;
    let source_etag = entry.s3_etag(meta.as_ref());
    crate::ops::check_copy_source_conditions(
        &source_etag,
        entry.modified,
        input.copy_source_if_match.as_ref(),
        input.copy_source_if_none_match.as_ref(),
        input.copy_source_if_modified_since.as_ref(),
        input.copy_source_if_unmodified_since.as_ref(),
    )?;
    let (start, length) = copy_range(input.copy_source_range.as_deref(), entry.size)?;
    let allowance = part_allowance(
        state,
        destination.owner_id,
        &input.upload_id,
        input.part_number,
    )
    .await?;
    if allowance.is_some_and(|allowance| length > allowance) {
        return Err(error::quota_exceeded());
    }

    let temp = upload::Temp::new_in(&state.fs().layout().tmp_dir());
    let path = temp.path().to_path_buf();
    let algorithm = upload_checksum.map(|upload_checksum| upload_checksum.algorithm);
    let (md5, part_checksum) =
        tokio::task::spawn_blocking(move || copy_part(file, start, length, &path, algorithm))
            .await
            .map_err(|_| s3_error!(InternalError))?
            .map_err(error::io)?;
    let etag = upload::hex(&md5);
    store_part(
        state,
        &input.upload_id,
        input.part_number,
        &temp,
        length,
        &etag,
        part_checksum.clone(),
    )
    .await?;
    let checksum = part_checksum_dto(upload_checksum, part_checksum);
    Ok(S3Response::new(dto::UploadPartCopyOutput {
        copy_part_result: Some(dto::CopyPartResult {
            e_tag: Some(ETag::Strong(etag)),
            last_modified: Some(Timestamp::from(SystemTime::now())),
            checksum_crc32: checksum.checksum_crc32,
            checksum_crc32c: checksum.checksum_crc32c,
            checksum_crc64nvme: checksum.checksum_crc64nvme,
            checksum_sha1: checksum.checksum_sha1,
            checksum_sha256: checksum.checksum_sha256,
            ..Default::default()
        }),
        ..Default::default()
    }))
}

/// `ListParts`.
pub(crate) async fn list_parts(
    state: &S3State,
    req: S3Request<dto::ListPartsInput>,
) -> S3Result<S3Response<dto::ListPartsOutput>> {
    let auth = authorized(&req)?;
    let bucket = auth.bucket()?;
    let input = req.input;
    let upload = find_open_upload(state, bucket, &input.key, &input.upload_id).await?;
    let upload_checksum = checksum_from_json(&upload.meta);
    let marker = input
        .part_number_marker
        .and_then(|marker| u32::try_from(marker).ok())
        .unwrap_or(0);
    let max = input.max_parts.map_or(MAX_LISTED, |max| {
        usize::try_from(max.max(0)).unwrap_or(0).min(MAX_LISTED)
    });
    let mut parts: Vec<UploadPart> = s3::parts(state.pool(), &input.upload_id)
        .await
        .map_err(error::database)?
        .into_iter()
        .filter(|part| part.part_number > marker)
        .collect();
    let truncated = parts.len() > max;
    parts.truncate(max);
    let next = parts
        .last()
        .map(|part| i32::try_from(part.part_number).unwrap_or(i32::MAX));
    let owner = dto::Owner {
        display_name: Some(bucket.owner_display_name.clone()),
        id: Some(bucket.owner_name.to_string()),
    };
    Ok(S3Response::new(dto::ListPartsOutput {
        bucket: Some(bucket.name.clone()),
        key: Some(input.key),
        upload_id: Some(input.upload_id),
        part_number_marker: input.part_number_marker,
        next_part_number_marker: truncated.then_some(next).flatten(),
        max_parts: Some(i32::try_from(max).unwrap_or(i32::MAX)),
        is_truncated: Some(truncated),
        initiator: Some(dto::Initiator {
            display_name: owner.display_name.clone(),
            id: owner.id.clone(),
        }),
        owner: Some(owner),
        storage_class: Some(dto::StorageClass::from_static(dto::StorageClass::STANDARD)),
        parts: Some(
            parts
                .into_iter()
                .map(|part| {
                    let checksum = part_checksum_dto(upload_checksum, part.checksum);
                    dto::Part {
                        e_tag: Some(ETag::Strong(part.etag)),
                        last_modified: Some(timestamp_from_secs(part.uploaded_at)),
                        part_number: i32::try_from(part.part_number).ok(),
                        size: i64::try_from(part.size).ok(),
                        checksum_crc32: checksum.checksum_crc32,
                        checksum_crc32c: checksum.checksum_crc32c,
                        checksum_crc64nvme: checksum.checksum_crc64nvme,
                        checksum_sha1: checksum.checksum_sha1,
                        checksum_sha256: checksum.checksum_sha256,
                        ..Default::default()
                    }
                })
                .collect(),
        ),
        checksum_algorithm: upload_checksum.map(|upload_checksum| {
            dto::ChecksumAlgorithm::from(upload_checksum.algorithm.to_owned())
        }),
        checksum_type: upload_checksum
            .map(|upload_checksum| dto::ChecksumType::from(upload_checksum.type_name().to_owned())),
        ..Default::default()
    }))
}

/// A part's checksum in the upload's algorithm, as the checksum fields of a response.
fn part_checksum_dto(
    upload_checksum: Option<UploadChecksum>,
    checksum: Option<String>,
) -> dto::Checksum {
    upload::stored_checksum(
        upload_checksum
            .zip(checksum)
            .map(|(upload_checksum, value)| Checksum {
                algorithm: upload_checksum.algorithm.to_owned(),
                value,
                composite: false,
            })
            .as_ref(),
    )
}

/// `ListMultipartUploads`: by key, then upload id, from the markers on, filtered by prefix.
pub(crate) async fn list_uploads(
    state: &S3State,
    req: S3Request<dto::ListMultipartUploadsInput>,
) -> S3Result<S3Response<dto::ListMultipartUploadsOutput>> {
    let auth = authorized(&req)?;
    let bucket = auth.bucket()?;
    let input = req.input;
    if input.delimiter.as_deref().is_some_and(|d| !d.is_empty()) {
        return Err(s3_error!(
            NotImplemented,
            "Listing multipart uploads with a delimiter is not supported"
        ));
    }
    let max = input.max_uploads.map_or(MAX_LISTED, |max| {
        usize::try_from(max.max(0)).unwrap_or(0).min(MAX_LISTED)
    });
    let prefix = input.prefix.clone().unwrap_or_default();
    let key_marker = input.key_marker.clone().unwrap_or_default();
    let id_marker = input.upload_id_marker.clone().unwrap_or_default();
    let mut uploads: Vec<Upload> = s3::uploads_of_bucket(state.pool(), bucket.id)
        .await
        .map_err(error::database)?
        .into_iter()
        .filter(|upload| upload.key.starts_with(&prefix))
        .filter(|upload| {
            key_marker.is_empty()
                || upload.key > key_marker
                || (upload.key == key_marker
                    && !id_marker.is_empty()
                    && upload.upload_id > id_marker)
        })
        .collect();
    let truncated = uploads.len() > max;
    uploads.truncate(max);
    let last = uploads.last().cloned();
    let owner = dto::Owner {
        display_name: Some(bucket.owner_display_name.clone()),
        id: Some(bucket.owner_name.to_string()),
    };
    let url = input
        .encoding_type
        .as_ref()
        .is_some_and(|encoding| encoding.as_str() == dto::EncodingType::URL);
    let encode = |value: String| if url { keys::url_encode(&value) } else { value };
    Ok(S3Response::new(dto::ListMultipartUploadsOutput {
        bucket: Some(bucket.name.clone()),
        prefix: input.prefix.map(encode),
        key_marker: input.key_marker.map(encode),
        upload_id_marker: input.upload_id_marker,
        max_uploads: Some(i32::try_from(max).unwrap_or(i32::MAX)),
        is_truncated: Some(truncated),
        next_key_marker: last
            .as_ref()
            .filter(|_| truncated)
            .map(|upload| encode(upload.key.clone())),
        next_upload_id_marker: last.filter(|_| truncated).map(|upload| upload.upload_id),
        encoding_type: input.encoding_type,
        uploads: Some(
            uploads
                .into_iter()
                .map(|upload| dto::MultipartUpload {
                    initiated: Some(timestamp_from_secs(upload.created_at)),
                    initiator: Some(dto::Initiator {
                        display_name: owner.display_name.clone(),
                        id: owner.id.clone(),
                    }),
                    key: Some(encode(upload.key)),
                    owner: Some(owner.clone()),
                    storage_class: Some(dto::StorageClass::from_static(
                        dto::StorageClass::STANDARD,
                    )),
                    upload_id: Some(upload.upload_id),
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    }))
}

/// `AbortMultipartUpload`.
pub(crate) async fn abort(
    state: &S3State,
    req: S3Request<dto::AbortMultipartUploadInput>,
) -> S3Result<S3Response<dto::AbortMultipartUploadOutput>> {
    let auth = authorized(&req)?;
    GonoS3::write_permission(&auth)?;
    let bucket = auth.bucket()?;
    let input = req.input;
    find_open_upload(state, bucket, &input.key, &input.upload_id).await?;
    let Some(_completing) = state.begin_completion(&input.upload_id) else {
        return Err(s3_error!(OperationAborted, "The upload is being completed"));
    };
    if !s3::delete_upload(state.pool(), &input.upload_id)
        .await
        .map_err(error::database)?
    {
        return Err(s3_error!(NoSuchUpload));
    }
    remove_staging(state, &input.upload_id).await;
    Ok(S3Response::new(dto::AbortMultipartUploadOutput::default()))
}

/// Gives up the upload `upload_id` with its parts (a lifecycle rule), unless it is being
/// completed right now. Returns whether it did.
pub(crate) async fn give_up(state: &S3State, upload_id: &str) -> gono_server_core::Result<bool> {
    let Some(_completing) = state.begin_completion(upload_id) else {
        return Ok(false);
    };
    let removed = s3::delete_upload(state.pool(), upload_id).await?;
    if removed {
        remove_staging(state, upload_id).await;
    }
    Ok(removed)
}

/// Removes the staging directory of `upload_id`.
async fn remove_staging(state: &S3State, upload_id: &str) {
    let dir = state.fs().layout().s3_upload_dir(upload_id);
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(upload_id, error = %err, "cannot remove an S3 upload's parts"),
    }
}

/// The checksum in `algorithm` a completion names for one of its parts.
fn completed_part_checksum<'a>(part: &'a dto::CompletedPart, algorithm: &str) -> Option<&'a str> {
    match algorithm {
        "CRC32" => part.checksum_crc32.as_deref(),
        "CRC32C" => part.checksum_crc32c.as_deref(),
        "CRC64NVME" => part.checksum_crc64nvme.as_deref(),
        "SHA1" => part.checksum_sha1.as_deref(),
        "SHA256" => part.checksum_sha256.as_deref(),
        _ => None,
    }
}

/// The parts a completion names, checked against the parts that arrived: their ETags, and
/// their checksums in the upload's algorithm where the completion names them.
fn chosen_parts(
    requested: &[dto::CompletedPart],
    stored: &[UploadPart],
    upload_checksum: Option<UploadChecksum>,
) -> S3Result<Vec<UploadPart>> {
    if requested.is_empty() {
        return Err(s3_error!(
            MalformedXML,
            "The list of parts must not be empty"
        ));
    }
    let mut chosen: Vec<UploadPart> = Vec::with_capacity(requested.len());
    for part in requested {
        let number = part
            .part_number
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(|| s3_error!(InvalidPart))?;
        if chosen.last().is_some_and(|last| last.part_number >= number) {
            return Err(s3_error!(InvalidPartOrder));
        }
        let found = stored
            .iter()
            .find(|stored| stored.part_number == number)
            .ok_or_else(|| s3_error!(InvalidPart, "Part {number} was not uploaded"))?;
        if part
            .e_tag
            .as_ref()
            .is_some_and(|etag| etag.value() != found.etag)
        {
            return Err(s3_error!(
                InvalidPart,
                "The ETag of part {number} does not match"
            ));
        }
        if let Some(upload_checksum) = upload_checksum
            && let Some(named) = completed_part_checksum(part, upload_checksum.algorithm)
            && found.checksum.as_deref() != Some(named)
        {
            return Err(s3_error!(
                InvalidPart,
                "The {} checksum of part {number} does not match",
                upload_checksum.algorithm
            ));
        }
        chosen.push(found.clone());
    }
    if let Some((_, rest)) = chosen.split_last()
        && let Some(small) = rest.iter().find(|part| part.size < MIN_PART_BYTES)
    {
        return Err(s3_error!(
            EntityTooSmall,
            "Part {} is smaller than 5 MiB and not the last part",
            small.part_number
        ));
    }
    Ok(chosen)
}

/// The ETag of a multipart object: the MD5 of the parts' MD5s, a dash and the number of parts.
fn multipart_etag(parts: &[UploadPart]) -> S3Result<String> {
    etag_of_parts(parts.iter().map(|part| part.etag.as_str()))
        .ok_or_else(|| s3_error!(InternalError, "a stored part ETag is not an MD5"))
}

/// The multipart ETag of parts with these MD5s (lowercase hex), or `None` if one is not an MD5.
fn etag_of_parts<'a>(etags: impl ExactSizeIterator<Item = &'a str>) -> Option<String> {
    let count = etags.len();
    let mut md5 = Md5::new();
    for etag in etags {
        if etag.len() != 32 {
            return None;
        }
        let mut digest = [0u8; 16];
        for (index, byte) in digest.iter_mut().enumerate() {
            *byte = etag
                .get(index * 2..index * 2 + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())?;
        }
        md5.update(&digest);
    }
    Some(format!("{}-{count}", upload::hex(&md5.finalize())))
}

/// The checksum of the object a completion creates from `parts`, checked against the one the
/// completion names in `claimed` (and its type, `claimed_type`): `None` for an upload without
/// a checksum algorithm, which cannot be completed with a checksum (as in S3).
fn completed_checksum(
    upload_checksum: Option<UploadChecksum>,
    parts: &[UploadPart],
    claimed: &dto::Checksum,
    claimed_type: Option<&str>,
) -> S3Result<Option<Checksum>> {
    let named: Vec<(&str, &str)> = upload::ALGORITHMS
        .iter()
        .filter_map(|(algorithm, _)| {
            upload::field(claimed, algorithm)
                .as_deref()
                .map(|value| (*algorithm, value))
        })
        .collect();
    let Some(upload_checksum) = upload_checksum else {
        if !named.is_empty() || claimed_type.is_some() {
            return Err(s3_error!(
                InvalidRequest,
                "The upload was created without a checksum algorithm"
            ));
        }
        return Ok(None);
    };
    if claimed_type
        .is_some_and(|claimed| !claimed.eq_ignore_ascii_case(upload_checksum.type_name()))
    {
        return Err(s3_error!(
            InvalidRequest,
            "The upload was created with the checksum type {}",
            upload_checksum.type_name()
        ));
    }
    if named
        .iter()
        .any(|(algorithm, _)| *algorithm != upload_checksum.algorithm)
    {
        return Err(s3_error!(
            InvalidRequest,
            "The upload was created with the checksum algorithm {}",
            upload_checksum.algorithm
        ));
    }
    let value = upload_checksum
        .of_parts(
            parts
                .iter()
                .map(|part| (part.size, part.checksum.as_deref())),
        )
        .ok_or_else(|| s3_error!(InternalError, "a part has no checksum"))?;
    if let Some((_, named)) = named.first() {
        // A composite checksum may be named with or without its `-<parts>`.
        let matches = *named == value
            || (upload_checksum.composite && format!("{named}-{}", parts.len()) == value);
        if !matches {
            return Err(S3Error::with_message(
                S3ErrorCode::BadDigest,
                format!(
                    "The {} checksum you specified did not match the parts",
                    upload_checksum.algorithm
                ),
            ));
        }
    }
    Ok(Some(Checksum {
        algorithm: upload_checksum.algorithm.to_owned(),
        value,
        composite: upload_checksum.composite,
    }))
}

/// The answer to a completion that created the object `key` in `bucket` with `etag` and
/// `checksum`.
fn completion_output(
    bucket: &str,
    key: &str,
    etag: String,
    checksum: Option<&Checksum>,
) -> dto::CompleteMultipartUploadOutput {
    let fields = upload::stored_checksum(checksum);
    dto::CompleteMultipartUploadOutput {
        bucket: Some(bucket.to_owned()),
        key: Some(key.to_owned()),
        e_tag: Some(ETag::Strong(etag)),
        location: Some(format!("/{bucket}/{key}")),
        checksum_crc32: fields.checksum_crc32,
        checksum_crc32c: fields.checksum_crc32c,
        checksum_crc64nvme: fields.checksum_crc64nvme,
        checksum_sha1: fields.checksum_sha1,
        checksum_sha256: fields.checksum_sha256,
        checksum_type: checksum.map(|checksum| {
            dto::ChecksumType::from(
                if checksum.composite {
                    "COMPOSITE"
                } else {
                    "FULL_OBJECT"
                }
                .to_owned(),
            )
        }),
        ..Default::default()
    }
}

/// The answer to a repeated completion of an upload that created an object with ETag
/// `completed` and checksum `checksum`: the same as the first one if the same parts are
/// named, `InvalidPart` otherwise.
fn repeated_completion(
    completed: &str,
    checksum: Option<Checksum>,
    requested: &[dto::CompletedPart],
    bucket: &str,
    key: &str,
) -> S3Result<dto::CompleteMultipartUploadOutput> {
    let etags: Vec<String> = requested
        .iter()
        .map(|part| {
            part.e_tag
                .as_ref()
                .map(|etag| etag.value().to_ascii_lowercase())
                .unwrap_or_default()
        })
        .collect();
    if etag_of_parts(etags.iter().map(String::as_str)).as_deref() != Some(completed) {
        return Err(s3_error!(
            InvalidPart,
            "The upload was completed with other parts"
        ));
    }
    Ok(completion_output(
        bucket,
        key,
        completed.to_owned(),
        checksum.as_ref(),
    ))
}

/// Assembles the parts in `dir` into a synced file at `temp` (in `tmp/`): the first part's file
/// is renamed there and the others are appended. On failure the first part is put back
/// ([`put_back_first_part`]).
fn assemble(dir: &Path, parts: &[UploadPart], temp: &Path) -> std::io::Result<()> {
    let wrong_size = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "a part's file does not have the part's size",
        )
    };
    let Some((first, rest)) = parts.split_first() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no parts",
        ));
    };
    std::fs::rename(dir.join(&first.file_name), temp)?;
    let appended = (|| {
        let mut out = std::fs::OpenOptions::new().write(true).open(temp)?;
        if out.metadata()?.len() != first.size {
            return Err(wrong_size());
        }
        // Not O_APPEND: copy_file_range refuses such a target. The offset is at the end.
        std::io::Seek::seek(&mut out, std::io::SeekFrom::End(0))?;
        let mut buffer = Vec::new();
        for part in rest {
            let mut file = std::fs::File::open(dir.join(&part.file_name))?;
            if append(&mut file, &mut out, &mut buffer)? != part.size {
                return Err(wrong_size());
            }
        }
        out.sync_all()
    })();
    if appended.is_err()
        && let Err(err) = put_back_first_part(dir, first, temp)
    {
        tracing::warn!(error = %err, "cannot put the first part of an upload back");
    }
    appended
}

/// Appends `from` to `to` at its offset and returns the bytes copied. On Linux the standard
/// library copies in the kernel (`copy_file_range`, falling back to `sendfile`); elsewhere it
/// would use a buffer of 8 KiB, so a buffer of 1 MiB is used instead.
fn append(
    from: &mut std::fs::File,
    to: &mut std::fs::File,
    buffer: &mut Vec<u8>,
) -> std::io::Result<u64> {
    if cfg!(target_os = "linux") {
        return std::io::copy(from, to);
    }
    buffer.resize(1024 * 1024, 0);
    let mut copied: u64 = 0;
    loop {
        let read = from.read(buffer)?;
        if read == 0 {
            return Ok(copied);
        }
        to.write_all(&buffer[..read])?;
        copied += read as u64;
    }
}

/// Undoes [`assemble`] for an object that was not installed: cuts the file at `temp` back to
/// the first part and renames it to that part's file again.
fn put_back_first_part(dir: &Path, first: &UploadPart, temp: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(temp)?
        .set_len(first.size)?;
    std::fs::rename(temp, dir.join(&first.file_name))
}

/// `CompleteMultipartUpload`.
pub(crate) async fn complete(
    s3: &GonoS3,
    req: S3Request<dto::CompleteMultipartUploadInput>,
) -> S3Result<S3Response<dto::CompleteMultipartUploadOutput>> {
    let state = s3.state().clone();
    let auth = authorized(&req)?;
    GonoS3::write_permission(&auth)?;
    let bucket = auth.bucket()?.clone();
    let input = req.input;
    let upload = find_upload(&state, &bucket, &input.key, &input.upload_id).await?;
    let upload_checksum = checksum_from_json(&upload.meta);
    if let Some(completed) = &upload.completed_etag {
        let requested = input
            .multipart_upload
            .and_then(|upload| upload.parts)
            .unwrap_or_default();
        let checksum = upload_checksum.zip(upload.completed_checksum.clone()).map(
            |(upload_checksum, value)| Checksum {
                algorithm: upload_checksum.algorithm.to_owned(),
                value,
                composite: upload_checksum.composite,
            },
        );
        return repeated_completion(completed, checksum, &requested, &bucket.name, &input.key)
            .map(S3Response::new);
    }
    let client = match keys::target(&bucket.name, &input.key) {
        Ok(Target::File(client)) => client,
        _ => return Err(s3_error!(InvalidArgument)),
    };
    let condition =
        crate::ops::write_condition(input.if_match.as_ref(), input.if_none_match.as_ref())?;
    let Some(completing) = state.begin_completion(&upload.upload_id) else {
        return Err(s3_error!(
            OperationAborted,
            "The upload is being completed already"
        ));
    };
    let stored = s3::parts(state.pool(), &upload.upload_id)
        .await
        .map_err(error::database)?;
    let claimed = dto::Checksum {
        checksum_crc32: input.checksum_crc32.clone(),
        checksum_crc32c: input.checksum_crc32c.clone(),
        checksum_crc64nvme: input.checksum_crc64nvme.clone(),
        checksum_md5: input.checksum_md5.clone(),
        checksum_sha1: input.checksum_sha1.clone(),
        checksum_sha256: input.checksum_sha256.clone(),
        checksum_sha512: input.checksum_sha512.clone(),
        checksum_xxhash128: input.checksum_xxhash128.clone(),
        checksum_xxhash3: input.checksum_xxhash3.clone(),
        checksum_xxhash64: input.checksum_xxhash64.clone(),
        ..Default::default()
    };
    let requested = input
        .multipart_upload
        .and_then(|upload| upload.parts)
        .unwrap_or_default();
    let parts = chosen_parts(&requested, &stored, upload_checksum)?;
    let total: u64 = parts.iter().map(|part| part.size).sum();
    if input
        .mpu_object_size
        .is_some_and(|size| u64::try_from(size).ok() != Some(total))
    {
        return Err(s3_error!(
            InvalidRequest,
            "The object size does not match the parts"
        ));
    }
    let etag = multipart_etag(&parts)?;
    let checksum = completed_checksum(
        upload_checksum,
        &parts,
        &claimed,
        input.checksum_type.as_ref().map(dto::ChecksumType::as_str),
    )?;
    let mut meta = meta_from_json(&upload.meta);
    meta.s3_etag = Some(etag.clone());
    meta.checksum = checksum.clone();
    meta.parts = parts
        .iter()
        .map(|part| ObjectPart {
            size: part.size,
            checksum: part.checksum.clone(),
        })
        .collect();
    // Once the answer has started, a failure can only be an error document in a 200; check
    // the condition now, so that a failed one is a 412 (the install checks it again).
    s3.check_write_condition(&auth, &bucket, &client, &condition)
        .await?;
    // The headers go out before the parts are assembled (s3s sends those of the finished
    // answer as trailers, which clients ignore): the object's age counts from now, a moment
    // before the install records it.
    let expiration = crate::lifecycle::header(
        &crate::lifecycle::from_stored(bucket.lifecycle.as_deref()),
        &input.key,
        total,
        &meta.tags,
        db::unix_now(),
    );

    // From here on the answer is 200 with whitespace until the object is in place; failures
    // arrive as an error document in the body.
    let s3 = s3.clone();
    let key = input.key.clone();
    let bucket_name = bucket.name.clone();
    let future = async move {
        let _completing = completing;
        let dir = state.fs().layout().s3_upload_dir(&upload.upload_id);
        let temp = upload::Temp::new_in(&state.fs().layout().tmp_dir());
        let path = temp.path().to_path_buf();
        let started = std::time::Instant::now();
        let part_count = parts.len();
        let first = parts.first().cloned();
        let assemble_dir = dir.clone();
        tokio::task::spawn_blocking(move || assemble(&assemble_dir, &parts, &path))
            .await
            .map_err(|_| s3_error!(InternalError))?
            .map_err(error::io)?;
        let assembled = started.elapsed();
        let installed = async {
            if let Some(time) = upload::mtime_of(&meta) {
                upload::set_mtime(temp.path(), time).await?;
            }
            s3.install(
                &auth,
                &bucket,
                &key,
                temp.path().to_path_buf(),
                meta,
                condition,
                total,
            )
            .await
        }
        .await;
        if let Err(err) = installed {
            // Not installed (a condition, a conflict, a lock): the upload stays complete-able.
            if let Some(first) = first {
                let path = temp.path().to_path_buf();
                let put_back =
                    tokio::task::spawn_blocking(move || put_back_first_part(&dir, &first, &path))
                        .await;
                if !matches!(put_back, Ok(Ok(()))) {
                    tracing::warn!(
                        upload_id = %upload.upload_id,
                        "cannot put the first part of an upload back"
                    );
                }
            }
            return Err(err);
        }
        // The request log sees only the start of the answer; this says what the time went to.
        tracing::info!(
            upload_id = %upload.upload_id,
            parts = part_count,
            bytes = total,
            assembled_ms = u64::try_from(assembled.as_millis()).unwrap_or(u64::MAX),
            installed_ms =
                u64::try_from((started.elapsed() - assembled).as_millis()).unwrap_or(u64::MAX),
            "s3 multipart upload completed"
        );
        let keep = i64::try_from(COMPLETED_KEEP.as_secs()).unwrap_or(i64::MAX);
        s3::complete_upload(
            state.pool(),
            &upload.upload_id,
            &etag,
            checksum.as_ref().map(|checksum| checksum.value.as_str()),
            db::unix_now().saturating_add(keep),
        )
        .await
        .map_err(error::database)?;
        remove_staging(&state, &upload.upload_id).await;
        Ok(completion_output(
            &bucket_name,
            &key,
            etag,
            checksum.as_ref(),
        ))
    };
    Ok(S3Response::new(dto::CompleteMultipartUploadOutput {
        future: Some(Box::pin(future)),
        expiration,
        ..Default::default()
    }))
}

/// Removes expired uploads and staging directories that belong to no upload. Returns the
/// number of directories removed.
pub async fn purge(state: &S3State) -> gono_server_core::Result<usize> {
    let expired = s3::purge_expired_uploads(state.pool(), db::unix_now()).await?;
    for upload_id in &expired {
        remove_staging(state, upload_id).await;
    }
    let live = s3::upload_ids(state.pool()).await?;
    let root = state.fs().layout().s3_uploads_root();
    let orphans = tokio::task::spawn_blocking(move || -> std::io::Result<usize> {
        let mut removed = 0;
        let now = SystemTime::now();
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            let known = entry
                .file_name()
                .to_str()
                .is_some_and(|name| live.contains(name));
            let old = entry
                .metadata()?
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > ORPHAN_GRACE);
            if !known && old {
                let path = entry.path();
                let result = if entry.file_type()?.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                match result {
                    Ok(()) => removed += 1,
                    Err(err) => tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "cannot remove an orphaned S3 upload"
                    ),
                }
            }
        }
        Ok(removed)
    })
    .await
    .map_err(|_| gono_server_core::Error::Io {
        path: state.fs().layout().s3_uploads_root(),
        source: std::io::Error::other("the purge task failed"),
    })?
    .map_err(|source| gono_server_core::Error::Io {
        path: state.fs().layout().s3_uploads_root(),
        source,
    })?;
    Ok(expired.len() + orphans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(number: u32, etag: &str, size: u64) -> UploadPart {
        UploadPart {
            part_number: number,
            file_name: format!("{number}.x"),
            etag: etag.to_owned(),
            size,
            uploaded_at: 0,
            checksum: Some(format!("sum-{number}")),
        }
    }

    fn completed(number: i32, etag: &str) -> dto::CompletedPart {
        dto::CompletedPart {
            part_number: Some(number),
            e_tag: Some(ETag::Strong(etag.to_owned())),
            ..Default::default()
        }
    }

    #[test]
    fn completions_name_uploaded_parts_in_order() {
        let big = MIN_PART_BYTES;
        let stored = [
            part(1, "a".repeat(32).as_str(), big),
            part(2, "b".repeat(32).as_str(), big),
            part(3, "c".repeat(32).as_str(), 1),
        ];
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let c = "c".repeat(32);
        let chosen = chosen_parts(&[completed(1, &a), completed(3, &c)], &stored, None).unwrap();
        assert_eq!(chosen.len(), 2);
        let code = |requested: &[dto::CompletedPart]| {
            chosen_parts(requested, &stored, None)
                .unwrap_err()
                .code()
                .clone()
        };
        assert_eq!(code(&[]), S3ErrorCode::MalformedXML);
        assert_eq!(
            code(&[completed(2, &b), completed(1, &a)]),
            S3ErrorCode::InvalidPartOrder
        );
        assert_eq!(code(&[completed(4, &a)]), S3ErrorCode::InvalidPart);
        assert_eq!(code(&[completed(1, &b)]), S3ErrorCode::InvalidPart);
        assert_eq!(
            code(&[completed(3, &c), completed(4, &c)]),
            S3ErrorCode::InvalidPart
        );
        let small = [part(1, &a, 1), part(2, &b, 1)];
        assert_eq!(
            chosen_parts(&[completed(1, &a), completed(2, &b)], &small, None)
                .unwrap_err()
                .code(),
            &S3ErrorCode::EntityTooSmall
        );
    }

    #[test]
    fn completions_naming_part_checksums_must_match_them() {
        let sha = UploadChecksum::requested(Some("SHA256"), None)
            .unwrap()
            .unwrap();
        let a = "a".repeat(32);
        let stored = [part(1, &a, 1)];
        let named = |checksum: Option<&str>| dto::CompletedPart {
            checksum_sha256: checksum.map(str::to_owned),
            ..completed(1, &a)
        };
        assert!(chosen_parts(&[named(None)], &stored, Some(sha)).is_ok());
        assert!(chosen_parts(&[named(Some("sum-1"))], &stored, Some(sha)).is_ok());
        assert_eq!(
            chosen_parts(&[named(Some("other"))], &stored, Some(sha))
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidPart
        );
        // Without an algorithm, part checksums are not compared.
        assert!(chosen_parts(&[named(Some("other"))], &stored, None).is_ok());
    }

    #[test]
    fn completions_get_the_checksum_of_their_parts() {
        let sha = UploadChecksum::requested(Some("SHA256"), None).unwrap();
        // The SHA-256 of 1024 'A's, and the composite checksum of it alone (s3-tests).
        let mut one = part(1, &"a".repeat(32), 1024);
        one.checksum = Some("arcu6553sHVAiX4MjW0j7I7vD4w6R+Gz9Ok0Q9lTa+0=".to_owned());
        let parts = [one];
        let composite = "Ok6Cs5b96ux6+MWQkJO7UBT5sKPBeXBLwvj/hK89smg=-1";
        let none = dto::Checksum::default();
        let claimed = |value: &str| dto::Checksum {
            checksum_sha256: Some(value.to_owned()),
            ..Default::default()
        };
        let checksum = completed_checksum(sha, &parts, &none, None)
            .unwrap()
            .unwrap();
        assert_eq!(checksum.value, composite);
        assert!(checksum.composite);
        assert!(completed_checksum(sha, &parts, &claimed(composite), None).is_ok());
        assert!(
            completed_checksum(
                sha,
                &parts,
                &claimed(&composite[..composite.len() - 2]),
                None
            )
            .is_ok(),
            "without the part count"
        );
        let code = |claimed: &dto::Checksum, checksum_type: Option<&str>| {
            completed_checksum(sha, &parts, claimed, checksum_type)
                .unwrap_err()
                .code()
                .clone()
        };
        assert_eq!(code(&claimed("bad"), None), S3ErrorCode::BadDigest);
        assert_eq!(
            code(&none, Some("FULL_OBJECT")),
            S3ErrorCode::InvalidRequest
        );
        let crc = dto::Checksum {
            checksum_crc32: Some("AAAAAA==".to_owned()),
            ..Default::default()
        };
        assert_eq!(code(&crc, None), S3ErrorCode::InvalidRequest);
        // An upload without an algorithm has no checksum and takes none.
        assert_eq!(completed_checksum(None, &parts, &none, None).unwrap(), None);
        assert!(completed_checksum(None, &parts, &crc, None).is_err());
    }

    #[test]
    fn multipart_etags_hash_the_part_md5s() {
        // The MD5s of "a" and "b", and the MD5 of their concatenated digests.
        let parts = [
            part(1, "0cc175b9c0f1b6a831c399e269772661", 1),
            part(2, "92eb5ffee6ae2fec3ad71c777531578f", 1),
        ];
        let etag = multipart_etag(&parts).unwrap();
        assert!(etag.ends_with("-2"), "{etag}");
        let mut expected = Md5::new();
        expected.update(&[
            0x0c, 0xc1, 0x75, 0xb9, 0xc0, 0xf1, 0xb6, 0xa8, 0x31, 0xc3, 0x99, 0xe2, 0x69, 0x77,
            0x26, 0x61,
        ]);
        expected.update(&[
            0x92, 0xeb, 0x5f, 0xfe, 0xe6, 0xae, 0x2f, 0xec, 0x3a, 0xd7, 0x1c, 0x77, 0x75, 0x31,
            0x57, 0x8f,
        ]);
        assert_eq!(etag, format!("{}-2", upload::hex(&expected.finalize())));
        assert!(multipart_etag(&[part(1, "zz", 1)]).is_err());
    }

    #[test]
    fn copy_ranges_name_inclusive_offsets() {
        assert_eq!(copy_range(None, 10).unwrap(), (0, 10));
        assert_eq!(copy_range(Some("bytes=0-9"), 10).unwrap(), (0, 10));
        assert_eq!(copy_range(Some("bytes=3-3"), 10).unwrap(), (3, 1));
        let code = |range: &str| copy_range(Some(range), 10).unwrap_err().code().clone();
        assert_eq!(code("bytes=0-10"), S3ErrorCode::InvalidRange);
        assert_eq!(code("bytes=5-4"), S3ErrorCode::InvalidRange);
        for malformed in ["0-9", "bytes=-5", "bytes=5-", "bytes=a-b", "items=0-1"] {
            assert_eq!(code(malformed), S3ErrorCode::InvalidArgument, "{malformed}");
        }
    }

    #[test]
    fn copied_parts_are_hashed_while_they_are_written() {
        let dir = std::env::temp_dir().join(format!(
            "gono-s3-copy-part-{:016x}",
            rand::rng().random::<u64>()
        ));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source");
        std::fs::write(&source, b"0123456789").unwrap();
        let part = dir.join("part");
        let (md5, crc) = copy_part(
            std::fs::File::open(&source).unwrap(),
            2,
            5,
            &part,
            Some("CRC32"),
        )
        .unwrap();
        assert_eq!(std::fs::read(&part).unwrap(), b"23456");
        assert_eq!(md5, Md5::checksum(b"23456"));
        let mut hasher = s3s::checksum::ChecksumHasher::default();
        upload::enable(&mut hasher, "CRC32");
        hasher.update(b"23456");
        assert_eq!(crc, hasher.finalize().checksum_crc32);
        let short = copy_part(
            std::fs::File::open(&source).unwrap(),
            8,
            5,
            &dir.join("short"),
            None,
        );
        assert_eq!(short.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parts_are_assembled_in_place_and_the_first_one_put_back() {
        let dir = std::env::temp_dir().join(format!(
            "gono-s3-assemble-{:016x}",
            rand::rng().random::<u64>()
        ));
        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        for (number, content) in [(1, "first-"), (2, "second-"), (3, "third")] {
            std::fs::write(staging.join(format!("{number}.x")), content).unwrap();
        }
        let parts = [part(1, "a", 6), part(2, "b", 7), part(3, "c", 5)];
        let temp = dir.join("object");
        assemble(&staging, &parts, &temp).unwrap();
        assert_eq!(std::fs::read(&temp).unwrap(), b"first-second-third");
        // The first part became the object; the others are still staged.
        assert!(!staging.join("1.x").exists());
        assert!(staging.join("2.x").exists());

        // An object that is not installed gives the first part back as it was.
        put_back_first_part(&staging, &parts[0], &temp).unwrap();
        assert!(!temp.exists());
        assert_eq!(std::fs::read(staging.join("1.x")).unwrap(), b"first-");

        // A part of the wrong size fails the assembly, and the first part is back too.
        let wrong = [part(1, "a", 6), part(2, "b", 99)];
        assert_eq!(
            assemble(&staging, &wrong, &temp).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(!temp.exists());
        assert_eq!(std::fs::read(staging.join("1.x")).unwrap(), b"first-");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn upload_metadata_round_trips() {
        let meta = ObjectMeta {
            public_read: true,
            content_type: Some("video/mp4".into()),
            cache_control: Some("no-cache".into()),
            user_meta: [("mtime".to_owned(), "1".to_owned())].into(),
            tags: [("project".to_owned(), "blue".to_owned())].into(),
            ..ObjectMeta::default()
        };
        assert_eq!(meta_from_json(&meta_to_json(&meta, None)), meta);
        assert_eq!(meta_from_json("not json"), ObjectMeta::default());
        assert_eq!(checksum_from_json(&meta_to_json(&meta, None)), None);
        let crc = UploadChecksum::requested(Some("CRC32"), Some("FULL_OBJECT")).unwrap();
        assert_eq!(checksum_from_json(&meta_to_json(&meta, crc)), crc);
    }
}
