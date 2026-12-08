# Deployment

See the [configuration reference](configuration.md) for environment variables and [troubleshooting](troubleshooting.md) for common failures.

The [cloud redesign](design.md#cloud-target-replaceable-api-replicas) is not
a deployment option yet. Do not mount the SQLite data directory into
multiple replicas.

## Production (single node, Docker)

`compose.yaml` runs the server and a `backup` sidecar from the same image, both
as UID/GID `10001`. After application and image checks pass, CI publishes to GHCR on pushes and manual runs for `master` or `v*` tags. It publishes `sha-<short-commit>` plus `latest` for `master` or the matching version tag:

```sh
# .env beside compose.yaml, chmod 600
GALLY_IMAGE=ghcr.io/cooldog14/gally:latest
ADMIN_PASS=...
GALLY_INVITE_CODE=...
GALLY_MEDIA_SECRET=...
GALLY_SECURE_COOKIES=1
```

See [configuration](configuration.md) for the media secret requirements.

```sh
docker compose pull
docker compose up -d --no-build
docker compose ps
docker compose logs -f gally
```

The package is private by default. Either make it public in the package
settings, or log in first with a token that can read packages:

```sh
docker login ghcr.io -u cooldog14
```

To build on the host instead of pulling:

```sh
docker compose up -d --build
```

`GALLY_IMAGE` is Compose-only; its default is the local tag
`gally-uring:local`. Pin a `sha-<commit>` or `v*` tag for reproducible
deploys; `latest` moves.

The app listens on `0.0.0.0:8000` inside the container and publishes to
`127.0.0.1:8000` on the host. Terminate TLS in a reverse proxy:

- Host proxy (nginx/Caddy on this host): upstream `http://127.0.0.1:8000`.
- Proxy container: attach it to the `gally` network and use
  `http://gally:8000`.
- Proxy on another host: set `GALLY_BIND=0.0.0.0` and set
  `GALLY_TRUST_PROXY` to the exact proxy IP, then firewall port 8000 to that
  host.

Forwarded IPs are not trusted by default, including on Docker. Set
`GALLY_TRUST_PROXY` to the exact peer IP(s) of your proxy hops as seen by the
app (for a host proxy this can be the Docker gateway's individual address).
Use stable addresses and do not trust a whole Docker bridge or any client
range. The app walks `X-Forwarded-For` right-to-left and accepts the first
address outside that list; a malformed chain falls back to the connection
peer. Configure your proxies to set the chain, and list every trusted hop
if there are multiple. Without this, clients can share the proxy's rate
limits.

At the public reverse proxy, block `/metrics`, `/gally/admin` and
`/gally/admin/` (including subpaths), and `/api/admin` and its subpaths.
Keep authenticated admin access on a separate private path to the service,
such as the loopback-published port over an SSH tunnel.
Public gallery and photo deletion require the owner key. Admin cookies are
scoped to `/api/admin`; scripts that use an admin cookie to delete an original
must use `DELETE /api/admin/photos/{name}`.

When upgrading from a version that allowed public media to be cached, purge
all cached originals and previews under `/photos/` from any CDN or caching
proxy. New response headers cannot invalidate copies already cached by public
clients, and previously downloaded files cannot be recalled.

`docker compose stop` sends SIGTERM and waits up to `stop_grace_period: 120s`
for in-flight requests; longer uploads are cut. Startup deletes partial
uploads, so an interrupted upload cannot resume across a restart and starts
that file from zero. `docker compose down` does the same.

The named volumes (`gally-data`, `gally-backups`) inherit the image's
ownership. A host bind mount does not: `chown -R 10001:10001 ./data` (and
`./backups`) first, or the app cannot create its lock, secret, and database.
See [data directory permissions](configuration.md#data-directory). Keep `.env` mode `0600`; it holds secrets.

See the [media contract](API.md#get-photosname-and-get-photosthumbnamejpg) for server previews. Browser-generated HEIC previews are optional and limited to originals up to 8 MiB. HEIC originals remain downloadable without a preview.

## Admin

Set `ADMIN_PASS` to a strong value and restart; then open
<http://127.0.0.1:8000/gally/admin/>. With `ADMIN_PASS` unset, the page loads
but the login returns 404.

The admin can:

- list galleries 200 at a time (slug, photo count, bytes, visibility);
- delete one gallery and its files;
- sweep files whose gallery row is gone, expired upload temp files, and
  unused galleries older than one hour.

The unused-gallery sweep also runs every ten minutes. It only removes
galleries known never to have stored a photo; deleting the last photo from
an established gallery does not retire its URL.

The admin cannot recover a key or a viewer password, and cannot read a private
gallery's photos. Deleting a gallery does not revoke its key: the same key
still works for a future upload. The admin session lasts 24 hours; login is
rate-limited and locks out after repeated failures. Use **Log out** on a shared
machine.

The [invite code](configuration.md) is separate from admin access.

## Health and metrics

- Use [the health endpoint](API.md#get-healthz) for proxy and container checks. Upload cleanup does not depend on an external probe.
- `GET /metrics` exposes Prometheus text only to an actual loopback socket
  peer that is not a trusted proxy, without `X-Forwarded-For`. A forwarded
  address does not make a scrape local. On Docker, scrape from the app's
  network namespace; the published host port is not a loopback peer as seen
  by the app. For a local check on the Linux Docker host:

  ```sh
  pid=$(docker inspect -f '{{.State.Pid}}' "$(docker compose ps -q gally)")
  sudo nsenter --target "$pid" --net curl --noproxy '*' -fsS http://127.0.0.1:8000/metrics
  ```

## Backup and restore

The `backup` sidecar runs the same image as `--backup`: it snapshots
immediately when it starts, then every 24 hours into `/backups/current`
(the `gally-backups` volume). A failed run exits and the container restarts;
watch its restart count. There is no separate timer to install.

The sidecar takes a SQLite `VACUUM INTO` snapshot, then copies its indexed
originals and their available `.thumbs/` previews into a private sibling
directory (`0700`, database `0600`). Unindexed files and upload/thumbnail
temps are not copied. An original that vanishes during copying is omitted
only if its row is also gone from the live database. A missing original still
in the live index, another I/O error, or losing every original from a nonempty
snapshot fails the run and leaves the previous snapshot in place.
Changes to the live gallery after the DB snapshot are not guaranteed to be
included.

Startup refuses a photos-only restore: if `galleries.db` is missing or empty,
restore the database before starting with existing originals. Startup also
refuses an initialized database missing either required table and refuses to
rebuild if any indexed original is missing, truncated, or otherwise invalid.
Startup recovers interrupted single-photo deletes before recounting. If a
parked original has no matching photo row, startup moves it into a private
`.quarantine-*` directory under `photos/`. Quarantined originals are not
listed, served, snapshotted, or automatically removed. Compare them with
known-good data before recovering or deleting them. Restore missing or
damaged data from a known-good copy rather than rebuilding over it.

After syncing the files and directories, the sidecar publishes the complete
directory as `current` with an atomic rename. Replacing an existing snapshot
requires Linux/filesystem support for `renameat2(RENAME_EXCHANGE)`, as on
ordinary Linux Docker local volumes. Without it the previous snapshot stays
in place and the command fails; there is no non-atomic fallback. Budget disk
space for both versions during the copy. A failed pre-publication run does
not change the installed snapshot. After publication is synced, removing the
previous version is best-effort; an interrupted run can leave a private
`.gally-stage-*` sibling. Inspect any such directory with the sidecar stopped
before deciding whether it is safe to remove.

For manual `--backup DEST`, use a dedicated backup location with no nested
mounts, under a parent you control. `DEST` must be missing, empty, or an
existing Gally snapshot (`galleries.db` and `photos/` only). Destination
symlinks and overlaps with the live data or photo tree are refused.
If an older directory has extra entries, leave it intact rather than
deleting files to make it pass validation. Stop the sidecar, inspect and
archive the old directory, and use `--backup` to write a fresh unused
sibling. After verifying that sibling, point the sidecar and off-host copy
at the new path explicitly.

### First backup after the library identity upgrade

The app assigns a permanent ID to its SQLite database on startup. The ID
travels with the snapshot and is kept on restore. A backup refuses to replace
`current` if its ID is missing or different. Matching IDs do not prove which
copy is newer; a restore uses a separate backup volume.

If the existing snapshot has no ID, first verify that the upgraded app is
using the intended data volume and can open a known original. Then set the
legacy snapshot aside without deleting it, and start the sidecar to write a
new `current`:

```sh
docker compose stop backup &&
docker compose run --rm -T --no-deps --entrypoint /bin/sh backup -ec '
  archive=$(mktemp -d /backups/.pre-library-id.XXXXXX)
  mv /backups/current "$archive/current"
  printf "Previous snapshot kept at %s/current\n" "$archive"
' &&
docker compose up -d --no-deps backup
```

Verify the new `current` before retiring the archived copy. If an existing
snapshot has a different ID, check the data volume and restore source before
moving anything.

**Retention:** `current` is a single snapshot; the app keeps no history. Add
retention in the off-host tool, for example `restic forget --keep-daily 7
--keep-weekly 4` after its backup.

### Copy a snapshot off-host

**Off-host copy is not configured.** Save an archive somewhere private, then
copy it to your off-host storage with rclone/restic and alert on failures.
Stop only the sidecar while reading `current`, so the archive cannot span
two different snapshots. Pass the deployment's Compose options to
`archive_current` so all three commands use the same volumes. Define the
function in your shell:

```sh
archive_current() (
  umask 077
  work=$(mktemp -d) || exit 1
  (
    trap 'status=$?; docker compose "$@" start backup || exit 1; exit "$status"' EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    docker compose "$@" stop backup || exit 1
    docker compose "$@" run --rm -T --no-deps --entrypoint tar backup \
      -C /backups/current -cf - galleries.db photos > "$work/gally.tar.partial"
  ) || exit 1
  mv "$work/gally.tar.partial" "$work/gally.tar" || exit 1
  printf 'Archive to copy off-host: %s/gally.tar\n' "$work"
)
```

Run `archive_current` for the default Compose configuration. For a restored
deployment, pass the restore override as shown below.

### Restore drill

Fetch a known-good archive you created into a fresh, private working
directory. Never extract an untrusted archive or restore over an existing
data volume. Run the restore commands in one shell from the recovered
Compose directory. Set `archive` to the absolute path of the downloaded
archive.

```sh
set -e
umask 077
: "${archive:?Set archive to the absolute path of the backup archive}"
work=$(mktemp -d)
image=$(docker compose config --images | sort -u)  # server and sidecar use one image
drill=
trap 'if [ -n "$drill" ]; then docker stop "$drill"; fi' EXIT

restore_drill() {
  test -z "$drill"
  test -f "$1"
  restore_volume="gally-restore-${work##*.}-$2"
  restore_backup_volume="$restore_volume-backups"
  if docker volume inspect "$restore_volume" >/dev/null 2>&1; then
    echo "Restore volume already exists; choose a fresh name" >&2
    exit 1
  fi
  if docker volume inspect "$restore_backup_volume" >/dev/null 2>&1; then
    echo "Restore backup volume already exists; choose a fresh name" >&2
    exit 1
  fi
  docker volume create "$restore_volume"
  docker run --rm -i --network none --read-only --user 10001:10001 \
    --mount "type=volume,src=$restore_volume,dst=/data" \
    --entrypoint /bin/sh "$image" -ec '
      umask 077
      entries=$(ls -A /data); test -z "$entries"
      tar -x -C /data --no-same-owner --no-same-permissions
      test -f /data/galleries.db
      test -s /data/galleries.db
      test -d /data/photos
      types=$(find /data -mindepth 1 ! -type f ! -type d -print -quit); test -z "$types"
      links=$(find /data -type f -links +1 -print -quit); test -z "$links"
      extras=$(find /data -mindepth 1 -maxdepth 1 ! -name galleries.db ! -name photos -print -quit); test -z "$extras"
    ' < "$1"

  override="compose.$restore_volume.yaml"
  (set -C; cat > "$override" <<EOF
volumes:
  data:
    external: true
    name: $restore_volume
  backups:
    name: $restore_backup_volume
EOF
  )
  drill=$(docker compose -f compose.yaml -f "$override" run --rm -d --no-deps \
    -e GALLY_SECURE_COOKIES=0 -p 127.0.0.1::8000 gally)
  docker port "$drill" 8000/tcp
}

restore_drill "$archive" initial
```

#### Verify and stop the drill

`GALLY_SECURE_COOKIES=0` is only for this isolated HTTP drill. Never use it in
production or for a TLS test. Only the fresh volume is writable during
extraction, and the temporary app uses it without changing live routing or
running the sidecar.

1. Open the printed loopback address in a browser. Use a known gallery URL
   and its owner key or viewer password if required.
2. Confirm the expected listing and open or download an **original**, not
   just a preview. Compare the bytes or checksum with a known copy if
   available. For a planned cutover's second drill, also check a known
   original or change newer than the first archive, if one exists.
   A 200 from `/healthz` alone says nothing about the recovered photos.
3. Always stop the drill before continuing:

   ```sh
   docker stop "$drill"
   drill=
   ```

If verification fails, stop the drill and do not start the recovered
deployment. If the former deployment has already been stopped, see rollback
below.

### Planned cutover from a healthy deployment

After stopping the first drill, stop the former app and backup sidecar. Set
`former_dir` to the former Compose directory and run this in the restore
shell. Use the former deployment's Compose files for both Docker commands
(include its former overrides, if any). Take a fresh snapshot with the
backup service's mounts, not from `current`.
If the former deployment is on another host, run the snapshot block there
with `set -e`, `umask 077`, and a separate `work=$(mktemp -d)`.

```sh
test -z "${drill:-}"  # The initial drill must already be stopped.
(
  cd "${former_dir:?Set former_dir to the former Compose directory}"
  docker compose stop gally backup
  docker compose run --rm -T --no-deps --entrypoint /bin/sh backup -ec '
    stage=$(mktemp -d /backups/.pre-cutover.XXXXXX)
    cleanup() { rm -rf -- "$stage"; }
    trap cleanup EXIT
    /usr/local/bin/gally-uring --backup "$stage/snapshot" >&2
    tar -C "$stage/snapshot" -cf - galleries.db photos
  ' > "$work/pre-cutover.tar.partial"
)
tar -tf "$work/pre-cutover.tar.partial" > /dev/null
mv "$work/pre-cutover.tar.partial" "$work/pre-cutover.tar"
```

Keep the former deployment stopped and retain its data volume. Copy
`$work/pre-cutover.tar` off-host, download that copy to
`$work/pre-cutover.off-host.tar` in the recovered shell, and verify it
against the source. When both files are on the same host:

```sh
cmp "$work/pre-cutover.tar" "$work/pre-cutover.off-host.tar"
```

For separate hosts, run these in their respective shells and proceed only
if the checksums match:

```sh
# Former host:
sha256sum "$work/pre-cutover.tar"
# Recovered host:
sha256sum "$work/pre-cutover.off-host.tar"
```

In the recovered shell, restore the verified fresh archive into a second
fresh volume:

```sh
restore_drill "$work/pre-cutover.off-host.tar" cutover
```

Repeat [Verify and stop the drill](#verify-and-stop-the-drill) on this second
volume. The second restore sets `override` to that volume. Use it for startup,
not the override from the initial drill.

### Disaster recovery without a usable former deployment

After verifying and stopping the initial drill, go directly to startup with
its restore override. Retain the already verified off-host archive. No local
`/backups/current` or former host is required.

### Start the recovered deployment

From the recovered Compose directory, keep the selected override beside
`compose.yaml` and use it for both services.

```sh
test -z "$drill"
docker compose -f compose.yaml -f "$override" up -d --no-build --no-deps gally
```

Verify the recovered server and a known original before starting the sidecar.
Use the same restore override: it gives the recovered sidecar a separate
backup volume, so it cannot replace `current` on the former volume even if
both copies have the same library ID. Keep the former backup volume.

```sh
docker compose -f compose.yaml -f "$override" up -d --no-build --no-deps backup
```

After verifying the recovered sidecar's first snapshot, use the same
override with the [off-host archive recipe](#copy-a-snapshot-off-host):

```sh
archive_current -f compose.yaml -f "$override"
```

Roll back only if the former healthy data volume and Compose configuration
are still available. If the recovered services have started, stop both
using the restore override. Then start `gally` and `backup` using the
former configuration, including any former overrides. New writes to the
recovered volume will not be on the former volume. Do not use `down -v` or
delete the former or restore volumes during the drills or cutover.

To keep media cookies valid across restores, configure the same [media secret](configuration.md) in `.env`. The generated secret is not in the snapshot. Startup recounts photo counts and
byte totals, rebuilds the listing from the restored photos directory, and
sweeps upload/thumbnail temps.

## Monitoring

There is no built-in alerting or dashboard. Watch at least:

- Disk free on the host filesystem backing the Docker volumes, alerted well
  above `GALLY_MIN_FREE_BYTES` (the app only refuses writes at the floor; it
  does not page anyone).
- Restart counts and state for both containers (`docker compose ps`,
  `docker inspect -f '{{.RestartCount}}'`).
- The `backup` container logs: success prints the snapshot path, failure exits
  and retries. `docker compose logs backup`.
- 5xx rate from `docker compose logs gally` (and your proxy's access log).
- `/healthz` from an external checker and `/metrics` from a local Prometheus
  scrape, if you run one.

For capacity planning, see the [single-node design](design.md#server-and-storage).
