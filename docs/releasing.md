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
   - `cargo xtask package --release` builds the packages on Ubuntu 22.04 and Windows, plus macOS (`mac-build`, Developer ID signed and notarized) once the macOS signing secrets are configured, as [packages](packages.md) describes. `--release` makes their programs check for updates and ignore the test feed (`SPARKSMITH_UPDATE_FEED`).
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

## macOS: Developer ID and notarization

The macOS package is signed with a Developer ID and notarized by Apple, so it opens without a warning and Gatekeeper accepts it offline ([packages](packages.md)). The packages workflow does this on the self-hosted Mac (`mac-build`) when its **signed** choice is ticked. It reads five repository secrets, writes them into a job-scoped `0700` directory, signs headlessly with pinned `rcodesign` (`apple-codesign` 0.29.0) directly from the `.p12`, notarizes via `xcrun notarytool`, and deletes the directory at the end of the job, however the job ended. When signing is asked for and any secret is missing, the job fails and names the missing secrets.

| Secret | What it holds |
| --- | --- |
| `MAC_CERTIFICATE_P12` | The Developer ID Application certificate with its private key, as a `.p12`, base64-encoded |
| `MAC_CERTIFICATE_PASSWORD` | The password the `.p12` was exported with |
| `APPSTORE_API_KEY_P8` | The App Store Connect API key file (`AuthKey_<KEYID>.p8`), as it is |
| `APPSTORE_API_KEY_ID` | That key's ID |
| `APPSTORE_API_ISSUER_ID` | The issuer ID shown above the keys |
| `MAC_PROVISIONING_PROFILE` | Optional Developer ID macOS provisioning profile for `io.sparksmith.app` (`.provisionprofile`, base64-encoded); enables Data Protection Keychain (`keychain-access-groups`) so macOS never shows Login Keychain ACL prompts |

To set them up (owner, once; the certificate and the key never leave the owner's hands except into these secrets):

1. **Enrol** in the Apple Developer Program at developer.apple.com/programs, as an organisation or an individual. Enrolment shows the team's ID (ten characters).
2. **Create the Developer ID Application certificate.** On a Mac signed in to that Apple account, open Xcode › Settings › Accounts, select the team, click **Manage Certificates…**, then **+** › **Developer ID Application**. Without Xcode, use Keychain Access › Certificate Assistant › **Request a Certificate From a Certificate Authority…** (saved to disk). Then, on developer.apple.com, open Certificates, IDs & Profiles › Certificates › **+**, choose **Developer ID Application**, upload the request, download the certificate and double-click it. Either way, the certificate and its private key end up in the login keychain.
3. **Export the `.p12`.** In Keychain Access › My Certificates, select **Developer ID Application: … (TEAMID)** with its private key, choose **Export…**, select the `.p12` format, and give it a strong password.
4. **Create the API key.** On appstoreconnect.apple.com, open Users and Access › Integrations › App Store Connect API › Team Keys, click **+**, name the key (for example "Sparksmith notarization") and give it the **Developer** role. Download `AuthKey_<KEYID>.p8`; it can be downloaded once only. Note the key's ID and the issuer ID shown above the list.
5. **Store the secrets**, from the folder holding the two files:
   ```sh
   base64 -i DeveloperIDApplication.p12 | gh secret set MAC_CERTIFICATE_P12 -R DAmesberger/sparksmith
   gh secret set MAC_CERTIFICATE_PASSWORD -R DAmesberger/sparksmith
   gh secret set APPSTORE_API_KEY_P8 -R DAmesberger/sparksmith < AuthKey_KEYID.p8
   gh secret set APPSTORE_API_KEY_ID -R DAmesberger/sparksmith
   gh secret set APPSTORE_API_ISSUER_ID -R DAmesberger/sparksmith
   base64 -i Sparksmith_Developer_ID.provisionprofile | tr -d '\n' | gh secret set MAC_PROVISIONING_PROFILE -R DAmesberger/sparksmith
   ```
   `gh secret set` without input asks for the value and doesn't echo it.
6. **Keep offline backups** of the `.p12` (with its password) and the `.p8`, then delete the copies on the machine.
7. **Try it.** Run the Packages workflow by hand with `["mac-build"]` and **signed** ticked. Its smoke test checks the signature (`codesign --verify --deep --strict`), Gatekeeper (`spctl --assess`) and both stapled tickets (`stapler validate`), on the disk image and on the updater's zip.

### Self-hosted macOS runner (`mac-build` / `zeus`)

`packaging/macos-keychain.sh` stages the `.p12`, its password file, and `AuthKey.p8` in a job-scoped `0700` directory (`$RUNNER_TEMP/signing-<run>-<attempt>`), locates `rcodesign` in `PATH` or downloads the SHA-256-verified `apple-codesign` `0.29.0` release binary, runs a 2-second preflight sign + Apple RFC 3161 timestamp + native `codesign --verify` check before building, and deletes the directory on exit (`if: always()`).

Because `rcodesign` signs directly from the `.p12` in memory (including automatically embedding Apple's Developer ID G2 intermediate chain) and `xcrun notarytool` authenticates with `AuthKey.p8`, CI never touches macOS Keychain or `securityd`: **no GUI login session, no `MAC_KEYCHAIN_PASSWORD`, and no `launchd` `SessionCreate` configuration are required** on a headless `nix-darwin` `LaunchDaemon` runner such as `zeus`. Local Mac builds with a Keychain identity (`SPARKSMITH_MAC_IDENTITY`, optionally `SPARKSMITH_MAC_KEYCHAIN`) and ad-hoc builds still use Apple's `codesign` directly.

A Developer ID certificate is valid for five years. Before it expires, create a new one (steps 2, 3 and 5). Packages signed and stapled before it expired keep opening. If the `.p12` or the API key leaks, revoke it at once on developer.apple.com (certificate) or App Store Connect (key), create a new one and set its secrets again.
