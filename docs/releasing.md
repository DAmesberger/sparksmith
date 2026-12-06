# Releasing

A release is made by pushing a tag. The release workflow (`.github/workflows/release.yml`) builds and tries the package, and leaves a draft release for the owner to read and publish. Sparksmith's update check (`crates/update`, the help topic `guide/updates`) then finds it.

## Making a release

1. Raise the version in `Cargo.toml` (`[workspace.package] version`, semver), commit with the updated `Cargo.lock`, and merge to `main`. A version with a pre-release part, such as `0.1.0-alpha.3`, is published as a GitHub pre-release; the final `0.1.0` as a release.
2. Tag that commit `v<version>` and push the tag:
   ```sh
   git tag v0.1.0-alpha.3 && git push origin v0.1.0-alpha.3
   ```
3. The workflow runs:
   - `cargo xtask release-version` checks that the tag is `v` and the workspace version, that the version is semver, and that it is newer than every published release. It stops the run otherwise.
   - `cargo xtask package --release` builds the packages on Ubuntu 22.04 and Windows, as [packages](packages.md) describes. `--release` makes their programs check for updates and ignore the test feed (`SPARKSMITH_UPDATE_FEED`).
   - `packaging/smoke.sh` tries each package.
   - A separate `sign` job, the only one that sees the signing key, writes `SHA256SUMS.txt` (one line per package, each listed once) and signs it when the key is set up (below). `cargo xtask update-signing` tells it whether the app expects a signature.
   - A draft release for the tag holds the packages, `SHA256SUMS.txt` and its signature.
4. Write the release notes on the draft (the update window shows them) and publish it.

The update check offers a pre-release to pre-release builds, and a release to every build ([guide/updates](../library/help/topics/guides/updates.md)). 0.1.0-alpha.1 has no update check, so the 0.1.0-alpha.2 notes ask its users to download that release once by hand.

## Update signing

**Update now** only installs a package whose SHA-256 matches the release's `SHA256SUMS.txt`, fetched over HTTPS. That protects against damaged and changed downloads on the way, but not against someone who can upload release assets. Signing the checksum list closes that gap:
- Once `PUBLIC_KEY` in `crates/update/src/verify.rs` is set, the app also requires `SHA256SUMS.txt.minisig`: a [minisign](https://jedisct1.github.io/minisign/) signature by that key, whose trusted comment names the release (`Sparksmith v<version>`). Otherwise it refuses to update in place.
- The workflow signs the list when the `UPDATE_SIGNING_KEY` secret exists, and fails when the app expects signatures but the secret is missing.

To turn it on (owner, once; the key never leaves the owner's hands):

1. On a trusted machine with minisign (`sudo apt install minisign`, `brew install minisign` or `winget install minisign`), make a key pair without a password, since the workflow can't type one:
   ```sh
   minisign -G -W -p sparksmith-update.pub -s sparksmith-update.key
   ```
2. Store the secret key as the repository secret, and keep an offline backup of it:
   ```sh
   gh secret set UPDATE_SIGNING_KEY -R DAmesberger/sparksmith < sparksmith-update.key
   ```
3. Put the public key (the second line of `sparksmith-update.pub`, starting with `RW`) into `crates/update/src/verify.rs`, and land that change:
   ```rust
   pub const PUBLIC_KEY: Option<&str> = Some("RW…");
   ```
   Builds from then on refuse unsigned updates. Releases made from then on carry `SHA256SUMS.txt.minisig`.
4. Delete `sparksmith-update.key` from the machine once the backup is safe.

Builds made before the key was set keep updating with the SHA-256 check alone. If the key is lost, make a new pair and a release that carries the new public key. If the key leaks, do the same, quickly.
