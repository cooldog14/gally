BEGIN;

CREATE TABLE galleries (
    slug text PRIMARY KEY,
    key_hash bytea NOT NULL CHECK (octet_length(key_hash) = 32),
    created bigint NOT NULL,
    pass_hash bytea,
    public boolean NOT NULL DEFAULT false,
    token_version bigint NOT NULL DEFAULT 0,
    ever_stored boolean
);

CREATE TABLE photos (
    slug text NOT NULL REFERENCES galleries (slug),
    name text NOT NULL,
    size bigint NOT NULL CHECK (size > 0),
    created bigint NOT NULL,
    object_key uuid NOT NULL UNIQUE,
    object_version text NOT NULL CHECK (object_version <> ''),
    PRIMARY KEY (slug, name)
);
CREATE INDEX photos_listing ON photos (slug, created DESC, name DESC);

CREATE TABLE upload_reservations (
    slug text NOT NULL REFERENCES galleries (slug),
    upload_id uuid NOT NULL,
    name text NOT NULL CHECK (name <> ''),
    size bigint NOT NULL CHECK (size > 0),
    object_key uuid NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (slug, upload_id)
);

-- Call after owner authorization. All writes that change a gallery's quota
-- must take this same gallery row lock before touching either child table.
CREATE FUNCTION reserve_upload(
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
        OR p_size IS NULL OR p_size <= 0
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
            SELECT size FROM upload_reservations WHERE slug = p_slug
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

COMMIT;
