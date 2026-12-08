//! Object operations: reads and writes by client path for callers that are not dav-server, such
//! as the S3 API.
//!
//! dav-server and the chunked upload reach the tree through DAV paths. An S3 request names a
//! bucket, which is a mount of the request's [`Identity`], and a key; together they are a client
//! path. The operations here take that client path, apply the same scope and path checks as
//! every WebDAV request, and add S3's rules:
//!
//! - **No folders in S3**: a write creates its missing parent folders, each recorded in the
//!   MetaStore. Parents are checked and created under a lock per account, so a file is never
//!   recorded below a folder whose own record is still to come (recording a folder clears stale
//!   rows below it, which would take the file's S3 metadata along). A WebDAV `MKCOL` of the same
//!   new folder at the same instant does not take that lock; the file's row is then adopted
//!   again on the next lookup, without its S3 metadata.
//! - **Keys name files**: writing where a folder is, or below a file, is refused
//!   ([`ObjectError::IsFolder`], [`ObjectError::ParentIsFile`]). Deleting removes only the file;
//!   folders that become empty stay, because they may be the WebDAV user's own.
//! - **Conditional writes** ([`WriteCondition`]): `CreateOnly` installs with `link(2)`, which
//!   fails atomically when the name is taken, by any writer. `IfMatch`, `IfExists` and
//!   `IfNoneMatch` compare the S3 ETag and install under a lock per path, which makes them
//!   atomic against the other writes here; WebDAV writes do not take that lock.
//! - **S3 metadata of one version**: [`ScopedFs::object`] returns the stored [`ObjectMeta`] only
//!   while the file on disk is still the version it was written with.
//! - **Spellings**: S3 keys need not be in NFC; the tree's names are. A write may name the client
//!   path as its key spelled it; the file and the folders it creates record that spelling
//!   (`files.s3_path`), and a write whose spelling differs from what is stored there already
//!   (a key that differs only in Unicode normalization, in any segment) fails with
//!   [`ObjectError::KeyConflict`]: one file tree cannot hold both. A folder without files below
//!   it holds no key, so it takes the new spelling instead. A write of a spelled key holds its
//!   account's spellings shared from its checks to its record, and a write that respells a
//!   folder holds them exclusively while it does, so no file is ever recorded with a spelling
//!   its folder no longer has.
//! - Every write runs to completion even if the request is dropped, like every other write.
//!
//! WebDAV locks are the caller's concern ([`crate::locks::write_conflict`]), as for the chunked
//! upload.

use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{Arc, Mutex as SyncMutex, Weak},
    time::SystemTime,
};

use dav_server::fs::FsError;
use gono_server_core::{
    RelPath,
    meta::{DiskStat, ObjectMeta},
    storage::lstat_beneath,
};
use http::Method;
use rand::RngExt as _;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};

use crate::{
    ctx::{Ctx, RequestInfo},
    fs::{ScopedFs, disk_stat},
    identity::Identity,
    metadata::Entry,
    resolve::{self, Location},
};

/// Locks per account are striped over this many mutexes.
const STRIPES: usize = 64;

/// The lock table of paths is swept of unused entries once it holds this many.
const PATH_TABLE_SWEEP: usize = 1024;

/// Why an object operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectError {
    /// Nothing is there, or the path is outside the identity's mounts.
    NotFound,
    /// The identity may not write there, or the path is a mount root.
    Forbidden,
    /// The path is a folder.
    IsFolder,
    /// A parent of the path is a file.
    ParentIsFile,
    /// The [`WriteCondition`] does not hold.
    PreconditionFailed,
    /// The path, or a folder on it, is stored with another spelling of its names (see the
    /// module documentation).
    KeyConflict,
    /// The file system is full.
    InsufficientStorage,
    /// The write does not fit the account's quota, or the account is over it
    /// ([`gono_server_core::quota`]).
    QuotaExceeded,
    /// Anything else; logged where it happened.
    Failed,
}

impl std::fmt::Display for ObjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "not found",
            Self::Forbidden => "forbidden",
            Self::IsFolder => "the path is a folder",
            Self::ParentIsFile => "a parent of the path is a file",
            Self::PreconditionFailed => "precondition failed",
            Self::KeyConflict => "stored with another spelling",
            Self::InsufficientStorage => "insufficient storage",
            Self::QuotaExceeded => "the account's quota is used up",
            Self::Failed => "failed",
        })
    }
}

impl std::error::Error for ObjectError {}

impl From<FsError> for ObjectError {
    fn from(err: FsError) -> Self {
        match err {
            FsError::NotFound => Self::NotFound,
            FsError::Forbidden => Self::Forbidden,
            FsError::InsufficientStorage => Self::InsufficientStorage,
            _ => Self::Failed,
        }
    }
}

fn object_io_error(err: io::Error) -> ObjectError {
    match err.kind() {
        io::ErrorKind::NotFound => ObjectError::NotFound,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            ObjectError::InsufficientStorage
        }
        _ => {
            tracing::error!(error = %err, "object operation failed");
            ObjectError::Failed
        }
    }
}

fn object_db_error(err: gono_server_core::Error) -> ObjectError {
    tracing::error!(error = %err, "metadata update failed");
    ObjectError::Failed
}

/// When a write may happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteCondition {
    /// Always.
    Always,
    /// Only if nothing is at the path (`If-None-Match: *`).
    CreateOnly,
    /// Only if a file is at the path and its S3 ETag (without quotes) is this one (`If-Match`).
    /// Fails with [`ObjectError::NotFound`] when nothing is there.
    IfMatch(String),
    /// Only if a file is at the path (`If-Match: *`). Fails with [`ObjectError::NotFound`]
    /// when nothing is there.
    IfExists,
    /// Unless a file is at the path whose S3 ETag (without quotes) is this one
    /// (`If-None-Match` with an ETag).
    IfNoneMatch(String),
}

/// The mutex of each path in use, by owner and storage path.
type PathLocks = HashMap<(i64, String), Weak<Mutex<()>>>;

/// The mutexes behind the locks per path and per account.
///
/// A path's lock is held from the checks of a write to its record in the database, which can
/// take a while under load; so writers of different paths never share one: the table holds a
/// mutex per path in use (writers of one path find the same one while any of them holds or
/// awaits it). Folder creation is rare and short, so accounts share striped mutexes, and so do
/// the spellings, which are held shared except while a folder is respelled.
///
/// Order: a path's lock, then the account's spellings, then the account's folder creation.
#[derive(Debug)]
pub(crate) struct ObjectLocks {
    paths: SyncMutex<PathLocks>,
    accounts: Vec<Arc<Mutex<()>>>,
    spellings: Vec<Arc<RwLock<()>>>,
}

impl ObjectLocks {
    pub(crate) fn new() -> Self {
        Self {
            paths: SyncMutex::new(HashMap::new()),
            accounts: (0..STRIPES).map(|_| Arc::new(Mutex::new(()))).collect(),
            spellings: (0..STRIPES).map(|_| Arc::new(RwLock::new(()))).collect(),
        }
    }

    fn stripe(owner: i64) -> usize {
        usize::try_from(owner.rem_euclid(STRIPES as i64)).unwrap_or(0)
    }

    /// The lock of `owner`'s spellings: a write of a spelled key holds it shared from its
    /// spelling checks to its record; respelling a folder holds it exclusively.
    fn spellings(&self, owner: i64) -> Arc<RwLock<()>> {
        self.spellings[Self::stripe(owner)].clone()
    }

    /// The lock of `owner`'s path `rel`. Taken before the account's lock, never after it.
    async fn path(&self, owner: i64, rel: &RelPath) -> OwnedMutexGuard<()> {
        let mutex = {
            let mut table = self
                .paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if table.len() >= PATH_TABLE_SWEEP {
                table.retain(|_, mutex| mutex.strong_count() > 0);
            }
            let entry = table.entry((owner, rel.as_str().to_owned())).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let mutex = Arc::new(Mutex::new(()));
                *entry = Arc::downgrade(&mutex);
                mutex
            })
        };
        mutex.lock_owned().await
    }

    /// The lock of `owner`'s folder creation.
    async fn account(&self, owner: i64) -> OwnedMutexGuard<()> {
        self.accounts[Self::stripe(owner)]
            .clone()
            .lock_owned()
            .await
    }
}

/// Runs blocking code on the blocking thread pool.
async fn blocking<T, F>(f: F) -> Result<T, ObjectError>
where
    F: FnOnce() -> Result<T, ObjectError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ObjectError::Failed)?
}

/// Runs `future` to completion even if the request that started it is dropped.
async fn detached<T, F>(future: F) -> Result<T, ObjectError>
where
    F: Future<Output = Result<T, ObjectError>> + Send + 'static,
    T: Send + 'static,
{
    tokio::spawn(future)
        .await
        .map_err(|_| ObjectError::Failed)?
}

/// A resolved write target.
struct Target {
    ctx: Ctx,
    location: Location,
    owner: i64,
    /// The path inside the owner's storage.
    storage: RelPath,
    /// The storage path of the target's mount: parents are created below it, never above.
    mount_root: RelPath,
    /// The client path of the target's mount.
    mount_path: RelPath,
}

impl ScopedFs {
    /// The file at client path `client` and its S3 metadata. The metadata is `None` when the
    /// version was not written through S3, and also when the file changed on disk behind the
    /// server's back since (it described other content then).
    pub async fn object(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
    ) -> Result<(Arc<Entry>, Option<ObjectMeta>), ObjectError> {
        let entry = self.stat(identity.clone(), client).await?;
        if entry.is_dir() {
            return Err(ObjectError::IsFolder);
        }
        let meta = self.version_meta(identity.user_id, &entry).await?;
        Ok((entry, meta))
    }

    /// What an object written to client path `client` may hold under the quota of the
    /// account: `None` without a limit, else what the quota leaves once the object it would
    /// replace is credited. [`ObjectError::QuotaExceeded`] while the account is over its quota.
    /// Writes check again when they install; this lets uploads fail before their body arrives.
    pub async fn object_allowance(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
    ) -> Result<Option<u64>, ObjectError> {
        let room = self.room(identity.user_id).await?;
        if room.over() {
            return Err(ObjectError::QuotaExceeded);
        }
        if room.limit.is_none() {
            return Ok(None);
        }
        let replaced = match self.stat(identity, client).await {
            Ok(entry) if !entry.is_dir() => entry.size,
            _ => 0,
        };
        Ok(room.allowance(replaced))
    }

    /// The S3 metadata of the file version `entry` describes, while it is the recorded version.
    async fn version_meta(
        &self,
        owner: i64,
        entry: &Entry,
    ) -> Result<Option<ObjectMeta>, ObjectError> {
        let file_id = entry.file_id.ok_or(ObjectError::Failed)?;
        // A file changed behind the server's back gets an ETag derived from the disk, never the
        // recorded one (see `ScopedFs::storage_entry`).
        let recorded = self
            .meta()
            .get_by_id(owner, file_id)
            .await
            .map_err(object_db_error)?
            .is_some_and(|row| row.etag == entry.etag);
        if !recorded {
            return Ok(None);
        }
        self.meta()
            .object_meta(file_id)
            .await
            .map_err(object_db_error)
    }

    /// Installs `temp` as the file at client path `client` with the S3 metadata `object`, if
    /// `condition` holds, creating missing parent folders. `spelled` is the client path as the
    /// S3 key spelled it (see the module documentation); `None` keeps what is stored.
    ///
    /// `temp` must be a complete, synced file on the data directory's file system (in `tmp/`).
    /// On error it is left for the caller to remove. It must fit the account's quota.
    pub async fn put_object(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
        spelled: Option<&str>,
        temp: PathBuf,
        object: ObjectMeta,
        condition: WriteCondition,
    ) -> Result<Arc<Entry>, ObjectError> {
        self.put_counted_object(identity, client, spelled, temp, object, condition, 0)
            .await
    }

    /// [`Self::put_object`] for content of which the account's usage counts `counted` bytes
    /// already (the parts of a multipart upload): only the rest must fit its quota, so
    /// completing an upload never fails on it.
    // The arguments of `put_object` and one more.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_counted_object(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
        spelled: Option<&str>,
        temp: PathBuf,
        object: ObjectMeta,
        condition: WriteCondition,
        counted: u64,
    ) -> Result<Arc<Entry>, ObjectError> {
        let target = self.object_target(identity, client, Method::PUT).await?;
        let spelled = self.spelled_storage(&target, spelled).await?;
        // A single upload's S3 ETag is the MD5 of its content.
        let md5 = object
            .s3_etag
            .as_deref()
            .and_then(gono_server_core::meta::md5_from_hex);
        let fs = self.clone();
        detached(async move {
            fs.install_object(target, temp, object, condition, spelled, md5, counted)
                .await
        })
        .await
    }

    /// Copies the file at client path `from` to client path `to` with the S3 metadata `object`,
    /// if `condition` holds, creating missing parent folders of `to`. The copy is a new version:
    /// its modification time is `modified`, or now.
    // The arguments are what a CopyObject request names; a struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub async fn copy_object(
        &self,
        identity: Arc<Identity>,
        from: &RelPath,
        to: &RelPath,
        spelled: Option<&str>,
        object: ObjectMeta,
        condition: WriteCondition,
        modified: Option<SystemTime>,
    ) -> Result<Arc<Entry>, ObjectError> {
        let source = self.stat(identity.clone(), from).await?;
        if source.is_dir() {
            return Err(ObjectError::IsFolder);
        }
        // The same content as the source.
        let md5 = source.md5.or_else(|| {
            object
                .s3_etag
                .as_deref()
                .and_then(gono_server_core::meta::md5_from_hex)
        });
        let source = source
            .location
            .storage()
            .cloned()
            .ok_or(ObjectError::NotFound)?;
        let target = self.object_target(identity, to, Method::PUT).await?;
        let spelled = self.spelled_storage(&target, spelled).await?;
        let root = self.user_root(target.owner);
        let tmp_dir = self.layout().tmp_dir();
        let fs = self.clone();
        detached(async move {
            let temp = blocking(move || {
                let meta = lstat_beneath(&root, &source)
                    .map_err(object_io_error)?
                    .ok_or(ObjectError::NotFound)?;
                if !meta.is_file() {
                    return Err(ObjectError::NotFound);
                }
                let temp = tmp_dir.join(format!("{:032x}.part", rand::rng().random::<u128>()));
                let copied = std::fs::copy(source.to_fs_path(&root), &temp).and_then(|_| {
                    let file = std::fs::OpenOptions::new().write(true).open(&temp)?;
                    file.set_modified(modified.unwrap_or_else(SystemTime::now))?;
                    file.sync_all()
                });
                if let Err(err) = copied {
                    let _ = std::fs::remove_file(&temp);
                    return Err(object_io_error(err));
                }
                Ok(temp)
            })
            .await?;
            let result = fs
                .install_object(target, temp.clone(), object, condition, spelled, md5, 0)
                .await;
            if result.is_err() {
                let _ = tokio::fs::remove_file(&temp).await;
            }
            result
        })
        .await
    }

    /// Creates the folder at client path `client` and its missing parents (an S3 folder
    /// marker, a key ending in `/` with an empty body). An existing folder is fine.
    pub async fn put_folder(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
    ) -> Result<Arc<Entry>, ObjectError> {
        self.put_spelled_folder(identity, client, None).await
    }

    /// [`Self::put_folder`] for an S3 key that spells the client path `spelled` (see the module
    /// documentation): an existing folder must be spelled that way.
    pub async fn put_spelled_folder(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
        spelled: Option<&str>,
    ) -> Result<Arc<Entry>, ObjectError> {
        let location = resolve::resolve_client(&identity, client.clone())?;
        if !location.writable(&identity) {
            return Err(ObjectError::Forbidden);
        }
        let (mount_root, mount_path) = location
            .mount(&identity)
            .map(|mount| (mount.storage_path.clone(), mount.mount_path.clone()))
            .ok_or(ObjectError::Forbidden)?;
        let storage = location.storage().cloned().ok_or(ObjectError::Forbidden)?;
        let owner = identity.user_id;
        self.ensure_user(owner).await?;
        // Nothing is created while the account is over its quota.
        if !self.room(owner).await?.admits(0, 0) {
            return Err(ObjectError::QuotaExceeded);
        }
        let spelled = match spelled {
            Some(spelled) => Some(
                self.spelled_below(owner, &mount_root, &mount_path, spelled)
                    .await?,
            ),
            None => None,
        };
        let fs = self.clone();
        let ctx = Ctx::new(identity.clone(), RequestInfo::new(Method::PUT));
        detached(async move {
            let _spellings = match &spelled {
                Some(spelled) => Some(
                    fs.spelled_folders(owner, &mount_root, &storage, true, spelled)
                        .await?,
                ),
                None => {
                    fs.create_folders(owner, &mount_root, &storage, true, None)
                        .await?;
                    None
                }
            };
            Ok(fs.lookup(&ctx, &location).await?)
        })
        .await
    }

    /// The storage path `target` names, as the S3 key spells it (`spelled` is the client path
    /// as spelled).
    async fn spelled_storage(
        &self,
        target: &Target,
        spelled: Option<&str>,
    ) -> Result<Option<String>, ObjectError> {
        match spelled {
            Some(spelled) => Ok(Some(
                self.spelled_below(
                    target.owner,
                    &target.mount_root,
                    &target.mount_path,
                    spelled,
                )
                .await?,
            )),
            None => Ok(None),
        }
    }

    /// The storage path of client path `spelled` (spelled as an S3 key spells it) below the
    /// mount at `mount_path`, whose storage folder is `mount_root`: the folder's own spelling,
    /// then the key's.
    async fn spelled_below(
        &self,
        owner: i64,
        mount_root: &RelPath,
        mount_path: &RelPath,
        spelled: &str,
    ) -> Result<String, ObjectError> {
        let below = if mount_path.is_root() {
            Some(spelled)
        } else {
            spelled
                .strip_prefix(mount_path.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
        }
        .ok_or(ObjectError::Failed)?;
        if mount_root.is_root() {
            return Ok(below.to_owned());
        }
        let root = self
            .meta()
            .get(owner, mount_root)
            .await
            .map_err(object_db_error)?;
        let root = root
            .as_ref()
            .map_or(mount_root.as_str(), |row| row.spelled());
        Ok(format!("{root}/{below}"))
    }

    /// Creates the folder `dir` (only its ancestors when `include_dir` is false) and its
    /// missing ancestors below `mount_root`, spelled as `spelled_dir`, the spelled path of `dir`,
    /// and makes the existing ones spelled that way: a folder spelled otherwise takes the new
    /// spelling if no file is below it (it holds no key then), and the write fails with
    /// [`ObjectError::KeyConflict`] otherwise.
    ///
    /// Returns the account's spellings held shared: the caller keeps them until its write is
    /// recorded, so that no folder on its path is respelled meanwhile.
    async fn spelled_folders(
        &self,
        owner: i64,
        mount_root: &RelPath,
        dir: &RelPath,
        include_dir: bool,
        spelled_dir: &str,
    ) -> Result<OwnedRwLockReadGuard<()>, ObjectError> {
        let lock = self.object_locks().spellings(owner);
        let shared = lock.clone().read_owned().await;
        self.create_folders(owner, mount_root, dir, include_dir, Some(spelled_dir))
            .await?;
        // The folder named last decides: with its spelling right, its ancestors' are too (a
        // row is spelled as its parent, plus its own name).
        let checked = if include_dir {
            Some(dir.clone())
        } else {
            dir.parent()
        };
        let Some(checked) = checked.filter(|folder| folder != mount_root && !folder.is_root())
        else {
            return Ok(shared);
        };
        let spelled_checked = if include_dir {
            spelled_dir
        } else {
            spelled_dir
                .rsplit_once('/')
                .map_or("", |(parent, _)| parent)
        };
        if self
            .check_spelling(owner, &checked, spelled_checked)
            .await
            .is_ok()
        {
            return Ok(shared);
        }
        // Respelling: wait until no other write of the account is between its spelling checks
        // and its record, then check again from the top.
        drop(shared);
        let exclusive = lock.write_owned().await;
        self.align_folder_spelling(owner, mount_root, &checked, spelled_checked)
            .await?;
        Ok(exclusive.downgrade())
    }

    /// Makes the folder `dir` (below the mount at `mount_root`) and its folders spelled as
    /// `spelled`, the spelled path of `dir`: a folder spelled otherwise takes the new spelling if
    /// no file is below it (it holds no key then), and the write fails with
    /// [`ObjectError::KeyConflict`] otherwise. Called with the account's spellings held
    /// exclusively.
    async fn align_folder_spelling(
        &self,
        owner: i64,
        mount_root: &RelPath,
        dir: &RelPath,
        spelled: &str,
    ) -> Result<(), ObjectError> {
        if self.check_spelling(owner, dir, spelled).await.is_ok() {
            return Ok(());
        }
        // From the top down, the first folder spelled otherwise decides.
        let mut folders: Vec<RelPath> = dir
            .ancestors()
            .into_iter()
            .filter(|ancestor| ancestor.starts_with(mount_root) && ancestor != mount_root)
            .collect();
        folders.push(dir.clone());
        for folder in folders {
            let depth = folder.as_str().split('/').count();
            let expected = spelled.split('/').take(depth).collect::<Vec<_>>().join("/");
            if self.check_spelling(owner, &folder, &expected).await.is_ok() {
                continue;
            }
            let respelled = self
                .meta()
                .respell_empty_folder(owner, &folder, &expected)
                .await
                .map_err(object_db_error)?;
            if !respelled {
                return Err(ObjectError::KeyConflict);
            }
        }
        Ok(())
    }

    /// Fails with [`ObjectError::KeyConflict`] unless the entry at `storage`, if there is one,
    /// is spelled `spelled`.
    async fn check_spelling(
        &self,
        owner: i64,
        storage: &RelPath,
        spelled: &str,
    ) -> Result<(), ObjectError> {
        let row = self
            .meta()
            .get(owner, storage)
            .await
            .map_err(object_db_error)?;
        match row {
            Some(row) if row.spelled() != spelled => Err(ObjectError::KeyConflict),
            _ => Ok(()),
        }
    }

    /// Opens the file at client path `client` for reading, with its S3 metadata as
    /// [`Self::object`] returns it. The last path component is opened without following
    /// symbolic links, like a WebDAV `GET`.
    pub async fn open_object(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
    ) -> Result<(Arc<Entry>, Option<ObjectMeta>, std::fs::File), ObjectError> {
        let (entry, meta) = self.object(identity.clone(), client).await?;
        let storage = entry
            .location
            .storage()
            .cloned()
            .ok_or(ObjectError::NotFound)?;
        let path = storage.to_fs_path(&self.user_root(identity.user_id));
        let file = blocking(move || {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
            options.open(path).map_err(object_io_error)
        })
        .await?;
        Ok((entry, meta, file))
    }

    /// Removes the folder at client path `client` with its subfolders if no file is left
    /// below it (deleting an S3 bucket, or an S3 folder marker). Returns `false`, and removes
    /// nothing, when there is no folder there or files are left. A mount root is refused.
    pub async fn remove_empty_folder(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
    ) -> Result<bool, ObjectError> {
        let target = self.object_target(identity, client, Method::DELETE).await?;
        let fs = self.clone();
        detached(async move {
            let _path = fs.object_locks().path(target.owner, &target.storage).await;
            // Folder creation of uploads takes this lock too, so none starts filling the
            // folder while it is checked and removed.
            let _account = fs.object_locks().account(target.owner).await;
            let root = fs.user_root(target.owner);
            let rel = target.storage.clone();
            let removed = blocking(move || {
                match lstat_beneath(&root, &rel).map_err(object_io_error)? {
                    Some(meta) if meta.is_dir() => {}
                    _ => return Ok(false),
                }
                let path = rel.to_fs_path(&root);
                if holds_files(&path).map_err(object_io_error)? {
                    return Ok(false);
                }
                std::fs::remove_dir_all(&path).map_err(object_io_error)?;
                Ok(true)
            })
            .await?;
            if removed {
                fs.meta()
                    .record_delete(target.owner, &target.storage)
                    .await
                    .map_err(object_db_error)?;
                target.ctx.forget(&target.storage);
            }
            Ok(removed)
        })
        .await
    }

    /// Deletes the file at client path `client` if it is still the version with WebDAV ETag
    /// `etag`, and on disk as recorded. Returns `false`, deleting nothing, otherwise: for
    /// deletions the server decides on its own (lifecycle rules), a write that came since
    /// wins. WebDAV locks are the caller's concern, as for every object write.
    pub async fn delete_object_version(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
        etag: &str,
    ) -> Result<bool, ObjectError> {
        let target = self.object_target(identity, client, Method::DELETE).await?;
        let fs = self.clone();
        let etag = etag.to_owned();
        detached(async move {
            let _path = fs.object_locks().path(target.owner, &target.storage).await;
            let row = fs
                .meta()
                .get(target.owner, &target.storage)
                .await
                .map_err(object_db_error)?;
            let Some(row) = row.filter(|row| !row.is_dir && row.etag == etag) else {
                return Ok(false);
            };
            let root = fs.user_root(target.owner);
            let rel = target.storage.clone();
            let removed = blocking(move || {
                match lstat_beneath(&root, &rel).map_err(object_io_error)? {
                    Some(meta) if meta.is_file() => {
                        let stat = disk_stat(&meta);
                        if stat.mtime_ns != row.mtime_ns || stat.size != row.size {
                            return Ok(false);
                        }
                    }
                    _ => return Ok(false),
                }
                match std::fs::remove_file(rel.to_fs_path(&root)) {
                    Ok(()) => Ok(true),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(err) => Err(object_io_error(err)),
                }
            })
            .await?;
            if removed {
                fs.meta()
                    .record_delete(target.owner, &target.storage)
                    .await
                    .map_err(object_db_error)?;
                target.ctx.forget(&target.storage);
            }
            Ok(removed)
        })
        .await
    }

    /// Deletes the file at client path `client`. Returns `false` when there is no file there
    /// (nothing, or a folder): deleting a missing object succeeds in S3. Parent folders stay.
    pub async fn delete_object(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
    ) -> Result<bool, ObjectError> {
        let target = self.object_target(identity, client, Method::DELETE).await?;
        let fs = self.clone();
        detached(async move {
            let _path = fs.object_locks().path(target.owner, &target.storage).await;
            let root = fs.user_root(target.owner);
            let rel = target.storage.clone();
            let removed = blocking(move || {
                match lstat_beneath(&root, &rel).map_err(object_io_error)? {
                    Some(meta) if meta.is_file() => {}
                    _ => return Ok(false),
                }
                match std::fs::remove_file(rel.to_fs_path(&root)) {
                    Ok(()) => Ok(true),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(err) => Err(object_io_error(err)),
                }
            })
            .await?;
            if removed {
                fs.meta()
                    .record_delete(target.owner, &target.storage)
                    .await
                    .map_err(object_db_error)?;
                target.ctx.forget(&target.storage);
            }
            Ok(removed)
        })
        .await
    }

    /// Resolves the target of a write or delete: a writable path inside a mount, not the mount
    /// root itself.
    async fn object_target(
        &self,
        identity: Arc<Identity>,
        client: &RelPath,
        method: Method,
    ) -> Result<Target, ObjectError> {
        let location = resolve::resolve_client(&identity, client.clone())?;
        if !location.writable(&identity) || location.is_mount_root(&identity) {
            return Err(ObjectError::Forbidden);
        }
        let (mount_root, mount_path) = location
            .mount(&identity)
            .map(|mount| (mount.storage_path.clone(), mount.mount_path.clone()))
            .ok_or(ObjectError::Forbidden)?;
        let storage = location.storage().cloned().ok_or(ObjectError::Forbidden)?;
        let owner = identity.user_id;
        self.ensure_user(owner).await?;
        Ok(Target {
            ctx: Ctx::new(identity, RequestInfo::new(method)),
            location,
            owner,
            storage,
            mount_root,
            mount_path,
        })
    }

    /// The body of [`Self::put_object`] and [`Self::copy_object`], run detached. `md5` is the
    /// MD5 of `temp`'s content, if known; the account's usage counts `counted` of its bytes
    /// already, and the rest must fit its quota.
    #[allow(clippy::too_many_arguments)]
    async fn install_object(
        &self,
        target: Target,
        temp: PathBuf,
        object: ObjectMeta,
        condition: WriteCondition,
        spelled: Option<String>,
        md5: Option<[u8; 16]>,
        counted: u64,
    ) -> Result<Arc<Entry>, ObjectError> {
        let Target {
            ctx,
            location,
            owner,
            storage,
            mount_root,
            ..
        } = target;
        let room = self.room(owner).await?;
        if counted == 0 && !room.admits(0, 0) {
            return Err(ObjectError::QuotaExceeded);
        }
        let _path = self.object_locks().path(owner, &storage).await;
        // Under the path's lock: a key that differs only in Unicode normalization from what is
        // stored on its path cannot be stored too. The spellings stay held until the record.
        let _spellings = match (&spelled, storage.parent()) {
            (Some(spelled), Some(_)) => Some(
                self.spelled_folders(owner, &mount_root, &storage, false, spelled)
                    .await?,
            ),
            (None, Some(parent)) => {
                self.create_folders(owner, &mount_root, &parent, true, None)
                    .await?;
                None
            }
            (_, None) => None,
        };
        if let Some(spelled) = &spelled {
            self.check_spelling(owner, &storage, spelled).await?;
        }
        if matches!(
            condition,
            WriteCondition::IfMatch(_) | WriteCondition::IfExists | WriteCondition::IfNoneMatch(_)
        ) {
            let current = match self.lookup(&ctx, &location).await {
                Ok(entry) => Some(entry),
                Err(FsError::NotFound) => None,
                Err(err) => return Err(err.into()),
            };
            let etag = match &current {
                // A folder has no ETag to match, and the write fails on it anyway.
                Some(current) if current.is_dir() => None,
                Some(current) => {
                    let meta = self.version_meta(owner, current).await?;
                    Some(current.s3_etag(meta.as_ref()))
                }
                None => None,
            };
            if current.is_none()
                && matches!(
                    condition,
                    WriteCondition::IfMatch(_) | WriteCondition::IfExists
                )
            {
                return Err(ObjectError::NotFound);
            }
            let holds = match &condition {
                WriteCondition::IfMatch(expected) => etag.as_deref() == Some(expected.as_str()),
                WriteCondition::IfExists => etag.is_some(),
                WriteCondition::IfNoneMatch(unwanted) => etag.as_deref() != Some(unwanted.as_str()),
                _ => true,
            };
            if !holds {
                return Err(ObjectError::PreconditionFailed);
            }
            ctx.forget(&storage);
        }
        let root = self.user_root(owner);
        let rel = storage.clone();
        let create_only = condition == WriteCondition::CreateOnly;
        let stat = blocking(move || {
            let freed = match lstat_beneath(&root, &rel).map_err(object_io_error)? {
                Some(meta) if meta.is_dir() => return Err(ObjectError::IsFolder),
                Some(_) if create_only => return Err(ObjectError::PreconditionFailed),
                Some(meta) => meta.len(),
                None => 0,
            };
            let adding = std::fs::metadata(&temp)
                .map_err(object_io_error)?
                .len()
                .saturating_sub(counted);
            if adding > 0 && !room.admits(adding, freed) {
                return Err(ObjectError::QuotaExceeded);
            }
            let path = rel.to_fs_path(&root);
            if create_only {
                // Unlike rename(2), link(2) never replaces what another writer put there since.
                match std::fs::hard_link(&temp, &path) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&temp);
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(ObjectError::PreconditionFailed);
                    }
                    Err(err) => return Err(object_io_error(err)),
                }
            } else {
                std::fs::rename(&temp, &path).map_err(|err| match err.kind() {
                    // A folder appeared there since the check above.
                    io::ErrorKind::IsADirectory
                    | io::ErrorKind::DirectoryNotEmpty
                    | io::ErrorKind::AlreadyExists => ObjectError::IsFolder,
                    _ => object_io_error(err),
                })?;
            }
            if let Some(parent) = path.parent() {
                std::fs::File::open(parent)
                    .and_then(|dir| dir.sync_all())
                    .map_err(object_io_error)?;
            }
            Ok(disk_stat(
                &std::fs::symlink_metadata(&path).map_err(object_io_error)?,
            ))
        })
        .await?;
        let row = self
            .meta()
            .record_object_write(owner, &storage, stat, md5, &object, spelled.as_deref())
            .await
            .map_err(object_db_error)?;
        Ok(self.remember_row(&ctx, location, &row, stat))
    }

    /// Makes sure `dir` and its ancestors below `mount_root` are folders (only `dir`'s
    /// ancestors when `include_dir` is false), creating and recording the missing ones under the
    /// account's lock.
    async fn create_folders(
        &self,
        owner: i64,
        mount_root: &RelPath,
        dir: &RelPath,
        include_dir: bool,
        spelled_dir: Option<&str>,
    ) -> Result<(), ObjectError> {
        let mut wanted: Vec<RelPath> = dir
            .ancestors()
            .into_iter()
            .filter(|ancestor| ancestor.starts_with(mount_root) && ancestor != mount_root)
            .collect();
        if include_dir && dir != mount_root {
            wanted.push(dir.clone());
        }
        if wanted.is_empty() {
            return Ok(());
        }
        // Mostly every folder is there already, and then nothing needs the account's lock: the
        // deepest one recorded as a folder means all of them are recorded (a row's parent always
        // has a row), and on disk as a folder (looked up without following links) means all of
        // them exist. Both are needed: a writer holding the lock creates a folder on disk before
        // it records it.
        if let Some(deepest) = wanted.last().cloned() {
            let recorded = self
                .meta()
                .get(owner, &deepest)
                .await
                .map_err(object_db_error)?
                .is_some_and(|row| row.is_dir);
            if recorded {
                let root = self.user_root(owner);
                let on_disk = blocking(move || {
                    Ok(lstat_beneath(&root, &deepest)
                        .map_err(object_io_error)?
                        .is_some_and(|meta| meta.is_dir()))
                })
                .await?;
                if on_disk {
                    return Ok(());
                }
            }
        }
        let _account = self.object_locks().account(owner).await;
        for folder in wanted {
            let root = self.user_root(owner);
            let rel = folder.clone();
            let created: Option<DiskStat> = blocking(move || {
                match lstat_beneath(&root, &rel).map_err(object_io_error)? {
                    Some(meta) if meta.is_dir() => return Ok(None),
                    Some(_) => return Err(ObjectError::ParentIsFile),
                    None => {}
                }
                let path = rel.to_fs_path(&root);
                match std::fs::create_dir(&path) {
                    Ok(()) => {}
                    // Created by a writer that does not take the account's lock.
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        return match lstat_beneath(&root, &rel).map_err(object_io_error)? {
                            Some(meta) if meta.is_dir() => Ok(None),
                            _ => Err(ObjectError::ParentIsFile),
                        };
                    }
                    Err(err) => return Err(object_io_error(err)),
                }
                Ok(Some(disk_stat(
                    &std::fs::symlink_metadata(&path).map_err(object_io_error)?,
                )))
            })
            .await?;
            if let Some(stat) = created {
                // The folder as the key spells it: as many segments of the spelled path as the
                // folder has (normalization never adds or removes a '/').
                let spelled = spelled_dir.map(|spelled| {
                    let depth = folder.as_str().split('/').count();
                    spelled.split('/').take(depth).collect::<Vec<_>>().join("/")
                });
                self.meta()
                    .record_spelled_mkdir(owner, &folder, stat.mtime_ns, spelled.as_deref())
                    .await
                    .map_err(object_db_error)?;
            }
        }
        Ok(())
    }
}

/// Whether anything but folders lies below the folder `dir` (symbolic links and special files
/// count, so they are never removed by accident).
fn holds_files(dir: &std::path::Path) -> io::Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if !kind.is_dir() || holds_files(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}
