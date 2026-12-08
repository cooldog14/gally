BEGIN;

ALTER TABLE upload_reservations
    ADD COLUMN multipart_id text CHECK (multipart_id <> ''),
    ADD COLUMN part_etags text[],
    ADD COLUMN part_sha256 bytea[],
    ADD COLUMN composite_sha256 bytea,
    ADD COLUMN published_version text CHECK (published_version NOT IN ('', 'null')),
    ADD COLUMN retired boolean NOT NULL DEFAULT false;

-- Migration 001 could reserve sizes the multipart plan cannot hold.
UPDATE upload_reservations SET retired = true WHERE size > 8388608::bigint * 10000;
ALTER TABLE upload_reservations
    ADD CONSTRAINT active_upload_size_limit CHECK (retired OR size <= 8388608::bigint * 10000);

CREATE INDEX upload_reservations_active_by_slug ON upload_reservations (slug)
    WHERE published_version IS NULL AND NOT retired;

CREATE TABLE preview_jobs (
    object_key uuid PRIMARY KEY REFERENCES photos (object_key) ON DELETE CASCADE
);

CREATE OR REPLACE FUNCTION reserve_upload(
    p_slug text, p_upload_id uuid, p_name text, p_size bigint,
    p_max_bytes bigint, p_max_photos bigint
) RETURNS uuid LANGUAGE plpgsql AS $$
DECLARE
    existing upload_reservations%ROWTYPE;
    used_bytes numeric;
    used_photos bigint;
    reserved_key uuid;
BEGIN
    IF p_upload_id IS NULL OR p_name IS NULL OR p_name = ''
        OR p_size IS NULL OR p_size <= 0 OR p_size > 8388608::bigint * 10000
        OR p_max_bytes IS NULL OR p_max_bytes < 0
        OR p_max_photos IS NULL OR p_max_photos < 0 THEN
        RAISE EXCEPTION 'invalid upload reservation' USING ERRCODE = '22023';
    END IF;

    PERFORM 1 FROM galleries WHERE slug = p_slug FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'gallery not found' USING ERRCODE = 'P0002';
    END IF;

    SELECT * INTO existing FROM upload_reservations
    WHERE slug = p_slug AND upload_id = p_upload_id;
    IF FOUND THEN
        IF existing.retired THEN
            RAISE EXCEPTION 'upload ID has been retired' USING ERRCODE = 'P1001';
        END IF;
        IF existing.name <> p_name OR existing.size <> p_size THEN
            RAISE EXCEPTION 'upload ID already used' USING ERRCODE = 'P1001';
        END IF;
        RETURN existing.object_key;
    END IF;

    IF p_max_bytes > 0 OR p_max_photos > 0 THEN
        SELECT coalesce(sum(size), 0), count(*) INTO used_bytes, used_photos
        FROM (
            SELECT size FROM photos WHERE slug = p_slug
            UNION ALL
            SELECT size FROM upload_reservations
            WHERE slug = p_slug AND published_version IS NULL AND NOT retired
        ) AS usage;
        IF (p_max_bytes > 0 AND used_bytes + p_size > p_max_bytes)
            OR (p_max_photos > 0 AND used_photos >= p_max_photos) THEN
            RAISE EXCEPTION 'gallery quota exceeded' USING ERRCODE = 'P1002';
        END IF;
    END IF;

    INSERT INTO upload_reservations (slug, upload_id, name, size)
    VALUES (p_slug, p_upload_id, p_name, p_size)
    RETURNING object_key INTO reserved_key;
    RETURN reserved_key;
END;
$$;

-- If another replica already bound an attempt, abort only the newly created
-- loser and keep using the returned ID. Do not sign parts before this commits.
CREATE FUNCTION bind_multipart(p_slug text, p_upload_id uuid, p_multipart_id text)
RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    selected_id text;
BEGIN
    IF p_multipart_id IS NULL OR p_multipart_id = '' THEN
        RAISE EXCEPTION 'missing multipart ID' USING ERRCODE = '22023';
    END IF;
    UPDATE upload_reservations SET multipart_id = p_multipart_id
    WHERE slug = p_slug AND upload_id = p_upload_id AND multipart_id IS NULL AND NOT retired
    RETURNING multipart_id INTO selected_id;
    IF NOT FOUND THEN
        SELECT multipart_id INTO STRICT selected_id FROM upload_reservations
        WHERE slug = p_slug AND upload_id = p_upload_id AND NOT retired;
    END IF;
    RETURN selected_id;
END;
$$;

-- Retire only the observed attempt (NULL if still unbound). Keep the key
-- and ID so cleanup can still reconcile late completions at that key.
CREATE FUNCTION retire_multipart(p_slug text, p_upload_id uuid, p_multipart_id text)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM galleries WHERE slug = p_slug FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'gallery not found' USING ERRCODE = 'P0002';
    END IF;

    UPDATE upload_reservations SET retired = true
    WHERE slug = p_slug AND upload_id = p_upload_id
        AND multipart_id IS NOT DISTINCT FROM p_multipart_id
        AND published_version IS NULL;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'cannot retire this multipart attempt' USING ERRCODE = 'P1001';
    END IF;
END;
$$;

-- The API must source these parts from S3, in ascending consecutive part
-- order, and check each part's planned length before freezing the manifest.
CREATE FUNCTION freeze_multipart(
    p_slug text, p_upload_id uuid, p_multipart_id text, p_etags text[], p_sha256 bytea[]
) RETURNS bytea LANGUAGE plpgsql AS $$
DECLARE
    upload upload_reservations%ROWTYPE;
    part_count bigint;
    checksum bytea;
BEGIN
    SELECT * INTO STRICT upload FROM upload_reservations
    WHERE slug = p_slug AND upload_id = p_upload_id FOR UPDATE;
    IF upload.retired OR upload.multipart_id IS NULL OR upload.multipart_id IS DISTINCT FROM p_multipart_id THEN
        RAISE EXCEPTION 'wrong multipart attempt' USING ERRCODE = 'P1001';
    END IF;
    IF upload.composite_sha256 IS NOT NULL THEN
        IF upload.part_etags IS DISTINCT FROM p_etags OR upload.part_sha256 IS DISTINCT FROM p_sha256 THEN
            RAISE EXCEPTION 'multipart manifest already frozen' USING ERRCODE = 'P1001';
        END IF;
        RETURN upload.composite_sha256;
    END IF;

    part_count := 1 + (upload.size - 1) / 8388608;
    IF part_count > 10000
        OR array_ndims(p_etags) IS DISTINCT FROM 1 OR array_ndims(p_sha256) IS DISTINCT FROM 1
        OR array_lower(p_etags, 1) <> 1 OR array_lower(p_sha256, 1) <> 1
        OR cardinality(p_etags) <> part_count OR cardinality(p_sha256) <> part_count
        OR EXISTS (SELECT 1 FROM unnest(p_etags) AS etag WHERE etag IS NULL OR etag = '')
        OR EXISTS (SELECT 1 FROM unnest(p_sha256) AS digest WHERE octet_length(digest) IS DISTINCT FROM 32) THEN
        RAISE EXCEPTION 'invalid multipart manifest' USING ERRCODE = '22023';
    END IF;

    SELECT sha256(string_agg(digest, ''::bytea ORDER BY part)) INTO checksum
    FROM unnest(p_sha256) WITH ORDINALITY AS parts(digest, part);
    UPDATE upload_reservations
    SET part_etags = p_etags, part_sha256 = p_sha256, composite_sha256 = checksum
    WHERE slug = p_slug AND upload_id = p_upload_id;
    RETURN checksum;
END;
$$;

-- The version, size and digest must come from S3 for the reserved object key,
-- not from a browser or from the response headers of a still-running Complete.
CREATE FUNCTION publish_upload(
    p_slug text, p_upload_id uuid, p_object_key uuid, p_version text,
    p_size bigint, p_composite_sha256 bytea, p_capture_ms bigint
) RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    upload upload_reservations%ROWTYPE;
    photo_name text;
BEGIN
    PERFORM 1 FROM galleries WHERE slug = p_slug FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'gallery not found' USING ERRCODE = 'P0002';
    END IF;
    SELECT * INTO STRICT upload FROM upload_reservations
    WHERE slug = p_slug AND upload_id = p_upload_id FOR UPDATE;
    IF upload.retired THEN
        RAISE EXCEPTION 'upload ID has been retired' USING ERRCODE = 'P1001';
    END IF;
    IF p_object_key IS DISTINCT FROM upload.object_key OR p_size IS DISTINCT FROM upload.size
        OR upload.composite_sha256 IS NULL OR p_composite_sha256 IS DISTINCT FROM upload.composite_sha256
        OR p_version IS NULL OR p_version IN ('', 'null') THEN
        RAISE EXCEPTION 'object does not match frozen upload' USING ERRCODE = '22023';
    END IF;

    photo_name := p_slug || '_' || replace(p_upload_id::text, '-', '') || '_' || upload.name;
    IF upload.published_version IS NOT NULL THEN
        IF upload.published_version <> p_version THEN
            RAISE EXCEPTION 'upload already published with a different version' USING ERRCODE = 'P1001';
        END IF;
        RETURN photo_name;
    END IF;

    INSERT INTO photos (slug, name, size, created, object_key, object_version)
    VALUES (p_slug, photo_name, upload.size,
            coalesce(p_capture_ms, floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint),
            upload.object_key, p_version);
    UPDATE upload_reservations SET published_version = p_version
    WHERE slug = p_slug AND upload_id = p_upload_id;
    UPDATE galleries SET ever_stored = true WHERE slug = p_slug;
    INSERT INTO preview_jobs (object_key) VALUES (upload.object_key);
    RETURN photo_name;
END;
$$;

COMMIT;
