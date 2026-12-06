# Releasing

## macOS: Developer ID and notarization

The macOS package is signed with a Developer ID and notarized by Apple, so it opens without a warning and Gatekeeper accepts it offline ([packages](packages.md)). The packages workflow does this on the self-hosted Mac (`mac-build`) when its **signed** choice is ticked. It reads six repository secrets, makes a keychain of the job's own from them, and deletes that keychain at the end of the job, however the job ended. When signing is asked for and any secret is missing, the job fails and names the missing secrets.

| Secret | What it holds |
| --- | --- |
| `MAC_CERTIFICATE_P12` | The Developer ID Application certificate with its private key, as a `.p12`, base64-encoded |
| `MAC_CERTIFICATE_PASSWORD` | The password the `.p12` was exported with |
| `MAC_KEYCHAIN_PASSWORD` | Any long random text: it locks the job's own keychain |
| `APPSTORE_API_KEY_P8` | The App Store Connect API key file (`AuthKey_<KEYID>.p8`), as it is |
| `APPSTORE_API_KEY_ID` | That key's ID |
| `APPSTORE_API_ISSUER_ID` | The issuer ID shown above the keys |

To set them up (owner, once; the certificate and the key never leave the owner's hands except into these secrets):

1. **Enrol** in the Apple Developer Program at developer.apple.com/programs, as an organisation or an individual. Enrolment shows the team's ID (ten characters).
2. **Create the Developer ID Application certificate.** On a Mac signed in to that Apple account, open Xcode › Settings › Accounts, select the team, click **Manage Certificates…**, then **+** › **Developer ID Application**. Without Xcode, use Keychain Access › Certificate Assistant › **Request a Certificate From a Certificate Authority…** (saved to disk). Then, on developer.apple.com, open Certificates, IDs & Profiles › Certificates › **+**, choose **Developer ID Application**, upload the request, download the certificate and double-click it. Either way, the certificate and its private key end up in the login keychain.
3. **Export the `.p12`.** In Keychain Access › My Certificates, select **Developer ID Application: … (TEAMID)** with its private key, choose **Export…**, select the `.p12` format, and give it a strong password.
4. **Create the API key.** On appstoreconnect.apple.com, open Users and Access › Integrations › App Store Connect API › Team Keys, click **+**, name the key (for example "Sparksmith notarization") and give it the **Developer** role. Download `AuthKey_<KEYID>.p8`; it can be downloaded once only. Note the key's ID and the issuer ID shown above the list.
5. **Store the secrets**, from the folder holding the two files:
   ```sh
   base64 -i DeveloperIDApplication.p12 | gh secret set MAC_CERTIFICATE_P12 -R DAmesberger/sparksmith
   gh secret set MAC_CERTIFICATE_PASSWORD -R DAmesberger/sparksmith
   openssl rand -base64 32 | gh secret set MAC_KEYCHAIN_PASSWORD -R DAmesberger/sparksmith
   gh secret set APPSTORE_API_KEY_P8 -R DAmesberger/sparksmith < AuthKey_KEYID.p8
   gh secret set APPSTORE_API_KEY_ID -R DAmesberger/sparksmith
   gh secret set APPSTORE_API_ISSUER_ID -R DAmesberger/sparksmith
   ```
   `gh secret set` without input asks for the value and doesn't echo it.
6. **Keep offline backups** of the `.p12` (with its password) and the `.p8`, then delete the copies on the machine.
7. **Try it.** Run the Packages workflow by hand with `["mac-build"]` and **signed** ticked. Its smoke test checks the signature (`codesign --verify --deep --strict`), Gatekeeper (`spctl --assess`) and both stapled tickets (`stapler validate`), on the disk image and on the updater's zip.

A Developer ID certificate is valid for five years. Before it expires, create a new one (steps 2, 3 and 5). Packages signed and stapled before it expired keep opening. If the `.p12` or the API key leaks, revoke it at once on developer.apple.com (certificate) or App Store Connect (key), create a new one and set its secrets again.
