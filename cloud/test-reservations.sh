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
psql <<'SQL'
CREATE EXTENSION dblink;
INSERT INTO galleries (slug, key_hash, created)
VALUES ('private', decode(repeat('00', 32), 'hex'), 0);
INSERT INTO photos (slug, name, size, created, object_key, object_version)
VALUES ('private', 'existing.jpg', 7, 0, gen_random_uuid(), 'version');

SELECT dblink_connect('first_api', 'dbname=postgres');
SELECT dblink_connect('second_api', 'dbname=postgres');
SELECT dblink_exec('first_api', 'BEGIN');
SELECT object_key AS first_key FROM dblink('first_api', $$
    SELECT reserve_upload('private', '00000000-0000-0000-0000-000000000001', 'one.jpg', 3, 10, 2)
$$) AS reserved(object_key uuid) \gset
SELECT set_config('test.first_key', :'first_key', false);
SELECT dblink_exec('second_api', 'SET lock_timeout = 500');

DO $$
BEGIN
    PERFORM key FROM dblink('second_api', $query$
        SELECT reserve_upload('private', '00000000-0000-0000-0000-000000000002', 'two.jpg', 1, 10, 2)
    $query$) AS reserved(key uuid);
    RAISE EXCEPTION 'second replica did not wait for the first reservation';
EXCEPTION WHEN lock_not_available THEN NULL;
END;
$$;
SELECT dblink_exec('first_api', 'COMMIT');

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
SQL
