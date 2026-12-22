# Patched copies of GPUI crates

Each folder's `BILLABLE_PATCH.md` says what we changed.

`native/Cargo.toml` takes these from this repository **at a fixed commit**, so
an edit here does nothing until that commit moves. (By path, CI rebuilt all of
GPUI in every job, because Rust's cache never keeps path crates.)

To change one:

1. Point `[patch.crates-io]` in `native/Cargo.toml` at the folder while you
   work, e.g. `gpui-pre = { path = "vendor/gpui-pre" }`, and try it.
2. Commit the change here and push it.
3. Set `rev` for both crates in `native/Cargo.toml` to a commit on `main` that
   has it (a branch's own commits can disappear after a squash merge), then run
   `cargo metadata` to update `Cargo.lock`.
