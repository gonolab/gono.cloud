//! The storage quota of a bucket's owner over HTTP: signed requests through the whole service
//! (SigV4, the access check, s3s's XML errors). A write that does not fit answers `403` with the
//! error code `QuotaExceeded` and stores nothing; `PutObject`, `CopyObject`, browser form uploads
//! and `CreateMultipartUpload` are each checked.

use std::sync::Arc;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use bytes::Bytes;
use gono_server_core::{
    RelPath, Username,
    audit::Actor,
    config::QuotaConfig,
    db,
    locks::LockStore,
    meta::MetaStore,
    products,
    quota::{self, Quotas},
    s3::{self, Grant},
    sealing, settings,
    storage::DataLayout,
    users::{self, NewUser},
};
use gono_server_dav::{Identity, Mount, ScopedFs};
use gono_server_s3::{S3Settings, S3State, Service};
use http::{Request, StatusCode};
use http_body_util::Full;
use s3s::HttpResponse;
use s3s_sigv4::{
    AmzDate, Payload, calculate_signature, create_canonical_request, create_string_to_sign,
};
use secrecy::ExposeSecret as _;

const REGION: &str = "us-east-1";
const BUCKET: &str = "data";
const HOST: &str = "127.0.0.1";
const BOUNDARY: &str = "gono-quota-test-boundary";

struct Fixture {
    _dir: tempfile::TempDir,
    state: S3State,
    service: Service,
    layout: DataLayout,
    owner: i64,
    bucket_id: i64,
    access_key: String,
    secret: String,
}

/// An owner with a bucket `data` (the folder `Buckets/data`), quotas enforced as the server
/// does, and an access key for every bucket.
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let layout = DataLayout::new(dir.path().join("data"));
    layout.create().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let username = Username::new("alice").unwrap();
    let owner = users::create(
        &pool,
        &NewUser {
            username: &username,
            display_name: "Alice",
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::ALL,
        },
        |id| layout.create_user(id),
    )
    .await
    .unwrap();
    let instance_id = settings::instance_id(&pool).await.unwrap();
    let quotas = Quotas::new(
        pool.clone(),
        Arc::new(products::testing()),
        QuotaConfig::default(),
    );
    let fs = ScopedFs::new(layout.clone(), MetaStore::new(pool.clone()), instance_id)
        .with_quotas(quotas);
    let identity = Arc::new(Identity {
        user_id: owner,
        username,
        display_name: "Alice".into(),
        app_password_id: None,
        services: gono_server_core::services::Services::ALL,
        mounts: vec![Mount {
            mount_path: RelPath::root(),
            storage_path: RelPath::root(),
            writable: true,
        }],
    });
    let folder = fs
        .put_folder(identity, &RelPath::parse("Buckets/data").unwrap())
        .await
        .unwrap();
    let bucket_id = s3::create_bucket(
        &pool,
        owner,
        &s3::BucketName::new(BUCKET).unwrap(),
        folder.file_id.unwrap(),
    )
    .await
    .unwrap()
    .id;
    let sealing = sealing::Key::from_bytes(&[7; 32]);
    let (key, secret) = s3::create_key(
        &pool,
        &sealing,
        owner,
        "quota test",
        vec![Grant::everything()],
        None,
    )
    .await
    .unwrap();
    let state = S3State::new(
        pool.clone(),
        fs,
        LockStore::new(pool),
        sealing,
        S3Settings {
            region: REGION.into(),
            bucket_folder: "Buckets".into(),
            allow_anonymous: false,
            multipart_ttl_secs: 3600,
            virtual_host_domain: None,
            website_domain: None,
        },
    );
    Fixture {
        _dir: dir,
        service: gono_server_s3::service(state.clone()),
        state,
        layout,
        owner,
        bucket_id,
        access_key: key.access_key_id,
        secret: secret.expose_secret().to_owned(),
    }
}

/// The current time as `x-amz-date` spells it.
fn amz_now() -> (String, AmzDate) {
    let now = time::OffsetDateTime::from_unix_timestamp(db::unix_now()).unwrap();
    let text = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let date = AmzDate::parse(&text).unwrap();
    (text, date)
}

impl Fixture {
    /// Gives the owner a quota of `bytes`.
    async fn limit(&self, bytes: u64) {
        quota::set_own(
            self.state.pool(),
            self.owner,
            Some(bytes),
            Actor::Cli,
            None,
            None,
            0,
        )
        .await
        .unwrap();
    }

    /// What the owner's files and unfinished uploads hold.
    async fn used(&self) -> quota::Usage {
        quota::usage(self.state.pool(), self.owner).await.unwrap()
    }

    /// Whether the object `key` of the bucket is on disk.
    fn stored(&self, key: &str) -> bool {
        RelPath::parse(&format!("Buckets/{BUCKET}/{key}"))
            .unwrap()
            .to_fs_path(&self.layout.user_files(self.owner))
            .exists()
    }

    /// Whether `tmp/` is empty: no received body was left behind.
    fn tmp_is_empty(&self) -> bool {
        std::fs::read_dir(self.layout.tmp_dir())
            .unwrap()
            .next()
            .is_none()
    }

    /// The credential scope of the access key on `date`.
    fn credential(&self, date: &AmzDate) -> String {
        format!(
            "{}/{}/{REGION}/s3/aws4_request",
            self.access_key,
            date.fmt_date()
        )
    }

    /// A request signed with SigV4 in its headers: `host`, `x-amz-content-sha256`
    /// (`UNSIGNED-PAYLOAD`), `x-amz-date` and the `x-amz-*` headers of `extra` are signed.
    fn signed(
        &self,
        method: &str,
        path: &str,
        query: &str,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Request<Full<Bytes>> {
        let (text, date) = amz_now();
        let mut headers = vec![
            ("host", HOST),
            ("x-amz-content-sha256", "UNSIGNED-PAYLOAD"),
            ("x-amz-date", text.as_str()),
        ];
        headers.extend_from_slice(extra);
        headers.sort_unstable();
        let pairs: Vec<(&str, &str)> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
            .collect();
        let canonical = create_canonical_request(method, path, &pairs, &headers, Payload::Unsigned);
        let to_sign = create_string_to_sign(&canonical, &date, REGION, "s3");
        let signature = calculate_signature(&to_sign, &self.secret, &date, REGION, "s3");
        let names: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}, SignedHeaders={}, Signature={signature}",
            self.credential(&date),
            names.join(";")
        );
        let uri = if query.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{query}")
        };
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", authorization)
            .header("content-length", body.len());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
            .body(Full::new(Bytes::copy_from_slice(body)))
            .unwrap()
    }

    /// `PutObject` of `content` as `key`.
    fn put(&self, key: &str, content: &str) -> Request<Full<Bytes>> {
        self.signed(
            "PUT",
            &format!("/{BUCKET}/{key}"),
            "",
            &[],
            content.as_bytes(),
        )
    }

    /// `CopyObject` of `from` to `to`, both in the bucket.
    fn copy(&self, from: &str, to: &str) -> Request<Full<Bytes>> {
        self.signed(
            "PUT",
            &format!("/{BUCKET}/{to}"),
            "",
            &[("x-amz-copy-source", &format!("/{BUCKET}/{from}"))],
            b"",
        )
    }

    /// A browser form upload (`POST` to the bucket) of `content` as `key`, signed with a policy
    /// that names every field of the form.
    fn form(&self, key: &str, content: &str) -> Request<Full<Bytes>> {
        let (date, amz_date) = amz_now();
        let credential = self.credential(&amz_date);
        let policy = serde_json::json!({
            "expiration": "2099-01-01T00:00:00.000Z",
            "conditions": [
                { "bucket": BUCKET },
                ["eq", "$key", key],
                ["eq", "$x-amz-algorithm", "AWS4-HMAC-SHA256"],
                ["eq", "$x-amz-credential", credential],
                ["eq", "$x-amz-date", date],
            ],
        });
        let policy = BASE64_STANDARD.encode(policy.to_string());
        // The signature of a form is that of its base64 policy, with the derived signing key.
        let signature = calculate_signature(&policy, &self.secret, &amz_date, REGION, "s3");
        let mut body = String::new();
        for (name, value) in [
            ("key", key),
            ("x-amz-algorithm", "AWS4-HMAC-SHA256"),
            ("x-amz-credential", &credential),
            ("x-amz-date", &date),
            ("policy", &policy),
            ("x-amz-signature", &signature),
        ] {
            body.push_str(&format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            ));
        }
        body.push_str(&format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"upload\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n{content}\r\n--{BOUNDARY}--\r\n"
        ));
        Request::builder()
            .method("POST")
            .uri(format!("/{BUCKET}"))
            .header("host", HOST)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .header("content-length", body.len())
            .body(Full::new(Bytes::from(body)))
            .unwrap()
    }

    /// `CreateMultipartUpload` for `key`.
    fn create_upload(&self, key: &str) -> Request<Full<Bytes>> {
        self.signed("POST", &format!("/{BUCKET}/{key}"), "uploads", &[], b"")
    }

    /// Sends `request` through the service: its status and body.
    async fn send(&self, request: Request<Full<Bytes>>) -> (StatusCode, String) {
        let response: HttpResponse = self.service.call(request).await.unwrap();
        let status = response.status();
        let body = response
            .into_body()
            .store_all_limited(1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// Sends `request`, which must succeed.
    async fn ok(&self, request: Request<Full<Bytes>>) -> String {
        let (status, body) = self.send(request).await;
        assert!(status.is_success(), "{status}: {body}");
        body
    }

    /// Sends `request`, which must be refused with `403 QuotaExceeded`.
    async fn quota_exceeded(&self, request: Request<Full<Bytes>>) {
        let (status, body) = self.send(request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("<Code>QuotaExceeded</Code>"), "{body}");
    }
}

/// `PutObject`: what fits is stored, what does not is refused before anything is kept; an object
/// that is replaced frees what it held.
#[tokio::test]
async fn put_object_must_fit_the_quota() {
    let f = fixture().await;
    f.limit(10).await;
    f.ok(f.put("a.txt", "123456")).await;
    assert_eq!(f.used().await.files, 6);

    f.quota_exceeded(f.put("b.txt", "12345")).await;
    assert!(!f.stored("b.txt"));
    assert!(f.tmp_is_empty());
    assert_eq!(f.used().await.files, 6);

    // Replacing `a.txt` frees its 6 bytes: 10 fit.
    f.ok(f.put("a.txt", "1234567890")).await;
    assert_eq!(f.used().await.files, 10);
}

/// `CopyObject`: a copy stores the source's bytes once more, and must fit as an upload would.
#[tokio::test]
async fn copy_object_must_fit_the_quota() {
    let f = fixture().await;
    f.limit(10).await;
    f.ok(f.put("a.txt", "123456")).await;
    f.ok(f.put("small.txt", "12")).await;
    f.ok(f.copy("small.txt", "copy.txt")).await;
    assert!(f.stored("copy.txt"));
    assert_eq!(f.used().await.files, 10);

    f.quota_exceeded(f.copy("a.txt", "b.txt")).await;
    assert!(!f.stored("b.txt"));
    assert!(f.tmp_is_empty());
    assert_eq!(f.used().await.files, 10);
}

/// A browser form upload (`POST` with a policy): refused like a `PutObject`.
#[tokio::test]
async fn form_uploads_must_fit_the_quota() {
    let f = fixture().await;
    f.limit(10).await;
    f.ok(f.form("a.txt", "123456")).await;
    assert!(f.stored("a.txt"));
    assert_eq!(f.used().await.files, 6);

    f.quota_exceeded(f.form("b.txt", "12345")).await;
    assert!(!f.stored("b.txt"));
    assert!(f.tmp_is_empty());
    assert_eq!(f.used().await.files, 6);
}

/// `CreateMultipartUpload` starts uploads up to the quota, and none while the account is over
/// it (here after its quota was lowered); nor does `PutObject` store anything then, not even an
/// empty object.
#[tokio::test]
async fn no_multipart_upload_starts_over_the_quota() {
    let f = fixture().await;
    f.limit(10).await;
    f.ok(f.put("a.txt", "1234567890")).await;
    // At the quota, not over it: an upload starts.
    let created = f.ok(f.create_upload("big.bin")).await;
    assert!(created.contains("<UploadId>"), "{created}");
    let uploads = s3::uploads_of_bucket(f.state.pool(), f.bucket_id)
        .await
        .unwrap();
    assert_eq!(uploads.len(), 1);

    f.limit(5).await;
    f.quota_exceeded(f.create_upload("other.bin")).await;
    let after = s3::uploads_of_bucket(f.state.pool(), f.bucket_id)
        .await
        .unwrap();
    assert_eq!(after, uploads);
    let upload_dirs = std::fs::read_dir(f.layout.s3_uploads_root())
        .unwrap()
        .count();
    assert_eq!(upload_dirs, 1);
    assert_eq!(
        f.used().await,
        quota::Usage {
            files: 10,
            uploads: 0
        }
    );

    f.quota_exceeded(f.put("empty.txt", "")).await;
    assert!(!f.stored("empty.txt"));
}
