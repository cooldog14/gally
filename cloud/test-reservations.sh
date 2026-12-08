#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "$0")"
container=$(docker run --rm -d --network none \
    -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17)
trap 'docker stop --time 2 "$container" >/dev/null' EXIT

psql() {
    docker exec -i "$container" psql -X -U postgres -v ON_ERROR_STOP=1 "$@"
}

for ((attempt = 0; attempt < 30; attempt++)); do
    if docker exec "$container" pg_isready -h 127.0.0.1 -U postgres >/dev/null; then
        break
    fi
    sleep 1
done
if ! docker exec "$container" pg_isready -h 127.0.0.1 -U postgres >/dev/null; then
    docker logs "$container" >&2
    exit 1
fi

psql < migrations/001_media.sql
{
cat <<'SQL'
CREATE EXTENSION dblink;
SELECT dblink_connect('first_api', 'dbname=postgres');
SELECT dblink_connect('second_api', 'dbname=postgres');
SELECT dblink_exec('second_api', 'SET statement_timeout = ''15s''');
SELECT pid AS second_pid FROM dblink('second_api', 'SELECT pg_backend_pid()') AS backend(pid int) \gset

CREATE FUNCTION pg_temp.wait_until_blocked(pid int) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    deadline timestamptz := clock_timestamp() + interval '5 seconds';
BEGIN
    WHILE cardinality(pg_blocking_pids(pid)) = 0 LOOP
        IF clock_timestamp() >= deadline THEN
            RAISE EXCEPTION 'second replica did not wait for the gallery lock';
        END IF;
        PERFORM pg_sleep(0.01);
    END LOOP;
END;
$$;

INSERT INTO galleries (slug, key_hash, created)
VALUES ('upgrade', decode(repeat('00', 32), 'hex'), 0);
SELECT reserve_upload('upgrade', '00000000-0000-0000-0000-000000000009', 'oversize.jpg', 83886080001, 0, 2);
SELECT reserve_upload('upgrade', '00000000-0000-0000-0000-000000000010', 'max.jpg', 83886080000, 0, 2);

-- Run the old function through validation, then hold it at the gallery lock
-- until the migration commits. The table must reject its stale insert.
SELECT dblink_exec('first_api', 'BEGIN');
SELECT dblink_exec('first_api', $$UPDATE galleries SET created = 0 WHERE slug = 'upgrade'$$);
SELECT dblink_send_query('second_api', $$
    SELECT reserve_upload('upgrade', '00000000-0000-0000-0000-000000000014', 'late.jpg', 83886080001, 0, 0)
$$);
SELECT pg_temp.wait_until_blocked(:second_pid);
SET lock_timeout = '5s';
SQL
cat migrations/002_finalize.sql
cat <<'SQL'
RESET lock_timeout;
SELECT dblink_exec('first_api', 'COMMIT');
DO $$
BEGIN
    PERFORM key FROM dblink_get_result('second_api') AS reserved(key uuid);
    RAISE EXCEPTION 'old reservation function inserted an oversized active ticket after migration';
EXCEPTION WHEN check_violation THEN NULL;
END;
$$;
SELECT key FROM dblink_get_result('second_api') AS reserved(key uuid);

DO $$
DECLARE
    legacy_oversize uuid := '00000000-0000-0000-0000-000000000009';
    legacy_valid uuid := '00000000-0000-0000-0000-000000000010';
    replacement uuid := '00000000-0000-0000-0000-000000000011';
BEGIN
    BEGIN
        PERFORM bind_multipart('upgrade', legacy_oversize, 'oversize-attempt');
        RAISE EXCEPTION 'a legacy oversized ticket could bind after upgrade';
    EXCEPTION WHEN no_data_found THEN NULL;
    END;
    BEGIN
        PERFORM reserve_upload('upgrade', legacy_oversize, 'oversize.jpg', 1, 0, 0);
        RAISE EXCEPTION 'a retired legacy upload ID was reused for a smaller file';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    PERFORM bind_multipart('upgrade', legacy_valid, 'valid-attempt');
    PERFORM reserve_upload('upgrade', replacement, 'tiny.jpg', 1, 83886080001, 2);
END;
$$;

INSERT INTO galleries (slug, key_hash, created)
VALUES ('private', decode(repeat('00', 32), 'hex'), 0);
INSERT INTO photos (slug, name, size, created, object_key, object_version)
VALUES ('private', 'existing.jpg', 7, 0, gen_random_uuid(), 'version');

SELECT dblink_exec('first_api', 'BEGIN');
SELECT object_key AS first_key FROM dblink('first_api', $$
    SELECT reserve_upload('private', '00000000-0000-0000-0000-000000000001', 'one.jpg', 3, 10, 2)
$$) AS reserved(object_key uuid) \gset
SELECT set_config('test.first_key', :'first_key', false);
SELECT dblink_send_query('second_api', $$
    SELECT reserve_upload('private', '00000000-0000-0000-0000-000000000002', 'two.jpg', 1, 10, 2)
$$);
SELECT pg_temp.wait_until_blocked(:second_pid);
SELECT dblink_exec('first_api', 'COMMIT');

DO $$
BEGIN
    PERFORM key FROM dblink_get_result('second_api') AS reserved(key uuid);
    RAISE EXCEPTION 'the waiting replica reserved against stale quota';
EXCEPTION WHEN SQLSTATE 'P1002' THEN NULL;
END;
$$;
SELECT key FROM dblink_get_result('second_api') AS reserved(key uuid);
SELECT dblink_exec('second_api', 'SET lock_timeout = 500');

DO $$
DECLARE
    first_id uuid := '00000000-0000-0000-0000-000000000001';
    second_id uuid := '00000000-0000-0000-0000-000000000002';
    retry_key uuid;
BEGIN
    SELECT key INTO STRICT retry_key FROM dblink('second_api', format(
        'SELECT reserve_upload(%L, %L, %L, 3, 10, 2)', 'private', first_id, 'one.jpg'
    )) AS reserved(key uuid);
    IF retry_key IS DISTINCT FROM current_setting('test.first_key')::uuid THEN
        RAISE EXCEPTION 'retry did not return the original object key';
    END IF;

    BEGIN
        PERFORM reserve_upload('private', first_id, 'one.jpg', 4, 10, 2);
        RAISE EXCEPTION 'accepted reuse of an upload ID with a different size';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    BEGIN
        PERFORM reserve_upload('private', second_id, 'two.jpg', 1, 10, 0);
        RAISE EXCEPTION 'accepted a reservation beyond the byte limit';
    EXCEPTION WHEN SQLSTATE 'P1002' THEN NULL;
    END;
    BEGIN
        PERFORM reserve_upload('private', second_id, 'two.jpg', 1, 0, 2);
        RAISE EXCEPTION 'accepted a reservation beyond the photo limit';
    EXCEPTION WHEN SQLSTATE 'P1002' THEN NULL;
    END;
END;
$$;

INSERT INTO galleries (slug, key_hash, created)
VALUES ('expiry', decode(repeat('00', 32), 'hex'), 0);
SELECT set_config('test.expired_key', reserve_upload(
    'expiry', '00000000-0000-0000-0000-000000000012', 'expired.jpg', 4, 4, 1
)::text, false);

SELECT dblink_exec('first_api', 'BEGIN');
SELECT retired FROM dblink('first_api', $$
    SELECT retire_multipart('expiry', '00000000-0000-0000-0000-000000000012', NULL)
$$) AS result(retired text);
DO $$
BEGIN
    PERFORM chosen FROM dblink('second_api', $query$
        SELECT bind_multipart('expiry', '00000000-0000-0000-0000-000000000012', 'late-attempt')
    $query$) AS attempt(chosen text);
    RAISE EXCEPTION 'a racing bind did not wait for retirement';
EXCEPTION WHEN lock_not_available THEN NULL;
END;
$$;
SELECT dblink_exec('first_api', 'COMMIT');

DO $$
DECLARE
    expired_id uuid := '00000000-0000-0000-0000-000000000012';
BEGIN
    BEGIN
        PERFORM bind_multipart('expiry', expired_id, 'late-attempt');
        RAISE EXCEPTION 'a late bind revived an expired unbound ticket';
    EXCEPTION WHEN no_data_found THEN NULL;
    END;
    IF NOT EXISTS (SELECT 1 FROM upload_reservations
                   WHERE slug = 'expiry' AND upload_id = expired_id AND retired
                     AND multipart_id IS NULL AND object_key = current_setting('test.expired_key')::uuid) THEN
        RAISE EXCEPTION 'expiry did not retain the unbound key tombstone';
    END IF;
    PERFORM reserve_upload('expiry', '00000000-0000-0000-0000-000000000013', 'new.jpg', 4, 4, 1);
END;
$$;

INSERT INTO galleries (slug, key_hash, created)
VALUES ('other', decode(repeat('00', 32), 'hex'), 0);
SELECT reserve_upload('other', '00000000-0000-0000-0000-000000000003', 'large.jpg', 8388611, 8388612, 2)
    AS object_key \gset
SELECT set_config('test.object_key', :'object_key', false);
SELECT bind_multipart('other', '00000000-0000-0000-0000-000000000003', 'first-attempt');

DO $$
DECLARE
    upload_id uuid := '00000000-0000-0000-0000-000000000003';
    selected_id text;
    hashes bytea[] := ARRAY[sha256('first'::bytea), sha256('last'::bytea)];
    checksum bytea := sha256(hashes[1] || hashes[2]);
    object_key uuid := current_setting('test.object_key')::uuid;
BEGIN
    SELECT chosen INTO STRICT selected_id FROM dblink('second_api', format(
        'SELECT bind_multipart(%L, %L, %L)', 'other', upload_id, 'losing-attempt'
    )) AS attempt(chosen text);
    IF selected_id <> 'first-attempt' THEN
        RAISE EXCEPTION 'a second attempt displaced the first';
    END IF;
    BEGIN
        PERFORM freeze_multipart('other', upload_id, selected_id, ARRAY['one'], hashes[1:1]);
        RAISE EXCEPTION 'froze a manifest missing a part';
    EXCEPTION WHEN invalid_parameter_value THEN NULL;
    END;
    IF freeze_multipart('other', upload_id, selected_id, ARRAY['one', 'two'], hashes)
        IS DISTINCT FROM checksum THEN
        RAISE EXCEPTION 'wrong composite SHA-256';
    END IF;
    BEGIN
        PERFORM freeze_multipart('other', upload_id, selected_id, ARRAY['two', 'one'], hashes);
        RAISE EXCEPTION 'changed the frozen manifest';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    BEGIN
        PERFORM publish_upload('other', upload_id, object_key, 'v1', 8388611, hashes[1], NULL);
        RAISE EXCEPTION 'published an object with the wrong checksum';
    EXCEPTION WHEN invalid_parameter_value THEN NULL;
    END;
    IF EXISTS (SELECT 1 FROM photos WHERE slug = 'other') THEN
        RAISE EXCEPTION 'unverified media became visible';
    END IF;
END;
$$;

-- End the first replica's connection after it attempts publication but before
-- it commits. The second replica retries using the same verified metadata.
SELECT format('SELECT publish_upload(%L, %L, %L, %L, %s, sha256(sha256(%L::bytea) || sha256(%L::bytea)), 946684800123)',
    'other', '00000000-0000-0000-0000-000000000003', :'object_key', 'v1', 8388611, 'first', 'last')
    AS publish_query \gset
SELECT dblink_exec('first_api', 'BEGIN');
SELECT name FROM dblink('first_api', :'publish_query') AS photo(name text);
SELECT dblink_disconnect('first_api');
SELECT name AS published_name FROM dblink('second_api', :'publish_query') AS photo(name text) \gset
SELECT set_config('test.published_name', :'published_name', false);

DO $$
DECLARE
    upload_id uuid := '00000000-0000-0000-0000-000000000003';
    object_id uuid := current_setting('test.object_key')::uuid;
    photo_name text := current_setting('test.published_name');
    checksum bytea := sha256(sha256('first'::bytea) || sha256('last'::bytea));
BEGIN
    IF publish_upload('other', upload_id, object_id, 'v1', 8388611, checksum, 946684800999)
        IS DISTINCT FROM photo_name THEN
        RAISE EXCEPTION 'finalization retry returned a different photo name';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM photos WHERE slug = 'other' AND name = photo_name
                   AND object_key = object_id AND object_version = 'v1' AND created = 946684800123)
        OR (SELECT count(*) FROM photos WHERE slug = 'other') <> 1
        OR NOT EXISTS (SELECT 1 FROM preview_jobs WHERE object_key = object_id) THEN
        RAISE EXCEPTION 'finalization retry did not retain one published photo and preview job';
    END IF;
    IF reserve_upload('other', upload_id, 'large.jpg', 8388611, 8388612, 2) IS DISTINCT FROM object_id THEN
        RAISE EXCEPTION 're-reserving switched the object key after publication';
    END IF;
    PERFORM reserve_upload('other', '00000000-0000-0000-0000-000000000004', 'tiny.jpg', 1, 8388612, 2);
END;
$$;

INSERT INTO galleries (slug, key_hash, created)
VALUES ('size-limit', decode(repeat('00', 32), 'hex'), 0),
       ('restart', decode(repeat('00', 32), 'hex'), 0);

DO $$
DECLARE
    max_size constant bigint := 83886080000;
    too_large uuid := '00000000-0000-0000-0000-000000000005';
    at_limit uuid := '00000000-0000-0000-0000-000000000006';
BEGIN
    BEGIN
        PERFORM reserve_upload('size-limit', too_large, 'oversize.jpg', max_size + 1, 0, 0);
        RAISE EXCEPTION 'accepted an upload requiring more than 10000 parts';
    EXCEPTION WHEN invalid_parameter_value THEN NULL;
    END;
    PERFORM reserve_upload('size-limit', at_limit, 'max.jpg', max_size, max_size, 1);
END;
$$;

DO $$
DECLARE
    failed_id uuid := '00000000-0000-0000-0000-000000000007';
    replacement_id uuid := '00000000-0000-0000-0000-000000000008';
    failed_key uuid;
    replacement_key uuid;
    hashes bytea[] := ARRAY[sha256('file'::bytea)];
    checksum bytea;
BEGIN
    failed_key := reserve_upload('restart', failed_id, 'file.jpg', 4, 4, 1);
    PERFORM bind_multipart('restart', failed_id, 'failed-attempt');
    checksum := freeze_multipart('restart', failed_id, 'failed-attempt', ARRAY['part'], hashes);

    BEGIN
        PERFORM retire_multipart('restart', failed_id, 'losing-attempt');
        RAISE EXCEPTION 'retired an attempt using a different multipart ID';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    BEGIN
        PERFORM retire_multipart('restart', failed_id, NULL);
        RAISE EXCEPTION 'retired a bound attempt using a stale unbound observation';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    BEGIN
        PERFORM reserve_upload('restart', replacement_id, 'file.jpg', 4, 4, 1);
        RAISE EXCEPTION 'released quota before retiring the bound attempt';
    EXCEPTION WHEN SQLSTATE 'P1002' THEN NULL;
    END;

    PERFORM retire_multipart('restart', failed_id, 'failed-attempt');
    replacement_key := reserve_upload('restart', replacement_id, 'file.jpg', 4, 4, 1);
    PERFORM retire_multipart('restart', failed_id, 'failed-attempt');
    IF replacement_key IS NOT DISTINCT FROM failed_key THEN
        RAISE EXCEPTION 'replacement reused the retired object key';
    END IF;
    BEGIN
        PERFORM reserve_upload('restart', failed_id, 'file.jpg', 4, 0, 0);
        RAISE EXCEPTION 'a retired ticket was reserved again';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    BEGIN
        PERFORM bind_multipart('restart', failed_id, 'new-attempt');
        RAISE EXCEPTION 'a retired ticket returned a multipart ID';
    EXCEPTION WHEN no_data_found THEN NULL;
    END;
    BEGIN
        PERFORM freeze_multipart('restart', failed_id, 'failed-attempt', ARRAY['part'], hashes);
        RAISE EXCEPTION 'a retired ticket returned its frozen manifest';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
    BEGIN
        PERFORM publish_upload('restart', failed_id, failed_key, 'late-version', 4, checksum, NULL);
        RAISE EXCEPTION 'a retired upload published a late completion';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;

    PERFORM bind_multipart('restart', replacement_id, 'replacement-attempt');
    checksum := freeze_multipart('restart', replacement_id, 'replacement-attempt', ARRAY['part'], hashes);
    PERFORM publish_upload('restart', replacement_id, replacement_key, 'replacement-version', 4, checksum, NULL);
    IF (SELECT created FROM photos WHERE object_key = replacement_key)
        IS DISTINCT FROM floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint THEN
        RAISE EXCEPTION 'publication without a capture timestamp did not use the publish time';
    END IF;
    BEGIN
        PERFORM retire_multipart('restart', replacement_id, 'replacement-attempt');
        RAISE EXCEPTION 'retired an already published upload';
    EXCEPTION WHEN SQLSTATE 'P1001' THEN NULL;
    END;
END;
$$;
SQL
} | psql
