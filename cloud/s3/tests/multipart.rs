use std::io::Write;
use std::process::{Command, Output, Stdio};

use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::complete_multipart_upload::CompleteMultipartUploadError;
use aws_sdk_s3::operation::head_object::HeadObjectError;
use aws_sdk_s3::operation::list_parts::ListPartsError;
use aws_sdk_s3::presigning::PresignedRequest;
use aws_sdk_s3::types::{BucketVersioningStatus, VersioningConfiguration};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gally_s3::{CompleteOutcome, PART_SIZE, Part, ResumeOutcome, Store, Upload, VerifiedObject};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use uuid::Uuid;

const KEY: Uuid = Uuid::from_u128(1);
const MANIFEST_MISMATCH: &str = "S3 object does not match frozen manifest";
const HEAD_MISSING: &str = "404 Not Found\r\nContent-Length: 0\r\n\r\n";
const HEAD_UNCERTAIN: [&str; 4] = [
    "404 Not Found\r\nx-amz-delete-marker: true\r\nContent-Length: 0\r\n\r\n",
    "403 Forbidden\r\nContent-Length: 0\r\n\r\n",
    "503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
    "",
];

fn put(request: &PresignedRequest, bytes: &[u8], checksum: Option<&str>) -> Output {
    let mut curl = Command::new("curl");
    curl.args([
        "--fail-with-body",
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--request",
        "PUT",
        "--data-binary",
        "@-",
        "--write-out",
        "%header{etag}",
    ]);
    for (name, value) in request.headers() {
        if !name.eq_ignore_ascii_case("content-length")
            && !(checksum.is_some() && name.eq_ignore_ascii_case("x-amz-checksum-sha256"))
        {
            curl.arg("--header").arg(format!("{name}: {value}"));
        }
    }
    if let Some(checksum) = checksum {
        curl.arg("--header")
            .arg(format!("x-amz-checksum-sha256: {checksum}"));
    }
    let mut child = curl
        .args(["--header", "Content-Type:"])
        .arg(request.uri())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let written = child.stdin.take().unwrap().write_all(bytes);
    let output = child.wait_with_output().unwrap();
    if output.status.success() {
        written.unwrap();
    }
    output
}

fn client(endpoint: String, retry_config: RetryConfig) -> Client {
    Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .credentials_provider(Credentials::new(
                "gallytest",
                "gallytest-secret",
                None,
                None,
                "test",
            ))
            .retry_config(retry_config)
            .build(),
    )
}

async fn versioned_bucket(bucket: &str) -> anyhow::Result<Client> {
    let client = client(
        std::env::var("GALLY_S3_TEST_ENDPOINT")?,
        RetryConfig::standard(),
    );
    client.create_bucket().bucket(bucket).send().await?;
    client
        .put_bucket_versioning()
        .bucket(bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await?;
    Ok(client)
}

fn accepted_etag(output: Output) -> String {
    assert!(
        output.status.success(),
        "S3 rejected the valid signed PUT: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let etag = String::from_utf8(output.stdout).unwrap();
    assert!(!etag.is_empty(), "S3 accepted the PUT without an ETag");
    etag
}

fn rejected_put(output: Output, code: &str, description: &str) {
    let body = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.code() == Some(22) && body.contains(&format!("<Code>{code}</Code>")),
        "{description}: expected S3 {code}; got {} {body} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

async fn upload_part(
    store: &Store,
    upload: &Upload,
    number: i32,
    bytes: &[u8],
) -> anyhow::Result<Part> {
    let sha256 = Sha256::digest(bytes).into();
    let signed = store.sign_part(upload, number, &sha256).await?;
    let etag = accepted_etag(put(&signed, bytes, None));
    Ok(Part {
        number,
        etag,
        sha256,
    })
}

async fn stage(store: &Store, bytes: &[u8]) -> anyhow::Result<(Upload, [Part; 1], [u8; 32])> {
    let size = bytes.len() as i64;
    let upload = Upload::new(KEY, store.start(KEY, size).await?, size)?;
    let part = upload_part(store, &upload, 1, bytes).await?;
    let checksum = Sha256::digest(part.sha256).into();
    Ok((upload, [part], checksum))
}

fn verified(outcome: CompleteOutcome) -> VerifiedObject {
    let CompleteOutcome::Verified(object) = outcome else {
        panic!("expected verified object, got {outcome:?}");
    };
    object
}

#[tokio::test]
#[ignore = "requires MinIO; use cloud/test-s3.sh"]
async fn signed_part_binds_size() -> anyhow::Result<()> {
    let bucket = "gally-signed-size";
    let store = Store::new(versioned_bucket(bucket).await?, bucket.into());
    let upload = Upload::new(KEY, store.start(KEY, 4).await?, 4)?;
    upload_part(&store, &upload, 1, b"tail").await?;

    // Match the checksum to the actual bytes so only the signed length is wrong.
    let wrong_size = b"big tail";
    let signed = store
        .sign_part(&upload, 1, &Sha256::digest(wrong_size).into())
        .await?;
    rejected_put(
        put(&signed, wrong_size, None),
        "SignatureDoesNotMatch",
        "wrong-sized part with a valid checksum",
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires MinIO; use cloud/test-s3.sh"]
async fn signed_part_binds_checksum() -> anyhow::Result<()> {
    let bucket = "gally-signed-checksum";
    let store = Store::new(versioned_bucket(bucket).await?, bucket.into());
    let upload = Upload::new(KEY, store.start(KEY, 4).await?, 4)?;
    let digest: [u8; 32] = Sha256::digest(b"tail").into();
    let signed = store.sign_part(&upload, 1, &digest).await?;
    // Send the caller's checksum explicitly so MinIO's missing-header check cannot mask unsigned checksums.
    let checksum = STANDARD.encode(digest);
    accepted_etag(put(&signed, b"tail", Some(&checksum)));
    rejected_put(
        put(&signed, b"bait", Some(&checksum)),
        "XAmzContentChecksumMismatch",
        "same-length bytes with the original checksum",
    );

    // An attacker cannot swap in a matching checksum to bypass MinIO's body check.
    let altered_checksum = STANDARD.encode(Sha256::digest(b"bait"));
    rejected_put(
        put(&signed, b"bait", Some(&altered_checksum)),
        "SignatureDoesNotMatch",
        "same-length bytes with a substituted checksum",
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires MinIO; use cloud/test-s3.sh"]
async fn multipart_survives_lost_completion() -> anyhow::Result<()> {
    let bucket = "gally-upload-test";
    let client = versioned_bucket(bucket).await?;

    let first = Store::new(client.clone(), bucket.into());
    let file_size = PART_SIZE + 4;
    let id = first.start(KEY, file_size).await?;
    let losing_id = first.start(KEY, file_size).await?;
    first.abort(KEY, &losing_id).await?;
    let losing_upload = Upload::new(KEY, losing_id, file_size)?;
    assert!(matches!(
        first.resume(&losing_upload, None).await?,
        ResumeOutcome::Restart
    ));
    let upload = Upload::new(KEY, id, file_size)?;
    let prefix = vec![b'a'; PART_SIZE as usize];
    let tail = b"tail";
    let tail_part = upload_part(&first, &upload, 2, tail).await?;
    let prefix_part = upload_part(&first, &upload, 1, &prefix).await?;
    let second = Store::new(client.clone(), bucket.into());
    let outcome = second.resume(&upload, None).await?;
    let ResumeOutcome::Parts(parts) = outcome else {
        panic!("expected accepted parts, got {outcome:?}");
    };
    assert_eq!(
        parts
            .iter()
            .map(|p| (p.number, p.etag.as_str(), p.sha256))
            .collect::<Vec<_>>(),
        [
            (1, prefix_part.etag.as_str(), prefix_part.sha256),
            (2, tail_part.etag.as_str(), tail_part.sha256)
        ],
        "fresh adapter did not list the accepted part numbers, ETags, and digests"
    );
    let mut digest = Sha256::new();
    digest.update(prefix_part.sha256);
    digest.update(tail_part.sha256);
    let checksum = digest.finalize().into();
    let initial = verified(first.complete(&upload, &parts, checksum).await?);

    // A new adapter has no completion receipt, only the upload and frozen manifest.
    let second = Store::new(client.clone(), bucket.into());
    let recovered = verified(second.complete(&upload, &parts, checksum).await?);
    assert_eq!(recovered.key(), KEY);
    assert_eq!(
        recovered.version(),
        initial.version(),
        "retry returned a different version"
    );
    assert_eq!(recovered.size(), file_size);
    assert_eq!(recovered.composite_sha256(), &checksum);
    let outcome = second.resume(&upload, Some(checksum)).await?;
    let ResumeOutcome::Recovered(resumed) = outcome else {
        panic!("expected the verified object, got {outcome:?}");
    };
    assert_eq!(resumed.version(), recovered.version());
    assert!(
        second.resume(&upload, None).await.is_err(),
        "an existing object must not be trusted or replaced without a frozen manifest"
    );
    let newer = client
        .put_object()
        .bucket(bucket)
        .key(format!("originals/{KEY}"))
        .body(b"newer".to_vec().into())
        .send()
        .await?;
    let newer_version = newer.version_id().expect("newer object has no version ID");
    assert_ne!(newer_version, recovered.version());
    let mut object = second.get(KEY, recovered.version(), None).await?;
    let mut delivered = 0;
    while let Some(bytes) = object.body.try_next().await? {
        for (index, &byte) in bytes.iter().enumerate() {
            let offset = delivered + index;
            assert_eq!(
                Some(&byte),
                prefix
                    .get(offset)
                    .or_else(|| tail.get(offset - prefix.len())),
                "versioned download returned different bytes at offset {offset}"
            );
        }
        delivered += bytes.len();
    }
    assert_eq!(delivered, file_size as usize);
    let range = format!("bytes={}-{}", PART_SIZE - 2, PART_SIZE + 1);
    let response = second.get(KEY, recovered.version(), Some(&range)).await?;
    let bytes = response.body.collect().await?.into_bytes();
    assert!(
        bytes.as_ref() == b"aata",
        "range {range} did not return exactly b\"aata\" (got {} bytes)",
        bytes.len()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires MinIO; use cloud/test-s3.sh"]
async fn completion_does_not_overwrite_current_object() -> anyhow::Result<()> {
    let bucket = "gally-no-overwrite";
    let client = versioned_bucket(bucket).await?;
    let store = Store::new(client.clone(), bucket.into());
    let (original, parts, checksum) = stage(&store, b"tail").await?;
    let initial = verified(store.complete(&original, &parts, checksum).await?);
    let (replacement, parts, checksum) = stage(&store, b"bait").await?;
    let result = store.complete(&replacement, &parts, checksum).await;

    let current = client
        .get_object()
        .bucket(bucket)
        .key(format!("originals/{KEY}"))
        .send()
        .await?;
    let version = current
        .version_id()
        .expect("current object has no version ID")
        .to_owned();
    let bytes = current.body.collect().await?.into_bytes();
    assert!(result.is_err(), "completion accepted an overwrite");
    assert_eq!(
        version,
        initial.version(),
        "overwrite changed the current version"
    );
    assert_eq!(
        bytes.as_ref(),
        b"tail",
        "overwrite changed the current bytes"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires MinIO; use cloud/test-s3.sh"]
async fn replaced_part_requires_restart_after_freeze() -> anyhow::Result<()> {
    let bucket = "gally-replaced-frozen-part";
    let store = Store::new(versioned_bucket(bucket).await?, bucket.into());
    let (upload, parts, checksum) = stage(&store, b"tail").await?;
    upload_part(&store, &upload, 1, b"bait").await?;
    assert!(matches!(
        store.complete(&upload, &parts, checksum).await?,
        CompleteOutcome::Restart
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires MinIO; use cloud/test-s3.sh"]
async fn retry_rejects_same_size_with_different_checksum() -> anyhow::Result<()> {
    let bucket = "gally-retry-checksum";
    let client = versioned_bucket(bucket).await?;
    let first = Store::new(client.clone(), bucket.into());
    let id = first.start(KEY, 4).await?;
    let pending = Upload::new(KEY, id.clone(), 4)?;
    let part = upload_part(&first, &pending, 1, b"tail").await?;
    let checksum = Sha256::digest(part.sha256).into();
    first.abort(KEY, &id).await?;
    let (other, other_parts, other_checksum) = stage(&first, b"bait").await?;
    verified(first.complete(&other, &other_parts, other_checksum).await?);

    let fresh = Store::new(client, bucket.into());
    let result = fresh
        .complete(&pending, &[part], checksum)
        .await
        .map(|_| ());
    assert_manifest_mismatch(result);
    assert_manifest_mismatch(fresh.resume(&pending, Some(checksum)).await.map(|_| ()));
    Ok(())
}

fn assert_manifest_mismatch(result: anyhow::Result<()>) {
    assert!(
        matches!(&result, Err(error) if error.chain().any(|cause| cause.to_string() == MANIFEST_MISMATCH)),
        "expected frozen manifest verification to reject the object: {result:?}"
    );
}

fn checksum_head(size: i64, digest: &str, checksum_type: Option<&str>) -> String {
    let checksum_type = checksum_type
        .map(|value| format!("x-amz-checksum-type: {value}\r\n"))
        .unwrap_or_default();
    format!(
        "200 OK\r\nContent-Length: {size}\r\nx-amz-checksum-sha256: {digest}\r\n{checksum_type}x-amz-version-id: original\r\n\r\n"
    )
}

async fn with_responses<T>(
    replies: [(String, String); 2],
    run: impl AsyncFnOnce(Store) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let store = Store::new(
        client(
            format!("http://{}", listener.local_addr()?),
            RetryConfig::disabled(),
        ),
        "bucket".into(),
    );

    let server = tokio::spawn(async move {
        for (request, reply) in replies {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(&request), "expected {request}, got {line}");
            let mut length = 0;
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            if reply.is_empty() {
                continue;
            }
            let (status, rest) = reply.split_once("\r\n").unwrap();
            socket
                .write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\n{rest}").as_bytes())
                .await
                .unwrap();
        }
    });

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let result = run(store).await;
        server.await?;
        result
    })
    .await?
}

fn error_response(status: &str, code: &str) -> String {
    let body = format!("<Error><Code>{code}</Code></Error>");
    format!("{status}\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

async fn complete_with_responses(
    status: &str,
    code: &str,
    head: impl FnOnce([u8; 32], i64) -> String,
) -> anyhow::Result<CompleteOutcome> {
    let size = 32;
    let part = Part {
        number: 1,
        etag: "\"etag\"".into(),
        sha256: Sha256::digest([b'a'; 32]).into(),
    };
    let checksum = Sha256::digest(part.sha256).into();
    let upload = Upload::new(KEY, "finished".into(), size)?;
    with_responses(
        [
            (
                format!("POST /bucket/originals/{KEY}?uploadId=finished "),
                error_response(status, code),
            ),
            (
                format!("HEAD /bucket/originals/{KEY} "),
                head(checksum, size),
            ),
        ],
        async |store| store.complete(&upload, &[part], checksum).await,
    )
    .await
}

#[tokio::test]
#[ignore = "run with the adapter integration suite: cloud/test-s3.sh"]
async fn retry_rejects_matching_checksum_with_wrong_size() {
    let result = complete_with_responses("404 Not Found", "NoSuchUpload", |checksum, size| {
        checksum_head(size + 1, &format!("{}-1", STANDARD.encode(checksum)), None)
    })
    .await;
    assert_manifest_mismatch(result.map(|_| ()));
}

#[tokio::test]
#[ignore = "run with the adapter integration suite: cloud/test-s3.sh"]
async fn retry_requires_a_composite_checksum() -> anyhow::Result<()> {
    for (kind, suffix, accepted) in [
        (Some("FULL_OBJECT"), "", false),
        (Some("FULL_OBJECT"), "-1", false),
        (None, "", false),
        (None, "-1", true),
        (Some("COMPOSITE"), "", true),
        (Some("COMPOSITE"), "-1", true),
        (Some("COMPOSITE"), "-2", false),
    ] {
        let result = complete_with_responses("404 Not Found", "NoSuchUpload", |checksum, size| {
            let digest = format!("{}{suffix}", STANDARD.encode(checksum));
            checksum_head(size, &digest, kind)
        })
        .await;
        if accepted {
            assert_eq!(
                verified(result?).version(),
                "original",
                "{kind:?}, suffix {suffix:?}"
            );
        } else {
            assert_manifest_mismatch(result.map(|_| ()));
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "run with the adapter integration suite: cloud/test-s3.sh"]
async fn completion_restarts_only_for_known_errors_and_missing_object() -> anyhow::Result<()> {
    for (status, code) in [
        ("400 Bad Request", "InvalidPart"),
        ("404 Not Found", "NoSuchUpload"),
        ("409 Conflict", "ConditionalRequestConflict"),
    ] {
        let outcome = complete_with_responses(status, code, |_, _| HEAD_MISSING.into()).await?;
        assert!(
            matches!(outcome, CompleteOutcome::Restart),
            "{code}: {outcome:?}"
        );
    }
    let error =
        complete_with_responses("403 Forbidden", "AccessDenied", |_, _| HEAD_MISSING.into())
            .await
            .expect_err("missing object alone must not authorize a restart");
    assert_completion_code(&error, "AccessDenied");
    Ok(())
}

fn assert_completion_code(error: &anyhow::Error, expected: &str) {
    let code = error
        .downcast_ref::<SdkError<CompleteMultipartUploadError>>()
        .and_then(SdkError::as_service_error)
        .and_then(ProvideErrorMetadata::code);
    assert_eq!(code, Some(expected), "{error:?}");
}

#[tokio::test]
#[ignore = "run with the adapter integration suite: cloud/test-s3.sh"]
async fn retry_preserves_completion_conflict_when_verification_fails() -> anyhow::Result<()> {
    let conflict = "ConditionalRequestConflict";
    for head in HEAD_UNCERTAIN {
        let error = complete_with_responses("409 Conflict", conflict, |_, _| head.into())
            .await
            .expect_err("uncertain HEAD must not authorize a restart");
        assert_completion_code(&error, conflict);
        assert!(
            error.downcast_ref::<SdkError<HeadObjectError>>().is_some(),
            "missing fallback HEAD error: {error:?}"
        );
    }
    let mismatch = complete_with_responses("409 Conflict", conflict, |checksum, size| {
        checksum_head(size + 1, &STANDARD.encode(checksum), Some("COMPOSITE"))
    })
    .await
    .expect_err("object does not match the frozen manifest");
    assert_completion_code(&mismatch, conflict);
    assert_manifest_mismatch(Err(mismatch));

    let recovered = complete_with_responses("409 Conflict", conflict, |checksum, size| {
        checksum_head(size, &STANDARD.encode(checksum), Some("COMPOSITE"))
    })
    .await?;
    assert_eq!(verified(recovered).version(), "original");
    Ok(())
}

#[tokio::test]
#[ignore = "run with the adapter integration suite: cloud/test-s3.sh"]
async fn resume_does_not_restart_when_head_is_uncertain() -> anyhow::Result<()> {
    let upload = Upload::new(KEY, "finished".into(), 32)?;
    for head in HEAD_UNCERTAIN {
        let error = with_responses(
            [
                (
                    format!("GET /bucket/originals/{KEY}?x-id=ListParts&uploadId=finished "),
                    error_response("404 Not Found", "NoSuchUpload"),
                ),
                (format!("HEAD /bucket/originals/{KEY} "), head.into()),
            ],
            async |store| store.resume(&upload, None).await,
        )
        .await
        .expect_err("uncertain HEAD must not authorize a restart");
        let code = error
            .downcast_ref::<SdkError<ListPartsError>>()
            .and_then(SdkError::as_service_error)
            .and_then(ProvideErrorMetadata::code);
        assert_eq!(code, Some("NoSuchUpload"), "{error:?}");
        assert!(
            error.downcast_ref::<SdkError<HeadObjectError>>().is_some(),
            "missing fallback HEAD error: {error:?}"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "run with the adapter integration suite: cloud/test-s3.sh"]
async fn abort_requires_parts_to_be_gone() {
    for (body, expected_error) in [
        ("<ListPartsResult/>", None),
        (
            "<ListPartsResult><Part><PartNumber>1</PartNumber></Part></ListPartsResult>",
            Some("S3 multipart parts remain after abort"),
        ),
    ] {
        let result = with_responses(
            [
                (
                    format!("DELETE /bucket/originals/{KEY}?"),
                    "204 No Content\r\nContent-Length: 0\r\n\r\n".into(),
                ),
                (
                    format!("GET /bucket/originals/{KEY}?"),
                    format!("200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()),
                ),
            ],
            async |store| store.abort(KEY, "expired").await,
        )
        .await;
        if let Some(expected) = expected_error {
            let error = result.expect_err("an abort with parts remaining must be retried");
            assert!(error.to_string().contains(expected), "{error:#}");
        } else {
            result.expect("an aborted attempt with no parts should be clean");
        }
    }
}
