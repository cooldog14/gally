# Get started

Install a current stable Rust toolchain with Cargo and a C toolchain for bundled SQLite. From the repository root, run:

```sh
cargo run --release
```

Open [the local gallery](http://127.0.0.1:8000). This run uses plain HTTP and does not set secure cookies by default. Do not expose it directly to the internet; use the [deployment guide](deployment.md) instead. See [configuration](configuration.md) for where Gally stores data and how to change it.

## Create or reopen a gallery

Choose Upload on the home page. A new owner key needs 6–128 visible ASCII characters (no spaces), at least one capital letter, and at least one symbol. Six is the minimum; choose a longer, unique key for a sensitive gallery. Use Copy key to save it; Show key in edit mode brings the banner back if you dismissed it.

If prompted for an invite code, enter the value shared by the site operator, not the setting name `GALLY_INVITE_CODE`. An invite code is only needed when creating a gallery.

Save the gallery link as well. The words and suffix in the link are a generated identifier, not your secret. A home-page upload always creates a new gallery, even with a key you have used before. To edit an existing gallery, open its link and enter the key. The entry form accepts 6–128 visible ASCII characters without spaces. If you lose the key, you cannot edit or delete the gallery as its owner.

## Share a gallery

New galleries are private. In Edit, select Public to let others open the link. To require a viewer password, save it in Protect while the gallery is still private, then select Public in Edit. A viewer password only gates a public gallery and is separate from the owner key. Copy the gallery link from your browser’s address bar and share it with the viewer password if set, not the owner key.

If something goes wrong, see [troubleshooting](troubleshooting.md).
