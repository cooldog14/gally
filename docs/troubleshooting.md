# Troubleshooting

## A gallery will not open or edit

Check that you opened the saved gallery URL, not the home page, and that you are using the owner key rather than the viewer password. If a viewer cannot open the link, check the [sharing settings](getting-started.md#share-a-gallery). There is no credential recovery.

## An upload stalls or starts over

After a server restart, start the interrupted file again. For a busy response or a quota or free-space error, check the [status codes](API.md#errors-and-status-codes) and [configured limits](configuration.md). If different users behind a reverse proxy seem to share a rate limit, check [trusted proxy addresses](deployment.md#production-single-node-docker).

## The server will not start or is unhealthy

Check the [service logs and health endpoint](deployment.md#health-and-metrics). Check that the process can write to the configured [data directory](configuration.md#data-directory) and that no other server is using it. If startup reports missing or damaged originals, do not initialize an empty index over the library; follow the [restore procedure](deployment.md#restore-drill).

## The backup sidecar keeps restarting

Check the [backup logs](deployment.md#monitoring) and confirm the sidecar has the intended source volume before moving anything. See [backup and restore](deployment.md#backup-and-restore) for recovery procedures.
