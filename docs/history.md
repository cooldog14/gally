# Project history

## 2026-10-30

The gallery model changed to separate generated URLs from owner keys in `aee47b7` and `c4e112d`. The [slug contract](API.md#keys-slugs-and-stored-names) explains which older URLs still work.

## 2026-11-17 to 2026-11-26: release audit

- November 17: `34f2621` added legacy schema migration, charged abandoned upload parts against quota until expiry, and made Enter save rather than remove viewer protection.
- November 19: `460f965` hardened upload accounting and committed offsets, kept authorized media out of caches, and staged backups before atomic publication.
- November 24: `3773c6a` tightened schema migration and recovery; `5377bac` added unused-gallery cleanup and made the lightbox a native dialog.
- November 26: `b30f56d` further hardened upload rollback and storage recovery. `776b486` bounded browser previews and rejected stale gallery replies. `bd58a1f` documented a second restore drill for planned cutover. `59cf23b` made image publication wait for application checks.

## Audit findings without a recorded release date

The audit found that atomic publication alone could not prevent replacing a snapshot with one from a different library. It also identified a risk in publishing before saving a viewer password and in archiving while the sidecar can still replace the snapshot.

The audit did not treat same-name backup races, whole-gallery partial deletion, or remaining editor and owner-key issues as release blockers. The current [delete contract](API.md#delete-apigalleriesslug) documents partial deletion; unresolved items are in [open work](open-work.md).
