# Get started

Install a current stable Rust toolchain with Cargo and a C toolchain for bundled SQLite. From the repository root, run:

```sh
cargo run --release
```

Open [the local gallery](http://127.0.0.1:8000). This run uses plain HTTP and does not set secure cookies by default. Do not expose it directly to the internet; use the [deployment guide](deployment.md) instead. See [configuration](configuration.md) for where Gally stores data and how to change it.

## Create or reopen a gallery

Choose Upload on the home page. Gally asks for a new owner key with at least 12 characters, a capital letter, and a symbol. Use Copy key to save it; Show key in edit mode brings the banner back if you dismissed it.

If prompted for an invite code, enter the value shared by the site operator, not the setting name `GALLY_INVITE_CODE`. An invite code is only needed when creating a gallery.

Save the gallery link as well. The words and suffix in the link are a generated identifier, not your secret. A home-page upload always creates a new gallery, even with a key you have used before. To edit an existing gallery, open its link and enter the key. The entry form accepts 6–128 visible ASCII characters without spaces. If you lose the key, you cannot edit or delete the gallery as its owner.

## Share a gallery

New galleries are private. In Edit, select Public to let others open the link. To require a viewer password, save it in Protect while the gallery is still private, then select Public in Edit. A viewer password only gates a public gallery. Share the link and, if set, the viewer password, not the owner key.

If something goes wrong, see [troubleshooting](troubleshooting.md).
