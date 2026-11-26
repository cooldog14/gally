# Design

## Gallery access

The gallery URL identifies the gallery; the owner key authorizes changes to that URL. Anyone with both can add photos, edit, publish, protect, or delete the gallery. A key alone cannot look up galleries. The [sharing guide](getting-started.md#share-a-gallery) explains the distinction between private galleries and viewer passwords. For credential handling and link formats, see the [HTTP API](API.md#conventions).

## Server and storage

A Rust server serves the browser client and its assets from the same origin. The client uses `app.js` and static files with no frontend build. Neither the server nor the client needs external services at runtime.

Gally runs on one node. SQLite indexes photos on local disk, a startup lock prevents a second writer on the same data directory, and rate limits and admin sessions are held in memory. Media cookies are signed and can survive a restart with the same [signing secret](configuration.md). Paginated listings come from the database rather than scanning the photo directory for each view. Scale up disk or upload capacity rather than adding replicas; shared storage, a shared database, and coordinated rate limiting are not implemented.

## Originals and uploads

Gally stores uploads byte for byte. Previews are separate files, and listings sort by EXIF `DateTimeOriginal` when available, otherwise by upload time. The capture-time migration backfills existing libraries once; the [upload contract](API.md#put-apiphotosname) explains the EXIF size cutoff.

The browser sends 8 MiB chunks and resumes from the server's committed offset after a failure. Other clients can also send [the whole file in one request](API.md#full-body-upload). For what happens after a restart or failed write, see [failure behavior](API.md#failure-behavior).
