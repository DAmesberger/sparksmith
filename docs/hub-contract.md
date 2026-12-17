# Hub contract

`crates/hub-contract` (package `sparksmith-hub-contract`) is the wire contract between Sparksmith and Sparksmith Hub: what the client (`sparksmith_assist::registry`, `sparksmith_assist::hub_review`, `sparksmith_assist::hub_org`, the mirror in `sparksmith_io::registry_mirror`) and a server both build against, so each route, document, limit and hash is written once. The client and the test registry in `crates/assist/src/registry_tests.rs` use it; neither defines a wire shape of its own.

It is a leaf (`cargo xtask layers`): no workspace crate, no I/O, no network, no clock, no async, and it builds for wasm (`cargo xtask wasm`). It depends on `serde`, `serde_json`, `sha2` and `ed25519-dalek` (verification only; `schemars` behind the `schema` feature, which the core turns on). The core takes its plain shared types from it (library, lineage and revision ids, `SourceRevision`, `ContentHash`, `Hidden`, the hashes and base64 of assets, the bundle and search bounds, entry ids, versions, licences and keys), so a server links the editor only if it searches or checks parts itself (`catalog::Index`, `validate_bundle`, the entry manifest).

## What it fixes

| Module | Contents |
| --- | --- |
| `version` | `MAJOR` 1 (on the wire: the `/v1` path and each catalog document's `format`), `MINOR` 13 (this crate's, never on the wire; 13 adds 1-click PCB fab ordering via `fab_order`, `GET /v1/fab-providers.json`, `ShareFile::FabZip` (`fab.zip`), `MAX_FAB_ZIP_BYTES`, and public-only `fab_zip`/`public_fab_zip_sha256` fields), and the compatibility rule |
| `route` | `Route`: every route's method, path and query, sign-in (`Auth`), the role it needs, reply and request bounds, `Caching`, the reply's media type; `Route::parse` for a server, `Route::target` for the client |
| `documents` | the index, shards (with optional `category` and `aliases` on `ShardEntry` since 1.7), search replies and bundle replies, generic over the core's `SourceCatalog`, `Hit` and `Bundle`; review words |
| `account` | device sign-in requests and replies, polling, the account with its role, plan (id, name and limits, all data; since 1.7 `collab_rooms`, `collab_editors`, `collab_guest_links`, `nl_search_per_month`), publisher and usage, bearer headers |
| `ai` | the account's AI credit, search with AI (since 1.7 `semantic`, `included_per_month`, `included_remaining` on `AiSearchInfo`), connected natural-language search (`POST /v1/search/nl`), and per-account / per-project AI privacy mode preferences (`eu-sovereign`, `eu-hybrid`, `frontier`, since 1.8), money in nano-euros |
| `assembly` | holistic 3D assemblies, mechanical 3D assets (`.solidcraft`/`.step`/`.glb`), `BoardSubstrateKind`, `AssemblyPin`, `CreateAssemblyRequest`, `AssemblySnapshotReply`, and glTF 2.0 node prefix helpers (`pcb__`, `mech__`, `ic__`; since 1.12) |
| `collab` | per-board cooperative editing rooms, distinct participant roles (`CollabRole`), disjoint `IdLease`, op envelopes, live presence and CAS binary assets |
| `review` | unified 2D board + 3D assembly spatial review notes and replies (`NoteView::Assembly`, `board`, `assembly_rev`, `node_key`, `local_pos_mm`, `normal_dir`), formal discipline sign-offs (`ProjectReview`), and Markdown research docs with CAS attachments |
| `org` | organizations, per-seat billing counts, org security policy, members, and `OrgDetailReply.projects` |
| `publish` | publisher names and keys, entry ids, versions and kinds, SPDX licences, visibility, trust, moderation, the submission, "my parts" and review-queue rows, the owner's and the admin's requests |
| `project` | holistic project detail & CRUD, boards (`BoardSummary`, `UpsertBoardRequest`), board revision uploads with previews, ECO metadata (`RevisionEco`, `EngineeringScorecard`), signed release milestones (`MilestoneTag`), optional E2EE headers, rolled-up BOM JSON/CSV, the share page and its files |
| `e2ee` | Zero-Knowledge E2EE envelopes (`E2eeEnvelope`), canonical AAD builder, per-recipient wrapped DEKs (`WrappedDek`), project E2EE policy (`ProjectE2eePolicy`), and account E2EE keys (`AccountE2eeKeys`, since 1.9) |
| `fab_order` | 1-click PCB fab ordering manifest (`FabProvidersManifest`, `FabProviderConfig`, `FabProviderId`), compiled-in offline defaults, strict HTTPS domain allowlist validation, and pure URL builders (`GET /v1/fab-providers.json`, since 1.13) |
| `sparkroute_repro` | structurally anonymized SparkRoute stuck-route reproducers (`StuckRouteReproducer`, zero free-text PII/net names) and opt-in post-turn client timing metrics (`TurnMetrics`, since 1.9) |
| `legal` | the legal notice and the wrong-data report, their receipt, the account export |
| `library` | the library id of every part a registry publishes, from its host |
| `sign` | Ed25519 keys and signatures, and their verification |
| `status` | what each status means, the error body and its codes, `Retry-After` |
| `limits` | every bound, as data |
| `hash` | how shard, asset and record hashes are computed; base64 of assets |
| `vectors`, `conformance` | committed example documents and a server's conformance test (feature `test-fixtures`) |

The entry manifest itself is the core's (`library::registry::Manifest`); the contract's submission is generic over it and the core's bundle.

### Catalog and sign-in

| Route | Sign-in | Reply bound | Caching |
| --- | --- | --- | --- |
| `GET /v1/index` | never | 4 MiB | revalidate |
| `GET /v1/shards/{sha256}` | never | 64 MiB each, 96 MiB together | immutable |
| `GET /v1/search?q=&limit=&offset=` | never | 4 MiB | revalidate |
| `GET /v1/bundles/{lineage}/{revision}` | when signed in | 160 MiB | immutable, private |
| `POST /v1/device/code`, `POST /v1/device/token` | never | 64 KiB | never kept |
| `GET /v1/account`, `DELETE /v1/auth/token` | always | 64 KiB | never kept |

An approved sign-in's reply (`DeviceTokenReply`) carries the same account `GET /v1/account` answers, role, plan and publisher included, so a client that has just signed in needs no second request to know them.

### Publishing

| Route | Body, reply | Sign-in |
| --- | --- | --- |
| `POST /v1/publisher` | `PublisherRequest` (name and optional public key), `Publisher` | always |
| `GET /v1/publisher/keys` | none, `PublisherKeys`: every key the account's publisher has had, oldest first, each with the machine it was registered from when the server knows it, when it was added and last used, and when it was revoked (since 1.3) | always |
| `POST /v1/publisher/keys/{key}/revoke` | none; 204, also when it was revoked already; 404 for a key the account's publisher does not have (since 1.3) | always |
| `POST /v1/parts` | `Submission` (manifest, bundle, visibility; a bundle reply's bound and the manifest's), 202 and its `PartRow` | always |
| `GET /v1/account/parts?limit=&offset=` | `PartList` | always |
| `GET /v1/account/shard` | none, the account's private versions as one `Shard` (as `/v1/shards/{sha256}` gives a public one, within its 64 MiB bound; an account without private versions gets an empty one, never 404; 507 `shard.too_large` when it would exceed the bound); `Cache-Control: no-store`, kept by no cache | always |
| `POST /v1/parts/{publisher}/{name}/visibility` | `VisibilityRequest` | always, the owner |
| `POST /v1/parts/{publisher}/{name}/withdraw` | none | always, the owner |
| `DELETE /v1/parts/{publisher}/{name}/{version}` | none; a private version only | always, the owner |
| `GET /v1/admin/review?limit=&offset=` | `PartList` | reviewer or admin |
| `POST /v1/admin/parts/{publisher}/{name}/{version}/review` | `ReviewRequest` (promote or reject, a reason) | reviewer or admin |
| `POST /v1/admin/parts/{publisher}/{name}/moderation` | `ModerationRequest` (hide, withdraw, remove, restore; a reason) | admin |
| `POST /v1/admin/projects/{publisher}/{project}/moderation` | `ModerationRequest` | admin |
| `GET /v1/entries/{publisher}/{name}/{version}/manifest` | none, the version's manifest (canonical bytes, countersigned once it passed the gate); revalidated, `private, no-store` for a private one | when signed in: anyone for a public or link version, the owner for a private one (404 to others) |

A publisher name is a slug (2–39 lower-case letters and digits, words joined by single `-`), chosen once. Which names are reserved or impersonate someone is the server's data. Each machine registers its own key with `POST /v1/publisher`; the name in a later request must be the account's. A revoked key is no longer in the account's `Publisher.keys`: the server refuses an upload signed with it, and registering it again, with 403 `publisher.key_revoked`, and the app makes a new key. Versions it signed before the revocation stay published: their signatures were good when they were made, and the registry's countersignature vouches for them. Plans are data, not a word set: the server's plans file defines each `Plan` (a slug `id`, a `name` for people and its `PlanLimits`: private parts and projects, `link`, storage, revision size, gate submissions per day), and ids and names change with pricing. The account reply carries its own `Plan` and its `Usage`; a client shows the name and reads the limits, never the id. A private allowance of `null` is no limit, and the field is required, so a missing one never reads as no limit.

Visibility is `public`, `private` or `link`; trust (public versions that passed the gate) `community` or `reviewed`, which is also the review word a shard and a search row carry; moderation `hidden`, `withdrawn` or `removed`. Removed content answers 410 `content.removed` on every route that would serve it, with the error body as its tombstone; its bytes are gone.

### AI credit and search with AI (since 1.4)

| Route | Body, reply | Sign-in |
| --- | --- | --- |
| `GET /v1/account/ai` | none, `AccountAi`: the balance, what is free of it, this month's spending, the latest requests (time, model, tokens, cost; never what was asked or answered), the latest credits, the list prices to show and whether search with AI is on; never kept | always |
| `POST /v1/search/ai` | `SearchAiRequest` (a part described in one line), `SearchAiReply`: the query to run as an ordinary search, how it reads, whether it fell back to the text as typed, whether it came from the cache, what it cost and the balance after; never kept | always |
| `POST /v1/search/nl` | `SearchNlRequest` (text, optional limit/category, `include_snippets`), `SearchNlReply<H>`: ranked catalog hits with structured query, chips, intent, per-hit reasons/snippets, billing and timing (4 MiB reply bound; never kept; since 1.7) | always |

AI is prepaid: money is whole nano-euros (`_neur`, 10⁻⁹ EUR), and a request needs free credit or is refused with 402 `ai.no_credit`. The server works out what a request costs; a client shows the amounts it is given and never computes a price. `POST /v1/search/ai` charges nothing when the text is a query already or a plain search finds enough (`needed: false`), and nothing for a text asked before (`cached: true`). Purposes and credit kinds are open words, shown as they are. The relay's own routes that reserve and settle credit are internal to the server and not part of this contract.

### Projects, Boards & Assemblies (1.12)

| Route | Body, reply | Sign-in | Caching |
| --- | --- | --- | --- |
| `GET /v1/projects?limit=&offset=&sort=` | `PublicProjectsReply` (public showcase projects, `sort` = `updated` or `remixes`) | never | revalidate |
| `POST /v1/projects` | `CreateProjectRequest`, `ProjectDetail` | always | never kept |
| `GET /v1/account/projects?limit=&offset=` | `ProjectList` | always | never kept |
| `GET /v1/projects/{pub}/{proj}` | `ProjectDetail` (`boards[]`, `latest_assembly?`, `members`, `docs`, `e2ee_enabled`, `ai_mode`, `open_notes`, `review_counts`) | when signed in | never kept |
| `PATCH /v1/projects/{pub}/{proj}` | `UpdateProjectRequest`, `ProjectDetail` | always | never kept |
| `DELETE /v1/projects/{pub}/{proj}` | none | always | never kept |
| `GET /v1/projects/{pub}/{proj}/bom?format=json\|csv&assembly_rev=` | `RolledUpBom` JSON or CSV | when signed in | never kept |
| `GET/POST/DELETE /v1/projects/{pub}/{proj}/members` | `ProjectMembersReply` / `InviteMemberRequest` → `MemberReply` | always | never kept |
| `GET /v1/projects/{pub}/{proj}/boards` | `BoardListReply` | when signed in | never kept |
| `PUT/DELETE /v1/projects/{pub}/{proj}/boards/{board}` | `UpsertBoardRequest` → `BoardReply` / 204 | always | never kept |
| `GET /v1/projects/{pub}/{proj}/boards/{board}/revisions?limit=&offset=` | `RevisionList` | when signed in | never kept |
| `POST /v1/projects/{pub}/{proj}/boards/{board}/revisions` | `ProjectUpload`, `OwnerRevision` | always | never kept |
| `GET /v1/projects/{pub}/{proj}/boards/{board}/files/{sha256}` | binary file bytes (`application/octet-stream`) | when signed in | immutable, private |
| `GET /v1/projects/{pub}/{proj}/boards/{board}/diff?from=&to=` | 4-way semantic & visual diff | when signed in | immutable, private |
| `GET/POST /v1/projects/{pub}/{proj}/boards/{board}/milestones` | `MilestoneList` / `MilestoneTag` | when signed in / always | never kept |
| `POST /v1/projects/{pub}/{proj}/boards/{board}/collab/join` | `CollabJoinRequest`, `CollabJoinReply` | always | never kept |
| `GET /v1/projects/{pub}/{proj}/boards/{board}/collab/ws` | WebSocket stream of `CollabOpEnvelope` and `CollabPresence` | always | never kept |
| `PUT/GET /v1/projects/{pub}/{proj}/boards/{board}/collab/assets/{sha256}` | CAS binary asset bytes (up to 64 MiB) | always | never kept / immutable, private |
| `PUT/GET /v1/projects/{pub}/{proj}/assemblies/blobs/{sha256}` | CAS assembly/mechanical blob bytes (up to 32 MiB) | always / when signed in | never kept / immutable, private |
| `POST/GET /v1/projects/{pub}/{proj}/assemblies` | `CreateAssemblyRequest` → `AssemblySnapshotReply` / `AssemblyListReply` | always / when signed in | never kept |
| `GET /v1/projects/{pub}/{proj}/assemblies/{rev}` | `AssemblySnapshotReply` (`rev` = positive integer or `"latest"`) | when signed in | never kept |
| `GET/POST /v1/projects/{pub}/{proj}/notes` (+ replies, status, delete) | Unified 2D board pins & 3D assembly pins (`ProjectNote`, `CreateNoteRequest`) | when signed in / always | never kept |
| `GET/POST /v1/projects/{pub}/{proj}/reviews` | Discipline sign-offs targeting `board + revision_sha` or `assembly_rev` (`ProjectReview`, `CreateReviewRequest`) | when signed in / always | never kept |
| `POST /v1/projects/{pub}/{proj}/visibility` | `VisibilityRequest`, replies 204 | always | never kept |
| `GET /v1/share/{pub}/{proj}` | `SharePage` (includes optional `fab_zip_bytes` and `fab_order_links` for public non-E2EE boards) | never | revalidate |
| `GET /v1/share/{pub}/{proj}/{model.glb,top.png,bottom.png,project.sparksmith,fab.zip}` | the file's bytes, of its own media type (`fab.zip` is `application/zip`, up to 16 MiB, public non-E2EE boards only) | never | revalidate |
| `GET /v1/fab-providers.json` | `FabProvidersManifest` (public 1-click PCB fab provider manifest; since 1.13) | never | `public, max-age=300` |

A revision is named by the SHA-256 of the file and names its parent; an upload whose parent is not the latest revision is refused with 409 `project.diverged`, and nothing is overwritten. The project takes the visibility, licence and download choice of its latest upload. The machine name is the owner's alone: it is only in `OwnerRevision`, which only the owner's routes send; `RevisionInfo`, which a share page carries, has no field for it.

Since 1.6 a project may be a remix: `ProjectUpload.remix_of` (`RemixOf`, a `ProjectRef` and a revision's SHA-256) names the project and revision it was made from. A server takes it with the project's first upload, only from an original that exists, has that revision and is public or the uploader's own, and refuses anything else with 400 `request.invalid`, in the same words whether the original is missing or private, so a private project is not revealed. It stays fixed: later uploads omit it or name the same. A share page names the original in `SharePage.remix_of` only while the original is public, and lists the project's own remixes in `remixes`: `total` counts the public and link ones, `public` names the public ones, newest first. A client of an older server reads no original and no remixes.

### 1-Click PCB fab ordering (since 1.13)

`GET /v1/fab-providers.json` serves `FabProvidersManifest` (`Auth::Public`, `Cache-Control: public, max-age=300`, 64 KiB bound) serialized directly from `fab_order::FabProvidersManifest::builtin_defaults()` (with optional server config override for live endpoint or referral code updates). Desktop and CLI ship `builtin_defaults()` compiled in so offline and private/NDA boards never need Hub, and validate any fetched manifest or dynamic fab callback/redirect URL through `fab_order::validate_provider_url` against each provider's strict HTTPS domain allowlist (`aisler.net`, `pcbway.com`, `oshpark.com`).

For **public, non-E2EE boards only**, `ProjectUpload` may attach an optional verified `fab_zip` (standard padded base64, up to `MAX_FAB_ZIP_BYTES` = 16 MiB), `public_fab_zip_sha256` (`ContentHash`, also carried on `RevisionInfo`), and `compatible_fab_providers` (unique `FabProviderId`s whose `RuleProfile::fabricator` rules passed locally, matched via `FabProviderConfig::fabricator_id`). Both `ProjectUpload::check()` and `RevisionInfo::check()` refuse fab ZIP / compatibility fields whenever `e2ee` is present (and `ProjectUpload::check()` refuses `fab_zip` / `public_fab_zip_sha256` on non-public visibility), ensuring zero private or encrypted bytes ever populate the public `GET /v1/share/{pub}/{proj}/fab.zip` slot. `SharePage` exposes optional `fab_zip_bytes`, `fab_order_links` (built via `fab_order::build_public_order_url`), and `compatible_fab_providers`, likewise refused on E2EE share pages by `SharePage::check()`.

### Reports and the account's data

| Route | Body, reply | Sign-in |
| --- | --- | --- |
| `POST /v1/reports` | `Notice` (what, why, the reporter's name and email, the good-faith statement), `ReportReceipt` | never |
| `POST /v1/reports/data` | `DataReport` (an entry version and what is wrong), `ReportReceipt` | always |
| `GET /v1/account/export` | `AccountExport` (the account, its part rows, its projects with their histories, its reports; since 1.3 also its publisher keys, its connected apps and the route targets of each part version's manifest and bundle) | always |

A wrong-data report names an entry version; an entry a registry serves from a library folder, not published by version, is reported as version `0.0.0`.

The client sends no conditional request and reads no caching header; the caching column says what a server may let be kept (`Caching::header`). Routes not in a caching column are never kept.

## Errors

Besides the catalog's and sign-in's codes, a server refuses with `request.invalid` (400), `auth.role` and `auth.stale` (403), `plan.visibility`, `quota.private` and `quota.storage` (403), `quota.revision` (413), `quota.gate` (429, until the next UTC midnight), `publisher.required` and `publisher.reserved` (403), `publisher.taken` and `publisher.fixed` (409), `signature.invalid` and `manifest.mismatch` (400), `entry.not_owner` (403), `entry.exists` and `entry.public` (409), `project.diverged` (409), `content.removed` (410), `shard.too_large` (507: the account's private shard would exceed its 64 MiB bound; since 1.2) `publisher.key_revoked` (403: a revoked key signed the upload, or is registered again; since 1.3), and since 1.4 `account.suspended` (403, the message says why), `ai.not_signed_in` (401, as `auth.required`), `ai.no_credit` (402), `ai.plan` (403: the plan does not include AI), `ai.off` (404: search with AI is switched off on this server) and `ai.unavailable` (502: the AI provider failed; nothing was charged), and since 1.7 `collab.plan` (403: plan does not include cooperative editing or room allowance reached), `collab.room_full` (409: concurrent editor limit reached), `collab.read_only` (403: viewer role cannot edit or upload assets), `collab.base_mismatch` (409: client base revision differs from the room's), `collab.not_found` (404: no room or CAS asset found) and `collab.asset_too_large` (413: binary asset exceeds size limit). Each message says in plain words what to do, over a quota what to delete.

## The entry manifest

`sparksmith_core::library::registry::Manifest` is one published version of an entry: its id (`publisher/name`), version (`major.minor.patch`), kind, title, summary, aliases, manufacturer and MPN, the bundle it names (root, record hashes in order, assets with media type, size and an optional own licence), the generator bundles its recipes need, the data's SPDX licence, and, set by the registry, its previews (`derived`) and trust (`review`). It is canonical JSON in the generator ABI's encoding (keys sorted, no whitespace, integers only, NFC, absent values left out), at most 320 KiB, and read strictly: `Manifest::decode` accepts only the bytes `Manifest::encode` writes, so a field added to it needs a new manifest `format`.

The publisher signs the core (the manifest without `derived`, `review` and `signatures`, `publisher_message`) with Ed25519; the registry countersigns the whole manifest but its own signature (`registry_message`). The digest, the manifest's identity, is the SHA-256 of the core, so it stays the same through review. `check_content` holds a manifest to its bundle. Category, style, package shape, typed fields and completeness are derived from the bundle into the registry's shards, not repeated in the manifest. A client fetches a version's manifest to check both signatures before it trusts the content.

## Compatibility

Within a major a new minor may add an optional field, query parameter, route, error code or review word, and raise a bound a reader accepts. A reader ignores what it does not know; an unknown code is read by its status, an unknown review word as not reviewed. Removing or renaming anything, another type or meaning, a newly required field, another hash, a smaller bound or a new value of a closed word set (role, visibility, trust, moderation, gate state, decision) need a new major, served beside the old one. A client refuses another `format`, naming it. Records inside a bundle and the entry manifest are read strictly in both directions, since a dropped field would change a content hash or break a signature.

A shard entry's `glb` is sent by the server; its meaning is not stated, and the client does not read it.

## Library ids

Every part published to one registry, public, link or private, is in one library: `library::registry_library(base_url)`, the first 16 bytes of the SHA-256 of `sparksmith registry library`, a line feed and the registry's host (`library::registry_host`: the base URL's authority, lower-case, without user information, the scheme's default port, a path or a trailing slash; `hub.sparksmith.io`). A submission's bundle carries it, and a server refuses another (400 `request.invalid`). The shard of the registry's published parts and every account's private shard (`GET /v1/account/shard`) list their versions under it, so a part keeps its library, and every copy placed from it its origin, when its visibility changes; a client checks a bundle against the shard that lists it. Folder libraries a registry also serves keep their own ids.

## Hashes

A shard is named by the SHA-256 of the bytes served, an asset by the SHA-256 of its decoded bytes (`data` is standard padded base64, and only the canonical text is accepted), a record by the SHA-256 of its canonical JSON: what `serde_json` writes for the core's `RevisionRecord` (compact, fields in declared order, `float_roundtrip`, without `preserve_order` or `arbitrary_precision`). A bundle is accepted only when it is the asked root and every record hashes to the content hash its shard lists for that revision. A manifest's digest is the SHA-256 of its canonical core; a project revision's the SHA-256 of the file.

## Example documents and the conformance test

`crates/hub-contract/vectors/` holds an index, a shard, a search reply, a bundle (with one asset), each account document, a rate-limit refusal, a countersigned manifest (the reply of its manifest route) and its submission, each publishing, project, review, org, AI privacy and report document, the removal tombstone, a private-allowance refusal, an empty account shard, a publisher key list, the AI credit and search-with-AI documents, a no-credit refusal and `cases.json` (the shard's, records' and assets' hashes, the manifest's digest and both keys, the request lines of every route and some that are none). The core writes them: `cargo test -p sparksmith-assist the_contract_vectors` holds them to it, and `SPARKSMITH_BLESS=1` rewrites them after a deliberate change. The contract's own tests read them without the core, as a server's would, and check the manifest's signatures from its JSON alone.

`conformance::run(transport, setup)` asks a server, through the caller's transport, what a v1 client depends on: the index and its shards, search pages and refusals, an unknown query parameter, bundles against their shard, the account and its refusals, sign-in codes and polls, the publishing routes' refusal without a sign-in, the account's parts, private shard, publisher keys and projects, the admin routes' refusal without a role, an unknown share page, and revocation. Each check passes, fails or is skipped for want of setup. The test registry passes every check (`the_fixture_registry_passes_the_contracts_conformance_test`).

## Taking it in a server

A server outside this repository adds it as a git dependency at a reviewed revision:

```toml
sparksmith-hub-contract = { git = "https://github.com/DAmesberger/sparksmith", rev = "<commit>" }
```

with `features = ["test-fixtures"]` under `[dev-dependencies]` for the vectors and the conformance test. Publishing it to crates.io is a later choice.
