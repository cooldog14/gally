//! SQLite gallery metadata: galleries.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, ensure};
use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use rand_core::OsRng;
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// Gallery-key digest. Keys are typed by hand, so this is a fast hash: anyone
/// holding a copy of `galleries.db` can wordlist them offline (viewer
/// passwords get Argon2 instead).
/// shortcut: no pepper; upgrading means HMAC under a server secret, which
/// invalidates every existing gallery — only worth it on a fresh install.
pub fn key_hash(key: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    h.finalize().to_vec()
}

/// Argon2id hash for a gallery viewer password (PHC string bytes).
pub fn hash_password(password: &str) -> Vec<u8> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string().into_bytes())
        .unwrap_or_default()
}

/// Verify a viewer password against a stored PHC hash.
pub fn verify_password(password: &str, hash: &[u8]) -> bool {
    let hash_str = match std::str::from_utf8(hash) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let parsed = match PasswordHash::new(hash_str) {
        Ok(p) => p,
        Err(_) => return false,
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Fresh-install schema. Older files are upgraded by `migrate`.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS galleries(slug TEXT PRIMARY KEY, key_hash BLOB NOT NULL, created INTEGER NOT NULL, pass_hash BLOB, public INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0, photos INTEGER NOT NULL DEFAULT 0, token_version INTEGER NOT NULL DEFAULT 0, ever_stored INTEGER);
    CREATE INDEX IF NOT EXISTS idx_galleries_key ON galleries(key_hash);
    CREATE TABLE IF NOT EXISTS photos(slug TEXT NOT NULL, name TEXT NOT NULL, size INTEGER NOT NULL, created INTEGER NOT NULL, PRIMARY KEY(slug, name));
    CREATE INDEX IF NOT EXISTS idx_photos_list ON photos(slug, created DESC, name DESC);
    CREATE TABLE IF NOT EXISTS gally_library(singleton INTEGER PRIMARY KEY CHECK(singleton = 1), id TEXT NOT NULL);
    INSERT OR IGNORE INTO gally_library(singleton, id)
        SELECT 1, lower(hex(randomblob(16))) WHERE NOT EXISTS (SELECT 1 FROM gally_library);";

/// Open (creating parent dirs as needed) and initialize the DB.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version >= 1 {
        for table in ["galleries", "photos"] {
            if !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |r| r.get::<_, bool>(0),
            )? {
                tracing::error!(table, "initialized database is missing a required table");
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
    }
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY; PRAGMA busy_timeout=5000; {SCHEMA}"
    ))?;
    migrate(&conn)?;
    Ok(conn)
}

fn gallery_columns(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("PRAGMA table_info(galleries)")?;
    stmt.query_map([], |r| r.get::<_, String>(1))?.collect()
}

/// Bring pre-current data dirs up to `SCHEMA`. Every step is guarded by the
/// live column set, so re-running on a current DB is a no-op.
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let mut cols = gallery_columns(conn)?;
    if !cols.contains("pass_hash") {
        conn.execute("ALTER TABLE galleries ADD COLUMN pass_hash BLOB", [])?;
        cols.insert("pass_hash".to_string());
    }
    // Pre-scoped-auth DDL carried a UNIQUE constraint on key_hash, so one key
    // could own only one gallery. Rebuild without it.
    let legacy_unique: bool = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='galleries'",
            [],
            |r| r.get::<_, String>(0),
        )
        .map(|ddl| ddl.contains("UNIQUE"))
        .unwrap_or(false);
    if legacy_unique {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE galleries_new(slug TEXT PRIMARY KEY, key_hash BLOB NOT NULL, created INTEGER NOT NULL, pass_hash BLOB);
             INSERT INTO galleries_new SELECT slug, key_hash, created, pass_hash FROM galleries;
             DROP TABLE galleries;
             ALTER TABLE galleries_new RENAME TO galleries;
             CREATE INDEX idx_galleries_key ON galleries(key_hash);
             COMMIT;",
        )?;
        cols = gallery_columns(conn)?;
    }
    // Pre-visibility galleries were all public: default the added column to 1.
    for (name, decl) in [
        ("public", "INTEGER NOT NULL DEFAULT 1"),
        ("bytes", "INTEGER NOT NULL DEFAULT 0"),
        ("photos", "INTEGER NOT NULL DEFAULT 0"),
        ("token_version", "INTEGER NOT NULL DEFAULT 0"),
        ("ever_stored", "INTEGER"),
    ] {
        if !cols.contains(name) {
            conn.execute(
                &format!("ALTER TABLE galleries ADD COLUMN {name} {decl}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Per-gallery counters + visibility, read in one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GalleryMeta {
    pub public: bool,
    pub bytes: i64,
    pub photos: i64,
}

#[derive(PartialEq, Eq)]
pub struct GalleryAccess {
    pub public: bool,
    pub hash: Option<Vec<u8>>,
    pub version: i64,
}

pub enum StoreUpload {
    Stored(i64, i64),
    Missing,
    Full,
    PhotoLimit,
}

pub(crate) const PENDING_DELETE_PREFIX: &str = ".pending-delete-";

/// A photos-only restore cannot reconstruct gallery keys or visibility.
pub(crate) fn require_no_originals(photos_dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(photos_dir)
        .with_context(|| format!("read photos dir {}", photos_dir.display()))?
    {
        let name = entry?.file_name();
        if let Some(name) = name.to_str() {
            let original = name.strip_prefix(PENDING_DELETE_PREFIX).unwrap_or(name);
            ensure!(
                crate::validate::photo_slug(original).is_none(),
                "database is missing or empty but {} contains originals; restore galleries.db before continuing",
                photos_dir.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Restore indexed pending originals. A missing row might mean an older
/// database was restored, so preserve unmatched originals out of the index.
pub(crate) fn reconcile_pending_deletes(
    conn: &Connection,
    photos_dir: &Path,
) -> anyhow::Result<()> {
    let mut changed = false;
    let mut quarantine: Option<std::path::PathBuf> = None;
    for entry in fs::read_dir(photos_dir)
        .with_context(|| format!("read photos dir {}", photos_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .and_then(|n| n.strip_prefix(PENDING_DELETE_PREFIX))
        else {
            continue;
        };
        let Some(slug) = crate::validate::photo_slug(name).filter(|_| !name.contains(['/', '\\']))
        else {
            continue;
        };
        let pending = entry.path();
        ensure!(
            entry.file_type()?.is_file(),
            "not a regular pending original: {}",
            pending.display()
        );
        let original = photos_dir.join(name);
        match original.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {}", original.display())),
            Ok(_) => anyhow::bail!(
                "both pending and original exist for {}; keeping both",
                original.display()
            ),
        }
        if conn.photo_size(slug, name)?.is_some() {
            fs::rename(&pending, &original)
                .with_context(|| format!("restore {}", pending.display()))?;
        } else {
            let dir = match &quarantine {
                Some(dir) => dir,
                None => {
                    let dir = photos_dir.join(format!(".quarantine-{}", uuid::Uuid::new_v4()));
                    fs::create_dir(&dir).with_context(|| {
                        format!("create pending-delete quarantine {}", dir.display())
                    })?;
                    sync_dir(photos_dir).context("sync quarantine directory entry")?;
                    quarantine.insert(dir)
                }
            };
            let saved = dir.join(name);
            fs::rename(&pending, &saved)
                .with_context(|| format!("quarantine {}", pending.display()))?;
            sync_dir(dir).with_context(|| format!("sync {}", dir.display()))?;
            tracing::warn!(path = %saved.display(), "parked original has no matching row; retained for review");
        }
        changed = true;
    }
    if changed {
        sync_dir(photos_dir).with_context(|| format!("sync {}", photos_dir.display()))?;
    }
    Ok(())
}

/// Recount `galleries.bytes`/`.photos` from the files on disk. Runs at
/// startup: repairs counters after a crash. A directory we cannot read aborts
/// the rebuild before the transaction, leaving the previous listing intact.
/// A missing indexed original also aborts: a normal delete removes its row.
pub fn recount(conn: &mut Connection, photos_dir: &Path) -> anyhow::Result<()> {
    use std::collections::HashMap;
    let mut galleries = {
        let mut stmt = conn.prepare("SELECT slug FROM galleries")?;
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, (0i64, 0i64))))?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?
    };
    let mut existing = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT p.slug, p.name, p.size, p.created FROM photos p JOIN galleries g ON g.slug = p.slug",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                (
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ),
            ))
        })?;
        for row in rows {
            let (name, indexed) = row?;
            ensure!(
                !existing.contains_key(&name),
                "duplicate live entries for indexed original {name}"
            );
            existing.insert(name, indexed);
        }
    }
    // The listing table is a projection of the directory: rebuild it, not
    // just the counters, so a crashed install gets its rows back.
    let mut files: Vec<(String, String, i64, i64)> = Vec::new();
    let mut found_existing = 0usize;
    let rd = fs::read_dir(photos_dir)
        .with_context(|| format!("read photos dir {}", photos_dir.display()))?;
    for ent in rd {
        let ent = ent.with_context(|| format!("read photos dir {}", photos_dir.display()))?;
        let name = ent.file_name();
        let Some(name) = name.to_str() else { continue };
        let known = existing.get(name);
        let gallery = crate::validate::photo_slug(name)
            .filter(|_| !name.contains('\\'))
            .and_then(|slug| galleries.get_mut(slug).map(|counts| (slug, counts)));
        if known.is_none() && gallery.is_none() {
            continue;
        }
        let md = match ent.metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("stat {}", ent.path().display()));
            }
        };
        if let Some((_, expected, _)) = known {
            ensure!(
                md.is_file() && u64::try_from(*expected) == Ok(md.len()),
                "indexed original {} is not a regular file of expected size {expected}",
                ent.path().display()
            );
        }
        let Some((slug, counts)) = gallery else {
            ensure!(
                known.is_none(),
                "invalid name or gallery for indexed original {name}"
            );
            continue;
        };
        if !md.is_file() {
            continue;
        }
        let size = i64::try_from(md.len())?;
        let created = if let Some((indexed_slug, _, created)) = known {
            ensure!(
                indexed_slug == slug,
                "wrong gallery for indexed original {name}"
            );
            found_existing += 1;
            *created
        } else {
            md.modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        };
        files.push((slug.to_owned(), name.to_owned(), size, created));
        counts.0 = counts
            .0
            .checked_add(size)
            .context("gallery size exceeds SQLite integer range")?;
        counts.1 += 1;
    }
    ensure!(
        found_existing == existing.len(),
        "photos directory {} is missing {} indexed originals; refusing to rebuild the index (restore the files, or move galleries.db and photos/ aside to reset)",
        photos_dir.display(),
        existing.len() - found_existing
    );
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM photos", [])?;
    {
        let mut ins =
            tx.prepare("INSERT INTO photos(slug, name, size, created) VALUES(?1, ?2, ?3, ?4)")?;
        for (slug, name, size, created) in &files {
            ins.execute(rusqlite::params![slug, name, size, created])?;
        }
    }
    tx.execute("UPDATE galleries SET bytes = 0, photos = 0", [])?;
    for (slug, (bytes, photos)) in galleries.into_iter().filter(|(_, (_, photos))| *photos > 0) {
        tx.execute(
            "UPDATE galleries SET bytes = ?1, photos = ?2, ever_stored = 1 WHERE slug = ?3",
            rusqlite::params![bytes, photos, slug],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// One-time EXIF capture-date backfill for libraries created before the
/// `created` column carried capture time. `user_version = 1` records that
/// it ran; unreadable/no-EXIF files keep their prior timestamps and are not
/// retried. Idempotent if interrupted before the version bump.
pub fn backfill_exif(conn: &mut Connection, photos_dir: &Path) -> rusqlite::Result<usize> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version >= 1 {
        return Ok(0);
    }
    let mut names = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT name FROM photos")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            names.push(row?);
        }
    }
    let tx = conn.transaction()?;
    let mut updated = 0;
    for name in names {
        if let Some(ms) = crate::exif_time::taken_millis(&photos_dir.join(&name)) {
            tx.execute(
                "UPDATE photos SET created = ?1 WHERE name = ?2",
                rusqlite::params![ms, name],
            )?;
            updated += 1;
        }
    }
    tx.commit()?;
    // Outside the transaction: a crash before this reruns the (idempotent)
    // backfill next boot.
    conn.execute_batch("PRAGMA user_version = 1")?;
    Ok(updated)
}

pub trait GalleryDb {
    /// Scoped auth: does this key own this slug? Same key may own many slugs.
    /// Errors are DB failures, not a denial.
    fn key_owns_slug(&self, key: &str, slug: &str) -> rusqlite::Result<bool>;
    /// Home upload: always mint a fresh gallery. `None` on DB failure.
    fn get_or_create_gallery(&mut self, key: &str) -> Option<String>;
    /// Does this gallery exist? DB failures are errors, not "missing".
    fn gallery_exists(&self, slug: &str) -> rusqlite::Result<bool>;
    /// Visibility + usage counters; `Ok(None)` when the slug is unknown.
    fn gallery_meta(&self, slug: &str) -> rusqlite::Result<Option<GalleryMeta>>;
    /// Publish (true) or hide (false) the whole gallery. `Ok(false)` when
    /// unknown; errors are DB failures.
    fn set_public(&mut self, slug: &str, public: bool) -> rusqlite::Result<bool>;
    /// Record one stored file in the listing table and the counters, one
    /// transaction: `(bytes, photos)` after. `Ok(None)` when the gallery
    /// vanished; errors are DB failures, not a missing gallery.
    /// `created` is the sort timestamp (capture time, or upload time).
    fn add_upload(
        &mut self,
        slug: &str,
        name: &str,
        bytes: u64,
        created: i64,
    ) -> rusqlite::Result<Option<(i64, i64)>>;
    fn add_upload_limited(
        &mut self,
        slug: &str,
        name: &str,
        bytes: u64,
        created: i64,
        caps: (u64, i64),
    ) -> rusqlite::Result<StoreUpload>;
    /// Forget one removed file and its listing row (saturating counters):
    /// `(bytes, photos)` after. `Ok(None)` when the gallery is unknown.
    fn remove_upload(
        &mut self,
        slug: &str,
        name: &str,
        bytes: u64,
    ) -> rusqlite::Result<Option<(i64, i64)>>;
    /// Delete the gallery row and every `photos` row for it, one transaction.
    /// `Ok(false)` when unknown; errors are DB failures. The key keeps working.
    fn remove_gallery(&mut self, slug: &str) -> rusqlite::Result<bool>;
    /// One page, newest first. `before` is the `(created, name)` cursor.
    /// Returns `(created, name)` pairs.
    fn photos_page(
        &self,
        slug: &str,
        before: Option<(i64, String)>,
        limit: usize,
    ) -> rusqlite::Result<Vec<(i64, String)>>;
    /// Does this stored file still have a listing row?
    fn photo_exists(&self, slug: &str, name: &str) -> bool;
    fn photo_size(&self, slug: &str, name: &str) -> rusqlite::Result<Option<i64>>;
    fn upload_name(&self, slug: &str, prefix: &str) -> rusqlite::Result<Option<String>>;
    /// Visibility, password hash, and viewer-cookie generation from one row.
    fn gallery_access(&self, slug: &str) -> rusqlite::Result<Option<GalleryAccess>>;
    /// Set (Some) or clear (None) the gallery password. `Ok(false)` when
    /// unknown; errors are DB failures. Also bumps `token_version`, revoking
    /// old viewer cookies.
    fn set_gallery_pass(&mut self, slug: &str, hash: Option<&[u8]>) -> rusqlite::Result<bool>;
}

impl GalleryDb for Connection {
    fn key_owns_slug(&self, key: &str, slug: &str) -> rusqlite::Result<bool> {
        let d = key_hash(key);
        self.query_row(
            "SELECT 1 FROM galleries WHERE slug = ?1 AND key_hash = ?2",
            rusqlite::params![slug, d],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
    }

    /// Home upload: always mint a fresh gallery, never reuse.
    /// Same password, different visit = different gallery.
    fn get_or_create_gallery(&mut self, key: &str) -> Option<String> {
        let d = key_hash(key);
        for _ in 0..50 {
            let slug = crate::validate::gen_slug(self);
            match self.execute(
                "INSERT INTO galleries(slug, key_hash, created, public, ever_stored) VALUES(?1,?2,?3,0,0)",
                rusqlite::params![slug, d, now_secs()],
            ) {
                Ok(_) => return Some(slug),
                // Retry only on slug collision; other failures are real errors.
                Err(_) if matches!(self.gallery_exists(&slug), Ok(true)) => continue,
                Err(_) => return None,
            }
        }
        None
    }

    fn gallery_exists(&self, slug: &str) -> rusqlite::Result<bool> {
        self.query_row(
            "SELECT 1 FROM galleries WHERE slug = ?1",
            [slug],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
    }

    fn gallery_meta(&self, slug: &str) -> rusqlite::Result<Option<GalleryMeta>> {
        self.query_row(
            "SELECT public, bytes, photos FROM galleries WHERE slug = ?1",
            [slug],
            |r| {
                Ok(GalleryMeta {
                    public: r.get::<_, i64>(0)? != 0,
                    bytes: r.get(1)?,
                    photos: r.get(2)?,
                })
            },
        )
        .optional()
    }

    fn set_public(&mut self, slug: &str, public: bool) -> rusqlite::Result<bool> {
        self.execute(
            "UPDATE galleries SET public = ?1 WHERE slug = ?2",
            rusqlite::params![public as i64, slug],
        )
        .map(|n| n > 0)
    }

    fn add_upload(
        &mut self,
        slug: &str,
        name: &str,
        bytes: u64,
        created: i64,
    ) -> rusqlite::Result<Option<(i64, i64)>> {
        match self.add_upload_limited(slug, name, bytes, created, (0, 0))? {
            StoreUpload::Stored(bytes, photos) => Ok(Some((bytes, photos))),
            _ => Ok(None),
        }
    }

    fn add_upload_limited(
        &mut self,
        slug: &str,
        name: &str,
        bytes: u64,
        created: i64,
        (byte_cap, photo_cap): (u64, i64),
    ) -> rusqlite::Result<StoreUpload> {
        let tx = self.transaction()?;
        let Some(meta) = tx.gallery_meta(slug)? else {
            return Ok(StoreUpload::Missing);
        };
        let total = (meta.bytes.max(0) as u64).saturating_add(bytes);
        if byte_cap > 0 && total > byte_cap {
            return Ok(StoreUpload::Full);
        }
        if photo_cap > 0 && meta.photos >= photo_cap {
            return Ok(StoreUpload::PhotoLimit);
        }
        let too_large = |_| {
            rusqlite::Error::ToSqlConversionFailure(
                "photo size exceeds SQLite integer range".into(),
            )
        };
        let bytes = i64::try_from(bytes).map_err(too_large)?;
        let total = i64::try_from(total).map_err(too_large)?;
        tx.execute(
            "INSERT INTO photos(slug, name, size, created) VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![slug, name, bytes, created],
        )?;
        let photos = meta.photos + 1;
        tx.execute(
            "UPDATE galleries SET bytes = ?1, photos = ?2, ever_stored = 1 WHERE slug = ?3",
            rusqlite::params![total, photos, slug],
        )?;
        tx.commit()?;
        Ok(StoreUpload::Stored(total, photos))
    }

    fn remove_upload(
        &mut self,
        slug: &str,
        name: &str,
        bytes: u64,
    ) -> rusqlite::Result<Option<(i64, i64)>> {
        let tx = self.transaction()?;
        let size = tx
            .photo_size(slug, name)?
            .unwrap_or(bytes.min(i64::MAX as u64) as i64);
        let removed = tx.execute(
            "DELETE FROM photos WHERE slug = ?1 AND name = ?2",
            rusqlite::params![slug, name],
        )?;
        if removed != 0 {
            tx.execute(
                "UPDATE galleries SET bytes = MAX(bytes - ?1, 0), photos = MAX(photos - 1, 0) WHERE slug = ?2",
                rusqlite::params![size, slug],
            )?;
        }
        let out = tx
            .query_row(
                "SELECT bytes, photos FROM galleries WHERE slug = ?1",
                [slug],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        tx.commit()?;
        Ok(out)
    }

    fn remove_gallery(&mut self, slug: &str) -> rusqlite::Result<bool> {
        let tx = self.transaction()?;
        tx.execute("DELETE FROM photos WHERE slug = ?1", [slug])?;
        let n = tx.execute(
            "DELETE FROM galleries WHERE slug = ?1 AND NOT EXISTS (SELECT 1 FROM photos WHERE slug = ?1)",
            [slug],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    fn photos_page(
        &self,
        slug: &str,
        before: Option<(i64, String)>,
        limit: usize,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        let (created, name) = match &before {
            Some((c, n)) => (Some(*c), Some(n.as_str())),
            None => (None, None),
        };
        let mut stmt = self.prepare(
            "SELECT created, name FROM photos
             WHERE slug = ?1 AND (?2 IS NULL OR created < ?2 OR (created = ?2 AND name < ?3))
             ORDER BY created DESC, name DESC LIMIT ?4",
        )?;
        stmt.query_map(rusqlite::params![slug, created, name, limit as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect()
    }

    fn photo_exists(&self, slug: &str, name: &str) -> bool {
        self.query_row(
            "SELECT 1 FROM photos WHERE slug = ?1 AND name = ?2",
            rusqlite::params![slug, name],
            |_| Ok(()),
        )
        .is_ok()
    }

    fn photo_size(&self, slug: &str, name: &str) -> rusqlite::Result<Option<i64>> {
        self.query_row(
            "SELECT size FROM photos WHERE slug = ?1 AND name = ?2",
            rusqlite::params![slug, name],
            |r| r.get(0),
        )
        .optional()
    }

    fn upload_name(&self, slug: &str, prefix: &str) -> rusqlite::Result<Option<String>> {
        self.query_row(
            "SELECT name FROM photos WHERE slug = ?1 AND substr(name, 1, length(?2)) = ?2 LIMIT 1",
            rusqlite::params![slug, prefix],
            |r| r.get(0),
        )
        .optional()
    }

    fn gallery_access(&self, slug: &str) -> rusqlite::Result<Option<GalleryAccess>> {
        self.query_row(
            "SELECT public, pass_hash, token_version FROM galleries WHERE slug = ?1",
            [slug],
            |r| {
                Ok(GalleryAccess {
                    public: r.get::<_, i64>(0)? != 0,
                    hash: r.get(1)?,
                    version: r.get(2)?,
                })
            },
        )
        .optional()
    }

    fn set_gallery_pass(&mut self, slug: &str, hash: Option<&[u8]>) -> rusqlite::Result<bool> {
        self.execute(
            "UPDATE galleries SET pass_hash = ?1, token_version = token_version + 1 WHERE slug = ?2",
            rusqlite::params![hash, slug],
        )
        .map(|n| n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().expect("mem db");
        conn.execute_batch(&format!("PRAGMA temp_store=MEMORY; {SCHEMA}"))
            .expect("schema");
        conn
    }

    #[test]
    fn create_lookup_roundtrip() {
        let mut db = mem();
        let slug = db
            .get_or_create_gallery("test-gallery-key-01")
            .expect("create");
        assert!(db.gallery_exists(&slug).expect("exists"));
        assert!(
            db.key_owns_slug("test-gallery-key-01", &slug)
                .expect("owns")
        );
        // Fresh mint each call: same key → new slug (home always creates).
        let slug2 = db
            .get_or_create_gallery("test-gallery-key-01")
            .expect("create");
        assert_ne!(slug, slug2);
        assert!(
            db.key_owns_slug("test-gallery-key-01", &slug2)
                .expect("owns")
        );
    }

    #[test]
    fn accessor_errors_are_not_missing() {
        let db = mem();
        db.execute_batch("DROP TABLE galleries").unwrap();
        // A broken table must not look like "no gallery" or "no password".
        assert!(db.gallery_exists("quiet-river-calm-pond-1a2b").is_err());
        assert!(db.gallery_meta("quiet-river-calm-pond-1a2b").is_err());
        assert!(db.gallery_access("quiet-river-calm-pond-1a2b").is_err());
        assert!(
            db.key_owns_slug("quiet-river-calm-pond-1a2b", "quiet-river-calm-pond-1a2b")
                .is_err()
        );
    }

    #[test]
    fn open_uses_durable_synchronous() {
        let dir = std::env::temp_dir().join(format!("gally-db-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = open(&dir.join("g.db")).expect("open");
        // 2 = FULL: an acknowledged SQLite commit survives a power cut.
        let mode: i64 = db
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_creates_schema() {
        let dir = std::env::temp_dir().join(format!("gally-db-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = open(&dir.join("g.db")).expect("open");
        let slug = db
            .get_or_create_gallery("test-gallery-key-04")
            .expect("create");
        assert!(db.gallery_exists(&slug).expect("exists"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_migrates_legacy_schemas() {
        let dir = std::env::temp_dir().join(format!("gally-db-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = "legacy-key-0001";
        let slug = "velvet-lagoon-quiet-river-1a2b";

        // Pre-scoped-auth: UNIQUE key_hash, no pass_hash/public/counters.
        let path = dir.join("legacy.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE galleries(slug TEXT PRIMARY KEY, key_hash BLOB NOT NULL UNIQUE, created INTEGER NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO galleries(slug, key_hash, created) VALUES(?1, ?2, 1)",
                rusqlite::params![slug, key_hash(key)],
            )
            .unwrap();
        }
        let mut db = open(&path).expect("open migrates pre-scoped-auth db");
        recount(&mut db, &dir).expect("recount after migration");
        assert!(db.key_owns_slug(key, slug).expect("owns"));
        assert!(db.gallery_meta(slug).expect("query").expect("meta").public);
        let marker: Option<i64> = db
            .query_row(
                "SELECT ever_stored FROM galleries WHERE slug = ?1",
                [slug],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, None, "legacy empty history is unknown");
        assert!(
            db.get_or_create_gallery(key).is_some(),
            "same key must mint a second gallery after the UNIQUE rebuild"
        );

        // Pre-token_version: a locked gallery from the previous release.
        let path = dir.join("legacy2.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE galleries(slug TEXT PRIMARY KEY, key_hash BLOB NOT NULL, created INTEGER NOT NULL, pass_hash BLOB, public INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0, photos INTEGER NOT NULL DEFAULT 0);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO galleries(slug, key_hash, created, public) VALUES(?1, X'00', 1, 1)",
                [slug],
            )
            .unwrap();
        }
        let mut db = open(&path).expect("open migrates pre-token_version db");
        assert_eq!(db.gallery_access(slug).expect("access").unwrap().version, 0);
        assert!(
            db.set_gallery_pass(slug, Some(&hash_password("Viewer-Pass-9")))
                .expect("set pass")
        );
        assert_eq!(
            db.gallery_access(slug).expect("access").unwrap().version,
            1,
            "changing the password bumps the new column"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counters_track_uploads_and_removals() {
        let mut db = mem();
        let slug = db.get_or_create_gallery("counters-key-01").expect("create");
        assert_eq!(db.add_upload(&slug, "a.jpg", 40, 1_000), Ok(Some((40, 1))));
        assert_eq!(db.add_upload(&slug, "b.jpg", 60, 2_000), Ok(Some((100, 2))));
        assert_eq!(db.remove_upload(&slug, "a.jpg", 40), Ok(Some((60, 1))));
        // Saturating: counters never go negative.
        assert_eq!(db.remove_upload(&slug, "b.jpg", 1_000), Ok(Some((0, 0))));
        assert_eq!(
            db.add_upload("no-such-gallery-aaaa", "x.jpg", 1, 3_000),
            Ok(None)
        );
        // The listing rows tracked the same add/remove cycle.
        let rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE slug = ?1",
                [&slug],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn set_public_and_remove_gallery() {
        let mut db = mem();
        let slug = db.get_or_create_gallery("public-key-0001").expect("create");
        assert!(db.set_public(&slug, true).expect("set public"));
        assert!(db.gallery_meta(&slug).expect("query").expect("meta").public);
        assert!(db.set_public(&slug, false).expect("set private"));
        assert!(!db.gallery_meta(&slug).expect("query").expect("meta").public);
        assert!(
            !db.set_public("no-such-gallery-aaaa", true)
                .expect("unknown")
        );
        // Removing one row leaves the key usable for a new gallery.
        assert!(db.remove_gallery(&slug).expect("remove"));
        assert!(!db.gallery_exists(&slug).expect("exists"));
        assert!(!db.remove_gallery(&slug).expect("already gone"));
        assert!(db.get_or_create_gallery("public-key-0001").is_some());
    }

    #[test]
    fn recount_aborts_before_wiping_on_photos_dir_error() {
        let dir = std::env::temp_dir().join(format!("gally-db-recount-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = open(&dir.join("g.db")).expect("open");
        let slug = db
            .get_or_create_gallery("recount-error-key")
            .expect("create");
        assert_eq!(db.add_upload(&slug, "kept.jpg", 5, 500), Ok(Some((5, 1))));
        // read_dir on a regular file fails like a permission or mount error.
        let not_a_dir = dir.join("photos");
        std::fs::write(&not_a_dir, b"not a directory").unwrap();
        let err = recount(&mut db, &not_a_dir).unwrap_err();
        assert!(format!("{err:#}").contains("read photos dir"), "{err:#}");
        // Nothing was deleted: the listing and counters are unchanged.
        assert!(db.photo_exists(&slug, "kept.jpg"));
        assert_eq!(
            db.gallery_meta(&slug).expect("query").expect("meta"),
            GalleryMeta {
                public: false,
                bytes: 5,
                photos: 1,
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recount_refuses_to_wipe_the_index_when_photos_are_missing() {
        let dir =
            std::env::temp_dir().join(format!("gally-db-recount-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let photos = dir.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        let mut db = open(&dir.join("g.db")).expect("open");
        let slug = db
            .get_or_create_gallery("recount-empty-key")
            .expect("create");
        let name = format!("{slug}_{}_missing.jpg", "a".repeat(32));
        assert_eq!(db.add_upload(&slug, &name, 5, 500), Ok(Some((5, 1))));
        // An empty photos dir with a non-empty index is a mount/restore error,
        // not a normal delete: abort before the transaction wipes the rows.
        let err = recount(&mut db, &photos).unwrap_err();
        assert!(
            format!("{err:#}").contains("is missing 1 indexed originals"),
            "{err:#}"
        );
        assert!(db.photo_exists(&slug, &name), "the stale row is kept");
        assert_eq!(
            db.gallery_meta(&slug).expect("query").expect("meta"),
            GalleryMeta {
                public: false,
                bytes: 5,
                photos: 1,
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recount_preserves_rows_and_counters_after_partial_loss() {
        let photos = tempfile::tempdir().unwrap();
        let mut db = mem();
        let slug = db.get_or_create_gallery("recount-partial-key").unwrap();
        let kept = format!("{slug}_{}_kept.jpg", "a".repeat(32));
        let lost = format!("{slug}_{}_lost.jpg", "b".repeat(32));
        fs::write(photos.path().join(&kept), b"kept").unwrap();
        db.add_upload(&slug, &kept, 4, 123).unwrap().unwrap();
        db.add_upload(&slug, &lost, 7, 456).unwrap().unwrap();
        let err = recount(&mut db, photos.path()).unwrap_err().to_string();
        assert!(err.contains("is missing 1 indexed originals"), "{err}");
        assert!(err.contains(photos.path().to_str().unwrap()), "{err}");
        assert_eq!(db.photo_size(&slug, &kept).unwrap(), Some(4));
        assert_eq!(db.photo_size(&slug, &lost).unwrap(), Some(7));
        assert_eq!(
            db.photos_page(&slug, None, 10).unwrap(),
            vec![(456, lost), (123, kept)]
        );
        let meta = db.gallery_meta(&slug).unwrap().unwrap();
        assert_eq!((meta.bytes, meta.photos), (11, 2));
    }

    #[test]
    fn recount_refuses_damaged_indexed_originals() {
        let photos = tempfile::tempdir().unwrap();
        let mut db = mem();
        let slug = db.get_or_create_gallery("recount-damaged-key").unwrap();
        let name = format!("{slug}_{}_damaged.jpg", "a".repeat(32));
        let path = photos.path().join(&name);
        db.add_upload(&slug, &name, 5, 123).unwrap().unwrap();
        fs::write(&path, b"cut").unwrap();
        assert!(
            recount(&mut db, photos.path())
                .unwrap_err()
                .to_string()
                .contains("expected size 5")
        );
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(
            recount(&mut db, photos.path())
                .unwrap_err()
                .to_string()
                .contains("regular file")
        );
        assert_eq!(db.photo_size(&slug, &name).unwrap(), Some(5));
        let meta = db.gallery_meta(&slug).unwrap().unwrap();
        assert_eq!((meta.bytes, meta.photos), (5, 1));
        assert_eq!(db.photos_page(&slug, None, 10).unwrap(), vec![(123, name)]);
    }

    #[test]
    fn recount_ignores_dead_gallery_rows_and_keeps_their_files() {
        let photos = tempfile::tempdir().unwrap();
        let mut db = mem();
        let dead_slug = "ghost-gallery-quiet-calm-1a2b";
        let name = |id: &str| format!("{dead_slug}_{}_original.jpg", id.repeat(32));
        let orphan = name("a");
        let missing = name("b");
        for name in [&orphan, &missing] {
            db.execute(
                "INSERT INTO photos(slug, name, size, created) VALUES(?1, ?2, 4, 1)",
                rusqlite::params![dead_slug, name],
            )
            .unwrap();
        }
        // A dead gallery's damaged and missing originals are ignored even
        // when their rows are all that was in the old index.
        let path = photos.path().join(&orphan);
        fs::write(&path, b"abc").unwrap();
        recount(&mut db, photos.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        assert!(db.photos_page(dead_slug, None, 10).unwrap().is_empty());
        fs::remove_file(&path).unwrap();
        recount(&mut db, photos.path()).unwrap();
    }

    #[test]
    fn recount_marks_a_new_gallery_with_an_adopted_original_as_used() {
        let photos = tempfile::tempdir().unwrap();
        let mut db = mem();
        let slug = db.get_or_create_gallery("recount-adopted-key").unwrap();
        let name = format!("{slug}_{}_original.jpg", "a".repeat(32));
        fs::write(photos.path().join(&name), b"abc").unwrap();
        recount(&mut db, photos.path()).unwrap();
        assert_eq!(db.photo_size(&slug, &name).unwrap(), Some(3));
        db.remove_upload(&slug, &name, 3).unwrap().unwrap();
        let marker: i64 = db
            .query_row(
                "SELECT ever_stored FROM galleries WHERE slug = ?1",
                [&slug],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, 1);
    }

    #[test]
    fn recount_rebuilds_counters_from_disk() {
        let dir = std::env::temp_dir().join(format!("gally-db-recount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let photos = dir.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        let mut db = open(&dir.join("g.db")).expect("open");
        let slug = db.get_or_create_gallery("recount-key-001").expect("create");
        let hex = "a".repeat(32);
        let name = |tail: &str| format!("{slug}_{hex}_{tail}");
        std::fs::write(photos.join(name("a.jpg")), vec![1u8; 40]).unwrap();
        std::fs::write(photos.join(name("b.jpg")), vec![1u8; 60]).unwrap();
        // Junk is ignored: a stale temp, a thumb subdir, and a ghost gallery.
        std::fs::write(photos.join(".part-dead"), b"junk").unwrap();
        std::fs::create_dir_all(photos.join(".thumbs")).unwrap();
        std::fs::write(photos.join(".thumbs").join("junk.jpg"), b"junk").unwrap();
        std::fs::write(
            photos.join(format!("ghost-gallery-calm-1a2b_{hex}_x.jpg")),
            b"zz",
        )
        .unwrap();
        // Capture times already in the DB survive the rebuild.
        assert_eq!(
            db.add_upload(&slug, &name("a.jpg"), 40, 12_345),
            Ok(Some((40, 1)))
        );
        recount(&mut db, &photos).expect("recount");
        let meta = db.gallery_meta(&slug).expect("query").expect("meta");
        assert_eq!((meta.bytes, meta.photos), (100, 2));
        // The listing table now includes the adopted second file.
        let rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE slug = ?1",
                [&slug],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 2);
        let created: i64 = db
            .query_row(
                "SELECT created FROM photos WHERE slug = ?1 AND name = ?2",
                rusqlite::params![slug, name("a.jpg")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(created, 12_345, "recount keeps the stored capture time");
        // .thumbs and dotfiles never become rows.
        let junk: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE name LIKE '.%' OR name = 'junk.jpg'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(junk, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backfill_runs_once() {
        let dir = std::env::temp_dir().join(format!("gally-db-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let photos = dir.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        let mut db = open(&dir.join("g.db")).expect("open");
        let slug = db.get_or_create_gallery("backfill-key-01").expect("create");
        let name = format!("{slug}_{}_old.jpg", "b".repeat(32));
        // No such file: no EXIF, so nothing is rewritten.
        assert_eq!(db.add_upload(&slug, &name, 3, 1), Ok(Some((3, 1))));
        assert_eq!(backfill_exif(&mut db, &photos).expect("backfill"), 0);
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1, "the run is recorded");
        // A later call must not touch rows again.
        db.execute("UPDATE photos SET created = 999 WHERE slug = ?1", [&slug])
            .unwrap();
        assert_eq!(backfill_exif(&mut db, &photos).expect("backfill"), 0);
        let created: i64 = db
            .query_row(
                "SELECT created FROM photos WHERE slug = ?1 AND name = ?2",
                rusqlite::params![slug, name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(created, 999, "user_version guards the backfill");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
