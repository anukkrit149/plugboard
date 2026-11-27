# Releasing Plugboard

A release starts when you push a version tag to `origin`, the GitHub repository at https://github.com/anukkrit149/plugboard. Releases are cut from `main`. The [release workflow](../.github/workflows/release.yml) builds the binaries and creates a **draft** GitHub release. Nothing is public until you publish the draft.

## Before you tag

1. Work from an up-to-date `main` with a clean tree.
2. Run the checks:

   ```bash
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```

3. Work through the real-number checklist in [`docs/release/real-number-checklist.md`](release/real-number-checklist.md) on a spare number. Don't tag if any step fails.
4. Check the version. `version` under `[workspace.package]` in the root `Cargo.toml` must match the tag without its `v` and any suffix, so `v0.2.0` and `v0.2.0-rc.1` both need `0.2.0`. `cargo build --release -p wa-mcp && target/release/plugboard --version` should print it.
5. Update `CHANGELOG.md`. The release notes are taken from the section headed `## [<version>]`, so it must exist. Change `Unreleased` in that heading to today's date, for example `## [0.2.0] - 2026-12-15`. The workflow warns, but doesn't stop, if it still says `Unreleased`.
6. Commit those changes and merge them to `main`.

## Tag

```bash
git tag -a v0.1.0 -m "Plugboard 0.1.0"
git push origin v0.1.0
```

The workflow then:

- checks that the tag looks like `v1.2.3` or `v1.2.3-rc.1` and matches the Cargo version,
- builds `plugboard` for `aarch64-apple-darwin` and `x86_64-apple-darwin` on a macOS runner,
- packages each with `LICENSE` and `README.md` as `plugboard-<version>-<target>.tar.gz`,
- writes `SHA256SUMS`,
- creates a draft release titled "Plugboard <version>", with the CHANGELOG section as its notes.

A tag with a suffix such as `-rc.1`, or any version below 1.0, is marked as a prerelease.

## Publish

1. Open the draft under the repository's Releases page.
2. Read the notes, and check that both tarballs and `SHA256SUMS` are attached.
3. Download the tarball for your Mac, check it with `shasum -a 256 -c --ignore-missing SHA256SUMS`, and run `plugboard --version` from it.
4. Publish the draft.

If something is wrong, delete the draft and the tag, fix it on `main`, and tag again:

```bash
git push --delete origin v0.1.0
git tag -d v0.1.0
```

The binaries are not signed or notarized yet.
