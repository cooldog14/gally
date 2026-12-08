# Design

## Gallery access

The gallery URL identifies the gallery; the owner key authorizes changes to that URL. Anyone with both can add photos, edit, publish, protect, or delete the gallery. A key alone cannot look up galleries. The [sharing guide](getting-started.md#share-a-gallery) explains the distinction between private galleries and viewer passwords. For credential handling and link formats, see the [HTTP API](API.md#conventions).

## Server and storage

A Rust server serves the browser client and its assets from the same origin. The client uses `app.js` and static files with no frontend build. Neither the server nor the client needs external services at runtime.

Gally runs on one node. SQLite indexes photos on local disk, a startup lock prevents a second writer on the same data directory, and rate limits and admin sessions are held in memory. Media cookies are signed and can survive a restart with the same [signing secret](configuration.md). Paginated listings come from the database rather than scanning the photo directory for each view. Scale up disk or upload capacity rather than adding replicas; shared storage, a shared database, and coordinated rate limiting are not implemented.

## Originals and uploads

Gally stores uploads byte for byte. Previews are separate files, and listings sort by EXIF `DateTimeOriginal` when available, otherwise by upload time. The capture-time migration backfills existing libraries once; the [upload contract](API.md#put-apiphotosname) explains the EXIF size cutoff.

The browser sends 8 MiB chunks and resumes from the server's committed offset after a failure. Other clients can also send [the whole file in one request](API.md#full-body-upload). For what happens after a restart or failed write, see [failure behavior](API.md#failure-behavior).

## Cloud target: replaceable API replicas

The design above is the current release. The target replaces its storage and
upload internals, not its Rust server, build-free client, gallery URLs, or
owner-key/viewer-password model. The acceptance test is to remove an API
replica during an upload and finish it through another, without sticky
sessions, shared mounts, duplicate photos, or lost quota reservations.

| Component | Owns | AWS deployment |
|---|---|---|
| Rust API | Auth, listings, upload tickets, authorized media reads; no durable local state | Two ECS Fargate tasks behind an ALB, one task per availability zone at minimum |
| Metadata | Galleries, visibility, hashes, photo references, upload reservations, admin sessions, credential limits, job records | RDS PostgreSQL; Multi-AZ for an availability claim |
| Media | Immutable original bytes and replaceable previews; no public reads | Private versioned S3; separate IAM permissions for API, worker, and backup |
| Background jobs | Previews, expired uploads, physical object cleanup | Scheduled bounded Lambda batches, claiming work in PostgreSQL |

Keep PostgreSQL authoritative for access and visibility. Stream authorized
reads from the bucket through the API, preserving range requests and private
cache rules. Don't issue media download URLs that would outlive a visibility
or password change. Signed upload URLs grant only a specific multipart part,
never a read or a finalization. Retain the same media-cookie signing secret
across replicas. Move admin sessions and credential-attempt budgets into
PostgreSQL; apply coarse public traffic limits at the edge and keep CPU
concurrency limits local. Keep admin routes and metrics off the public
listener. Use no Redis, shared filesystem, or cluster scheduler on top of ECS.

### Upload and deletion protocol

1. **Reserve.** The API authenticates the owner, locks the gallery row in a
   short PostgreSQL transaction, reserves the declared bytes and one photo
   slot, and records an upload ID and unique object key. Reject sizes above
   10,000 parts (83,886,080,000 bytes) before reserving quota. Upgrading from
   `001` retires oversized reservations and releases their quota. A matching
   retry keeps its reservation unless it was retired; conflicting metadata is
   rejected. No network call happens inside the transaction.
2. **Transfer.** The browser uploads parts directly to S3 using short-lived
   signed URLs constrained to the planned part number, size, and checksum.
   The API reports S3's accepted parts on resume; instance memory and local
   temporary files are not part of the protocol. This replaces both legacy
   upload forms; other clients migrate to the same API.
3. **Publish.** Only the API can complete the multipart upload. Persist the
   selected multipart attempt and part manifest before calling S3. On retry
   after a lost response, verify and reuse any already-completed object at
   the reserved key; never overwrite it or adopt an unrelated object. Verify
   the object size and checksum. For originals up to 16 MiB, read the
   verified version and extract EXIF capture time before publishing. Pass
   that timestamp in Unix milliseconds, or use publication time if no
   capture time is available. Commit the photo's object version and final
   listing timestamp, consume the reservation, and insert the preview job
   in one transaction. Preview work never changes the listing timestamp.
   Until then, there's nothing to list or read. Serialize publication with
   deletion and expiry in PostgreSQL; a cancelled upload cannot publish.
   A missing multipart ID on S3 resume, a rejected frozen part, or a
   conditional completion conflict can require a new attempt. Check for a
   completed object before restarting: recover it only if verified against
   the frozen manifest, and restart only if S3 confirms absence. Treat a
   delete marker or a denied or failed metadata lookup as unresolved, not as
   absence. The API role needs permission to distinguish missing objects
   from denied reads (`s3:ListBucket` as well as the object read permissions).
   On restart, retire the observed attempt in PostgreSQL before reserving
   a new upload ID and key. Retirement releases quota and blocks
   publication while keeping the old key and multipart ID for cleanup.
4. **Clean up.** In one transaction, hide deleted photos, release quota, and
   record object cleanup work. Claim jobs with a lease; retry after a worker
   crash, and publish derived results only if the lease is current and the
   photo still references the source version. Expiry can also retire an
   unbound reservation by matching a null multipart ID under the gallery
   lock. If binding wins first, expiry must re-read the reservation before
   aborting the bound attempt. Keep the cleanup job open until the adapter
   verifies that no parts remain; retry the abort if parts remain or the
   check fails. Reconcile objects from cancelled or interrupted finalization;
   never publish an object just because it exists in the bucket.

### Rollout and proof

The cloud database migrations are
[`001_media.sql`](../cloud/migrations/001_media.sql) and
[`002_finalize.sql`](../cloud/migrations/002_finalize.sql). Run
`bash cloud/test-reservations.sh` from the repository root to verify quotas,
attempt selection, and publication retry after a disconnected transaction
on disposable PostgreSQL 17. The SQL functions are internal: the API must
authorize the owner first and commit each phase at `READ COMMITTED` before
making any S3 requests. The live SQLite server does not call them.

The API asks the S3 adapter to create a multipart upload, then calls
PostgreSQL's `bind_multipart`. Commit that result before signing any parts.
Use the returned multipart ID; if another replica won the race, abort only
the newly created attempt that lost. Parts are 8 MiB except for the last,
which may be shorter. Freeze the ordered ETags and SHA-256 digests from
S3 before calling Complete with `If-None-Match: *`. Recover completed
uploads using the frozen digest and the verified object's size and actual
version ID at the reserved key. PostgreSQL stores the raw digest of the
concatenated part digests, not the ETag or full-file SHA-256.
Use `Store::resume` with the stored digest if the manifest is frozen.
`ResumeOutcome::Parts` lists S3's accepted parts; `Recovered` and
`CompleteOutcome::Verified` give a verified version to publish. If parts
are still listed for a frozen manifest, retry Complete with the stored
parts, not a fresh manifest or new signed URLs. Only an explicit
`Restart` outcome permits retiring that failed attempt; other
errors leave the reservation unchanged for retry or investigation.
Call `publish_upload` with the verified metadata and the nullable capture
timestamp as its final argument. A successful publication retry returns
the same name without changing the timestamp.

The [Rust S3 adapter](../cloud/s3/src/lib.rs) uses the AWS SDK for request
signing, conditional completion and streaming version-pinned reads. It takes
an SDK client configured by its caller and uses `originals/<object UUID>`
inside a private versioned bucket. The bucket must allow browser PUTs from
the app origin with `x-amz-checksum-sha256` in its CORS rules; `Content-Length`
is signed and supplied by the browser from the part body. Configure S3
lifecycle aborts as a backstop, not as quota cleanup: the rule applies by
age even to uploads already bound in PostgreSQL.

CI runs the PostgreSQL and S3 integration scripts. MinIO covers signed
PUTs, accepted-parts listing, no-overwrite completion, lost-completion
recovery, and versioned and ranged reads. Controlled S3 responses cover
checksum and size verification and whether a failed attempt can safely
restart. The suite does not test browser CORS, live AWS IAM, or HTTP
replica failover.

1. **First implementation slice:** build gallery creation and one complete
   reserve–upload–publish–authorized-read flow against real PostgreSQL and S3
   interfaces. Boot two API processes, swap replicas between upload steps,
   race two reservations at the quota limit, and retry after object completion
   but before the metadata commit. Preserve original bytes and private access.
2. **Complete the cutover surface:** migrate the browser, admin, visibility,
   deletion, and derived-media work before directing real traffic at it.
   Run schema migrations as a release job; app startup checks compatibility
   without scanning or modifying media. Prove a worker crash leaves either
   retryable work or a committed result, and deletion stays hidden on retry.
3. **Import, not dual-write:** rehearse from a SQLite snapshot. Freeze the old
   writer for the final export; import gallery IDs, auth hashes, photo names,
   and ordering metadata. Compare counts, hashes, and private access before
   routing traffic. Keep the old deployment intact; once the new system takes
   writes, switching back requires reconciling those writes, not just DNS.
4. **Recover both stores:** use PostgreSQL point-in-time recovery and keep
   referenced S3 versions for at least the database recovery window. Retain
   copies independently of the live deployment. A restored DB can point to
   photo versions deleted from the live view, so verify exact versions and
   checksums before opening traffic. Measure RPO and RTO in an isolated drill.
