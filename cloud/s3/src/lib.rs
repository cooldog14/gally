use std::time::Duration;

use anyhow::{Context, Result, ensure};
use aws_sdk_s3::Client;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::get_object::GetObjectOutput;
use aws_sdk_s3::operation::head_object::{HeadObjectError, HeadObjectOutput};
use aws_sdk_s3::presigning::{PresignedRequest, PresigningConfig};
use aws_sdk_s3::types::{
    ChecksumAlgorithm, ChecksumMode, ChecksumType, CompletedMultipartUpload, CompletedPart,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const PART_SIZE: i64 = 8 * 1024 * 1024;
const MAX_PARTS: i32 = 10_000;

pub struct Store {
    client: Client,
    bucket: String,
}

/// The attempt selected in PostgreSQL, not an ID supplied by the browser.
pub struct Upload {
    key: Uuid,
    id: String,
    size: i64,
}

impl Upload {
    pub fn new(key: Uuid, id: String, size: i64) -> Result<Self> {
        validate_size(size)?;
        ensure!(!id.is_empty(), "missing multipart ID");
        Ok(Self { key, id, size })
    }

    fn part_count(&self) -> i32 {
        ((self.size - 1) / PART_SIZE + 1) as i32
    }

    fn part_length(&self, number: i32) -> Result<i64> {
        ensure!(
            (1..=self.part_count()).contains(&number),
            "part outside upload plan"
        );
        Ok((self.size - i64::from(number - 1) * PART_SIZE).min(PART_SIZE))
    }
}

#[derive(Debug)]
pub struct Part {
    pub number: i32,
    pub etag: String,
    pub sha256: [u8; 32],
}

#[derive(Debug)]
pub enum ResumeOutcome {
    Parts(Vec<Part>),
    Recovered(VerifiedObject),
    Restart,
}

#[derive(Debug)]
pub enum CompleteOutcome {
    Verified(VerifiedObject),
    Restart,
}

// Only a successful metadata verification constructs this receipt.
#[derive(Debug)]
pub struct VerifiedObject {
    key: Uuid,
    version: String,
    size: i64,
    composite_sha256: [u8; 32],
}

impl VerifiedObject {
    pub fn key(&self) -> Uuid {
        self.key
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn size(&self) -> i64 {
        self.size
    }
    pub fn composite_sha256(&self) -> &[u8; 32] {
        &self.composite_sha256
    }
}

fn object_key(id: Uuid) -> String {
    format!("originals/{id}")
}

fn validate_size(size: i64) -> Result<()> {
    ensure!(
        (1..=PART_SIZE * i64::from(MAX_PARTS)).contains(&size),
        "size outside multipart plan"
    );
    Ok(())
}

fn verify_object(
    upload: &Upload,
    frozen_checksum: [u8; 32],
    object: HeadObjectOutput,
) -> Result<VerifiedObject> {
    let reported = object
        .checksum_sha256()
        .context("S3 object missing composite SHA-256")?;
    let expected = STANDARD.encode(frozen_checksum);
    // Older S3-compatible servers may omit the type but suffix composite digests.
    let matches = match (object.checksum_type(), reported.split_once('-')) {
        (Some(ChecksumType::Composite), None) => reported == expected,
        (None | Some(ChecksumType::Composite), Some((digest, count))) => {
            digest == expected && count.parse::<i32>() == Ok(upload.part_count())
        }
        _ => false,
    };
    ensure!(
        object.content_length() == Some(upload.size) && matches,
        "S3 object does not match frozen manifest"
    );
    let version = object
        .version_id()
        .filter(|v| !v.is_empty() && *v != "null")
        .context("S3 object has no real version ID; enable bucket versioning")?;
    Ok(VerifiedObject {
        key: upload.key,
        version: version.to_owned(),
        size: upload.size,
        composite_sha256: frozen_checksum,
    })
}

fn object_missing(error: &SdkError<HeadObjectError>) -> bool {
    error.as_service_error().is_some()
        && error.raw_response().is_some_and(|response| {
            response.status().as_u16() == 404
                && response.headers().get("x-amz-delete-marker") != Some("true")
        })
}

impl Store {
    pub fn new(client: Client, bucket: String) -> Self {
        Self { client, bucket }
    }

    /// Persist the winning ID before signing parts. Abort any losing attempt.
    pub async fn start(&self, key: Uuid, size: i64) -> Result<String> {
        validate_size(size)?;
        let response = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(object_key(key))
            .checksum_algorithm(ChecksumAlgorithm::Sha256)
            .checksum_type(ChecksumType::Composite)
            .send()
            .await
            .context("start S3 multipart upload")?;
        Ok(response
            .upload_id()
            .filter(|id| !id.is_empty())
            .context("S3 did not return a multipart ID")?
            .to_owned())
    }

    /// Retry cleanup on error; an accepted abort alone does not free in-flight parts.
    pub async fn abort(&self, key: Uuid, id: &str) -> Result<()> {
        let key = object_key(key);
        if let Err(error) = self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(&key)
            .upload_id(id)
            .send()
            .await
        {
            if !error
                .as_service_error()
                .is_some_and(|e| e.is_no_such_upload())
            {
                return Err(error).context("abort S3 multipart upload");
            }
        }
        match self
            .client
            .list_parts()
            .bucket(&self.bucket)
            .key(&key)
            .upload_id(id)
            .max_parts(1)
            .send()
            .await
        {
            Ok(page) => {
                ensure!(
                    page.parts().is_empty() && page.is_truncated() != Some(true),
                    "S3 multipart parts remain after abort; retry cleanup"
                );
                Ok(())
            }
            Err(error)
                if error
                    .as_service_error()
                    .and_then(ProvideErrorMetadata::code)
                    == Some("NoSuchUpload") =>
            {
                Ok(())
            }
            Err(error) => Err(error).context("verify S3 multipart cleanup"),
        }
    }

    /// Send each signed header with the PUT. In browsers the body supplies
    /// Content-Length automatically; the caller sets x-amz-checksum-sha256.
    pub async fn sign_part(
        &self,
        upload: &Upload,
        number: i32,
        sha256: &[u8; 32],
    ) -> Result<PresignedRequest> {
        let length = upload.part_length(number)?;
        self.client
            .upload_part()
            .bucket(&self.bucket)
            .key(object_key(upload.key))
            .upload_id(&upload.id)
            .part_number(number)
            .content_length(length)
            .checksum_sha256(STANDARD.encode(sha256))
            .presigned(PresigningConfig::expires_in(Duration::from_secs(300))?)
            .await
            .context("sign S3 upload part")
    }

    /// Return the accepted parts, even if a PUT lost its response. If the upload
    /// is gone, recover only against the frozen digest or restart after HEAD 404.
    pub async fn resume(
        &self,
        upload: &Upload,
        frozen_checksum: Option<[u8; 32]>,
    ) -> Result<ResumeOutcome> {
        let key = object_key(upload.key);
        let mut pages = self
            .client
            .list_parts()
            .bucket(&self.bucket)
            .key(&key)
            .upload_id(&upload.id)
            .into_paginator()
            .send();
        let mut parts: Vec<Part> = Vec::new();
        while let Some(page) = pages.next().await {
            let page = match page {
                Err(error)
                    if error
                        .as_service_error()
                        .and_then(ProvideErrorMetadata::code)
                        == Some("NoSuchUpload") =>
                {
                    let head = self
                        .head_object(&key, None, frozen_checksum.is_some())
                        .await;
                    if head.as_ref().err().is_some_and(object_missing) {
                        return Ok(ResumeOutcome::Restart);
                    }
                    return head
                        .context("read completed S3 object metadata")
                        .and_then(|object| {
                            let checksum = frozen_checksum
                                .context("S3 object exists without a frozen manifest")?;
                            verify_object(upload, checksum, object).map(ResumeOutcome::Recovered)
                        })
                        .map_err(|verification| {
                            verification.context(error).context(
                                "multipart upload missing and existing S3 object could not be verified",
                            )
                        });
                }
                page => page.context("list S3 upload parts")?,
            };
            for part in page.parts() {
                let number = part.part_number().context("missing S3 part number")?;
                ensure!(
                    part.size() == Some(upload.part_length(number)?),
                    "S3 part has wrong length"
                );
                ensure!(
                    parts.last().is_none_or(|last| last.number < number),
                    "S3 parts out of order"
                );
                let etag = part
                    .e_tag()
                    .filter(|tag| !tag.is_empty())
                    .context("missing S3 part ETag")?;
                let digest = part.checksum_sha256().context("missing S3 part checksum")?;
                // Base64 decoders may write a whole final quantum into their output buffer.
                let mut decoded = [0; 33];
                ensure!(
                    STANDARD.decode_slice(digest, &mut decoded)? == 32,
                    "wrong S3 part digest length"
                );
                let sha256 = decoded[..32].try_into()?;
                parts.push(Part {
                    number,
                    etag: etag.to_owned(),
                    sha256,
                });
            }
        }
        Ok(ResumeOutcome::Parts(parts))
    }

    /// `parts` and `frozen_checksum` are the committed PostgreSQL manifest.
    /// A retry can verify an existing object even if the multipart ID is gone.
    /// Only InvalidPart, NoSuchUpload, and ConditionalRequestConflict followed by
    /// HEAD 404 authorize a restart. Uncertain errors retain the Complete SDK error.
    pub async fn complete(
        &self,
        upload: &Upload,
        parts: &[Part],
        frozen_checksum: [u8; 32],
    ) -> Result<CompleteOutcome> {
        ensure!(
            parts.len() == upload.part_count() as usize,
            "incomplete multipart manifest"
        );
        let mut digest = Sha256::new();
        let mut manifest = Vec::with_capacity(parts.len());
        for (index, part) in parts.iter().enumerate() {
            ensure!(
                part.number == index as i32 + 1 && !part.etag.is_empty(),
                "invalid multipart manifest"
            );
            digest.update(part.sha256);
            manifest.push(
                CompletedPart::builder()
                    .part_number(part.number)
                    .e_tag(&part.etag)
                    .checksum_sha256(STANDARD.encode(part.sha256))
                    .build(),
            );
        }
        ensure!(
            <[u8; 32]>::from(digest.finalize()) == frozen_checksum,
            "manifest checksum changed"
        );
        let key = object_key(upload.key);
        let completion = self
            .client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(&key)
            .upload_id(&upload.id)
            .if_none_match("*")
            .mpu_object_size(upload.size)
            .checksum_type(ChecksumType::Composite)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(manifest))
                    .build(),
            )
            .send()
            .await;
        let version = completion
            .as_ref()
            .ok()
            .and_then(|response| response.version_id());
        let head = self.head_object(&key, version, true).await;
        if head.as_ref().err().is_some_and(object_missing)
            && matches!(
                completion
                    .as_ref()
                    .err()
                    .and_then(SdkError::as_service_error)
                    .and_then(ProvideErrorMetadata::code),
                Some("InvalidPart" | "NoSuchUpload" | "ConditionalRequestConflict")
            )
        {
            return Ok(CompleteOutcome::Restart);
        }
        let verified = head
            .context("read completed S3 object metadata")
            .and_then(|object| verify_object(upload, frozen_checksum, object));
        match (verified, completion) {
            (Err(verification), Err(completion)) => Err(verification.context(completion).context(
                "multipart completion failed and existing S3 object could not be verified",
            )),
            (verified, _) => verified.map(CompleteOutcome::Verified),
        }
    }

    async fn head_object(
        &self,
        key: &str,
        version: Option<&str>,
        checksum: bool,
    ) -> std::result::Result<HeadObjectOutput, SdkError<HeadObjectError>> {
        self.client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .set_version_id(version.map(str::to_owned))
            .set_checksum_mode(checksum.then_some(ChecksumMode::Enabled))
            .send()
            .await
    }

    /// Internal pre-publication work (e.g. EXIF) may read the exact verified version.
    /// External media reads require authorization of the committed PostgreSQL photo.
    pub async fn get(
        &self,
        key: Uuid,
        version: &str,
        range: Option<&str>,
    ) -> Result<GetObjectOutput> {
        ensure!(
            !version.is_empty() && version != "null",
            "missing stored object version"
        );
        self.client
            .get_object()
            .bucket(&self.bucket)
            .key(object_key(key))
            .version_id(version)
            .set_range(range.map(str::to_owned))
            .send()
            .await
            .context("read versioned S3 original")
    }
}
