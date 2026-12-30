//! The committed example documents read and write as the contract says,
//! and hostile input is refused within its bounds. No core type is used:
//! these are the checks a server that links no core runs too.
use crate::account::{
    self, DevicePoll, decode_account, decode_code, decode_code_request, decode_token_request,
    read_bearer,
};
use crate::conformance::compact;
use crate::documents::{
    Index, Review, ShardInfo, decode_bundle, decode_index, decode_search, decode_shard,
};
use crate::hash::{base64_decode, base64_encode, bytes_hash};
use crate::ids::{ContentHash, LibraryId};
use crate::limits::{MAX_CLIENT_NAME, MAX_INDEX_BYTES, MAX_SHARD_BYTES, MAX_SHARDS};
use crate::route::{Refused, Route, percent_decode, percent_encode};
use crate::status::{ErrorBody, retry_after};
use crate::version::{FORMAT, MAJOR, PREFIX};
use crate::{Error, vectors};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

type Fallible = Result<(), Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Asset {
    hash: ContentHash,
    data: String,
}

#[derive(Deserialize)]
struct Bundle {
    records: Vec<Box<RawValue>>,
    assets: Vec<Asset>,
}

#[test]
fn the_catalog_vectors_read_and_hash_as_committed() -> Fallible {
    let cases = vectors::cases()?;
    let index = decode_index(vectors::INDEX)?;
    assert_eq!(
        serde_json::to_vec(&index)?,
        vectors::INDEX,
        "a writer's bytes"
    );
    assert_eq!(bytes_hash(vectors::SHARD), cases.shard);
    assert_eq!(index.shards.first().map(|s| s.sha256), Some(cases.shard));
    let shard = decode_shard::<Value>(vectors::SHARD, cases.shard)?;
    assert_eq!(
        index.shards[0].entries,
        shard.catalog["entries"].as_array().map_or(0, Vec::len)
    );
    let search = decode_search::<Value>(vectors::SEARCH)?;
    assert!(!search.results.is_empty() && search.total >= search.results.len());
    let bundle: Bundle = decode_bundle(vectors::BUNDLE)?;
    let records: Vec<ContentHash> = bundle
        .records
        .iter()
        .map(|r| bytes_hash(compact(r.get()).as_bytes()))
        .collect();
    assert_eq!(records, cases.records);
    assert!(!bundle.assets.is_empty(), "the vectors carry an asset");
    for (asset, hash) in bundle.assets.iter().zip(&cases.assets) {
        assert_eq!(asset.hash, *hash);
        let data = base64_decode(&asset.data).ok_or("not base64")?;
        assert_eq!(bytes_hash(&data), *hash);
    }
    Ok(())
}

#[test]
fn the_account_vectors_read_and_write_as_committed() -> Fallible {
    let request = decode_code_request(vectors::CODE_REQUEST)?;
    assert_eq!(serde_json::to_vec(&request)?, vectors::CODE_REQUEST);
    let code = decode_code(vectors::CODE)?;
    assert_eq!(serde_json::to_vec(&code)?, vectors::CODE);
    assert!(!format!("{code:?}").contains(code.device_code.expose()));
    let poll = decode_token_request(vectors::TOKEN_REQUEST)?;
    assert_eq!(poll.device_code, code.device_code);
    let DevicePoll::Approved(token) = DevicePoll::read(200, vectors::TOKEN)? else {
        return Err("not approved".into());
    };
    assert_eq!(serde_json::to_vec(&token)?, vectors::TOKEN);
    let account = decode_account(vectors::ACCOUNT)?;
    assert_eq!(serde_json::to_vec(&account)?, vectors::ACCOUNT);
    let limited = ErrorBody::read(vectors::RATE_LIMITED);
    assert_eq!(limited.retry_after, Some(300));
    assert_eq!(limited.bytes(), vectors::RATE_LIMITED);
    Ok(())
}

#[test]
fn routes_are_one_spelling_each() -> Fallible {
    let cases = vectors::cases()?;
    for (method, target) in &cases.routes {
        let route = Route::parse(method, target).map_err(|e| format!("{target}: {e:?}"))?;
        assert_eq!(route.method().as_str(), method);
        assert_eq!(&route.target(), target);
        assert!(target.starts_with(&format!("{PREFIX}/")));
    }
    for (method, target) in &cases.refused {
        assert!(Route::parse(method, target).is_err(), "{method} {target}");
    }
    assert_eq!(PREFIX, format!("/v{MAJOR}"));
    let long = format!("/v1/search?q=a&pad={}", "x".repeat(8000));
    assert_eq!(Route::parse("GET", &long), Err(Refused::NotFound));
    // Unknown parameters are ignored; the last of a repeated one counts.
    let Ok(Route::Search(query)) = Route::parse("GET", "/v1/search?q=a&new=1&q=b+c%21") else {
        return Err("not a search".into());
    };
    assert_eq!(
        (query.text.as_str(), query.limit, query.offset),
        ("b c!", 50, 0)
    );
    Ok(())
}

#[test]
fn percent_encoding_round_trips_and_refuses_noise() {
    for text in ["", "EX-R0603 kind:part", "10 kΩ ±1%", "a&b=c+d"] {
        assert_eq!(percent_decode(&percent_encode(text)).as_deref(), Some(text));
    }
    for noise in ["%4", "%zz", "%ff", "%"] {
        assert_eq!(percent_decode(noise), None, "{noise}");
    }
}

fn index_with(shards: usize, format: u32) -> Result<Vec<u8>, serde_json::Error> {
    let info = ShardInfo {
        library: LibraryId(1),
        name: "x".into(),
        sha256: ContentHash::default(),
        entries: 0,
    };
    serde_json::to_vec(&Index {
        format,
        snapshot: "s".into(),
        shards: vec![info; shards],
    })
}

#[test]
fn hostile_catalog_documents_are_refused_within_their_bounds() -> Fallible {
    let oversized = vec![b' '; usize::try_from(MAX_INDEX_BYTES)? + 1];
    assert!(matches!(decode_index(&oversized), Err(Error::TooLarge(_))));
    assert!(matches!(decode_index(&index_with(1, 2)?), Err(Error::Invalid(m)) if m.contains('2')));
    assert!(matches!(
        decode_index(&index_with(MAX_SHARDS + 1, FORMAT)?),
        Err(Error::TooLarge(_))
    ));
    assert!(decode_index(&index_with(MAX_SHARDS, FORMAT)?).is_ok());
    // Unknown fields are ignored; missing and mistyped ones refused.
    assert!(decode_index(br#"{"format":1,"snapshot":"s","shards":[],"new":{}}"#).is_ok());
    assert!(matches!(
        decode_index(br#"{"format":1,"shards":[]}"#),
        Err(Error::Unreadable(_))
    ));
    let upper = format!(
        r#"{{"format":1,"snapshot":"s","shards":[{{"library":"{}","name":"x","sha256":"{}","entries":0}}]}}"#,
        "0".repeat(32),
        "A".repeat(64)
    );
    assert!(matches!(
        decode_index(upper.as_bytes()),
        Err(Error::Unreadable(_))
    ));
    let shard = br#"{"format":1,"catalog":{}}"#;
    let refused = decode_shard::<Value>(shard, ContentHash::default());
    assert!(matches!(refused, Err(Error::Invalid(m)) if m.contains("does not match its hash")));
    let shard = decode_shard::<Value>(shard, bytes_hash(shard))?;
    assert!(shard.entries.is_empty());
    let other = br#"{"format":7,"catalog":{}}"#;
    assert!(matches!(
        decode_shard::<Value>(other, bytes_hash(other)),
        Err(Error::Invalid(_))
    ));
    let huge = vec![b' '; usize::try_from(MAX_SHARD_BYTES)? + 1];
    assert!(matches!(
        decode_shard::<Value>(&huge, bytes_hash(&huge)),
        Err(Error::TooLarge(_))
    ));
    // A search reply's fields a v1 client does not read never cost it.
    let reply = br#"{"format":1,"query":5,"offset":-1,"total":0,"results":[]}"#;
    assert!(decode_search::<Value>(reply).is_ok());
    assert!(decode_search::<Value>(br#"{"format":1,"results":[]}"#).is_err());
    // Another format is refused, naming it, as the other documents are.
    let other = br#"{"format":2,"total":0,"results":[]}"#;
    assert!(matches!(decode_search::<Value>(other), Err(Error::Invalid(m)) if m.contains('2')));
    assert!(decode_search::<Value>(br#"{"total":0,"results":[]}"#).is_err());
    assert!(matches!(
        decode_bundle::<Value>(br#"{"format":2,"bundle":{}}"#),
        Err(Error::Invalid(_))
    ));
    Ok(())
}

#[test]
fn hostile_account_documents_are_refused() -> Fallible {
    let long = serde_json::to_vec(&account::DeviceCodeRequest {
        client_name: "é".repeat(MAX_CLIENT_NAME + 1),
    })?;
    assert!(matches!(
        decode_code_request(&long),
        Err(Error::TooLarge(_))
    ));
    let fits = serde_json::to_vec(&account::DeviceCodeRequest {
        client_name: "é".repeat(MAX_CLIENT_NAME),
    })?;
    assert!(decode_code_request(&fits).is_ok());
    assert!(decode_account(br#"{"id":5,"providers":"email","email":"a@b"}"#).is_ok());
    assert!(decode_code(br#"{"device_code":"d","user_code":"u"}"#).is_err());
    let code = decode_code(
        br#"{"device_code":"d","user_code":"0123456789012345678901234567890123456789","verification_uri":"https://x","expires_in":1}"#,
    )?;
    assert_eq!(code.shown_code().chars().count(), 32);
    assert_eq!(code.interval, 0);
    assert_eq!(DevicePoll::read(400, b"not json")?, DevicePoll::Refused);
    assert_eq!(DevicePoll::read(429, b"")?, DevicePoll::SlowDown);
    assert_eq!(
        DevicePoll::read(400, br#"{"error":{"code":"device.pending"}}"#)?,
        DevicePoll::Pending
    );
    assert!(DevicePoll::read(200, b"{}").is_err());
    Ok(())
}

#[test]
fn refusals_headers_and_words_read_leniently() {
    assert_eq!(ErrorBody::read(b"<html>"), ErrorBody::default());
    assert_eq!(
        ErrorBody::read(br#"{"error":"x","retry_after":"soon"}"#),
        ErrorBody::default()
    );
    assert_eq!(retry_after(" 120 "), Some(120));
    assert_eq!(retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    assert_eq!(read_bearer("Bearer abc"), Some("abc"));
    assert_eq!(read_bearer("bearer  abc "), Some("abc"));
    assert_eq!(read_bearer("Basic abc"), None);
    assert_eq!(read_bearer("Bearer "), None);
    assert_eq!(Review::of("reviewed"), Review::Reviewed);
    assert_eq!(Review::of("in_review"), Review::InReview);
    assert_eq!(Review::of("approved by the moon"), Review::NotReviewed);
}

#[test]
fn base64_round_trips_and_rejects_noise() {
    for len in 0..10 {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 5) as u8).collect();
        let text = base64_encode(&bytes);
        assert_eq!(base64_decode(&text), Some(bytes));
    }
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_decode("Zm9=x"), None);
    assert_eq!(base64_decode("Zm9"), None);
    assert_eq!(base64_decode("Zm9="), None, "stray bits under padding");
}

/// A JSON document reads as `T` and writes back byte for byte.
fn round_trips<T: serde::de::DeserializeOwned + serde::Serialize>(bytes: &[u8]) -> Fallible {
    let value: T = serde_json::from_slice(bytes)?;
    assert_eq!(
        serde_json::to_vec(&value)?,
        bytes,
        "{}",
        String::from_utf8_lossy(bytes)
    );
    Ok(())
}

#[test]
fn the_publishing_vectors_read_and_write_as_committed() -> Fallible {
    use crate::legal::{AccountExport, DataReport, Notice, ReportReceipt};
    use crate::project::{ProjectList, ProjectUpload, RevisionList, SharePage};
    use crate::publish::{
        ModerationRequest, PartList, PublisherRequest, ReviewRequest, Submission, VisibilityRequest,
    };
    round_trips::<Submission<Box<RawValue>, Box<RawValue>>>(vectors::SUBMISSION)?;
    round_trips::<PublisherRequest>(vectors::PUBLISHER_REQUEST)?;
    // Handle-only `PublisherRequest` (omitting Ed25519 key for project sync / Hub Web)
    // and key-bearing `PublisherRequest` (Desktop part signing) both round-trip cleanly.
    let handle_only_bytes = br#"{"slug":"maker"}"#;
    round_trips::<PublisherRequest>(handle_only_bytes)?;
    let handle_only: PublisherRequest = serde_json::from_slice(handle_only_bytes)?;
    assert_eq!(handle_only.slug.as_str(), "maker");
    assert_eq!(handle_only.key, None);
    let with_key: PublisherRequest = serde_json::from_slice(vectors::PUBLISHER_REQUEST)?;
    assert_eq!(with_key.slug.as_str(), "maker");
    assert!(with_key.key.is_some());
    round_trips::<PartList>(vectors::PART_LIST)?;
    round_trips::<VisibilityRequest>(vectors::VISIBILITY_REQUEST)?;
    round_trips::<ReviewRequest>(vectors::REVIEW_REQUEST)?;
    round_trips::<ModerationRequest>(vectors::MODERATION_REQUEST)?;
    round_trips::<ProjectUpload>(vectors::PROJECT_UPLOAD)?;
    round_trips::<RevisionList>(vectors::REVISIONS)?;
    round_trips::<ProjectList>(vectors::PROJECTS)?;
    round_trips::<SharePage>(vectors::SHARE)?;
    round_trips::<Notice>(vectors::NOTICE)?;
    round_trips::<DataReport>(vectors::DATA_REPORT)?;
    round_trips::<ReportReceipt>(vectors::RECEIPT)?;
    round_trips::<AccountExport>(vectors::EXPORT)?;
    round_trips::<crate::publish::PublisherKeys>(vectors::PUBLISHER_KEYS)?;
    round_trips::<crate::ai::AccountAi>(vectors::ACCOUNT_AI)?;
    round_trips::<crate::ai::SearchAiRequest>(vectors::SEARCH_AI_REQUEST)?;
    round_trips::<crate::ai::SearchAiReply>(vectors::SEARCH_AI)?;
    round_trips::<crate::project::PublicProjectsReply>(vectors::PUBLIC_PROJECTS)?;
    round_trips::<crate::ai::SearchNlRequest>(vectors::SEARCH_NL_REQUEST)?;
    round_trips::<crate::ai::SearchNlReply<Box<RawValue>>>(vectors::SEARCH_NL)?;
    round_trips::<crate::collab::CollabJoinRequest>(vectors::COLLAB_JOIN_REQUEST)?;
    round_trips::<crate::collab::CollabJoinReply>(vectors::COLLAB_JOIN)?;
    round_trips::<crate::collab::CollabOpEnvelope>(vectors::COLLAB_OP)?;
    round_trips::<crate::collab::CollabPresence>(vectors::COLLAB_PRESENCE)?;
    let no_credit = ErrorBody::read(vectors::NO_CREDIT);
    assert_eq!(no_credit.error.code, crate::status::codes::AI_NO_CREDIT);
    assert_eq!(no_credit.bytes(), vectors::NO_CREDIT);
    let upload: ProjectUpload = serde_json::from_slice(vectors::PROJECT_UPLOAD)?;
    assert!(!upload.decode()?.file.is_empty());
    let account = decode_account(vectors::ACCOUNT)?;
    assert!(account.publisher.is_some() && account.plan.is_some());
    // The tombstone and the allowance refusal are error bodies.
    let removed = ErrorBody::read(vectors::REMOVED);
    assert_eq!(removed.error.code, crate::status::codes::CONTENT_REMOVED);
    assert_eq!(removed.bytes(), vectors::REMOVED);
    let private = ErrorBody::read(vectors::PRIVATE_ALLOWANCE);
    assert_eq!(private.error.code, crate::status::codes::QUOTA_PRIVATE);
    // The submission's manifest is the countersigned one's core.
    let submission: Submission<Value, Value> = serde_json::from_slice(vectors::SUBMISSION)?;
    assert!(submission.manifest.get("review").is_none());
    assert_eq!(
        submission.manifest["signatures"]["publisher"],
        serde_json::from_slice::<Value>(vectors::MANIFEST)?["signatures"]["publisher"]
    );
    Ok(())
}

#[test]
fn the_manifest_vector_is_canonical_and_its_signatures_verify() -> Fallible {
    use crate::sign::{Ed25519Signature, verify};
    // For a manifest (integers only) `serde_json`'s compact output of a
    // `Value` is the canonical encoding, keys sorted: a server that links
    // no core can check the signatures too.
    let cases = vectors::cases()?;
    let manifest: Value = serde_json::from_slice(vectors::MANIFEST)?;
    assert_eq!(serde_json::to_vec(&manifest)?, vectors::MANIFEST);
    let signature = |who: &str| -> Result<Ed25519Signature, Box<dyn std::error::Error>> {
        let text = manifest["signatures"][who]["sig"]
            .as_str()
            .ok_or("no sig")?;
        Ok(Ed25519Signature::parse(text).ok_or("not a signature")?)
    };
    let mut core = manifest.clone();
    let mut unsigned = manifest.clone();
    if let (Some(core), Some(signatures)) =
        (core.as_object_mut(), unsigned["signatures"].as_object_mut())
    {
        for key in ["derived", "review", "signatures"] {
            core.remove(key);
        }
        signatures.remove("registry");
    }
    let core = serde_json::to_vec(&core)?;
    assert_eq!(
        bytes_hash(&core),
        cases.manifest,
        "the digest is the core's"
    );
    assert!(verify(
        &cases.publisher_key,
        &core,
        &signature("publisher")?
    ));
    let whole = serde_json::to_vec(&unsigned)?;
    assert!(verify(&cases.registry_key, &whole, &signature("registry")?));
    // Not the other way round, and not over other bytes.
    assert!(!verify(
        &cases.registry_key,
        &core,
        &signature("publisher")?
    ));
    assert!(!verify(
        &cases.publisher_key,
        &whole,
        &signature("publisher")?
    ));
    Ok(())
}

#[test]
fn publishing_words_are_strict() -> Fallible {
    use crate::account::PlanLimits;
    use crate::project::Bom;
    use crate::publish::{EntryId, EntryVersion, PublisherSlug, Spdx, Text};
    for good in ["ti", "maker", "a-b-1"] {
        assert!(PublisherSlug::parse(good).is_some(), "{good}");
    }
    let long = "x".repeat(40);
    for bad in ["t", "Maker", "a--b", "-a", "a-", "a_b", "é", long.as_str()] {
        assert!(PublisherSlug::parse(bad).is_none(), "{bad}");
    }
    assert!(EntryId::parse("maker/1n4148").is_some());
    assert!(EntryId::parse("maker/a/b").is_none());
    assert_eq!(
        EntryVersion::parse("10.0.3").map(|v| v.to_string()),
        Some("10.0.3".into())
    );
    for bad in [
        "1.0",
        "1.0.0.0",
        "01.0.0",
        "1.+0.0",
        "1..0",
        "v1.0.0",
        "4294967296.0.0",
    ] {
        assert!(EntryVersion::parse(bad).is_none(), "{bad}");
    }
    assert!(Spdx::parse("MIT OR Apache-2.0").is_some());
    assert!(Spdx::parse("MIT; rm").is_none());
    assert!(Spdx::parse(" ").is_none());
    assert!(Text::<3>::new("abc").is_some() && Text::<3>::new("abcd").is_none());
    assert!(serde_json::from_str::<Text<3>>("\"äöüß\"").is_err());
    // A plan's private allowance is never read as "no limit" when missing.
    let full = r#"{"private_parts":25,"private_projects":null,"link":false,"storage_bytes":1,"revision_bytes":1,"gate_per_day":20}"#;
    let limits: PlanLimits = serde_json::from_str(full)?;
    assert_eq!(
        (limits.private_parts, limits.private_projects),
        (Some(25), None)
    );
    let missing = full.replace("\"private_parts\":25,", "");
    assert!(serde_json::from_str::<PlanLimits>(&missing).is_err());
    // Closed word sets refuse words they do not hold.
    assert!(serde_json::from_str::<crate::publish::Visibility>("\"unlisted\"").is_err());
    let bom: Bom = serde_json::from_str(r#"{"format":2,"lines":[]}"#)?;
    assert!(matches!(bom.check(), Err(Error::Invalid(_))));
    Ok(())
}

#[test]
fn a_project_upload_is_refused_over_its_bounds() -> Fallible {
    use crate::project::ProjectUpload;
    let mut upload: ProjectUpload = serde_json::from_slice(vectors::PROJECT_UPLOAD)?;
    upload.previews.top = "not base64!".into();
    assert!(matches!(upload.decode(), Err(Error::Invalid(_))));
    upload.previews.top = "A".repeat(crate::limits::MAX_RENDER_BYTES.div_ceil(3) * 4 + 4);
    assert!(matches!(upload.decode(), Err(Error::TooLarge(_))));
    Ok(())
}

#[test]
fn routes_say_who_may_ask_and_what_may_be_kept() -> Fallible {
    use crate::account::Role;
    use crate::route::{Auth, Caching, Method};
    let cases = vectors::cases()?;
    let open = [Route::Notice, Route::DeviceCode, Route::DeviceToken];
    for (method, target) in &cases.routes {
        let route = Route::parse(method, target).map_err(|e| format!("{target}: {e:?}"))?;
        // Every write carries a sign-in except legal notice, device sign-in,
        // and anonymous guest OPAQUE Share PIN auth (`snapshot-v1`); nothing
        // an account owns is kept by a shared cache.
        let is_public_write = open.contains(&route)
            || matches!(
                route,
                Route::SnapshotPinStart(_) | Route::SnapshotPinFinish(_)
            );
        if route.method() != Method::Get && !is_public_write {
            assert_eq!(route.auth(), Auth::Required, "{target}");
        }
        if route.auth() == Auth::Required {
            assert!(
                matches!(route.caching(), Caching::Never | Caching::ImmutablePrivate),
                "{target}"
            );
        }
        assert!(route.max_request() == 0 || route.method() != Method::Get);
    }
    // The manifest vector is the reply of its manifest route.
    let manifest = Route::parse("GET", "/v1/entries/maker/ex-r0603/1.0.0/manifest")
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(manifest.auth(), Auth::WhenSignedIn);
    let entry: Value = crate::decode_reply(&manifest, vectors::MANIFEST)?;
    assert_eq!(
        (entry["id"].as_str(), entry["version"].as_str()),
        (Some("maker/ex-r0603"), Some("1.0.0"))
    );
    // The account's private shard is a shard, kept by no cache; an account
    // without private versions gets an empty one.
    let mine = Route::parse("GET", "/v1/account/shard").map_err(|e| format!("{e:?}"))?;
    assert_eq!(mine, Route::AccountShard);
    assert_eq!(
        (mine.auth(), mine.caching()),
        (Auth::Required, Caching::Never)
    );
    assert_eq!(mine.caching().header(), "no-store");
    let shard: crate::documents::Shard<Value> = crate::decode_reply(&mine, vectors::ACCOUNT_SHARD)?;
    assert_eq!(shard.format, crate::version::FORMAT);
    assert_eq!(shard.catalog["entries"].as_array().map(Vec::len), Some(0));
    let moderation = Route::parse("POST", "/v1/admin/parts/maker/ex-r0603/moderation");
    assert_eq!(moderation.map(|r| r.role()), Ok(Some(Role::Admin)));
    assert_eq!(
        Route::parse("GET", "/v1/account/parts?limit=x"),
        Err(Refused::Invalid("limit is not a number".into()))
    );
    Ok(())
}

/// The published parts' library is the server's deployed one, derived from
/// the host alone: the same for every spelling of one registry's URL.
#[test]
fn a_registry_library_is_its_host() {
    use crate::library::{registry_host, registry_library};
    let ids = |url: &str| registry_library(url).map(|id| id.to_string());
    assert_eq!(
        ids("https://hub.sparksmith.io").as_deref(),
        Some("5186629b9c78f555e321b43a27e0b3aa")
    );
    for same in [
        "https://Hub.Sparksmith.io/",
        "https://hub.sparksmith.io:443",
        "http://hub.sparksmith.io",
        "https://hub.sparksmith.io/v1?x#y",
    ] {
        assert_eq!(
            registry_host(same).as_deref(),
            Some("hub.sparksmith.io"),
            "{same}"
        );
    }
    assert_eq!(
        ids("http://localhost:8787").as_deref(),
        Some("891a66a0ac6a32cdc5d8ae27cbac2b11")
    );
    assert_ne!(
        ids("https://hub.sparksmith.io:8443"),
        ids("https://hub.sparksmith.io")
    );
    assert_eq!(
        registry_host("http://[::1]:8787").as_deref(),
        Some("[::1]:8787")
    );
    for refused in [
        "ftp://parts.example",
        "https://",
        "https://:443",
        "https://me@parts.example",
        "parts.example",
    ] {
        assert_eq!(registry_library(refused), None, "{refused}");
    }
}

#[test]
fn contract_1_7_additions_are_additive_and_validated() -> Fallible {
    use crate::account::PlanLimits;
    use crate::ai::{AiSearchInfo, decode_search_nl};
    use crate::collab::{CollabJoinReply, CollabRole, IdLease};
    use crate::documents::ShardEntry;
    use crate::limits::{
        MAX_ACCOUNT_BYTES, MAX_COLLAB_ASSET_BYTES, MAX_LIST_BYTES, MAX_SEARCH_BYTES,
    };
    use crate::project::{ProjectSort, PublicProjectsQuery, ShareFile};
    use crate::route::{Auth, Caching, Method};
    use crate::status::codes;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));

    // Current PlanLimits, AiSearchInfo, and ShardEntry round-trip cleanly.
    let current_limits = PlanLimits {
        private_parts: Some(25),
        private_projects: Some(1),
        link: false,
        storage_bytes: 1,
        revision_bytes: 1,
        gate_per_day: 20,
        collab_rooms: 2,
        collab_editors: 4,
        collab_guest_links: 2,
        nl_search_per_month: 50,
    };
    let limits_back: PlanLimits = serde_json::from_slice(&serde_json::to_vec(&current_limits)?)?;
    assert_eq!(limits_back, current_limits);

    fn assert_copy<T: Copy>() {}
    assert_copy::<AiSearchInfo>();
    let current_ai_search = AiSearchInfo {
        few_results: 3,
        semantic: true,
        included_per_month: Some(100),
        included_remaining: Some(85),
    };
    let ai_search_back: AiSearchInfo =
        serde_json::from_slice(&serde_json::to_vec(&current_ai_search)?)?;
    assert_eq!(ai_search_back, current_ai_search);

    let rich_entry = ShardEntry {
        lineage: crate::ids::SourceLineageId::parse("0000000000000000000000000000a008")
            .ok_or("lineage")?,
        id: "maker/ex-r0603".into(),
        review: "reviewed".into(),
        glb: None,
        category: Some("resistors".into()),
        aliases: vec!["10k".into(), "0603-10k".into()],
        canonical_slug: None,
        part_class: None,
        aml: Vec::new(),
        completeness: None,
        key_map: std::collections::BTreeMap::new(),
        reference_blocks: Vec::new(),
        advisory: None,
    };
    let rich_back: ShardEntry = serde_json::from_slice(&serde_json::to_vec(&rich_entry)?)?;
    assert_eq!(rich_back, rich_entry);

    // PublicProjects query parsing & canonical target.
    let default_public = Route::parse("GET", "/v1/projects").map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        default_public,
        Route::PublicProjects(PublicProjectsQuery::default())
    );
    assert_eq!(default_public.auth(), Auth::Public);
    assert_eq!(default_public.caching(), Caching::Revalidate);
    assert_eq!(default_public.max_reply(), MAX_LIST_BYTES);
    assert_eq!(
        default_public.target(),
        "/v1/projects?limit=50&offset=0&sort=updated"
    );
    let Ok(Route::PublicProjects(remixed)) = Route::parse(
        "GET",
        "/v1/projects?limit=12&offset=24&sort=remixes&extra=1",
    ) else {
        return Err("expected PublicProjects".into());
    };
    assert_eq!(
        (remixed.page.limit, remixed.page.offset, remixed.sort),
        (12, 24, ProjectSort::Remixes)
    );
    assert!(matches!(
        Route::parse("GET", "/v1/projects?sort=unknown"),
        Err(Refused::Invalid(_))
    ));

    // SearchNl route bounds & format check.
    let nl = Route::parse("POST", "/v1/search/nl").map_err(|e| format!("{e:?}"))?;
    assert_eq!(nl, Route::SearchNl);
    assert_eq!(
        (nl.method(), nl.auth(), nl.caching()),
        (Method::Post, Auth::Required, Caching::Never)
    );
    assert_eq!(
        (nl.max_request(), nl.max_reply()),
        (MAX_ACCOUNT_BYTES, MAX_SEARCH_BYTES)
    );
    assert!(matches!(
        decode_search_nl::<Value>(br#"{"format":2,"query":"q","total":0,"results":[]}"#),
        Err(Error::Invalid(m)) if m.contains('2')
    ));

    // Collab routes, roles, leases, token redaction and error codes.
    assert!(
        CollabRole::Owner.can_edit()
            && CollabRole::Editor.can_edit()
            && !CollabRole::Viewer.can_edit()
    );
    let lease = IdLease {
        start: 100,
        end: 250,
    };
    assert_eq!(lease.len(), 150);
    assert!(!lease.is_empty());
    assert!(IdLease { start: 10, end: 10 }.is_empty());
    let join: CollabJoinReply = serde_json::from_slice(vectors::COLLAB_JOIN)?;
    assert!(!format!("{join:?}").contains("ws-secret-token"));

    let hash = "24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93";
    let asset_path = format!("/v1/projects/maker/blinky/boards/main/collab/assets/{hash}");
    let put = Route::parse("PUT", &asset_path).map_err(|e| format!("{e:?}"))?;
    let get = Route::parse("GET", &asset_path).map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        (put.method(), put.auth(), put.caching()),
        (Method::Put, Auth::Required, Caching::Never)
    );
    assert_eq!(
        (put.max_request(), put.max_reply()),
        (MAX_COLLAB_ASSET_BYTES, MAX_ACCOUNT_BYTES)
    );
    assert_eq!(
        (get.method(), get.auth(), get.caching()),
        (Method::Get, Auth::Required, Caching::ImmutablePrivate)
    );
    assert_eq!(
        (get.max_request(), get.max_reply()),
        (0, MAX_COLLAB_ASSET_BYTES)
    );
    assert_eq!(get.reply_media_type(), ShareFile::Project.media_type());
    assert_eq!(
        [
            codes::COLLAB_PLAN,
            codes::COLLAB_ROOM_FULL,
            codes::COLLAB_READ_ONLY,
            codes::COLLAB_BASE_MISMATCH,
            codes::COLLAB_NOT_FOUND,
            codes::COLLAB_ASSET_TOO_LARGE,
        ],
        [
            "collab.plan",
            "collab.room_full",
            "collab.read_only",
            "collab.base_mismatch",
            "collab.not_found",
            "collab.asset_too_large",
        ]
    );
    Ok(())
}

#[test]
fn contract_1_8_phase_b_c_and_ai_privacy_wire_exact() -> Fallible {
    use crate::ai::{
        AccountAiPreferences, AiPrivacyMode, ProjectAiPreferences, UpdateProjectAiPreferences,
    };
    use crate::ids::BoardSlug;
    use crate::limits::{
        MAX_ACCOUNT_BYTES, MAX_BOM_BYTES, MAX_DOC_ASSET_BYTES, MAX_LIST_BYTES,
        MAX_RESEARCH_DOC_BYTES,
    };
    use crate::org::{OrgDetailReply, OrgSlug};
    use crate::project::{BomFormat, ProjectBomQuery, ProjectDetail, ProjectRef, RolledUpBom};
    use crate::publish::{EntryName, PublisherSlug};
    use crate::review::{
        CreateNoteRequest, CreateReviewRequest, DocSlug, NoteStatus, NoteStatusFilter, NoteView,
        ProjectNote, ProjectReview, ProjectReviewsQuery, ResearchDoc, ReviewDecision,
        ReviewDiscipline, WorkspaceRole, WorkspaceSummary,
    };
    use crate::route::{Auth, CSV_MEDIA_TYPE, Caching, MEDIA_TYPE, Method};

    // Role hierarchy: Viewer < Reviewer < Editor < Admin < Owner
    assert!(WorkspaceRole::Viewer < WorkspaceRole::Reviewer);
    assert!(WorkspaceRole::Reviewer < WorkspaceRole::Editor);
    assert!(WorkspaceRole::Editor < WorkspaceRole::Admin);
    assert!(WorkspaceRole::Admin < WorkspaceRole::Owner);
    assert!(!WorkspaceRole::Viewer.can_review());
    assert!(WorkspaceRole::Reviewer.can_review());
    assert!(!WorkspaceRole::Reviewer.can_edit());
    assert!(!WorkspaceRole::Reviewer.is_paid_seat());
    assert!(WorkspaceRole::Editor.can_edit());
    assert!(WorkspaceRole::Editor.is_paid_seat());
    assert!(WorkspaceRole::Admin.can_admin());

    // Exact enum wire encodings
    assert_eq!(serde_json::to_string(&NoteView::ThreeD)?, "\"3d\"");
    assert_eq!(serde_json::to_string(&NoteView::Assembly)?, "\"assembly\"");
    assert_eq!(
        serde_json::to_string(&ReviewDecision::ChangesRequested)?,
        "\"changes_requested\""
    );
    assert_eq!(
        serde_json::to_string(&ReviewDiscipline::Firmware)?,
        "\"firmware\""
    );
    assert_eq!(
        serde_json::to_string(&AiPrivacyMode::EuSovereign)?,
        "\"eu-sovereign\""
    );
    assert_eq!(
        serde_json::to_string(&AiPrivacyMode::EuHybrid)?,
        "\"eu-hybrid\""
    );
    assert_eq!(
        serde_json::to_string(&AiPrivacyMode::Frontier)?,
        "\"frontier\""
    );

    // UpdateProjectAiPreferences accepts "inherit", null, and all three modes.
    let inherit_word: UpdateProjectAiPreferences =
        serde_json::from_str(r#"{"ai_mode":"inherit"}"#)?;
    assert_eq!(inherit_word.ai_mode, None);
    let inherit_null: UpdateProjectAiPreferences = serde_json::from_str(r#"{"ai_mode":null}"#)?;
    assert_eq!(inherit_null.ai_mode, None);
    assert_eq!(serde_json::to_string(&inherit_null)?, r#"{"ai_mode":null}"#);
    let locked: UpdateProjectAiPreferences = serde_json::from_str(r#"{"ai_mode":"eu-sovereign"}"#)?;
    assert_eq!(locked.ai_mode, Some(AiPrivacyMode::EuSovereign));

    // Committed wire vectors round-trip cleanly.
    let ws: WorkspaceSummary = serde_json::from_slice(vectors::WORKSPACE_SUMMARY)?;
    assert_eq!(serde_json::to_vec(&ws)?, vectors::WORKSPACE_SUMMARY);
    let note: ProjectNote = serde_json::from_slice(vectors::PROJECT_NOTE)?;
    assert_eq!(serde_json::to_vec(&note)?, vectors::PROJECT_NOTE);
    assert_eq!(note.view, NoteView::Layout);
    assert_eq!(note.status, NoteStatus::Open);
    assert_eq!(note.resolved_at, None);
    let rev: ProjectReview = serde_json::from_slice(vectors::REVISION_REVIEW)?;
    assert_eq!(serde_json::to_vec(&rev)?, vectors::REVISION_REVIEW);
    let doc: ResearchDoc = serde_json::from_slice(vectors::RESEARCH_DOC)?;
    assert_eq!(serde_json::to_vec(&doc)?, vectors::RESEARCH_DOC);
    let org_detail: OrgDetailReply = serde_json::from_slice(vectors::ORG_DETAIL)?;
    assert_eq!(serde_json::to_vec(&org_detail)?, vectors::ORG_DETAIL);
    let proj_detail: ProjectDetail = serde_json::from_slice(vectors::PROJECT_DETAIL)?;
    assert_eq!(serde_json::to_vec(&proj_detail)?, vectors::PROJECT_DETAIL);
    let bom: RolledUpBom = serde_json::from_slice(vectors::ROLLED_UP_BOM)?;
    assert_eq!(serde_json::to_vec(&bom)?, vectors::ROLLED_UP_BOM);
    let acct_ai: AccountAiPreferences = serde_json::from_slice(vectors::ACCOUNT_AI_PREFS)?;
    assert_eq!(serde_json::to_vec(&acct_ai)?, vectors::ACCOUNT_AI_PREFS);
    let proj_ai: ProjectAiPreferences = serde_json::from_slice(vectors::PROJECT_AI_PREFS)?;
    assert_eq!(serde_json::to_vec(&proj_ai)?, vectors::PROJECT_AI_PREFS);
    assert!(proj_ai.locked_sovereign);

    // Spec JSON request shapes
    let note_req: CreateNoteRequest = serde_json::from_str(
        r#"{"view":"layout","x_nm":12500000,"y_nm":-4200000,"layer":"F.Cu","refdes":"U1","body":"Move C4 closer"}"#,
    )?;
    assert_eq!(note_req.x_nm, Some(12_500_000));
    assert_eq!(note_req.y_nm, Some(-4_200_000));
    let review_req: CreateReviewRequest = serde_json::from_str(
        r#"{"discipline":"ee","decision":"approved","summary":"Power tree verified."}"#,
    )?;
    assert_eq!(review_req.discipline, ReviewDiscipline::Ee);
    assert_eq!(review_req.decision, ReviewDecision::Approved);

    // All review, org, and AI preference routes parse and round-trip target().
    let pref = ProjectRef {
        publisher: PublisherSlug::parse("acme").ok_or("pub")?,
        project: EntryName::parse("flight-ctrl").ok_or("proj")?,
    };
    let hash =
        ContentHash::parse("24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93")
            .ok_or("hash")?;
    let slug = DocSlug::parse("power-tree").ok_or("doc slug")?;
    let org = OrgSlug::parse("acme-hw").ok_or("org slug")?;

    let routes = [
        Route::ProjectWorkspace(pref.clone()),
        Route::ProjectNotes(pref.clone(), None),
        Route::ProjectNotes(pref.clone(), Some(NoteStatusFilter::Open)),
        Route::CreateProjectNote(pref.clone()),
        Route::CreateNoteReply(pref.clone(), 42),
        Route::UpdateNoteStatus(pref.clone(), 42),
        Route::DeleteProjectNote(pref.clone(), 42),
        Route::ProjectReviews(pref.clone(), ProjectReviewsQuery::default()),
        Route::ProjectReviews(
            pref.clone(),
            ProjectReviewsQuery {
                board: Some(BoardSlug::main()),
                revision_sha: Some(hash),
                assembly_rev: None,
            },
        ),
        Route::CreateProjectReview(pref.clone()),
        Route::ProjectDocs(pref.clone()),
        Route::ProjectDoc(pref.clone(), slug.clone()),
        Route::UpsertProjectDoc(pref.clone(), slug.clone()),
        Route::DeleteProjectDoc(pref.clone(), slug.clone()),
        Route::UploadProjectDocAsset(pref.clone(), slug.clone()),
        Route::DownloadProjectDocAsset(pref.clone(), slug.clone(), 7),
        Route::Orgs,
        Route::CreateOrg,
        Route::OrgDetail(org.clone()),
        Route::DeleteOrg(org.clone()),
        Route::InviteOrgMember(org.clone()),
        Route::RemoveOrgMember(org.clone(), 9),
        Route::OrgPolicy(org.clone()),
        Route::UpdateOrgPolicy(org.clone()),
        Route::ProjectBom(pref.clone(), ProjectBomQuery::default()),
        Route::ProjectBom(
            pref.clone(),
            ProjectBomQuery {
                format: BomFormat::Csv,
                assembly_rev: Some(2),
            },
        ),
        Route::AccountAiPreferences,
        Route::UpdateAccountAiPreferences,
        Route::ProjectAiPreferences(pref.clone()),
        Route::UpdateProjectAiPreferences(pref.clone()),
    ];
    for route in &routes {
        let parsed = Route::parse(route.method().as_str(), &route.target())
            .map_err(|e| format!("{route:?}: {e:?}"))?;
        assert_eq!(&parsed, route);
        assert_eq!(route.caching(), Caching::Never);
        if route.method() != Method::Get {
            assert_eq!(route.auth(), Auth::Required);
        }
    }

    // Specific bounds & media types
    let upsert = Route::UpsertProjectDoc(pref.clone(), slug.clone());
    assert_eq!(upsert.max_request(), MAX_RESEARCH_DOC_BYTES);
    assert_eq!(upsert.max_reply(), MAX_LIST_BYTES);
    let upload_asset = Route::UploadProjectDocAsset(pref.clone(), slug.clone());
    assert_eq!(upload_asset.max_request(), MAX_DOC_ASSET_BYTES);
    assert_eq!(upload_asset.max_reply(), MAX_ACCOUNT_BYTES);
    let dl_asset = Route::DownloadProjectDocAsset(pref.clone(), slug, 7);
    assert_eq!(dl_asset.max_reply(), MAX_DOC_ASSET_BYTES);
    assert_eq!(dl_asset.reply_media_type(), "application/octet-stream");
    let bom_json = Route::ProjectBom(pref.clone(), ProjectBomQuery::default());
    assert_eq!(bom_json.max_reply(), MAX_BOM_BYTES);
    assert_eq!(bom_json.reply_media_type(), MEDIA_TYPE);
    let bom_csv = Route::ProjectBom(
        pref,
        ProjectBomQuery {
            format: BomFormat::Csv,
            assembly_rev: None,
        },
    );
    assert_eq!(
        bom_csv.target(),
        "/v1/projects/acme/flight-ctrl/bom?format=csv"
    );
    assert_eq!(bom_csv.reply_media_type(), CSV_MEDIA_TYPE);
    assert_eq!(bom_csv.method(), Method::Get);

    // Invalid query parameters and removed legacy Program routes are refused
    assert!(matches!(
        Route::parse("GET", "/v1/projects/acme/flight-ctrl/notes?status=bogus"),
        Err(Refused::Invalid(_))
    ));
    assert!(matches!(
        Route::parse("GET", "/v1/projects/acme/flight-ctrl/bom?format=xml"),
        Err(Refused::Invalid(_))
    ));
    assert_eq!(
        Route::parse("GET", "/v1/orgs/acme-hw/programs/drone-v2"),
        Err(Refused::NotFound)
    );
    assert_eq!(
        Route::parse("POST", "/v1/orgs/acme-hw/programs"),
        Err(Refused::NotFound)
    );
    Ok(())
}

#[test]
fn contract_1_9_e2ee_eco_canonical_parts_and_telemetry() -> Fallible {
    use crate::ai::{AccountAi, AiCategorySpend, AiRequest};
    use crate::collab::{CollabOpEnvelope, CollabPresence};
    use crate::documents::{AmlEntry, PartClass, PartCompleteness, ShardEntry};
    use crate::e2ee::{
        AccountE2eeKeys, E2EE_ENVELOPE_VERSION, E2eeBlobKind, E2eeCipher, E2eeEnvelope,
        ProjectE2eePolicy, RecipientKind, WrappedDekList, aad,
    };
    use crate::limits::{MAX_ACCOUNT_BYTES, MAX_LIST_BYTES, MAX_REPRO_BYTES};
    use crate::org::{OrgPolicy, OrgSummary};
    use crate::project::{
        EngineeringScorecard, MilestoneList, MilestoneStage, MilestoneTag, ProjectRef,
        ProjectUpload, RevisionEco, RevisionInfo,
    };
    use crate::publish::{EntryName, PartRow, PublisherSlug};
    use crate::route::{Auth, Caching, Method};
    use crate::sparkroute_repro::{
        AnonNet, AnonObstacle, AnonPad, AnonRouteRules, STUCK_ROUTE_REPRO_FORMAT_VERSION,
        StuckRouteReproducer, TurnMetrics,
    };
    use std::collections::BTreeMap;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));

    // 1. Committed 1.9 vectors round-trip byte-for-byte and pass check().
    round_trips::<E2eeEnvelope>(vectors::E2EE_ENVELOPE)?;
    round_trips::<WrappedDekList>(vectors::WRAPPED_DEK_LIST)?;
    round_trips::<ProjectE2eePolicy>(vectors::PROJECT_E2EE_POLICY)?;
    round_trips::<AccountE2eeKeys>(vectors::ACCOUNT_E2EE_KEYS)?;
    round_trips::<RevisionEco>(vectors::REVISION_ECO)?;
    round_trips::<MilestoneTag>(vectors::MILESTONE_TAG)?;
    round_trips::<StuckRouteReproducer>(vectors::STUCK_ROUTE_REPRODUCER)?;
    round_trips::<TurnMetrics>(vectors::TURN_METRICS)?;

    let env: E2eeEnvelope = serde_json::from_slice(vectors::E2EE_ENVELOPE)?;
    env.check()?;
    assert_eq!(env.version, E2EE_ENVELOPE_VERSION);
    assert_eq!(env.cipher, E2eeCipher::Aes256Gcm);
    assert_eq!(env.blob_kind, E2eeBlobKind::Project);

    let deks: WrappedDekList = serde_json::from_slice(vectors::WRAPPED_DEK_LIST)?;
    deks.check()?;
    assert_eq!(deks.deks[0].recipient_kind, RecipientKind::Account);

    let policy: ProjectE2eePolicy = serde_json::from_slice(vectors::PROJECT_E2EE_POLICY)?;
    policy.check()?;
    assert!(policy.enabled && !policy.allow_browser_preview && policy.key_epoch == 2);

    let acct_keys: AccountE2eeKeys = serde_json::from_slice(vectors::ACCOUNT_E2EE_KEYS)?;
    acct_keys.check()?;

    // Canonical AAD format & all blob kinds.
    assert_eq!(
        aad("acme/flight-ctrl", "rev-42", E2eeBlobKind::PreviewGlb, 3),
        "sparksmith-e2ee-v1|acme/flight-ctrl|rev-42|preview_glb|3"
    );
    for kind in E2eeBlobKind::ALL {
        assert_eq!(E2eeBlobKind::parse(kind.as_str()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }

    // E2EE validation rejects wrong version and empty nonce.
    let mut bad_env = env.clone();
    bad_env.version = 1;
    assert!(matches!(bad_env.check(), Err(Error::Invalid(_))));
    bad_env.version = E2EE_ENVELOPE_VERSION;
    bad_env.nonce_b64 = String::new();
    assert!(matches!(bad_env.check(), Err(Error::Invalid(_))));
    let mut bad_dek = deks.deks[0].clone();
    bad_dek.wrapped_key_b64 = "   ".into();
    assert!(matches!(bad_dek.check(), Err(Error::Invalid(_))));

    // 2. Org E2EE policy & 1.8 backward compatibility.
    let legacy_org: OrgSummary =
        serde_json::from_str(r#"{"id":1,"slug":"acme-hw","name":"Acme","role":"owner"}"#)?;
    assert!(!legacy_org.require_e2ee);
    let org_policy: OrgPolicy = serde_json::from_str(r#"{"require_e2ee":true}"#)?;
    assert!(org_policy.require_e2ee);
    assert_eq!(org_policy.escrow_pubkey_b64, None);

    // 3. Collab E2EE opaque frames + 1.7/1.8 backward compatibility.
    let legacy_op: CollabOpEnvelope = serde_json::from_slice(vectors::COLLAB_OP)?;
    assert_eq!(legacy_op.e2ee_epoch, None);
    assert_eq!(legacy_op.ciphertext_b64, None);
    let mut e2ee_op = legacy_op;
    e2ee_op.e2ee_epoch = Some(2);
    e2ee_op.ciphertext_b64 = Some("YWJjZA==".into());
    e2ee_op.payload = Value::Null;
    let e2ee_op_back: CollabOpEnvelope = serde_json::from_slice(&serde_json::to_vec(&e2ee_op)?)?;
    assert_eq!(e2ee_op_back, e2ee_op);

    let legacy_presence: CollabPresence = serde_json::from_slice(vectors::COLLAB_PRESENCE)?;
    assert_eq!(legacy_presence.e2ee_epoch, None);
    assert_eq!(legacy_presence.ciphertext_b64, None);

    // 4. ECO revisions & signed milestones + 1.8 backward compatibility.
    let eco: RevisionEco = serde_json::from_slice(vectors::REVISION_ECO)?;
    eco.check()?;
    let bad_scorecard = EngineeringScorecard {
        board_mm: Some([-1.0, 20.0]),
        ..EngineeringScorecard::default()
    };
    assert!(matches!(bad_scorecard.check(), Err(Error::Invalid(_))));

    let milestone: MilestoneTag = serde_json::from_slice(vectors::MILESTONE_TAG)?;
    milestone.check()?;
    assert_eq!(milestone.stage, MilestoneStage::Evt);
    for stage in MilestoneStage::ALL {
        assert_eq!(MilestoneStage::parse(stage.as_str()), Some(stage));
    }
    let mlist = MilestoneList {
        milestones: vec![milestone.clone()],
    };
    mlist.check()?;

    let mut upload: ProjectUpload = serde_json::from_slice(vectors::PROJECT_UPLOAD)?;
    assert_eq!(upload.eco, None);
    assert_eq!(upload.e2ee_assets, None);
    upload.fab_compatibility.clear();
    upload.eco = Some(Box::new(eco.clone()));
    upload.e2ee_assets = Some(Box::new(crate::e2ee::E2eeRevisionEnvelopes {
        project: env.clone(),
        top: None,
        bottom: None,
        model: None,
        bom: None,
    }));
    assert!(upload.is_e2ee());
    assert_eq!(upload.project_e2ee(), Some(&env));
    assert!(upload.decode().is_ok());
    let rev_info: RevisionInfo = serde_json::from_str(
        r#"{"sha256":"24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93","bytes":43,"uploaded_at":1765200000}"#,
    )?;
    assert_eq!(rev_info.eco, None);
    assert_eq!(rev_info.e2ee_assets, None);
    assert!(!rev_info.is_e2ee());

    // 5. Canonical `/p/{slug}` parts metadata on ShardEntry & PartRow.
    let mut shard_entry: ShardEntry = serde_json::from_str(
        r#"{"lineage":"0000000000000000000000000000a008","id":"maker/ex-r0603","review":"reviewed"}"#,
    )?;
    shard_entry.canonical_slug = Some("r-0402-10k-1pct".into());
    shard_entry.part_class = Some(PartClass::StandardCommodity);
    shard_entry.aml = vec![AmlEntry {
        manufacturer: "Yageo".into(),
        mpn: "RC0402FR-0710KL".into(),
        packaging_suffix: Some("-07".into()),
    }];
    let comp = PartCompleteness {
        has_symbol: true,
        has_footprint: true,
        has_3d: true,
    };
    assert!(comp.is_complete());
    assert!(
        !(PartCompleteness {
            has_3d: false,
            ..comp
        })
        .is_complete()
    );
    shard_entry.completeness = Some(comp);
    shard_entry.key_map = BTreeMap::from([("10k_0402".into(), "r-0402-10k-1pct".into())]);
    let shard_entry_back: ShardEntry = serde_json::from_slice(&serde_json::to_vec(&shard_entry)?)?;
    assert_eq!(shard_entry_back, shard_entry);

    let part_list: crate::publish::PartList = serde_json::from_slice(vectors::PART_LIST)?;
    let mut part_row: PartRow = part_list.rows[0].clone();
    part_row.canonical_slug = Some("stm32h743vit6".into());
    part_row.part_class = Some(PartClass::SpecificMpn);
    let part_row_back: PartRow = serde_json::from_slice(&serde_json::to_vec(&part_row)?)?;
    assert_eq!(part_row_back, part_row);

    // 6. AI category/phase ledger spend (exact `month_neur` wire shape).
    let mut account_ai: AccountAi = serde_json::from_slice(vectors::ACCOUNT_AI)?;
    assert!(account_ai.by_category.is_empty());
    assert!(account_ai.recent.iter().all(|r| r.phase.is_none()));
    account_ai.by_category.push(AiCategorySpend {
        category: "assistant:floorplan".into(),
        month_neur: 5_570_000_000,
        requests: 41,
    });
    account_ai.recent.push(AiRequest {
        at: 1_765_300_100,
        model: Some("google/gemini-4-neon".into()),
        input_tokens: Some(12_000),
        cached_input_tokens: Some(10_000),
        output_tokens: Some(250),
        cost_neur: 120_000_000,
        purpose: Some("assistant:floorplan".into()),
        phase: Some("floorplan".into()),
    });
    let ai_json = serde_json::to_string(&account_ai)?;
    assert!(ai_json.contains("\"month_neur\":5570000000"));
    assert!(ai_json.contains("\"phase\":\"floorplan\""));
    let account_ai_back: AccountAi = serde_json::from_str(&ai_json)?;
    assert_eq!(account_ai_back, account_ai);

    // 7. Structurally anonymized StuckRouteReproducer & TurnMetrics validation.
    let repro: StuckRouteReproducer = serde_json::from_slice(vectors::STUCK_ROUTE_REPRODUCER)?;
    repro.check()?;
    assert_eq!(repro.format_version, STUCK_ROUTE_REPRO_FORMAT_VERSION);

    let mut bad_repro = repro.clone();
    bad_repro
        .diagnostic_codes
        .push("net VCC_3V3 failed!".into());
    assert!(matches!(bad_repro.check(), Err(Error::Invalid(_))));
    let mut bad_idx_repro = repro.clone();
    bad_idx_repro.open_net_indices.push(99);
    assert!(matches!(bad_idx_repro.check(), Err(Error::Invalid(_))));
    let bad_empty_repro = StuckRouteReproducer {
        format_version: 1,
        layer_count: 2,
        board_outline_nm: vec![[0, 0], [10, 0]],
        pads: vec![AnonPad::default()],
        obstacles: vec![AnonObstacle::default()],
        nets: vec![AnonNet::default()],
        rules: AnonRouteRules::default(),
        open_net_indices: vec![],
        diagnostic_codes: vec![],
    };
    assert!(matches!(bad_empty_repro.check(), Err(Error::Invalid(_))));

    let metrics: TurnMetrics = serde_json::from_slice(vectors::TURN_METRICS)?;
    metrics.check()?;
    assert_eq!(metrics.erc_errors, None);
    assert_eq!(metrics.user_steered, None);
    let mut rich_metrics = metrics.clone();
    rich_metrics.erc_errors = Some(0);
    rich_metrics.drc_errors = Some(2);
    rich_metrics.open_nets = Some(1);
    rich_metrics.routed_nets = Some(14);
    rich_metrics.unplaced_components = Some(0);
    rich_metrics.subagent_count = Some(3);
    rich_metrics.subagent_decision_chars = Some(1840);
    rich_metrics.sandbox_winner_applied = Some(true);
    rich_metrics.user_steered = Some(true);
    rich_metrics.user_undid = Some(false);
    rich_metrics.check()?;
    let rich_json = serde_json::to_string(&rich_metrics)?;
    let rich_back: TurnMetrics = serde_json::from_str(&rich_json)?;
    assert_eq!(rich_back, rich_metrics);
    let mut bad_metrics = metrics.clone();
    bad_metrics.stop_reason = Some("user typed free text prompt".into());
    assert!(matches!(bad_metrics.check(), Err(Error::Invalid(_))));

    // 8. All 1.9 routes parse, round-trip target(), enforce Auth::Required & bounds.
    let pref = ProjectRef {
        publisher: PublisherSlug::parse("acme").ok_or("pub")?,
        project: EntryName::parse("flight-ctrl").ok_or("proj")?,
    };
    let routes_1_9 = [
        (Route::AccountE2eeKeys, Method::Get, "/v1/account/e2ee/keys"),
        (
            Route::UpdateAccountE2eeKeys,
            Method::Put,
            "/v1/account/e2ee/keys",
        ),
        (
            Route::ProjectE2eePolicy(pref.clone()),
            Method::Get,
            "/v1/projects/acme/flight-ctrl/e2ee/policy",
        ),
        (
            Route::UpdateProjectE2eePolicy(pref.clone()),
            Method::Put,
            "/v1/projects/acme/flight-ctrl/e2ee/policy",
        ),
        (
            Route::ProjectWrappedDeks(pref.clone()),
            Method::Get,
            "/v1/projects/acme/flight-ctrl/e2ee/deks",
        ),
        (
            Route::PutProjectWrappedDeks(pref.clone()),
            Method::Put,
            "/v1/projects/acme/flight-ctrl/e2ee/deks",
        ),
        (
            Route::BoardMilestones(pref.clone(), crate::ids::BoardSlug::main()),
            Method::Get,
            "/v1/projects/acme/flight-ctrl/boards/main/milestones",
        ),
        (
            Route::CreateBoardMilestone(pref, crate::ids::BoardSlug::main()),
            Method::Post,
            "/v1/projects/acme/flight-ctrl/boards/main/milestones",
        ),
        (
            Route::SparkrouteReproducers,
            Method::Post,
            "/v1/telemetry/sparkroute-reproducer",
        ),
        (
            Route::TelemetryTurnMetrics,
            Method::Post,
            "/v1/telemetry/turn-metrics",
        ),
    ];
    for (route, expected_method, expected_target) in &routes_1_9 {
        assert_eq!(route.method(), *expected_method);
        assert_eq!(route.target(), *expected_target);
        if *expected_method != Method::Get {
            assert_eq!(route.auth(), Auth::Required);
        }
        assert_eq!(route.caching(), Caching::Never);
        let parsed = Route::parse(expected_method.as_str(), expected_target)
            .map_err(|e| format!("{expected_target}: {e:?}"))?;
        assert_eq!(&parsed, route);
    }
    assert_eq!(Route::SparkrouteReproducers.max_request(), MAX_REPRO_BYTES);
    assert_eq!(Route::SparkrouteReproducers.max_reply(), MAX_ACCOUNT_BYTES);
    assert_eq!(Route::TelemetryTurnMetrics.max_request(), MAX_ACCOUNT_BYTES);
    assert_eq!(
        Route::PutProjectWrappedDeks(ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("flight-ctrl").ok_or("proj")?,
        })
        .max_request(),
        MAX_LIST_BYTES
    );
    // Wrong methods on 1.9 routes are refused.
    assert!(Route::parse("GET", "/v1/telemetry/sparkroute-reproducer").is_err());
    assert!(Route::parse("GET", "/v1/telemetry/turn-metrics").is_err());
    assert!(Route::parse("DELETE", "/v1/account/e2ee/keys").is_err());
    assert!(Route::parse("POST", "/v1/projects/acme/flight-ctrl/e2ee/policy").is_err());
    Ok(())
}

#[test]
fn contract_1_10_blocks_advisories_issues_and_ai_lock() -> Fallible {
    use crate::ai::{AccountAiPreferences, AiPrivacyMode};
    use crate::documents::{GeneratorBundleReply, ShardEntry};
    use crate::issues::{
        CreatePartIssueRequest, PartIssueCategory, PartIssueList, PartIssueSummary,
    };
    use crate::limits::{
        MAX_ACCOUNT_BYTES, MAX_BUNDLE_BYTES, MAX_LIST_BYTES, MAX_PART_ISSUE_DESCRIPTION,
        MAX_PART_ISSUE_TITLE, MAX_REPORT_BYTES,
    };
    use crate::publish::{
        AdvisorySeverity, EntryId, EntryKind, EntryRef, EntryVersion, Page, PartRow,
        RevisionAdvisory,
    };
    use crate::route::{Auth, Caching, Method};
    use std::collections::BTreeMap;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));

    // 1. EntryKind::Block round-trips cleanly alongside existing kinds.
    assert_eq!(serde_json::to_string(&EntryKind::Block)?, "\"block\"");
    assert_eq!(
        serde_json::from_str::<EntryKind>("\"block\"")?,
        EntryKind::Block
    );
    assert_eq!(
        serde_json::from_str::<EntryKind>("\"part\"")?,
        EntryKind::Part
    );
    assert_eq!(
        serde_json::from_str::<EntryKind>("\"package\"")?,
        EntryKind::Package
    );
    assert_eq!(
        serde_json::from_str::<EntryKind>("\"generator\"")?,
        EntryKind::Generator
    );

    // 2. RevisionAdvisory & AdvisorySeverity round-trip and validation.
    let adv = RevisionAdvisory {
        severity: AdvisorySeverity::Error,
        yanked: true,
        message: "Swapped VIN and GND pads in rev 1.0.0; do not fabricate.".into(),
        fixed_in: Some(EntryVersion {
            major: 1,
            minor: 1,
            patch: 0,
        }),
    };
    adv.check()?;
    assert!(adv.is_yanked_or_error());
    let adv_json = serde_json::to_string(&adv)?;
    assert_eq!(serde_json::from_str::<RevisionAdvisory>(&adv_json)?, adv);

    let warn_adv: RevisionAdvisory = serde_json::from_str(
        r#"{"severity":"warning","message":"Thermal pad paste aperture updated."}"#,
    )?;
    assert!(!warn_adv.yanked);
    assert!(!warn_adv.is_yanked_or_error());
    assert_eq!(warn_adv.fixed_in, None);

    let empty_adv = RevisionAdvisory {
        severity: AdvisorySeverity::Warning,
        yanked: false,
        message: "   ".into(),
        fixed_in: None,
    };
    assert!(matches!(empty_adv.check(), Err(Error::Invalid(_))));

    // 3. ShardEntry & PartRow round-trip of reference_blocks & advisory.
    let block_ref = EntryRef {
        id: EntryId::parse("sparksmith/ap63203-buck-layout-ref").ok_or("block id")?,
        version: EntryVersion {
            major: 1,
            minor: 0,
            patch: 0,
        },
    };
    let rich_entry = ShardEntry {
        lineage: crate::ids::SourceLineageId::parse("0000000000000000000000000000a008")
            .ok_or("lineage")?,
        id: "maker/ap63203".into(),
        review: "reviewed".into(),
        glb: None,
        category: Some("power".into()),
        aliases: Vec::new(),
        canonical_slug: None,
        part_class: None,
        aml: Vec::new(),
        completeness: None,
        key_map: std::collections::BTreeMap::new(),
        reference_blocks: vec![block_ref.clone()],
        advisory: Some(adv.clone()),
    };
    let rich_back: ShardEntry = serde_json::from_slice(&serde_json::to_vec(&rich_entry)?)?;
    assert_eq!(rich_back, rich_entry);

    let mut rich_row: PartRow = serde_json::from_str(
        r#"{"id":"maker/ap63203","version":"1.0.0","digest":"24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93","title":"AP63203","visibility":"public","gate":"passed","submitted_at":1700000000}"#,
    )?;
    rich_row.reference_blocks = vec![block_ref];
    rich_row.advisory = Some(adv);
    let rich_row_back: PartRow = serde_json::from_slice(&serde_json::to_vec(&rich_row)?)?;
    assert_eq!(rich_row_back, rich_row);

    // 4. Part issue reporting types & bounded validation.
    for cat in PartIssueCategory::ALL {
        let s = serde_json::to_string(&cat)?;
        assert_eq!(serde_json::from_str::<PartIssueCategory>(&s)?, cat);
        assert!(!cat.display_label().is_empty());
    }
    let issue_req = CreatePartIssueRequest {
        category: PartIssueCategory::PinoutError,
        title: "Pin 3 and Pin 4 swapped against datasheet rev C".into(),
        description: "Datasheet Table 4 lists pin 3 as SW and pin 4 as GND.".into(),
        revision: Some(EntryVersion {
            major: 1,
            minor: 0,
            patch: 0,
        }),
    };
    issue_req.check()?;
    let req_back: CreatePartIssueRequest =
        serde_json::from_slice(&serde_json::to_vec(&issue_req)?)?;
    assert_eq!(req_back, issue_req);

    // Optional revision omitted on wire stays valid.
    let minimal_req: CreatePartIssueRequest = serde_json::from_str(
        r#"{"category":"footprint_error","title":"Pad width narrow","description":"IPC heel fillet too short."}"#,
    )?;
    minimal_req.check()?;
    assert_eq!(minimal_req.revision, None);

    // Bounds enforced: empty and oversized title/description refused.
    let mut bad = issue_req.clone();
    bad.title = "   ".into();
    assert!(matches!(bad.check(), Err(Error::Invalid(_))));
    bad.title = "x".repeat(MAX_PART_ISSUE_TITLE + 1);
    assert!(matches!(bad.check(), Err(Error::TooLarge(_))));
    bad.title = "ok".into();
    bad.description = "   ".into();
    assert!(matches!(bad.check(), Err(Error::Invalid(_))));
    bad.description = "y".repeat(MAX_PART_ISSUE_DESCRIPTION + 1);
    assert!(matches!(bad.check(), Err(Error::TooLarge(_))));

    let summary = PartIssueSummary {
        id: "iss_01abc".into(),
        entry_id: EntryId::parse("sparksmith/ap63203").ok_or("id")?,
        category: PartIssueCategory::PinoutError,
        title: issue_req.title.clone(),
        status: "open".into(),
        created_at: "2026-12-11T16:00:00Z".into(),
    };
    let list = PartIssueList {
        total: 1,
        issues: vec![summary.clone()],
    };
    list.check()?;
    assert_eq!(
        serde_json::from_slice::<PartIssueList>(&serde_json::to_vec(&list)?)?,
        list
    );

    // 5. AccountAiPreferences explicit policy semantics (clean break: missing or empty allowed_modes fails closed).
    assert!(
        serde_json::from_str::<AccountAiPreferences>(r#"{"ai_mode":"eu-hybrid"}"#).is_err(),
        "missing allowed_modes must be rejected"
    );
    let empty_modes_prefs: AccountAiPreferences =
        serde_json::from_str(r#"{"ai_mode":"eu-hybrid","allowed_modes":[]}"#)?;
    assert!(!empty_modes_prefs.is_mode_allowed(AiPrivacyMode::EuSovereign));
    assert!(!empty_modes_prefs.is_mode_allowed(AiPrivacyMode::EuHybrid));
    assert!(!empty_modes_prefs.is_mode_allowed(AiPrivacyMode::Frontier));
    assert!(matches!(empty_modes_prefs.check(), Err(Error::Invalid(_))));

    let explicit_all: AccountAiPreferences = serde_json::from_str(
        r#"{"ai_mode":"eu-hybrid","allowed_modes":["eu-sovereign","eu-hybrid","frontier"]}"#,
    )?;
    explicit_all.check()?;
    assert!(!explicit_all.plan_locked_sovereign);
    assert!(explicit_all.is_mode_allowed(AiPrivacyMode::EuSovereign));
    assert!(explicit_all.is_mode_allowed(AiPrivacyMode::EuHybrid));
    assert!(explicit_all.is_mode_allowed(AiPrivacyMode::Frontier));

    let locked_prefs: AccountAiPreferences = serde_json::from_str(
        r#"{"ai_mode":"eu-sovereign","plan_locked_sovereign":true,"allowed_modes":["eu-sovereign"]}"#,
    )?;
    locked_prefs.check()?;
    assert!(locked_prefs.plan_locked_sovereign);
    assert!(locked_prefs.is_mode_allowed(AiPrivacyMode::EuSovereign));
    assert!(!locked_prefs.is_mode_allowed(AiPrivacyMode::EuHybrid));
    assert!(!locked_prefs.is_mode_allowed(AiPrivacyMode::Frontier));
    assert_eq!(
        serde_json::from_slice::<AccountAiPreferences>(&serde_json::to_vec(&locked_prefs)?)?,
        locked_prefs
    );

    // 6. GeneratorBundleReply round-trips.
    let gen_reply = GeneratorBundleReply {
        format: crate::version::FORMAT,
        manifest_json: r#"{"format":1,"name":"usb-c-receptacle"}"#.into(),
        manifest_sha256: ContentHash::parse(
            "24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93",
        )
        .ok_or("hash")?,
        module_b64: "AGFzbQE=".into(),
        parts_b64: BTreeMap::from([("parts/shell.solidcraft".into(), "e30=".into())]),
    };
    assert_eq!(
        serde_json::from_slice::<GeneratorBundleReply>(&serde_json::to_vec(&gen_reply)?)?,
        gen_reply
    );

    // 7. New 1.10 routes parse and round-trip.
    let entry_id = EntryId::parse("sparksmith/ap63203").ok_or("entry id")?;
    let entry_ref = EntryRef {
        id: EntryId::parse("sparksmith/usb-c-receptacle").ok_or("gen id")?,
        version: EntryVersion {
            major: 1,
            minor: 2,
            patch: 0,
        },
    };
    let create_issue = Route::CreateEntryIssue(entry_id.clone());
    assert_eq!(create_issue.method(), Method::Post);
    assert_eq!(
        create_issue.target(),
        "/v1/entries/sparksmith/ap63203/issues"
    );
    assert_eq!(create_issue.auth(), Auth::Required);
    assert_eq!(create_issue.caching(), Caching::Never);
    assert_eq!(create_issue.max_request(), MAX_REPORT_BYTES);
    assert_eq!(create_issue.max_reply(), MAX_ACCOUNT_BYTES);
    assert_eq!(
        Route::parse("POST", "/v1/entries/sparksmith/ap63203/issues")
            .map_err(|e| format!("{e:?}"))?,
        create_issue
    );

    let list_issues = Route::EntryIssues(entry_id, Page::default());
    assert_eq!(list_issues.method(), Method::Get);
    assert_eq!(list_issues.auth(), Auth::WhenSignedIn);
    assert_eq!(list_issues.caching(), Caching::Revalidate);
    assert_eq!(list_issues.max_reply(), MAX_LIST_BYTES);
    assert_eq!(
        Route::parse("GET", &list_issues.target()).map_err(|e| format!("{e:?}"))?,
        list_issues
    );

    let gen_route = Route::GeneratorBundle(entry_ref);
    assert_eq!(gen_route.method(), Method::Get);
    assert_eq!(
        gen_route.target(),
        "/v1/entries/sparksmith/usb-c-receptacle/1.2.0/generator"
    );
    assert_eq!(gen_route.auth(), Auth::WhenSignedIn);
    assert_eq!(gen_route.caching(), Caching::Immutable);
    assert_eq!(gen_route.max_reply(), MAX_BUNDLE_BYTES);
    assert_eq!(
        Route::parse("GET", &gen_route.target()).map_err(|e| format!("{e:?}"))?,
        gen_route
    );
    Ok(())
}

#[test]
fn contract_1_11_feedback_issues_round_trip_bounds_and_png_magic() -> Fallible {
    use crate::feedback::{
        CreateFeedbackIssueRequest, FeedbackCategory, FeedbackEntryPoint, FeedbackIssueReceipt,
        PNG_MAGIC,
    };
    use crate::limits::{
        MAX_FEEDBACK_ACTIONS, MAX_FEEDBACK_CHAT_LOG_BYTES, MAX_FEEDBACK_DESCRIPTION,
        MAX_FEEDBACK_GPU_BACKEND, MAX_FEEDBACK_META_SHORT, MAX_FEEDBACK_PANELS,
        MAX_FEEDBACK_REPLY_BYTES, MAX_FEEDBACK_REPRO_BYTES, MAX_FEEDBACK_REQUEST_BYTES,
        MAX_FEEDBACK_SCREENSHOT_B64_BYTES, MAX_FEEDBACK_TITLE,
    };
    use crate::route::{Auth, CREATE_FEEDBACK_ISSUE, Caching, Method};
    use crate::status::codes;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));
    assert_eq!(codes::FEEDBACK_RATE_LIMITED, "feedback.rate_limited");

    // Enum wire spelling & labels.
    assert_eq!(FeedbackCategory::ALL.len(), 6);
    assert_eq!(FeedbackCategory::UiUx.as_str(), "ui_ux");
    assert_eq!(FeedbackCategory::AiAssistant.as_str(), "ai_assistant");
    assert_eq!(
        FeedbackCategory::RoutingDrc.display_label(),
        "Routing / DRC"
    );
    assert_eq!(FeedbackEntryPoint::ALL.len(), 6);
    assert_eq!(FeedbackEntryPoint::AiChatTurn.as_str(), "ai_chat_turn");

    // Route registration & uniqueness.
    let route = CREATE_FEEDBACK_ISSUE;
    assert_eq!(route, Route::CreateFeedbackIssue);
    assert_eq!(route.method(), Method::Post);
    assert_eq!(route.path(), "/v1/feedback/issues");
    assert_eq!(route.target(), "/v1/feedback/issues");
    assert_eq!(route.auth(), Auth::WhenSignedIn);
    assert_eq!(route.caching(), Caching::Never);
    assert_eq!(route.max_request(), MAX_FEEDBACK_REQUEST_BYTES);
    assert_eq!(route.max_reply(), MAX_FEEDBACK_REPLY_BYTES);
    assert_eq!(route.max_reply(), 16 * 1024);
    assert_eq!(
        Route::parse("POST", "/v1/feedback/issues").map_err(|e| format!("{e:?}"))?,
        Route::CreateFeedbackIssue
    );
    assert!(Route::parse("GET", "/v1/feedback/issues").is_err());

    // Valid PNG magic payload round-trips cleanly.
    let mut fake_png = PNG_MAGIC.to_vec();
    fake_png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
    let valid_req = CreateFeedbackIssueRequest {
        category: FeedbackCategory::UiUx,
        entry_point: FeedbackEntryPoint::HelpMenu,
        title: "Toolbar wraps awkwardly at 1280px".into(),
        description: "The right-hand chip overlaps the document tab on narrow windows.".into(),
        app_version: "0.1.0-beta.2".into(),
        git_sha: "728857ac".into(),
        os: "linux".into(),
        gpu_backend: Some("Vulkan / Mesa".into()),
        workspace: "pcb".into(),
        open_panels: vec!["browser".into(), "assistant".into()],
        recent_actions: vec!["workspace:pcb".into(), "cmd:app.report_issue".into()],
        ai_run_id: Some("run_01abc".into()),
        ai_privacy_mode: Some("eu-hybrid".into()),
        chat_log_json: Some(r#"{"turns":[]}"#.into()),
        screenshot_png_b64: Some(base64_encode(&fake_png)),
        repro_bundle_json: Some(r#"{"schema_version":1}"#.into()),
    };
    valid_req.check()?;
    let encoded = serde_json::to_vec(&valid_req)?;
    let decoded: CreateFeedbackIssueRequest =
        crate::decode_request(&CREATE_FEEDBACK_ISSUE, &encoded)?;
    assert_eq!(decoded, valid_req);

    // Receipt round-trip.
    let receipt = FeedbackIssueReceipt {
        id: "FB-0042".into(),
        status: "new".into(),
        created_at: "2026-12-12T10:00:00Z".into(),
        anonymous: true,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)?;
    let receipt_back: FeedbackIssueReceipt =
        crate::decode_reply(&CREATE_FEEDBACK_ISSUE, &receipt_bytes)?;
    assert_eq!(receipt_back, receipt);

    // Non-PNG magic bytes rejected.
    let mut bad_png = valid_req.clone();
    bad_png.screenshot_png_b64 = Some(base64_encode(b"GIF89a\x01\x00\x01\x00"));
    assert!(matches!(bad_png.check(), Err(Error::Invalid(_))));

    // Invalid base64 rejected.
    bad_png.screenshot_png_b64 = Some("not!valid!base64".into());
    assert!(matches!(bad_png.check(), Err(Error::Invalid(_))));

    // Oversized screenshot rejected.
    bad_png.screenshot_png_b64 = Some("A".repeat(MAX_FEEDBACK_SCREENSHOT_B64_BYTES + 4));
    assert!(matches!(bad_png.check(), Err(Error::TooLarge(_))));

    // Empty / oversized title & description rejected.
    let mut bad = valid_req.clone();
    bad.title = "   ".into();
    assert!(matches!(bad.check(), Err(Error::Invalid(_))));
    bad.title = "t".repeat(MAX_FEEDBACK_TITLE + 1);
    assert!(matches!(bad.check(), Err(Error::TooLarge(_))));
    bad.title = "ok".into();
    bad.description = "\t\n ".into();
    assert!(matches!(bad.check(), Err(Error::Invalid(_))));
    bad.description = "d".repeat(MAX_FEEDBACK_DESCRIPTION + 1);
    assert!(matches!(bad.check(), Err(Error::TooLarge(_))));

    // Oversized metadata & collections rejected.
    let mut meta = valid_req.clone();
    meta.gpu_backend = Some("g".repeat(MAX_FEEDBACK_GPU_BACKEND + 1));
    assert!(matches!(meta.check(), Err(Error::TooLarge(_))));

    let mut panels = valid_req.clone();
    panels.open_panels = vec!["p".into(); MAX_FEEDBACK_PANELS + 1];
    assert!(matches!(panels.check(), Err(Error::TooLarge(_))));
    panels.open_panels = vec!["p".repeat(MAX_FEEDBACK_META_SHORT + 1)];
    assert!(matches!(panels.check(), Err(Error::TooLarge(_))));

    let mut actions = valid_req.clone();
    actions.recent_actions = vec!["a".into(); MAX_FEEDBACK_ACTIONS + 1];
    assert!(matches!(actions.check(), Err(Error::TooLarge(_))));

    let mut logs = valid_req.clone();
    logs.chat_log_json = Some("x".repeat(MAX_FEEDBACK_CHAT_LOG_BYTES + 1));
    assert!(matches!(logs.check(), Err(Error::TooLarge(_))));

    let mut repro = valid_req;
    repro.repro_bundle_json = Some("r".repeat(MAX_FEEDBACK_REPRO_BYTES + 1));
    assert!(matches!(repro.check(), Err(Error::TooLarge(_))));

    Ok(())
}

#[test]
fn contract_1_12_holistic_projects_boards_assemblies_and_3d_notes() -> Fallible {
    use crate::assembly::{
        AssemblyBlobReceipt, AssemblyListReply, AssemblyPin, AssemblyRev, AssemblySnapshotReply,
        AssemblySummary, BoardSubstrateKind, CreateAssemblyRequest, GLTF_NODE_PREFIX_IC,
        GLTF_NODE_PREFIX_MECH, GLTF_NODE_PREFIX_PCB, MechanicalFormat, ic_node_key, mech_node_key,
        pcb_node_key,
    };
    use crate::ids::{BoardSlug, DEFAULT_BOARD_SLUG};
    use crate::limits::{
        MAX_ACCOUNT_BYTES, MAX_ASSEMBLY_BLOB_BYTES, MAX_ASSEMBLY_REQUEST_BYTES, MAX_LIST_BYTES,
        MAX_PROJECT_BYTES, MAX_PROJECT_UPLOAD_BYTES,
    };
    use crate::org::OrgSlug;
    use crate::project::{
        BoardDiffQuery, BoardListReply, BoardReply, BoardSummary, BomFormat, CreateProjectRequest,
        ProjectBomQuery, ProjectDetail, ProjectMembersReply, ProjectRef, ProjectSummary,
        UpdateProjectRequest, UpsertBoardRequest,
    };
    use crate::publish::{EntryName, Page, PublisherSlug, Visibility};
    use crate::review::{
        CreateNoteRequest, CreateReviewRequest, NoteView, ProjectNote, ProjectReview,
        ProjectReviewsQuery, ReviewDecision, ReviewDiscipline,
    };
    use crate::route::{Auth, Caching, Method};

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));

    // 1. BoardSlug validation (explicit only, no Default impl).
    assert_eq!(BoardSlug::main().as_str(), DEFAULT_BOARD_SLUG);
    assert_eq!(BoardSlug::main().as_str(), "main");
    for good in ["main", "a", "esc-4in1", "power-rail-2"] {
        assert!(BoardSlug::parse(good).is_some(), "{good}");
    }
    let long = "b".repeat(65);
    for bad in ["", "Main", "a--b", "-a", "a-", "a_b", long.as_str()] {
        assert!(BoardSlug::parse(bad).is_none(), "{bad}");
    }

    // 2. glTF 2.0 node prefix helpers & enums.
    assert_eq!(GLTF_NODE_PREFIX_PCB, "pcb__");
    assert_eq!(GLTF_NODE_PREFIX_MECH, "mech__");
    assert_eq!(GLTF_NODE_PREFIX_IC, "ic__");
    assert_eq!(pcb_node_key("ctrl"), "pcb__ctrl");
    assert_eq!(mech_node_key("shell-top"), "mech__shell-top");
    assert_eq!(ic_node_key("ffc-1"), "ic__ffc-1");
    for kind in BoardSubstrateKind::ALL {
        assert_eq!(BoardSubstrateKind::parse(kind.as_str()), Some(kind));
    }
    for fmt in MechanicalFormat::ALL {
        assert_eq!(MechanicalFormat::parse(fmt.as_str()), Some(fmt));
        assert!(!fmt.file_extension().is_empty());
    }

    // 3. Committed AssemblySnapshotReply & ProjectDetail vectors round-trip byte-for-byte.
    round_trips::<AssemblySnapshotReply>(vectors::ASSEMBLY_SNAPSHOT)?;
    round_trips::<ProjectDetail>(vectors::PROJECT_DETAIL)?;

    // 4. CreateAssemblyRequest + AssemblyPin validation & default_opacity.
    let hash =
        ContentHash::parse("24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93")
            .ok_or("hash")?;
    let mech_pin: AssemblyPin = serde_json::from_str(&format!(
        r#"{{"kind":"mechanical","id":"shell-top","filename":"shell.solidcraft","format":"solidcraft","blob_sha256":"{hash}","transform_mm_deg":[0,0,10,0,0,0]}}"#
    ))?;
    match &mech_pin {
        AssemblyPin::Mechanical {
            default_opacity, ..
        } => assert_eq!(*default_opacity, 1.0),
        _ => return Err("expected mechanical pin".into()),
    }
    mech_pin.check()?;

    let asm_req = CreateAssemblyRequest {
        assembly_manifest: serde_json::json!({"format": 1, "name": "drone-asm"}),
        child_pins: vec![
            AssemblyPin::Pcb {
                id: "ctrl".into(),
                board: BoardSlug::main(),
                revision_sha256: hash,
                substrate: BoardSubstrateKind::RigidFlex,
                transform_mm_deg: [0.0; 6],
                quantity_per_unit: Some(2),
                role: Some("Controller".into()),
            },
            mech_pin,
        ],
        preview_glb_sha256: hash,
        erc_report: Some(serde_json::json!({"errors": 0})),
        unified_bom: None,
        net_index: None,
        e2ee: None,
    };
    asm_req.check()?;
    assert_eq!(
        serde_json::from_slice::<CreateAssemblyRequest>(&serde_json::to_vec(&asm_req)?)?,
        asm_req
    );

    let mut bad_asm = asm_req.clone();
    bad_asm.child_pins.push(AssemblyPin::Mechanical {
        id: "bad".into(),
        filename: "shell.glb".into(),
        format: MechanicalFormat::Glb,
        blob_sha256: hash,
        transform_mm_deg: [0.0; 6],
        default_opacity: 1.5,
    });
    assert!(matches!(bad_asm.check(), Err(Error::Invalid(_))));

    let asm_list = AssemblyListReply {
        assemblies: vec![AssemblySummary {
            rev: 1,
            preview_glb_sha256: hash,
            pcb_count: 1,
            mechanical_count: 1,
            erc_errors: 0,
            created_at: 1_765_200_400,
            author_email: Some("bob@acme.com".into()),
            e2ee: None,
        }],
    };
    asm_list.check()?;
    let receipt = AssemblyBlobReceipt {
        sha256: hash,
        bytes: 4096,
    };
    assert_eq!(
        serde_json::from_slice::<AssemblyBlobReceipt>(&serde_json::to_vec(&receipt)?)?,
        receipt
    );

    // 5. Project & Board CRUD types.
    let pref = ProjectRef {
        publisher: PublisherSlug::parse("acme").ok_or("pub")?,
        project: EntryName::parse("drone-v2").ok_or("proj")?,
    };
    let board = BoardSlug::parse("esc").ok_or("board")?;
    let create_proj = CreateProjectRequest {
        publisher: pref.publisher.clone(),
        project: pref.project.clone(),
        title: "Drone v2".into(),
        description: "Holistic multi-board flight platform.".into(),
        visibility: Visibility::Private,
        org_slug: OrgSlug::parse("acme-hw"),
        licence: None,
        e2ee_init: None,
    };
    create_proj.check()?;
    let update_proj = UpdateProjectRequest {
        title: Some("Drone v2.1".into()),
        ..Default::default()
    };
    update_proj.check()?;
    let upsert_board = UpsertBoardRequest {
        title: "4-in-1 ESC".into(),
        role: Some("Motor ESC".into()),
        substrate: BoardSubstrateKind::Rigid,
        quantity_per_unit: Some(1),
    };
    upsert_board.check()?;
    // Omitted role & quantity_per_unit stay None so sync upserts preserve Hub metadata.
    let minimal_upsert = UpsertBoardRequest {
        title: "4-in-1 ESC".into(),
        role: None,
        substrate: BoardSubstrateKind::Rigid,
        quantity_per_unit: None,
    };
    minimal_upsert.check()?;
    let mut zero_qty_upsert = minimal_upsert;
    zero_qty_upsert.quantity_per_unit = Some(0);
    assert!(matches!(zero_qty_upsert.check(), Err(Error::Invalid(_))));
    let board_reply = BoardReply {
        board: BoardSummary {
            board: board.clone(),
            title: "4-in-1 ESC".into(),
            role: "Motor ESC".into(),
            substrate: BoardSubstrateKind::Rigid,
            quantity_per_unit: 1,
            latest_sha256: Some(hash),
            latest_uploaded_at: Some(1_765_200_000),
            revisions: 2,
            open_notes: 0,
            approved_reviews: 1,
            latest_reviews: None,
        },
    };
    let board_list = BoardListReply {
        boards: vec![board_reply.board.clone()],
    };
    board_list.check()?;
    let proj_summary = ProjectSummary {
        project: pref.clone(),
        title: "Drone v2".into(),
        description: String::new(),
        visibility: Visibility::Private,
        licence: None,
        org_slug: OrgSlug::parse("acme-hw"),
        board_count: 2,
        doc_count: 1,
        member_count: 3,
        open_notes: 1,
        latest_assembly: Some(asm_list.assemblies[0].clone()),
        updated_at: 1_765_200_500,
    };
    assert_eq!(
        serde_json::from_slice::<ProjectSummary>(&serde_json::to_vec(&proj_summary)?)?,
        proj_summary
    );
    let _members_reply = ProjectMembersReply::default();

    // 6. Unified 2D + 3D ProjectNote & ProjectReview.
    let note_3d = CreateNoteRequest {
        board: None,
        revision_sha: None,
        assembly_rev: Some(1),
        view: NoteView::Assembly,
        x_nm: None,
        y_nm: None,
        layer: None,
        refdes: None,
        node_key: Some(mech_node_key("shell-top")),
        local_pos_mm: Some([12.5, -4.2, 8.0]),
        normal_dir: Some([0.0, 0.0, 1.0]),
        discipline: Some(ReviewDiscipline::Me),
        severity: Some(crate::review::NoteSeverity::Blocking),
        body: "Increase standoff clearance by 0.5 mm.".into(),
    };
    note_3d.check()?;
    assert_eq!(
        serde_json::from_slice::<CreateNoteRequest>(&serde_json::to_vec(&note_3d)?)?,
        note_3d
    );
    let mut bad_note_3d = note_3d.clone();
    bad_note_3d.local_pos_mm = Some([f64::NAN, 0.0, 0.0]);
    assert!(matches!(bad_note_3d.check(), Err(Error::Invalid(_))));
    let note_out = ProjectNote {
        id: 10,
        board: None,
        revision_sha: None,
        assembly_rev: Some(1),
        view: NoteView::Assembly,
        x_nm: None,
        y_nm: None,
        layer: None,
        refdes: None,
        node_key: Some(mech_node_key("shell-top")),
        local_pos_mm: Some([12.5, -4.2, 8.0]),
        normal_dir: Some([0.0, 0.0, 1.0]),
        discipline: Some(ReviewDiscipline::Me),
        severity: Some(crate::review::NoteSeverity::Blocking),
        status: crate::review::NoteStatus::Open,
        author_email: "me@acme.com".into(),
        body: "Increase standoff clearance by 0.5 mm.".into(),
        created_at: 1_765_200_600,
        updated_at: 1_765_200_600,
        resolved_at: None,
        replies: Vec::new(),
    };
    assert_eq!(
        serde_json::from_slice::<ProjectNote>(&serde_json::to_vec(&note_out)?)?,
        note_out
    );

    let asm_review = CreateReviewRequest {
        board: None,
        revision_sha: None,
        assembly_rev: Some(1),
        discipline: ReviewDiscipline::Me,
        decision: ReviewDecision::Approved,
        summary: "Mechanical shell clearance verified.".into(),
    };
    assert_eq!(
        serde_json::from_slice::<CreateReviewRequest>(&serde_json::to_vec(&asm_review)?)?,
        asm_review
    );
    let rev_out = ProjectReview {
        id: 2,
        board: None,
        revision_sha: None,
        assembly_rev: Some(1),
        reviewer_email: "me@acme.com".into(),
        discipline: ReviewDiscipline::Me,
        decision: ReviewDecision::Approved,
        summary: "Mechanical shell clearance verified.".into(),
        created_at: 1_765_200_700,
    };
    assert_eq!(
        serde_json::from_slice::<ProjectReview>(&serde_json::to_vec(&rev_out)?)?,
        rev_out
    );

    // 7. All new 1.12 routes parse, round-trip target(), and enforce methods/bounds.
    let routes_1_12 = [
        (Route::CreateProject, Method::Post, "/v1/projects"),
        (
            Route::ProjectDetail(pref.clone()),
            Method::Get,
            "/v1/projects/acme/drone-v2",
        ),
        (
            Route::UpdateProject(pref.clone()),
            Method::Patch,
            "/v1/projects/acme/drone-v2",
        ),
        (
            Route::ProjectMembers(pref.clone()),
            Method::Get,
            "/v1/projects/acme/drone-v2/members",
        ),
        (
            Route::InviteProjectMember(pref.clone()),
            Method::Post,
            "/v1/projects/acme/drone-v2/members",
        ),
        (
            Route::RemoveProjectMember(pref.clone(), 5),
            Method::Delete,
            "/v1/projects/acme/drone-v2/members/5",
        ),
        (
            Route::ProjectBom(
                pref.clone(),
                ProjectBomQuery {
                    format: BomFormat::Csv,
                    assembly_rev: Some(3),
                },
            ),
            Method::Get,
            "/v1/projects/acme/drone-v2/bom?format=csv&assembly_rev=3",
        ),
        (
            Route::ListBoards(pref.clone()),
            Method::Get,
            "/v1/projects/acme/drone-v2/boards",
        ),
        (
            Route::UpsertBoard(pref.clone(), board.clone()),
            Method::Put,
            "/v1/projects/acme/drone-v2/boards/esc",
        ),
        (
            Route::DeleteBoard(pref.clone(), board.clone()),
            Method::Delete,
            "/v1/projects/acme/drone-v2/boards/esc",
        ),
        (
            Route::BoardRevisions(pref.clone(), board.clone(), Page::default()),
            Method::Get,
            "/v1/projects/acme/drone-v2/boards/esc/revisions?limit=50&offset=0",
        ),
        (
            Route::UploadBoardRevision(pref.clone(), board.clone()),
            Method::Post,
            "/v1/projects/acme/drone-v2/boards/esc/revisions",
        ),
        (
            Route::BoardFile(pref.clone(), board.clone(), hash),
            Method::Get,
            &format!("/v1/projects/acme/drone-v2/boards/esc/files/{hash}"),
        ),
        (
            Route::BoardDiff(
                pref.clone(),
                board.clone(),
                BoardDiffQuery {
                    from: hash,
                    to: hash,
                },
            ),
            Method::Get,
            &format!("/v1/projects/acme/drone-v2/boards/esc/diff?from={hash}&to={hash}"),
        ),
        (
            Route::BoardCollabJoin(pref.clone(), board.clone()),
            Method::Post,
            "/v1/projects/acme/drone-v2/boards/esc/collab/join",
        ),
        (
            Route::BoardCollabWs(pref.clone(), board.clone()),
            Method::Get,
            "/v1/projects/acme/drone-v2/boards/esc/collab/ws",
        ),
        (
            Route::UploadAssemblyBlob(pref.clone(), hash),
            Method::Put,
            &format!("/v1/projects/acme/drone-v2/assemblies/blobs/{hash}"),
        ),
        (
            Route::AssemblyBlob(pref.clone(), hash),
            Method::Get,
            &format!("/v1/projects/acme/drone-v2/assemblies/blobs/{hash}"),
        ),
        (
            Route::CreateAssembly(pref.clone()),
            Method::Post,
            "/v1/projects/acme/drone-v2/assemblies",
        ),
        (
            Route::ListAssemblies(pref.clone()),
            Method::Get,
            "/v1/projects/acme/drone-v2/assemblies",
        ),
        (
            Route::AssemblyDetail(pref.clone(), AssemblyRev::Latest),
            Method::Get,
            "/v1/projects/acme/drone-v2/assemblies/latest",
        ),
        (
            Route::AssemblyDetail(pref.clone(), AssemblyRev::Seq(4)),
            Method::Get,
            "/v1/projects/acme/drone-v2/assemblies/4",
        ),
        (
            Route::ProjectReviews(
                pref.clone(),
                ProjectReviewsQuery {
                    board: None,
                    revision_sha: None,
                    assembly_rev: Some(1),
                },
            ),
            Method::Get,
            "/v1/projects/acme/drone-v2/reviews?assembly_rev=1",
        ),
    ];
    for (route, expected_method, expected_target) in &routes_1_12 {
        assert_eq!(route.method(), *expected_method);
        assert_eq!(route.target(), *expected_target);
        let parsed = Route::parse(expected_method.as_str(), expected_target)
            .map_err(|e| format!("{expected_target}: {e:?}"))?;
        assert_eq!(&parsed, route);
    }

    // Bounds & caching checks on new routes.
    let upload_blob = Route::UploadAssemblyBlob(pref.clone(), hash);
    assert_eq!(upload_blob.max_request(), MAX_ASSEMBLY_BLOB_BYTES);
    assert_eq!(upload_blob.max_reply(), MAX_ACCOUNT_BYTES);
    let get_blob = Route::AssemblyBlob(pref.clone(), hash);
    assert_eq!(get_blob.max_reply(), MAX_ASSEMBLY_BLOB_BYTES);
    assert_eq!(get_blob.caching(), Caching::ImmutablePrivate);
    assert_eq!(get_blob.auth(), Auth::WhenSignedIn);
    let create_asm = Route::CreateAssembly(pref.clone());
    assert_eq!(create_asm.max_request(), MAX_ASSEMBLY_REQUEST_BYTES);
    assert_eq!(create_asm.max_reply(), MAX_ASSEMBLY_REQUEST_BYTES);
    let board_file = Route::BoardFile(pref.clone(), board.clone(), hash);
    assert_eq!(board_file.max_reply(), MAX_PROJECT_BYTES as u64);
    assert_eq!(board_file.caching(), Caching::ImmutablePrivate);
    let upload_rev = Route::UploadBoardRevision(pref.clone(), board);
    assert_eq!(upload_rev.max_request(), MAX_PROJECT_UPLOAD_BYTES);
    assert_eq!(Route::ListBoards(pref).max_reply(), MAX_LIST_BYTES);

    // Invalid assembly revs and diff queries refused.
    assert!(Route::parse("GET", "/v1/projects/acme/drone-v2/assemblies/0").is_err());
    assert!(Route::parse("GET", "/v1/projects/acme/drone-v2/assemblies/01").is_err());
    assert!(Route::parse("GET", "/v1/projects/acme/drone-v2/boards/main/diff").is_err());

    Ok(())
}

#[test]
fn fab_order_contract_1_13_manifest_urls_security_and_e2ee_privacy() -> Fallible {
    use crate::e2ee::{E2eeEnvelope, ProjectE2eePolicy};
    use crate::fab_order::{
        FAB_PROVIDERS_MANIFEST_PATH, FAB_PROVIDERS_SCHEMA_VERSION, FabProviderConfig,
        FabProviderId, FabProvidersManifest, PublicFabOrderLink, build_aisler_new_url,
        build_aisler_revision_url, build_public_order_url, validate_provider_url,
    };
    use crate::hash::{base64_encode, bytes_hash};
    use crate::limits::{MAX_FAB_PROVIDERS_BYTES, MAX_FAB_ZIP_BYTES};
    use crate::project::{ProjectRef, ProjectUpload, RevisionInfo, ShareFile, SharePage};
    use crate::publish::{EntryName, PublisherSlug, Visibility};
    use crate::route::{Auth, Caching, MEDIA_TYPE, Method};
    use std::str::FromStr;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));
    assert_eq!(FAB_PROVIDERS_MANIFEST_PATH, "/v1/fab-providers.json");
    assert_eq!(FAB_PROVIDERS_SCHEMA_VERSION, 1);
    assert_eq!(MAX_FAB_ZIP_BYTES, 16 * 1024 * 1024);

    // 1. FabProviderId wire spellings, Display, parse & FromStr.
    let expected_ids = [
        (FabProviderId::Aisler, "aisler"),
        (FabProviderId::PcbWay, "pcbway"),
        (FabProviderId::OshPark, "oshpark"),
    ];
    for (id, wire) in expected_ids {
        assert_eq!(id.as_str(), wire);
        assert_eq!(id.to_string(), wire);
        assert_eq!(FabProviderId::parse(wire), Some(id));
        assert_eq!(FabProviderId::from_str(wire), Ok(id));
        assert_eq!(serde_json::to_string(&id)?, format!("\"{wire}\""));
        let decoded: FabProviderId = serde_json::from_str(&format!("\"{wire}\""))?;
        assert_eq!(decoded, id);
    }
    assert!(FabProviderId::from_str("jlcpcb").is_err());
    assert!(FabProviderId::from_str("AISLER").is_err());
    assert!(serde_json::from_str::<FabProviderId>("\"pcb_way\"").is_err());

    // 2. Builtin defaults & committed vector round-trip.
    round_trips::<FabProvidersManifest>(vectors::FAB_PROVIDERS)?;
    let manifest: FabProvidersManifest = serde_json::from_slice(vectors::FAB_PROVIDERS)?;
    assert_eq!(manifest, FabProvidersManifest::builtin_defaults());
    manifest.check().map_err(Error::Invalid)?;
    let aisler = manifest
        .provider(FabProviderId::Aisler)
        .ok_or("missing aisler")?;
    let pcbway = manifest
        .provider(FabProviderId::PcbWay)
        .ok_or("missing pcbway")?;
    let oshpark = manifest
        .provider(FabProviderId::OshPark)
        .ok_or("missing oshpark")?;
    assert_eq!(aisler.fabricator_id, "aisler");
    assert_eq!(pcbway.fabricator_id, "pcbway");
    assert_eq!(oshpark.fabricator_id, "oshpark");
    assert_eq!(aisler.region, "EU");
    assert_eq!(pcbway.region, "Global");
    assert_eq!(oshpark.region, "US");
    assert!(aisler.supports_direct_upload && aisler.supports_public_url_import);
    assert!(pcbway.supports_direct_upload && !pcbway.supports_public_url_import);
    assert!(oshpark.supports_direct_upload && oshpark.supports_public_url_import);

    // Unknown fields rejected (`deny_unknown_fields`).
    assert!(
        serde_json::from_str::<FabProvidersManifest>(
            r#"{"schema_version":1,"providers":[],"extra":true}"#
        )
        .is_err()
    );

    // Manifest check rejects bad schema version, duplicate IDs, empty labels, bad ref_code.
    let mut bad_schema = manifest.clone();
    bad_schema.schema_version = 2;
    assert!(bad_schema.check().is_err());

    let mut dup_ids = manifest.clone();
    dup_ids.providers.push(aisler.clone());
    assert!(dup_ids.check().is_err());

    let mut bad_ref = aisler.clone();
    bad_ref.ref_code = Some("spark&evil=1".into());
    assert!(bad_ref.check().is_err());

    let mut empty_name = aisler.clone();
    empty_name.name = "   ".into();
    assert!(empty_name.check().is_err());

    for bad_fab_id in ["", "Aisler", "aisler_eu", "-aisler", "aisler-", "a--b"] {
        let mut bad_cfg = aisler.clone();
        bad_cfg.fabricator_id = bad_fab_id.into();
        assert!(
            bad_cfg.check().is_err(),
            "expected bad fabricator_id '{bad_fab_id}' to be rejected"
        );
    }
    let mut dashed_fab = aisler.clone();
    dashed_fab.fabricator_id = "aisler-eu-2".into();
    assert!(dashed_fab.check().is_ok());

    // 3. Pure URL builders.
    assert_eq!(
        build_aisler_new_url(aisler).map_err(Error::Invalid)?,
        "https://aisler.net/p/new.json?ref=sparksmith"
    );
    let mut aisler_no_ref = aisler.clone();
    aisler_no_ref.ref_code = None;
    assert_eq!(
        build_aisler_new_url(&aisler_no_ref).map_err(Error::Invalid)?,
        "https://aisler.net/p/new.json"
    );
    assert!(build_aisler_new_url(pcbway).is_err());

    assert_eq!(
        build_aisler_revision_url(aisler, "ABCD1234").map_err(Error::Invalid)?,
        "https://aisler.net/p/ABCD1234/uploads.json"
    );
    assert_eq!(
        build_aisler_revision_url(aisler, "proj_01-ab").map_err(Error::Invalid)?,
        "https://aisler.net/p/proj_01-ab/uploads.json"
    );
    for bad_project_id in [
        "",
        "abc",
        "a_project_id_that_is_way_too_long_33c",
        "../admin",
        "ab/cd",
        "abcd?x=1",
        "abcd#frag",
        "abcd efgh",
    ] {
        assert!(
            build_aisler_revision_url(aisler, bad_project_id).is_err(),
            "expected bad project_id '{bad_project_id}' to be rejected"
        );
    }

    let zip_url = "https://hub.sparksmith.io/v1/share/maker/blinky/fab.zip";
    assert_eq!(
        build_public_order_url(aisler, zip_url).map_err(Error::Invalid)?,
        "https://aisler.net/p/new?url=https%3A%2F%2Fhub.sparksmith.io%2Fv1%2Fshare%2Fmaker%2Fblinky%2Ffab.zip&ref=sparksmith"
    );
    assert_eq!(
        build_public_order_url(&aisler_no_ref, zip_url).map_err(Error::Invalid)?,
        "https://aisler.net/p/new?url=https%3A%2F%2Fhub.sparksmith.io%2Fv1%2Fshare%2Fmaker%2Fblinky%2Ffab.zip"
    );
    assert_eq!(
        build_public_order_url(oshpark, zip_url).map_err(Error::Invalid)?,
        "https://oshpark.com/import?url=https%3A%2F%2Fhub.sparksmith.io%2Fv1%2Fshare%2Fmaker%2Fblinky%2Ffab.zip"
    );
    assert!(build_public_order_url(pcbway, zip_url).is_err());

    let links = manifest
        .public_order_links(zip_url)
        .map_err(Error::Invalid)?;
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].provider, FabProviderId::Aisler);
    assert_eq!(links[1].provider, FabProviderId::OshPark);

    for bad_zip_url in [
        "http://hub.sparksmith.io/v1/share/maker/blinky/fab.zip",
        "https://127.0.0.1/fab.zip",
        "https://[::1]/fab.zip",
        "https://localhost/fab.zip",
        "https://user@hub.sparksmith.io/fab.zip",
        "javascript:alert(1)",
    ] {
        assert!(
            build_public_order_url(aisler, bad_zip_url).is_err(),
            "expected bad public_zip_url '{bad_zip_url}' to be rejected"
        );
    }

    // 4. Strict HTTPS domain allowlist security tests (manifest + dynamic redirects).
    for (provider, good_url) in [
        (FabProviderId::Aisler, "https://aisler.net/p/new.json"),
        (
            FabProviderId::Aisler,
            "https://app.aisler.net/p/ABCD1234/status",
        ),
        (FabProviderId::Aisler, "https://aisler.net:443/p/ABCD1234"),
        (
            FabProviderId::PcbWay,
            "https://www.pcbway.com/Common/KiCadUpFile/",
        ),
        (FabProviderId::PcbWay, "https://pcbway.com/quote/123"),
        (FabProviderId::OshPark, "https://oshpark.com/import.json"),
        (
            FabProviderId::OshPark,
            "https://uploads.oshpark.com/uploads/abc",
        ),
    ] {
        assert!(
            validate_provider_url(provider, good_url).is_ok(),
            "expected '{good_url}' to be accepted for {provider}"
        );
    }

    for (provider, evil_url) in [
        (FabProviderId::Aisler, "http://aisler.net/p/new.json"),
        (FabProviderId::Aisler, "HTTPS://aisler.net/p/new.json"),
        (FabProviderId::Aisler, "https://evil.com/p/new.json"),
        (
            FabProviderId::Aisler,
            "https://aisler.net@evil.com/p/new.json",
        ),
        (
            FabProviderId::Aisler,
            "https://aisler.net.evil.com/p/new.json",
        ),
        (FabProviderId::Aisler, "https://evilaisler.net/p/new.json"),
        (
            FabProviderId::Aisler,
            r"https://aisler.net\@evil.com/p/new.json",
        ),
        (FabProviderId::Aisler, "https://127.0.0.1/p/new.json"),
        (FabProviderId::Aisler, "https://[::1]/p/new.json"),
        (FabProviderId::Aisler, "https://aisler.net:8443/p/new.json"),
        (FabProviderId::Aisler, "https://aisler.net/p/new.json\r\n"),
        (FabProviderId::Aisler, "https://aisler.net/p/new json"),
        (FabProviderId::Aisler, "https://aisler.net/p/../admin"),
        (
            FabProviderId::Aisler,
            "https://aisler.net/p/{project_id}/uploads.json",
        ),
        (FabProviderId::Aisler, "https://oshpark.com/import.json"),
        (FabProviderId::PcbWay, "https://aisler.net/p/new.json"),
        (
            FabProviderId::OshPark,
            "https://www.pcbway.com/Common/KiCadUpFile/",
        ),
    ] {
        assert!(
            validate_provider_url(provider, evil_url).is_err(),
            "expected '{evil_url}' to be rejected for {provider}"
        );
    }

    // Template with placeholder in host must be rejected.
    let bad_host_template = FabProviderConfig {
        revision_upload_url_template: Some("https://{project_id}.aisler.net/uploads.json".into()),
        ..aisler.clone()
    };
    assert!(bad_host_template.check().is_err());

    // 5. Route::FabProvidersManifest & ShareFile::FabZip.
    let route = Route::FabProvidersManifest;
    assert_eq!(route.method(), Method::Get);
    assert_eq!(route.path(), FAB_PROVIDERS_MANIFEST_PATH);
    assert_eq!(route.target(), FAB_PROVIDERS_MANIFEST_PATH);
    assert_eq!(route.auth(), Auth::Public);
    assert_eq!(route.caching(), Caching::ShortPublic);
    assert_eq!(route.caching().header(), "public, max-age=300");
    assert_eq!(route.max_reply(), MAX_FAB_PROVIDERS_BYTES);
    assert_eq!(route.max_request(), 0);
    assert_eq!(route.reply_media_type(), MEDIA_TYPE);
    assert_eq!(
        Route::parse("GET", "/v1/fab-providers.json").ok(),
        Some(Route::FabProvidersManifest)
    );
    assert!(Route::parse("POST", "/v1/fab-providers.json").is_err());

    assert_eq!(ShareFile::FabZip.file_name(), "fab.zip");
    assert_eq!(ShareFile::FabZip.media_type(), "application/zip");
    assert_eq!(ShareFile::FabZip.max_bytes(), MAX_FAB_ZIP_BYTES);
    assert_eq!(ShareFile::parse("fab.zip"), Some(ShareFile::FabZip));
    let pref = ProjectRef {
        publisher: PublisherSlug::parse("maker").ok_or("pub")?,
        project: EntryName::parse("blinky").ok_or("proj")?,
    };
    let fab_route = Route::ShareFile(pref, ShareFile::FabZip);
    assert_eq!(fab_route.target(), "/v1/share/maker/blinky/fab.zip");
    assert_eq!(fab_route.reply_media_type(), "application/zip");
    assert_eq!(fab_route.max_reply(), MAX_FAB_ZIP_BYTES as u64);
    assert_eq!(
        Route::parse("GET", "/v1/share/maker/blinky/fab.zip").ok(),
        Some(fab_route)
    );

    // 6. ProjectUpload, RevisionInfo & SharePage public-only / zero-E2EE fab ZIP enforcement.
    let zip_bytes = b"PK\x03\x04dummy-verified-fab-zip";
    let zip_sha = bytes_hash(zip_bytes);
    let e2ee_env: E2eeEnvelope = serde_json::from_slice(vectors::E2EE_ENVELOPE)?;
    let e2ee_policy: ProjectE2eePolicy = serde_json::from_slice(vectors::PROJECT_E2EE_POLICY)?;

    let mut upload: ProjectUpload = serde_json::from_slice(vectors::PROJECT_UPLOAD)?;
    assert_eq!(upload.visibility, Some(Visibility::Public));
    assert_eq!(upload.download, Some(true));
    upload.fab_zip = Some(base64_encode(zip_bytes));
    upload.public_fab_zip_sha256 = Some(zip_sha);
    let aisler_compat = crate::fab_order::FabCompatibilityEntry {
        provider: "aisler".into(),
        profile_id: "aisler-2-layer".into(),
        profile_name: "AISLER 2-layer".into(),
        compatible: true,
        readback_verified: true,
        failure_count: 0,
        failure_summaries: Vec::new(),
    };
    let oshpark_compat = crate::fab_order::FabCompatibilityEntry {
        provider: "oshpark".into(),
        profile_id: "oshpark-2-layer".into(),
        profile_name: "OSH Park 2-layer".into(),
        compatible: true,
        readback_verified: true,
        failure_count: 0,
        failure_summaries: Vec::new(),
    };
    upload.fab_compatibility = vec![aisler_compat.clone(), oshpark_compat.clone()];
    upload.check()?;
    let decoded = upload.decode()?;
    assert_eq!(decoded.fab_zip.as_deref(), Some(zip_bytes.as_slice()));

    // Duplicate fab_compatibility provider rejected.
    let mut dup_compat = upload.clone();
    dup_compat.fab_compatibility = vec![aisler_compat.clone(), aisler_compat.clone()];
    assert!(matches!(dup_compat.check(), Err(Error::Invalid(_))));

    let e2ee_assets = crate::e2ee::E2eeRevisionEnvelopes {
        project: e2ee_env.clone(),
        top: None,
        bottom: None,
        model: None,
        bom: None,
    };

    // E2EE + fab_compatibility (even without fab_zip) MUST be refused!
    let mut e2ee_compat_only = upload.clone();
    e2ee_compat_only.fab_zip = None;
    e2ee_compat_only.public_fab_zip_sha256 = None;
    e2ee_compat_only.e2ee_assets = Some(Box::new(e2ee_assets.clone()));
    assert!(matches!(e2ee_compat_only.check(), Err(Error::Invalid(_))));

    // Non-public visibility + fab_compatibility (even without fab_zip) MUST be refused!
    for non_public in [Visibility::Private, Visibility::Link] {
        let mut non_pub_compat = upload.clone();
        non_pub_compat.fab_zip = None;
        non_pub_compat.public_fab_zip_sha256 = None;
        non_pub_compat.visibility = Some(non_public);
        assert!(matches!(non_pub_compat.check(), Err(Error::Invalid(_))));
    }

    // Mismatched hash rejected.
    let mut bad_hash_upload = upload.clone();
    bad_hash_upload.public_fab_zip_sha256 = Some(bytes_hash(b"different"));
    assert!(matches!(bad_hash_upload.check(), Err(Error::Invalid(_))));
    assert!(matches!(bad_hash_upload.decode(), Err(Error::Invalid(_))));

    // Invalid base64 & oversized fab_zip rejected.
    let mut bad_b64_upload = upload.clone();
    bad_b64_upload.fab_zip = Some("not-base64!".into());
    assert!(matches!(bad_b64_upload.check(), Err(Error::Invalid(_))));

    let mut huge_zip_upload = upload.clone();
    huge_zip_upload.fab_zip = Some("A".repeat(MAX_FAB_ZIP_BYTES.div_ceil(3) * 4 + 4));
    assert!(matches!(huge_zip_upload.check(), Err(Error::TooLarge(_))));

    // E2EE + fab_zip or public_fab_zip_sha256 MUST be refused!
    let mut e2ee_with_zip = upload.clone();
    e2ee_with_zip.e2ee_assets = Some(Box::new(e2ee_assets.clone()));
    assert!(matches!(e2ee_with_zip.check(), Err(Error::Invalid(_))));
    assert!(matches!(e2ee_with_zip.decode(), Err(Error::Invalid(_))));

    let mut e2ee_with_sha_only = upload.clone();
    e2ee_with_sha_only.fab_zip = None;
    e2ee_with_sha_only.fab_compatibility.clear();
    e2ee_with_sha_only.e2ee_assets = Some(Box::new(e2ee_assets.clone()));
    assert!(matches!(e2ee_with_sha_only.check(), Err(Error::Invalid(_))));

    // Private / Link visibility + fab_zip or public_fab_zip_sha256 MUST be refused!
    for non_public in [Visibility::Private, Visibility::Link] {
        let mut non_pub_upload = upload.clone();
        non_pub_upload.visibility = Some(non_public);
        assert!(matches!(non_pub_upload.check(), Err(Error::Invalid(_))));
    }

    // RevisionInfo check refuses E2EE + public_fab_zip_sha256 or fab_compatibility.
    let mut rev_info = RevisionInfo {
        sha256: bytes_hash(b"board"),
        parent: None,
        bytes: 128,
        uploaded_at: 1_765_200_000,
        eco: None,
        e2ee_assets: None,
        public_fab_zip_sha256: Some(zip_sha),
        fab_compatibility: vec![aisler_compat.clone()],
    };
    rev_info.check()?;
    rev_info.e2ee_assets = Some(Box::new(e2ee_assets.clone()));
    assert!(matches!(rev_info.check(), Err(Error::Invalid(_))));
    rev_info.public_fab_zip_sha256 = None;
    assert!(matches!(rev_info.check(), Err(Error::Invalid(_))));

    // SharePage check accepts public fab metadata (Option A: via revision.fab_compatibility)
    // and refuses E2EE + fab metadata or evil URLs.
    let mut share: SharePage = serde_json::from_slice(vectors::SHARE)?;
    share.fab_zip_bytes = Some(zip_bytes.len() as u64);
    share.fab_order_links = links;
    share.revision.fab_compatibility = vec![aisler_compat.clone(), oshpark_compat];
    share.check()?;

    let mut share_dup_compat = share.clone();
    share_dup_compat.revision.fab_compatibility =
        vec![aisler_compat.clone(), aisler_compat.clone()];
    assert!(matches!(share_dup_compat.check(), Err(Error::Invalid(_))));

    let mut share_e2ee = share.clone();
    share_e2ee.e2ee = Some(e2ee_policy.clone());
    assert!(matches!(share_e2ee.check(), Err(Error::Invalid(_))));

    let mut share_e2ee_compat_only = serde_json::from_slice::<SharePage>(vectors::SHARE)?;
    share_e2ee_compat_only.e2ee = Some(e2ee_policy);
    share_e2ee_compat_only.revision.fab_compatibility = vec![aisler_compat];
    assert!(matches!(
        share_e2ee_compat_only.check(),
        Err(Error::Invalid(_))
    ));

    let mut share_huge = share.clone();
    share_huge.fab_zip_bytes = Some(MAX_FAB_ZIP_BYTES as u64 + 1);
    assert!(matches!(share_huge.check(), Err(Error::TooLarge(_))));

    let mut share_evil_link = share;
    share_evil_link.fab_order_links = vec![PublicFabOrderLink {
        provider: FabProviderId::Aisler,
        name: "AISLER".into(),
        region: "EU".into(),
        url: "https://evil.com/phish".into(),
    }];
    assert!(matches!(share_evil_link.check(), Err(Error::Invalid(_))));

    Ok(())
}

#[test]
fn contract_1_14_e2ee_sync_per_asset_envelopes_and_collab_frames() -> Fallible {
    use crate::collab::{COLLAB_WS_TOKEN_HEADER, CollabWsFrame};
    use crate::e2ee::{
        E2EE_ENVELOPE_HEADER, E2EE_REVISION_SCOPE, E2eeBlobAsset, E2eeBlobKind, E2eeProjectInit,
        E2eeRevisionEnvelopes, ProjectE2eePolicy, RecipientKind, WrappedDek, WrappedDekList, aad,
        revision_aad, revision_aad_for_asset,
    };
    use crate::hash::{base64_encode, bytes_hash};
    use crate::ids::BoardSlug;
    use crate::limits::{
        MAX_ACCOUNT_BYTES, MAX_BOM_BYTES, MAX_LIST_BYTES, MAX_PREVIEW_MODEL_BYTES,
        MAX_PROJECT_BYTES, MAX_RENDER_BYTES,
    };
    use crate::project::{
        CreateProjectRequest, ProjectRef, ProjectUpload, RevisionInfo, SharePage,
        UpdateProjectRequest,
    };
    use crate::publish::{EntryName, PublisherSlug, Visibility};
    use crate::route::{Auth, Caching, MEDIA_TYPE, Method};
    use crate::status::codes;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));
    assert_eq!(codes::E2EE_EPOCH_CONFLICT, "e2ee.epoch_conflict");
    assert_eq!(codes::E2EE_REQUIRED, "e2ee.required");
    assert_eq!(codes::E2EE_COLLAB_UNSUPPORTED, "e2ee.collab_unsupported");
    assert_eq!(E2EE_REVISION_SCOPE, "revision");
    assert_eq!(E2EE_ENVELOPE_HEADER, "x-sparksmith-e2ee-envelope");
    assert_eq!(COLLAB_WS_TOKEN_HEADER, "x-sparksmith-ws-token");

    // 1. Committed 1.14 golden vectors round-trip byte-for-byte.
    round_trips::<E2eeRevisionEnvelopes>(vectors::E2EE_REVISION_ENVELOPES)?;
    round_trips::<E2eeProjectInit>(vectors::E2EE_PROJECT_INIT)?;
    round_trips::<Vec<CollabWsFrame>>(vectors::COLLAB_WS_FRAMES)?;

    // 2. S1/S2: expected_epoch on WrappedDekList & ProjectE2eePolicy, multi-epoch retention,
    // and atomic CreateProjectRequest::e2ee_init.
    let init: E2eeProjectInit = serde_json::from_slice(vectors::E2EE_PROJECT_INIT)?;
    init.check()?;
    assert_eq!(init.policy.expected_epoch, Some(0));
    assert_eq!(init.policy.key_epoch, 1);
    assert_eq!(init.deks.expected_epoch, Some(0));
    assert_eq!(init.deks.for_epoch(1).count(), 1);
    assert_eq!(init.deks.for_epoch(2).count(), 0);

    // Historical epochs retained alongside active epoch in WrappedDekList.
    let mut rotated_deks = init.deks.clone();
    rotated_deks.expected_epoch = Some(1);
    rotated_deks.deks.push(WrappedDek {
        recipient_kind: RecipientKind::Account,
        recipient_id: "acct_1".into(),
        key_epoch: 2,
        ephemeral_x25519_pub_b64: "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into(),
        nonce_b64: "BQUFBQUFBQUFBQUF".into(),
        wrapped_key_b64: "BgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYG".into(),
    });
    rotated_deks.check()?;
    assert_eq!(rotated_deks.for_epoch(1).count(), 1);
    assert_eq!(rotated_deks.for_epoch(2).count(), 1);
    let rotated_back: WrappedDekList = serde_json::from_slice(&serde_json::to_vec(&rotated_deks)?)?;
    assert_eq!(rotated_back, rotated_deks);

    let pref = ProjectRef {
        publisher: PublisherSlug::parse("maker").ok_or("pub")?,
        project: EntryName::parse("blinky").ok_or("proj")?,
    };
    let mut create_private_e2ee = CreateProjectRequest {
        publisher: pref.publisher.clone(),
        project: pref.project.clone(),
        title: "Private E2EE Blinky".into(),
        description: String::new(),
        visibility: Visibility::Private,
        org_slug: None,
        licence: None,
        e2ee_init: Some(init.clone()),
    };
    create_private_e2ee.check()?;
    let create_bytes = serde_json::to_vec(&create_private_e2ee)?;
    assert_eq!(
        serde_json::from_slice::<CreateProjectRequest>(&create_bytes)?,
        create_private_e2ee
    );
    assert_eq!(Route::CreateProject.max_request(), MAX_LIST_BYTES);

    // Public project with e2ee_init MUST be refused.
    create_private_e2ee.visibility = Visibility::Public;
    assert!(matches!(
        create_private_e2ee.check(),
        Err(Error::Invalid(_))
    ));

    // Invalid e2ee_init states MUST be refused.
    let mut disabled_init = init.clone();
    disabled_init.policy.enabled = false;
    assert!(matches!(disabled_init.check(), Err(Error::Invalid(_))));

    let mut zero_epoch_init = init.clone();
    zero_epoch_init.policy.key_epoch = 0;
    assert!(matches!(zero_epoch_init.check(), Err(Error::Invalid(_))));

    let mut empty_deks_init = init.clone();
    empty_deks_init.deks.deks.clear();
    assert!(matches!(empty_deks_init.check(), Err(Error::Invalid(_))));

    let mut mismatched_epoch_init = init.clone();
    mismatched_epoch_init.policy.key_epoch = 2;
    assert!(matches!(
        mismatched_epoch_init.check(),
        Err(Error::Invalid(_))
    ));

    // When policy specifies org_escrow_pubkey_b64, deks MUST include an OrgEscrow entry for key_epoch.
    let mut missing_escrow_dek = init;
    missing_escrow_dek.policy.org_escrow_pubkey_b64 =
        Some("BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ=".into());
    assert!(matches!(missing_escrow_dek.check(), Err(Error::Invalid(_))));
    missing_escrow_dek.deks.deks.push(WrappedDek {
        recipient_kind: RecipientKind::OrgEscrow,
        recipient_id: "acme-hw".into(),
        key_epoch: 1,
        ephemeral_x25519_pub_b64: "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into(),
        nonce_b64: "BQUFBQUFBQUFBQUF".into(),
        wrapped_key_b64: "BgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYGBgYG".into(),
    });
    missing_escrow_dek.check()?;

    // 3. S3: ProjectUpload omits visibility/licence/download by default;
    // UpdateProjectRequest carries explicit download toggle.
    let mut minimal_upload: ProjectUpload = serde_json::from_slice(vectors::PROJECT_UPLOAD)?;
    minimal_upload.visibility = None;
    minimal_upload.licence = None;
    minimal_upload.download = None;
    let minimal_json = serde_json::to_string(&minimal_upload)?;
    assert!(!minimal_json.contains("\"visibility\""));
    assert!(!minimal_json.contains("\"licence\""));
    assert!(!minimal_json.contains("\"download\""));
    let minimal_back: ProjectUpload = serde_json::from_str(&minimal_json)?;
    assert_eq!(minimal_back, minimal_upload);
    minimal_back.check()?;

    let patch = UpdateProjectRequest {
        visibility: Some(Visibility::Private),
        download: Some(false),
        ..Default::default()
    };
    patch.check()?;
    let patch_json = serde_json::to_string(&patch)?;
    assert!(patch_json.contains("\"download\":false"));
    assert_eq!(
        serde_json::from_str::<UpdateProjectRequest>(&patch_json)?,
        patch
    );

    // 4. S5: Canonical AAD, E2eeBlobAsset, E2eeRevisionEnvelopes, encrypted_bom_b64.
    assert_eq!(
        revision_aad("maker", "blinky", E2eeBlobKind::Project, 2),
        "sparksmith-e2ee-v1|maker/blinky|revision|project|2"
    );
    assert_eq!(
        revision_aad("maker", "blinky", E2eeBlobKind::PreviewPng, 2),
        aad(
            "maker/blinky",
            E2EE_REVISION_SCOPE,
            E2eeBlobKind::PreviewPng,
            2
        )
    );
    for (asset, wire, kind, max) in [
        (
            E2eeBlobAsset::File,
            "file",
            E2eeBlobKind::Project,
            MAX_PROJECT_BYTES as u64,
        ),
        (
            E2eeBlobAsset::Top,
            "top",
            E2eeBlobKind::PreviewPng,
            MAX_RENDER_BYTES as u64,
        ),
        (
            E2eeBlobAsset::Bottom,
            "bottom",
            E2eeBlobKind::PreviewPng,
            MAX_RENDER_BYTES as u64,
        ),
        (
            E2eeBlobAsset::Model,
            "model",
            E2eeBlobKind::PreviewGlb,
            MAX_PREVIEW_MODEL_BYTES as u64,
        ),
        (E2eeBlobAsset::Bom, "bom", E2eeBlobKind::Bom, MAX_BOM_BYTES),
    ] {
        assert_eq!(asset.as_str(), wire);
        assert_eq!(asset.to_string(), wire);
        assert_eq!(E2eeBlobAsset::parse(wire), Some(asset));
        assert_eq!(asset.blob_kind(), kind);
        assert_eq!(asset.max_bytes(), max);
        assert_eq!(
            revision_aad_for_asset("maker", "blinky", "main", asset, 1),
            format!("sparksmith-e2ee-v2|maker/blinky|board:main|revision|{wire}|{kind}|1")
        );
    }
    // Distinct asset slots sharing `PreviewPng` and distinct boards MUST have distinct AADs.
    assert_ne!(
        revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::Top, 1),
        revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::Bottom, 1)
    );
    assert_ne!(
        revision_aad_for_asset("maker", "blinky", "main", E2eeBlobAsset::File, 1),
        revision_aad_for_asset("maker", "blinky", "sensor", E2eeBlobAsset::File, 1)
    );

    let envs: E2eeRevisionEnvelopes = serde_json::from_slice(vectors::E2EE_REVISION_ENVELOPES)?;
    envs.check()?;
    assert_eq!(envs.for_asset(E2eeBlobAsset::File), Some(&envs.project));
    assert_eq!(envs.for_asset(E2eeBlobAsset::Top), envs.top.as_ref());
    assert_eq!(envs.for_asset(E2eeBlobAsset::Bottom), envs.bottom.as_ref());
    assert_eq!(envs.for_asset(E2eeBlobAsset::Model), envs.model.as_ref());
    assert_eq!(envs.for_asset(E2eeBlobAsset::Bom), envs.bom.as_ref());

    // Wrong blob_kind, mismatched epoch, and reused nonces MUST be rejected.
    let mut bad_kind = envs.clone();
    if let Some(top) = bad_kind.top.as_mut() {
        top.blob_kind = E2eeBlobKind::Project;
    }
    assert!(matches!(bad_kind.check(), Err(Error::Invalid(_))));

    let mut bad_epoch = envs.clone();
    if let Some(model) = bad_epoch.model.as_mut() {
        model.key_epoch = 9;
    }
    assert!(matches!(bad_epoch.check(), Err(Error::Invalid(_))));

    let mut reused_nonce = envs.clone();
    if let Some(bottom) = reused_nonce.bottom.as_mut() {
        bottom.nonce_b64 = reused_nonce.project.nonce_b64.clone();
    }
    assert!(matches!(reused_nonce.check(), Err(Error::Invalid(_))));

    // ProjectUpload with canonical e2ee_assets + encrypted_bom_b64 decodes cleanly.
    let bom_ct = b"encrypted-bom-ciphertext-bytes";
    let mut e2ee_upload = minimal_upload.clone();
    e2ee_upload.fab_compatibility.clear();
    e2ee_upload.e2ee_assets = Some(Box::new(envs.clone()));
    e2ee_upload.encrypted_bom_b64 = Some(base64_encode(bom_ct));
    assert!(e2ee_upload.is_e2ee());
    assert_eq!(e2ee_upload.project_e2ee(), Some(&envs.project));
    e2ee_upload.check()?;
    let decoded = e2ee_upload.decode()?;
    assert_eq!(decoded.encrypted_bom.as_deref(), Some(bom_ct.as_slice()));

    // encrypted_bom_b64 without e2ee_assets.bom rejected.
    let mut bom_no_env = minimal_upload.clone();
    bom_no_env.encrypted_bom_b64 = Some(base64_encode(bom_ct));
    assert!(matches!(bom_no_env.check(), Err(Error::Invalid(_))));

    // Public fab ZIP forbidden when e2ee_assets is set.
    let mut assets_with_fab = e2ee_upload.clone();
    assets_with_fab.public_fab_zip_sha256 = Some(bytes_hash(b"zip"));
    assert!(matches!(assets_with_fab.check(), Err(Error::Invalid(_))));

    // RevisionInfo & SharePage enforce canonical e2ee_assets invariants.
    let mut rev_info = RevisionInfo {
        sha256: bytes_hash(b"rev"),
        parent: None,
        bytes: 128,
        uploaded_at: 1_765_200_000,
        eco: None,
        e2ee_assets: Some(Box::new(envs.clone())),
        public_fab_zip_sha256: None,
        fab_compatibility: Vec::new(),
    };
    rev_info.check()?;
    rev_info.public_fab_zip_sha256 = Some(bytes_hash(b"zip"));
    assert!(matches!(rev_info.check(), Err(Error::Invalid(_))));

    let mut share: SharePage = serde_json::from_slice(vectors::SHARE)?;
    share.revision.e2ee_assets = Some(Box::new(envs));
    share.fab_zip_bytes = Some(128);
    assert!(matches!(share.check(), Err(Error::Invalid(_))));

    // 5. C1: Unified tagged CollabWsFrame variants round-trip cleanly.
    let frames: Vec<CollabWsFrame> = serde_json::from_slice(vectors::COLLAB_WS_FRAMES)?;
    assert_eq!(frames.len(), 4);
    assert!(matches!(frames[0], CollabWsFrame::Op(_)));
    assert!(matches!(frames[1], CollabWsFrame::Presence(_)));
    assert!(matches!(
        &frames[2],
        CollabWsFrame::Leave { session_id } if session_id == "sess-1"
    ));
    assert!(matches!(
        &frames[3],
        CollabWsFrame::Error { code, .. } if code == codes::COLLAB_READ_ONLY
    ));
    // Verify wire discriminator field is `"type"`.
    let leave_json = serde_json::to_string(&frames[2])?;
    assert_eq!(leave_json, r#"{"type":"leave","session_id":"sess-1"}"#);
    // Reject untagged frames (no `"type"` discriminator).
    assert!(serde_json::from_slice::<CollabWsFrame>(vectors::COLLAB_OP).is_err());

    // 6. S4/C2/C3 & S5 routes: BoardRevision and BoardE2eeBlob.
    let board = BoardSlug::parse("esc").ok_or("board")?;
    let sha =
        ContentHash::parse("24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93")
            .ok_or("sha")?;

    let rev_route = Route::BoardRevision(pref.clone(), board.clone(), sha);
    assert_eq!(rev_route.method(), Method::Get);
    assert_eq!(
        rev_route.target(),
        format!("/v1/projects/maker/blinky/boards/esc/revisions/{sha}")
    );
    assert_eq!(rev_route.auth(), Auth::WhenSignedIn);
    assert_eq!(rev_route.caching(), Caching::ImmutablePrivate);
    assert_eq!(rev_route.max_request(), 0);
    assert_eq!(rev_route.max_reply(), MAX_ACCOUNT_BYTES);
    assert_eq!(rev_route.reply_media_type(), MEDIA_TYPE);
    assert_eq!(
        Route::parse("GET", &rev_route.target()).map_err(|e| format!("{e:?}"))?,
        rev_route
    );
    assert!(Route::parse("POST", &rev_route.target()).is_err());

    for asset in E2eeBlobAsset::ALL {
        let blob_route = Route::BoardE2eeBlob(pref.clone(), board.clone(), sha, asset);
        assert_eq!(blob_route.method(), Method::Get);
        assert_eq!(
            blob_route.target(),
            format!("/v1/web/projects/maker/blinky/boards/esc/e2ee/blobs/{sha}/{asset}")
        );
        assert_eq!(blob_route.auth(), Auth::Required);
        assert_eq!(blob_route.caching(), Caching::Never);
        assert_eq!(blob_route.max_request(), 0);
        assert_eq!(blob_route.max_reply(), asset.max_bytes());
        assert_eq!(blob_route.reply_media_type(), "application/octet-stream");
        assert_eq!(
            Route::parse("GET", &blob_route.target()).map_err(|e| format!("{e:?}"))?,
            blob_route
        );
    }
    assert!(
        Route::parse(
            "GET",
            &format!("/v1/web/projects/maker/blinky/boards/esc/e2ee/blobs/{sha}/bad")
        )
        .is_err()
    );
    // Ensure policy expected_epoch round-trips cleanly.
    let policy_with_expected = ProjectE2eePolicy {
        enabled: true,
        allow_browser_preview: true,
        key_epoch: 2,
        org_escrow_pubkey_b64: None,
        expected_epoch: Some(1),
    };
    policy_with_expected.check()?;
    assert_eq!(
        serde_json::from_slice::<ProjectE2eePolicy>(&serde_json::to_vec(&policy_with_expected)?)?,
        policy_with_expected
    );

    // Featured public example projects filter & sort on GET /v1/projects (1.14).
    let featured_query = crate::project::PublicProjectsQuery::featured_examples(12);
    let featured_route = Route::PublicProjects(featured_query);
    assert_eq!(featured_route.method(), Method::Get);
    assert_eq!(featured_route.auth(), Auth::Public);
    assert_eq!(
        featured_route.target(),
        "/v1/projects?limit=12&offset=0&sort=featured&featured=true"
    );
    assert_eq!(
        Route::parse("GET", &featured_route.target()).map_err(|e| format!("{e:?}"))?,
        featured_route
    );
    assert!(Route::parse("GET", "/v1/projects?featured=yes").is_err());
    assert!(Route::parse("GET", "/v1/projects?sort=bogus").is_err());

    let mut featured_reply: crate::project::PublicProjectsReply =
        serde_json::from_slice(vectors::PUBLIC_PROJECTS)?;
    featured_reply.check()?;
    assert!(!featured_reply.rows[0].featured);
    assert!(featured_reply.rows[0].description.is_empty());
    featured_reply.rows[0].featured = true;
    featured_reply.rows[0].featured_order = Some(0);
    featured_reply.rows[0].description =
        "4-layer ESP32-S31 dev board with USB-C 90 ohm differential pair.".into();
    featured_reply.rows[0].layers = Some(4);
    featured_reply.rows[0].part_count = Some(20);
    featured_reply.check()?;
    assert_eq!(
        featured_reply.rows[0].project_download_route().path(),
        format!(
            "/v1/share/{}/{}/project.sparksmith",
            featured_reply.rows[0].project.publisher, featured_reply.rows[0].project.project
        )
    );
    let rt_featured: crate::project::PublicProjectsReply =
        serde_json::from_slice(&serde_json::to_vec(&featured_reply)?)?;
    assert_eq!(rt_featured, featured_reply);

    Ok(())
}

#[test]
fn contract_v1_15_collab_replay_and_board_scoped_review_state() -> Fallible {
    use crate::collab::{CollabJoinReply, CollabRole, CollabWsFrame};
    use crate::ids::BoardSlug;
    use crate::project::{BoardSummary, ProjectRef};
    use crate::publish::Visibility;
    use crate::review::{WorkspaceReviewCounts, WorkspaceRole, WorkspaceSummary};
    use crate::status::codes;

    assert_eq!(crate::version::MINOR, 17);
    assert_eq!(codes::COLLAB_RESYNC_REQUIRED, "collab.resync_required");
    assert_eq!(codes::BOARD_AMBIGUOUS, "project.board_ambiguous");
    assert_eq!(codes::E2EE_COLLAB_UNSUPPORTED, "e2ee.collab_unsupported");
    assert_eq!(
        codes::E2EE_ASSEMBLY_UNSUPPORTED,
        "e2ee.assembly_unsupported"
    );

    let pref = ProjectRef {
        publisher: crate::publish::PublisherSlug::parse("acme").ok_or("pub")?,
        project: crate::publish::EntryName::parse("sensor-pod").ok_or("proj")?,
    };
    let hash = ContentHash([0xAB; 32]);

    // Empty room: seq == 0, journal_min_seq == 0.
    let empty_room = CollabJoinReply {
        room_id: "room-1".into(),
        project: pref.clone(),
        board: BoardSlug::main(),
        role: CollabRole::Owner,
        base_revision: hash,
        seq: 0,
        replay_from_seq: 0,
        journal_min_seq: 0,
        id_lease: None,
        session_id: "s-1".into(),
        ws_token: None,
        participants: Vec::new(),
        max_editors: 4,
    };
    assert!(empty_room.can_replay_from(0));
    assert!(!empty_room.can_replay_from(1));

    // Negative clean-break checks: omitting board, replay_from_seq, or journal_min_seq fails.
    let missing_board = format!(
        r#"{{"room_id":"r","project":{{"publisher":"acme","project":"sensor-pod"}},"role":"owner","base_revision":"{hash}","seq":0,"replay_from_seq":0,"journal_min_seq":0,"session_id":"s-1"}}"#
    );
    assert!(serde_json::from_str::<CollabJoinReply>(&missing_board).is_err());
    let missing_replay = format!(
        r#"{{"room_id":"r","project":{{"publisher":"acme","project":"sensor-pod"}},"board":"main","role":"owner","base_revision":"{hash}","seq":0,"journal_min_seq":0,"session_id":"s-1"}}"#
    );
    assert!(serde_json::from_str::<CollabJoinReply>(&missing_replay).is_err());
    let missing_min_seq = format!(
        r#"{{"room_id":"r","project":{{"publisher":"acme","project":"sensor-pod"}},"board":"main","role":"owner","base_revision":"{hash}","seq":0,"replay_from_seq":0,"session_id":"s-1"}}"#
    );
    assert!(serde_json::from_str::<CollabJoinReply>(&missing_min_seq).is_err());

    // Late join on room base_revision after 3 ops (untruncated journal: min == 1).
    let untruncated = CollabJoinReply {
        seq: 3,
        replay_from_seq: 0,
        journal_min_seq: 1,
        ..empty_room.clone()
    };
    assert!(untruncated.can_replay_from(0));
    assert!(untruncated.can_replay_from(1));
    assert!(untruncated.can_replay_from(3));
    assert!(!untruncated.can_replay_from(4));

    // Truncated journal (evicted ops 1..=4, retained 5..=8): seq 0..3 cannot replay; 4..=8 can.
    let truncated = CollabJoinReply {
        seq: 8,
        replay_from_seq: 0,
        journal_min_seq: 5,
        ..empty_room.clone()
    };
    assert!(!truncated.can_replay_from(0));
    assert!(!truncated.can_replay_from(3));
    assert!(truncated.can_replay_from(4));
    assert!(truncated.can_replay_from(8));
    assert!(!truncated.can_replay_from(9));

    // Wire roundtrip of CollabJoinReply + collab.resync_required WS error frame.
    let rt_join: CollabJoinReply = serde_json::from_slice(&serde_json::to_vec(&untruncated)?)?;
    assert_eq!(rt_join, untruncated);
    let resync_frame: CollabWsFrame<serde_json::Value> = CollabWsFrame::Error {
        code: codes::COLLAB_RESYNC_REQUIRED.into(),
        message: "room journal truncated; resync snapshot required".into(),
    };
    let rt_frame: CollabWsFrame<serde_json::Value> =
        serde_json::from_slice(&serde_json::to_vec(&resync_frame)?)?;
    assert_eq!(rt_frame, resync_frame);

    // Board-scoped vs project-wide WorkspaceSummary & BoardSummary review counts.
    let sensor = BoardSlug::parse("sensor").ok_or("sensor slug")?;
    let ws = WorkspaceSummary {
        project: pref,
        visibility: Visibility::Private,
        licence: None,
        role: WorkspaceRole::Owner,
        board: Some(sensor.clone()),
        latest: None,
        revisions: 5,
        open_notes: 1,
        total_notes: 3,
        docs: 1,
        latest_reviews: WorkspaceReviewCounts {
            approved: 1,
            changes_requested: 0,
        },
        project_reviews: Some(WorkspaceReviewCounts {
            approved: 4,
            changes_requested: 1,
        }),
    };
    let rt_ws: WorkspaceSummary = serde_json::from_slice(&serde_json::to_vec(&ws)?)?;
    assert_eq!(rt_ws, ws);

    let board_summary = BoardSummary {
        board: sensor,
        title: "Sensor".into(),
        role: "Daughterboard".into(),
        substrate: crate::assembly::BoardSubstrateKind::Rigid,
        quantity_per_unit: 1,
        latest_sha256: Some(hash),
        latest_uploaded_at: Some(1_765_200_000),
        revisions: 2,
        open_notes: 0,
        approved_reviews: 3,
        latest_reviews: Some(WorkspaceReviewCounts {
            approved: 1,
            changes_requested: 0,
        }),
    };
    let rt_board: BoardSummary = serde_json::from_slice(&serde_json::to_vec(&board_summary)?)?;
    assert_eq!(rt_board, board_summary);

    Ok(())
}

#[test]
fn contract_1_16_fab_compatibility_note_severity_recovery_and_snapshot_shares() -> Fallible {
    use crate::e2ee::{
        ARGON2ID_64M_V1_PROFILE, AccountE2eeKeys, E2eeBlobAsset, PasskeyChallengeOperation,
        PasskeyChallengeReply, PasskeyChallengeRequest, PasskeyVerifyReply, PasskeyVerifyRequest,
        RecoverySlotKind, account_recovery_context, account_recovery_slot_aad,
    };
    use crate::fab_order::{FabCompatibilityEntry, check_fab_compatibility_list};
    use crate::hash::{base64_encode, base64url_decode, base64url_encode};
    use crate::ids::BoardSlug;
    use crate::limits::{MAX_FAB_FAILURE_SUMMARIES, MAX_FAB_PROVIDERS, MAX_SNAPSHOT_LIFETIME_SECS};
    use crate::project::{ProjectRef, SharePage};
    use crate::publish::{EntryName, PublisherSlug, Text};
    use crate::review::{CreateNoteRequest, NoteSeverity, NoteView, ProjectNote, ReviewDiscipline};
    use crate::route::{Auth, Caching, Method, Route};
    use crate::snapshot::{
        CreateSnapshotShareReply, CreateSnapshotShareRequest, RevokeSnapshotShareReply,
        SNAPSHOT_PIN_PROFILE, SealSnapshotShareReply, SealSnapshotShareRequest,
        SnapshotAssetUploadReply, SnapshotId, SnapshotInfoReply, SnapshotManifest,
        SnapshotManifestAsset, SnapshotManifestEnvelope, SnapshotPinAuthFinishReply,
        SnapshotPinAuthFinishRequest, SnapshotPinAuthStartReply, SnapshotPinAuthStartRequest,
        SnapshotPinEnrollFinishReply, SnapshotPinEnrollFinishRequest, SnapshotPinEnrollStartReply,
        SnapshotPinEnrollStartRequest, SnapshotShareListReply, SnapshotShareState,
        SnapshotUnlockMode, snapshot_asset_aad, snapshot_context, snapshot_manifest_aad,
    };
    use crate::status::codes;

    assert_eq!(crate::version::MAJOR, 1);
    assert_eq!(crate::version::MINOR, 17);

    // 1. Canonical unpadded base64url round-trip & strict non-canonical rejection.
    for len in 0..=35 {
        let raw: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
        let enc = base64url_encode(&raw);
        assert!(!enc.contains('='));
        assert!(!enc.contains('+'));
        assert!(!enc.contains('/'));
        assert_eq!(base64url_decode(&enc), Some(raw));
    }
    assert!(base64url_decode("AAAA=").is_none());
    assert!(base64url_decode("A").is_none());
    assert!(base64url_decode("AB").is_none()); // stray low bits in 2-char quantum

    // 2. FabCompatibilityEntry strict invariants + Option A (no top-level field on SharePage).
    let good_compat = FabCompatibilityEntry {
        provider: "aisler".into(),
        profile_id: "aisler-2-layer".into(),
        profile_name: "AISLER 2-layer".into(),
        compatible: true,
        readback_verified: true,
        failure_count: 0,
        failure_summaries: Vec::new(),
    };
    good_compat.check()?;

    let good_no_profile = FabCompatibilityEntry {
        provider: "oshpark".into(),
        profile_id: String::new(),
        profile_name: String::new(),
        compatible: false,
        readback_verified: false,
        failure_count: 2,
        failure_summaries: vec![Text::new("No 6-layer profile available.").ok_or("text")?],
    };
    good_no_profile.check()?;
    check_fab_compatibility_list(&[good_compat.clone(), good_no_profile.clone()])?;

    // Negative invariants on FabCompatibilityEntry.
    let mut bad_provider = good_compat.clone();
    bad_provider.provider = "AISLER".into();
    assert!(matches!(bad_provider.check(), Err(Error::Invalid(_))));

    let mut bad_empty_profile = good_compat.clone();
    bad_empty_profile.profile_id.clear();
    assert!(matches!(bad_empty_profile.check(), Err(Error::Invalid(_))));

    let mut bad_compat_failures = good_compat.clone();
    bad_compat_failures.failure_count = 1;
    assert!(matches!(
        bad_compat_failures.check(),
        Err(Error::Invalid(_))
    ));

    let mut bad_incompat_readback = good_no_profile.clone();
    bad_incompat_readback.readback_verified = true;
    assert!(matches!(
        bad_incompat_readback.check(),
        Err(Error::Invalid(_))
    ));

    let mut bad_incompat_zero = good_no_profile.clone();
    bad_incompat_zero.failure_count = 0;
    bad_incompat_zero.failure_summaries.clear();
    assert!(matches!(bad_incompat_zero.check(), Err(Error::Invalid(_))));

    let mut bad_summaries_gt_count = good_no_profile.clone();
    bad_summaries_gt_count.failure_count = 1;
    bad_summaries_gt_count.failure_summaries =
        vec![Text::new("a").ok_or("a")?, Text::new("b").ok_or("b")?];
    assert!(matches!(
        bad_summaries_gt_count.check(),
        Err(Error::Invalid(_))
    ));

    let mut too_many_summaries = good_no_profile;
    too_many_summaries.failure_count = (MAX_FAB_FAILURE_SUMMARIES + 1) as u32;
    too_many_summaries.failure_summaries =
        vec![Text::new("err").ok_or("e")?; MAX_FAB_FAILURE_SUMMARIES + 1];
    assert!(matches!(
        too_many_summaries.check(),
        Err(Error::TooLarge(_))
    ));

    let too_many_providers: Vec<FabCompatibilityEntry> = (0..=MAX_FAB_PROVIDERS)
        .map(|i| FabCompatibilityEntry {
            provider: format!("fab-{i}"),
            ..good_compat.clone()
        })
        .collect();
    assert!(matches!(
        check_fab_compatibility_list(&too_many_providers),
        Err(Error::TooLarge(_))
    ));

    // Option A verification: SharePage carries fab_compatibility under `revision`, NEVER at top level.
    let share: SharePage = serde_json::from_slice(vectors::SHARE)?;
    share.check()?;
    let share_val: serde_json::Value = serde_json::to_value(&share)?;
    assert!(share_val.get("fab_compatibility").is_none());
    assert!(share_val.get("compatible_fab_providers").is_none());
    assert!(share_val["revision"]["fab_compatibility"].is_array());

    // 3. NoteSeverity & ReviewDiscipline on CreateNoteRequest & ProjectNote.
    for sev in NoteSeverity::ALL {
        assert_eq!(NoteSeverity::parse(sev.as_str()), Some(sev));
        assert!(!sev.display_label().is_empty());
    }
    let note_vec: ProjectNote = serde_json::from_slice(vectors::PROJECT_NOTE)?;
    assert_eq!(note_vec.discipline, Some(ReviewDiscipline::Ee));
    assert_eq!(note_vec.severity, Some(NoteSeverity::Blocking));
    let req_with_meta = CreateNoteRequest {
        view: NoteView::Layout,
        discipline: Some(ReviewDiscipline::Firmware),
        severity: Some(NoteSeverity::Question),
        body: "Confirm SWD pull-up value".into(),
        ..Default::default()
    };
    req_with_meta.check()?;
    let encoded_req = serde_json::to_string(&req_with_meta)?;
    assert!(encoded_req.contains(r#""discipline":"firmware""#));
    assert!(encoded_req.contains(r#""severity":"question""#));
    assert_eq!(
        serde_json::from_str::<CreateNoteRequest>(&encoded_req)?,
        req_with_meta
    );

    // 4. Browser E2EE Vault (`account-recovery-v1`) WebAuthn + golden vector validation.
    let rec_vec: serde_json::Value = serde_json::from_slice(vectors::ACCOUNT_RECOVERY_V1)?;
    let keys: AccountE2eeKeys =
        serde_json::from_value(rec_vec["expected"]["account_e2ee_keys"].clone())?;
    keys.check()?;
    let rec = keys.recovery.as_ref().ok_or("recovery")?;
    let ctx = account_recovery_context(&rec.account_id, &rec.key_id, &keys.x25519_pub_b64)?;
    assert_eq!(ctx, rec_vec["expected"]["context_c"].as_str().ok_or("c")?);
    assert_eq!(
        account_recovery_slot_aad(
            &rec.account_id,
            &rec.key_id,
            &keys.x25519_pub_b64,
            RecoverySlotKind::Passphrase
        )?,
        rec_vec["expected"]["passphrase_slot_aad"]
            .as_str()
            .ok_or("pass aad")?
    );
    assert_eq!(
        account_recovery_slot_aad(
            &rec.account_id,
            &rec.key_id,
            &keys.x25519_pub_b64,
            RecoverySlotKind::PasskeyPrf
        )?,
        rec_vec["expected"]["passkey_prf_slot_aad"]
            .as_str()
            .ok_or("prf aad")?
    );
    assert_eq!(ARGON2ID_64M_V1_PROFILE, "argon2id-64m-v1");

    // Every invalid descriptor in the shared golden vector MUST be rejected by check().
    let invalid_list = rec_vec["negative_cases"]["invalid_descriptors"]
        .as_array()
        .ok_or("invalid_descriptors")?;
    assert!(!invalid_list.is_empty());
    for item in invalid_list {
        let doc: AccountE2eeKeys = serde_json::from_value(item["document"].clone())?;
        assert!(
            doc.check().is_err(),
            "expected invalid descriptor '{}' to fail check()",
            item["reason"]
        );
    }

    // WebAuthn passkey challenge & verify wire structs.
    let key_id = base64url_encode(&[0x11u8; 16]);
    let cid = base64url_encode(&[0x22u8; 16]);
    let ch_reg = PasskeyChallengeRequest {
        operation: PasskeyChallengeOperation::Register,
        key_id: key_id.clone(),
        credential_id_b64url: None,
    };
    ch_reg.check()?;
    let ch_unlock = PasskeyChallengeRequest {
        operation: PasskeyChallengeOperation::Unlock,
        key_id: key_id.clone(),
        credential_id_b64url: Some(cid.clone()),
    };
    ch_unlock.check()?;
    let ch_bad = PasskeyChallengeRequest {
        operation: PasskeyChallengeOperation::Unlock,
        key_id: key_id.clone(),
        credential_id_b64url: None,
    };
    assert!(ch_bad.check().is_err());

    let ch_reply = PasskeyChallengeReply {
        id: base64url_encode(&[0x33u8; 16]),
        account_id: "acct_1".into(),
        key_id,
        credential_id_b64url: None,
        challenge_b64url: base64url_encode(&[0x44u8; 32]),
        rp_id: "hub.sparksmith.io".into(),
        rp_name: Some("Sparksmith Hub".into()),
        user_handle_b64url: Some(base64url_encode(&[0x55u8; 16])),
        algorithms: vec![-7, -257],
        user_verification: "required".into(),
        expires_at: 1_765_300_060,
    };
    ch_reply.check()?;

    let verify_reg = PasskeyVerifyRequest {
        id: ch_reply.id.clone(),
        credential_id_b64url: cid.clone(),
        client_data_json_b64url: base64url_encode(b"{}"),
        attestation_object_b64url: Some(base64url_encode(b"att")),
        authenticator_data_b64url: None,
        signature_b64url: None,
    };
    verify_reg.check()?;
    let verify_unlock = PasskeyVerifyRequest {
        id: ch_reply.id.clone(),
        credential_id_b64url: cid.clone(),
        client_data_json_b64url: base64url_encode(b"{}"),
        attestation_object_b64url: None,
        authenticator_data_b64url: Some(base64url_encode(b"auth")),
        signature_b64url: Some(base64url_encode(b"sig")),
    };
    verify_unlock.check()?;
    let verify_mixed = PasskeyVerifyRequest {
        attestation_object_b64url: Some(base64url_encode(b"att")),
        ..verify_unlock
    };
    assert!(verify_mixed.check().is_err());
    let verify_reply = PasskeyVerifyReply {
        verified: true,
        credential_id_b64url: cid,
    };
    verify_reply.check()?;

    // 5. Scoped Encrypted Snapshot Shares (`snapshot-v1` + `opaque-v1`) golden vector & routes.
    let snap_vec: serde_json::Value = serde_json::from_slice(vectors::SNAPSHOT_V1)?;
    for case_name in ["fragment_case", "fragment_and_pin_case"] {
        let case = &snap_vec[case_name];
        let info: SnapshotInfoReply = serde_json::from_value(case["expected"]["info"].clone())?;
        info.check()?;
        let env: SnapshotManifestEnvelope =
            serde_json::from_value(case["expected"]["manifest_envelope"].clone())?;
        env.check()?;
        let seal: SealSnapshotShareRequest =
            serde_json::from_value(case["expected"]["seal_request"].clone())?;
        seal.check()?;
        let manifest: SnapshotManifest =
            serde_json::from_value(case["expected"]["manifest"].clone())?;
        manifest.check(&env.manifest_nonce_b64)?;

        let s = snapshot_context(&info.id, &info.snapshot, info.expires_at, info.unlock)?;
        assert_eq!(s, case["expected"]["context_s"].as_str().ok_or("s")?);
        assert_eq!(
            snapshot_manifest_aad(&s),
            case["expected"]["manifest_aad"].as_str().ok_or("m aad")?
        );
        for kind in [E2eeBlobAsset::Top, E2eeBlobAsset::Bom] {
            assert_eq!(
                snapshot_asset_aad(
                    &s,
                    &manifest.publisher,
                    &manifest.project,
                    &manifest.board,
                    &manifest.revision,
                    kind
                )?,
                case["expected"]["asset_aads"][kind.as_str()]
                    .as_str()
                    .ok_or("a aad")?
            );
        }

        // Manifest nonce reused on an asset MUST fail check().
        let mut reused = manifest.clone();
        reused.assets[0].nonce_b64 = env.manifest_nonce_b64.clone();
        assert!(reused.check(&env.manifest_nonce_b64).is_err());
    }

    // Negative SnapshotInfoReply fixtures from snapshot-v1.json MUST fail check().
    for key in [
        "invalid_info_same_id_and_snapshot",
        "invalid_info_fragment_with_pin_profile",
        "invalid_info_pin_missing_profile",
    ] {
        let bad: SnapshotInfoReply =
            serde_json::from_value(snap_vec["negative_cases"][key].clone())?;
        assert!(bad.check().is_err(), "{key} must fail check()");
    }

    // Snapshot lifecycle & opaque-v1 wire validation.
    let id = SnapshotId::from_bytes(&[0x11u8; 32]);
    let salt = SnapshotId::from_bytes(&[0x22u8; 32]);
    let board = BoardSlug::parse("sensor").ok_or("board")?;
    let rev =
        ContentHash::parse("24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93")
            .ok_or("rev")?;
    let create_req = CreateSnapshotShareRequest {
        board: board.clone(),
        revision: rev,
        assets: vec![E2eeBlobAsset::Top, E2eeBlobAsset::Bom],
        expires_at: 1_765_386_400,
        unlock: SnapshotUnlockMode::FragmentAndPin,
    };
    create_req.check_against_now(1_765_300_000)?;
    assert!(
        create_req
            .check_against_now(1_765_386_400 - MAX_SNAPSHOT_LIFETIME_SECS - 1)
            .is_err()
    );
    let mut dup_assets = create_req;
    dup_assets.assets.push(E2eeBlobAsset::Top);
    assert!(dup_assets.check().is_err());

    CreateSnapshotShareReply {
        id: id.clone(),
        snapshot: salt,
        state: SnapshotShareState::Uploading,
        upload_deadline: 1_765_300_900,
        expires_at: 1_765_386_400,
    }
    .check()?;
    SnapshotAssetUploadReply {
        sha256: rev,
        bytes: 10_816,
    }
    .check()?;
    SealSnapshotShareReply {
        state: SnapshotShareState::Active,
        path: format!("/b/maker/blinky?snapshot={id}"),
        expires_at: 1_765_386_400,
    }
    .check()?;
    assert!(
        SealSnapshotShareReply {
            state: SnapshotShareState::Active,
            path: format!("/b/maker/blinky?snapshot={id}#secret"),
            expires_at: 1_765_386_400,
        }
        .check()
        .is_err()
    );
    SnapshotShareListReply::default().check()?;
    RevokeSnapshotShareReply {
        state: SnapshotShareState::Revoked,
        revoked_at: 1_765_300_600,
    }
    .check()?;

    // opaque-v1 wire messages
    assert_eq!(SNAPSHOT_PIN_PROFILE, "opaque-v1");
    let msg = base64_encode(&[0xaa; 64]);
    let tok = base64url_encode(&[0xbb; 16]);
    SnapshotPinEnrollStartRequest {
        registration_request_b64: msg.clone(),
    }
    .check()?;
    SnapshotPinEnrollStartReply {
        enrollment: tok.clone(),
        registration_response_b64: msg.clone(),
        expires_at: 1_765_300_060,
    }
    .check()?;
    SnapshotPinEnrollFinishRequest {
        enrollment: tok.clone(),
        registration_record_b64: msg.clone(),
    }
    .check()?;
    assert!(
        SnapshotPinEnrollFinishReply {
            pin_registered: true
        }
        .pin_registered
    );
    SnapshotPinAuthStartRequest {
        ke1_b64: msg.clone(),
    }
    .check()?;
    SnapshotPinAuthStartReply {
        attempt: tok.clone(),
        ke2_b64: msg.clone(),
        expires_at: 1_765_300_060,
    }
    .check()?;
    SnapshotPinAuthFinishRequest {
        attempt: tok,
        ke3_b64: msg,
    }
    .check()?;
    SnapshotPinAuthFinishReply {
        verified: true,
        expires_at: 1_765_300_300,
    }
    .check()?;

    // Verify all 14 new 1.16 routes round-trip via Route::parse with exact Auth & Caching.
    let pref = ProjectRef {
        publisher: PublisherSlug::parse("maker").ok_or("pub")?,
        project: EntryName::parse("blinky").ok_or("proj")?,
    };
    let routes_1_16 = [
        (
            Route::AccountE2eePasskeyChallenges,
            Method::Post,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::AccountE2eePasskeyVerify,
            Method::Post,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::ProjectShares(pref.clone()),
            Method::Get,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::CreateProjectShare(pref.clone()),
            Method::Post,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::ProjectShare(pref.clone(), id.clone()),
            Method::Delete,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::ProjectShareAsset(pref.clone(), id.clone(), board.clone(), E2eeBlobAsset::Top),
            Method::Put,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::ProjectShareSeal(pref.clone(), id.clone()),
            Method::Post,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::ProjectSharePinStart(pref.clone(), id.clone()),
            Method::Post,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::ProjectSharePinFinish(pref, id.clone()),
            Method::Post,
            Auth::Required,
            Caching::Never,
        ),
        (
            Route::SnapshotInfo(id.clone()),
            Method::Get,
            Auth::Public,
            Caching::Never,
        ),
        (
            Route::SnapshotManifest(id.clone()),
            Method::Get,
            Auth::Public,
            Caching::Never,
        ),
        (
            Route::SnapshotAsset(id.clone(), board, E2eeBlobAsset::Top),
            Method::Get,
            Auth::Public,
            Caching::Never,
        ),
        (
            Route::SnapshotPinStart(id.clone()),
            Method::Post,
            Auth::Public,
            Caching::Never,
        ),
        (
            Route::SnapshotPinFinish(id),
            Method::Post,
            Auth::Public,
            Caching::Never,
        ),
    ];
    for (route, method, auth, caching) in &routes_1_16 {
        assert_eq!(route.method(), *method);
        assert_eq!(route.auth(), *auth);
        assert_eq!(route.caching(), *caching);
        let parsed = Route::parse(route.method().as_str(), &route.target())
            .map_err(|e| format!("failed to parse {}: {e:?}", route.target()))?;
        assert_eq!(parsed, *route);
    }

    // Error codes exist with exact wire spelling.
    assert_eq!(codes::E2EE_RECOVERY_CONFLICT, "e2ee.recovery_conflict");
    assert_eq!(codes::E2EE_RECOVERY_UNVERIFIED, "e2ee.recovery_unverified");
    assert_eq!(codes::SNAPSHOT_EXPIRED, "snapshot.expired");
    assert_eq!(codes::SNAPSHOT_REVOKED, "snapshot.revoked");
    assert_eq!(codes::SNAPSHOT_SEAL_CONFLICT, "snapshot.seal_conflict");
    assert_eq!(codes::SNAPSHOT_PIN_REQUIRED, "snapshot.pin_required");

    // Verify SnapshotAsset returns application/octet-stream.
    let asset_route = &routes_1_16[11].0;
    assert_eq!(asset_route.reply_media_type(), "application/octet-stream");

    let _ = SnapshotManifestAsset {
        asset: E2eeBlobAsset::Top,
        nonce_b64: base64_encode(&[0u8; 12]),
        sha256: rev,
        bytes: 16,
    };
    Ok(())
}

#[test]
fn org_files_contract_v1_17() -> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::limits::{MAX_ORG_FILE_BYTES, MAX_ORG_FILE_PATH_BYTES};
    use crate::org::OrgSlug;
    use crate::org_files::{
        OrgFileDeleteQuery, OrgFileDownloadQuery, OrgFileEntry, OrgFileHistoryResponse,
        OrgFilePath, OrgFileRevertRequest, OrgFileRevision, OrgFileUploadQuery,
        OrgFilesListResponse,
    };
    use crate::route::{Auth, Caching, Method, Route};
    use crate::status::codes;

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 17));
    assert_eq!(codes::ORG_FILES_CONFLICT, "org_files.conflict");
    assert_eq!(MAX_ORG_FILE_BYTES, 50 * 1024 * 1024);
    assert_eq!(MAX_ORG_FILE_PATH_BYTES, 256);

    // 1. Valid OrgFilePath cases.
    let p_root = OrgFilePath::parse("readme.md")?;
    assert_eq!(p_root.as_str(), "readme.md");
    assert_eq!(p_root.file_name(), "readme.md");
    assert_eq!(p_root.parent_dir(), None);

    let p_nested = OrgFilePath::parse("datasheets/mcu/STM32 H743 Rev9.pdf")?;
    assert_eq!(p_nested.file_name(), "STM32 H743 Rev9.pdf");
    assert_eq!(p_nested.parent_dir(), Some("datasheets/mcu"));
    assert_eq!(
        p_nested.segments().collect::<Vec<_>>(),
        vec!["datasheets", "mcu", "STM32 H743 Rev9.pdf"]
    );

    let max_ok = "a".repeat(MAX_ORG_FILE_PATH_BYTES);
    assert!(OrgFilePath::parse(&max_ok).is_ok());

    // 2. Traversal, normalization & control character rejections.
    let bad_paths = [
        "",
        "/",
        "/etc/passwd",
        "datasheets/",
        "datasheets//stm32.pdf",
        ".",
        "..",
        "../secret.pdf",
        "datasheets/../secret.pdf",
        "datasheets/./stm32.pdf",
        "./stm32.pdf",
        "datasheets\\stm32.pdf",
        "datasheets/foo\0bar.pdf",
        "datasheets/foo\nbar.pdf",
        "datasheets/foo\rbar.pdf",
        "datasheets/foo\x1fbar.pdf",
        "datasheets/foo\x7fbar.pdf",
    ];
    for bad in bad_paths {
        assert!(
            OrgFilePath::parse(bad).is_err(),
            "OrgFilePath must reject {bad:?}"
        );
        let json_str = serde_json::to_string(bad)?;
        assert!(
            serde_json::from_str::<OrgFilePath>(&json_str).is_err(),
            "serde must reject invalid OrgFilePath {bad:?}"
        );
    }
    let too_long = "a".repeat(MAX_ORG_FILE_PATH_BYTES + 1);
    assert!(OrgFilePath::parse(&too_long).is_err());

    // 3. Golden vector wire round-trip.
    #[derive(serde::Deserialize)]
    struct OrgFilesVector {
        list: OrgFilesListResponse,
        history: OrgFileHistoryResponse,
        revert_request: OrgFileRevertRequest,
        deleted_revision: OrgFileRevision,
    }
    let vec_doc: OrgFilesVector = serde_json::from_slice(crate::vectors::ORG_FILES_V1)?;
    assert_eq!(vec_doc.list.org_slug, "acme-hw");
    assert_eq!(vec_doc.list.files.len(), 1);
    assert_eq!(vec_doc.list.files[0].path, "datasheets/stm32h743.pdf");
    assert_eq!(vec_doc.list.files[0].latest_rev, 2);
    assert_eq!(vec_doc.history.revisions.len(), 2);
    assert_eq!(vec_doc.history.revisions[1].message, None);
    assert!(!vec_doc.history.revisions[1].deleted);
    assert!(vec_doc.deleted_revision.deleted);
    vec_doc.revert_request.check()?;

    // Verify optional fields omit when None and deleted defaults to false.
    let minimal_rev: OrgFileRevision = serde_json::from_str(
        r#"{"rev":1,"sha256":"2222222222222222222222222222222222222222222222222222222222222222","size_bytes":10,"mime_type":"text/plain","created_by":"alice","created_at":"2026-12-18T00:00:00Z"}"#,
    )?;
    assert_eq!(minimal_rev.message, None);
    assert!(!minimal_rev.deleted);
    let minimal_json = serde_json::to_string(&minimal_rev)?;
    assert!(!minimal_json.contains("\"message\""));

    let entry_roundtrip: OrgFileEntry =
        serde_json::from_slice(&serde_json::to_vec(&vec_doc.list.files[0])?)?;
    assert_eq!(entry_roundtrip, vec_doc.list.files[0]);

    let mut bad_revert = vec_doc.revert_request.clone();
    bad_revert.path = "../escape.pdf".into();
    assert!(bad_revert.check().is_err());
    let mut bad_rev_zero = vec_doc.revert_request;
    bad_rev_zero.target_rev = 0;
    assert!(bad_rev_zero.check().is_err());

    // 4. All 6 routes: exact path, query, method, auth, caching, limits & round-trip parse.
    let org = OrgSlug::parse("acme-hw").ok_or("org slug")?;
    let rel = OrgFilePath::parse("datasheets/stm32.pdf")?;
    let routes_1_17 = [
        (
            Route::OrgFiles(org.clone()),
            Method::Get,
            "/v1/orgs/acme-hw/files",
            Auth::Required,
            Caching::Never,
            0u64,
            crate::limits::MAX_LIST_BYTES,
        ),
        (
            Route::OrgFileUpload(
                org.clone(),
                OrgFileUploadQuery {
                    path: rel.clone(),
                    expected_rev: Some(0),
                    message: Some("Initial datasheet".into()),
                    mime_type: Some("application/pdf".into()),
                },
            ),
            Method::Put,
            "/v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&expected_rev=0&message=Initial%20datasheet&mime_type=application%2Fpdf",
            Auth::Required,
            Caching::Never,
            MAX_ORG_FILE_BYTES,
            crate::limits::MAX_ACCOUNT_BYTES,
        ),
        (
            Route::OrgFileDownload(
                org.clone(),
                OrgFileDownloadQuery {
                    path: rel.clone(),
                    rev: None,
                },
            ),
            Method::Get,
            "/v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf",
            Auth::Required,
            Caching::Never,
            0u64,
            MAX_ORG_FILE_BYTES,
        ),
        (
            Route::OrgFileDownload(
                org.clone(),
                OrgFileDownloadQuery {
                    path: rel.clone(),
                    rev: Some(2),
                },
            ),
            Method::Get,
            "/v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&rev=2",
            Auth::Required,
            Caching::ImmutablePrivate,
            0u64,
            MAX_ORG_FILE_BYTES,
        ),
        (
            Route::OrgFileHistory(org.clone(), rel.clone()),
            Method::Get,
            "/v1/orgs/acme-hw/files/history?path=datasheets%2Fstm32.pdf",
            Auth::Required,
            Caching::Never,
            0u64,
            crate::limits::MAX_LIST_BYTES,
        ),
        (
            Route::OrgFileRevert(org.clone()),
            Method::Post,
            "/v1/orgs/acme-hw/files/revert",
            Auth::Required,
            Caching::Never,
            crate::limits::MAX_ACCOUNT_BYTES,
            crate::limits::MAX_ACCOUNT_BYTES,
        ),
        (
            Route::OrgFileDelete(
                org,
                OrgFileDeleteQuery {
                    path: rel,
                    expected_rev: Some(2),
                    message: Some("Obsolete".into()),
                },
            ),
            Method::Delete,
            "/v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&expected_rev=2&message=Obsolete",
            Auth::Required,
            Caching::Never,
            0u64,
            crate::limits::MAX_ACCOUNT_BYTES,
        ),
    ];

    for (route, method, expected_target, auth, caching, max_req, max_rep) in &routes_1_17 {
        assert_eq!(route.method(), *method);
        assert_eq!(route.target(), *expected_target);
        assert_eq!(route.auth(), *auth);
        assert_eq!(route.caching(), *caching);
        assert_eq!(route.max_request(), *max_req);
        assert_eq!(route.max_reply(), *max_rep);
        let parsed = Route::parse(method.as_str(), expected_target)
            .map_err(|e| format!("failed to parse {expected_target}: {e:?}"))?;
        assert_eq!(parsed, *route);
    }
    assert_eq!(
        routes_1_17[2].0.reply_media_type(),
        "application/octet-stream"
    );

    // Invalid query rejections on org files routes.
    assert!(
        Route::parse(
            "GET",
            "/v1/orgs/acme-hw/files/content?path=..%2Fetc%2Fpasswd"
        )
        .is_err()
    );
    assert!(Route::parse("GET", "/v1/orgs/acme-hw/files/content?path=a.pdf&rev=0").is_err());
    assert!(Route::parse("PUT", "/v1/orgs/acme-hw/files/content").is_err());
    assert!(Route::parse("GET", "/v1/orgs/acme-hw/files/history").is_err());
    assert!(
        Route::parse(
            "DELETE",
            "/v1/orgs/acme-hw/files/content?path=a.pdf&expected_rev=bad"
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn v035_w1d_ai_codes_share_board_and_e2ee_strict_base64_checks() -> Fallible {
    use crate::e2ee::{E2eeEnvelope, ProjectE2eePolicy, WrappedDek};
    use crate::ids::BoardSlug;
    use crate::project::SharePage;
    use crate::status::codes;

    // 1. X-08: all relay/hub AI and project error codes live in status::codes.
    assert_eq!(codes::AI_INVALID_PROJECT, "ai.invalid_project");
    assert_eq!(codes::AI_UPSTREAM, "ai.upstream");
    assert_eq!(codes::AI_UPSTREAM_CREDITS, "ai.upstream_credits");
    assert_eq!(codes::AI_CREDITS_ERROR, "ai.credits_error");
    assert_eq!(codes::AI_MODEL, "ai.model");
    assert_eq!(codes::AI_RESERVATION_UNKNOWN, "ai.reservation_unknown");
    assert_eq!(codes::AI_PLAN_MODE_LOCKED, "ai.plan_mode_locked");
    assert_eq!(codes::PROJECT_NOT_FOUND, "project.not_found");

    // 2. R2 CONTRACT-P1-1: E2eeEnvelope, WrappedDek, and ProjectE2eePolicy enforce
    // exact canonical Base64 decoded byte lengths.
    let mut env: E2eeEnvelope = serde_json::from_slice(vectors::E2EE_ENVELOPE)?;
    env.check()?;
    env.nonce_b64 = "not!valid!base64".into();
    assert!(matches!(env.check(), Err(Error::Invalid(_))));
    // 11-byte nonce (too short for 96-bit AES-GCM).
    env.nonce_b64 = base64_encode(&[1u8; 11]);
    assert!(matches!(env.check(), Err(Error::Invalid(_))));

    let deks: crate::e2ee::WrappedDekList = serde_json::from_slice(vectors::WRAPPED_DEK_LIST)?;
    let valid_dek: WrappedDek = deks.deks[0].clone();
    valid_dek.check()?;
    let mut bad_pub = valid_dek.clone();
    bad_pub.ephemeral_x25519_pub_b64 = base64_encode(&[2u8; 31]);
    assert!(matches!(bad_pub.check(), Err(Error::Invalid(_))));
    let mut bad_nonce = valid_dek.clone();
    bad_nonce.nonce_b64 = base64_encode(&[3u8; 16]);
    assert!(matches!(bad_nonce.check(), Err(Error::Invalid(_))));
    let mut bad_wrapped = valid_dek;
    bad_wrapped.wrapped_key_b64 = base64_encode(&[4u8; 32]);
    assert!(matches!(bad_wrapped.check(), Err(Error::Invalid(_))));

    let mut policy: ProjectE2eePolicy = serde_json::from_slice(vectors::PROJECT_E2EE_POLICY)?;
    policy.check()?;
    policy.org_escrow_pubkey_b64 = Some(base64_encode(&[5u8; 16]));
    assert!(matches!(policy.check(), Err(Error::Invalid(_))));

    // 3. SharePage always serializes `board` on the wire and defaults to `main` if omitted.
    let mut share: SharePage = serde_json::from_slice(vectors::SHARE)?;
    assert_eq!(share.board, BoardSlug::main());
    let serialized = serde_json::to_string(&share)?;
    assert!(serialized.contains("\"board\":\"main\""), "{serialized}");
    let sensor = BoardSlug::parse("sensor").ok_or("board slug")?;
    share.board = sensor.clone();
    let sensor_json = serde_json::to_string(&share)?;
    assert!(
        sensor_json.contains("\"board\":\"sensor\""),
        "{sensor_json}"
    );
    let sensor_back: SharePage = serde_json::from_str(&sensor_json)?;
    assert_eq!(sensor_back.board, sensor);
    // Omitting `board` in an older wire payload defaults to `main`.
    let without_board = serialized.replace("\"board\":\"main\",", "");
    let defaulted: SharePage = serde_json::from_str(&without_board)?;
    assert_eq!(defaulted.board, BoardSlug::main());

    Ok(())
}

#[test]
fn xr1_e2ee_envelope_version_2_rejects_v1_with_version_error() -> Fallible {
    use crate::e2ee::{E2EE_ENVELOPE_VERSION, E2eeBlobKind, E2eeCipher, E2eeEnvelope};

    assert_eq!(E2EE_ENVELOPE_VERSION, 2);
    let legacy_v1 = E2eeEnvelope {
        version: 1,
        cipher: E2eeCipher::Aes256Gcm,
        key_epoch: 1,
        nonce_b64: "AAAAAAAAAAAAAAAA".into(),
        blob_kind: E2eeBlobKind::Project,
    };
    let err = legacy_v1
        .check()
        .err()
        .ok_or("expected v1 envelope to be rejected")?;
    assert_eq!(
        err.to_string(),
        "E2EE envelope version 1 is not supported (2 is)"
    );
    Ok(())
}

#[test]
fn f1_guarded_research_doc_upsert_and_delete_wire_contract() -> Fallible {
    use crate::review::{
        DeleteDocQuery, DocPrecondition, DocWriteCondition, ResearchDoc, UpsertDocRequest,
    };

    // 0. ResearchDoc carries monotonic `version` (omitted only in legacy payloads -> 0).
    let versioned_doc_json = r##"{"id":42,"slug":"power-tree","title":"Power Tree","body_md":"# Rails","author_email":"bob@acme.com","version":3,"created_at":1765200100,"updated_at":1765200200,"assets":[]}"##;
    let versioned_doc: ResearchDoc = serde_json::from_str(versioned_doc_json)?;
    assert_eq!(versioned_doc.id, 42);
    assert_eq!(versioned_doc.version, 3);
    assert_eq!(serde_json::to_string(&versioned_doc)?, versioned_doc_json);

    // 1. Create-only request matches Hub's PutDocRequest wire JSON exactly.
    let create = UpsertDocRequest::create("Power Tree", "# Rails");
    assert_eq!(create.check()?, DocWriteCondition::CreateOnly);
    let create_json = serde_json::to_string(&create)?;
    assert_eq!(
        create_json,
        r##"{"title":"Power Tree","body_md":"# Rails","create_only":true}"##
    );
    assert_eq!(
        serde_json::from_str::<UpsertDocRequest>(&create_json)?,
        create
    );

    // 2. Identity + version-guarded update matches Hub's PutDocRequest wire JSON exactly.
    let update = UpsertDocRequest::update("Power Tree", "# Updated", 42, 3, 1_765_200_200);
    assert_eq!(
        update.check()?,
        DocWriteCondition::ExpectedDoc {
            id: 42,
            version: 3,
            updated_at: Some(1_765_200_200),
        }
    );
    let update_json = serde_json::to_string(&update)?;
    assert_eq!(
        update_json,
        r##"{"title":"Power Tree","body_md":"# Updated","expected_id":42,"expected_version":3,"expected_updated_at":1765200200}"##
    );
    assert_eq!(
        serde_json::from_str::<UpsertDocRequest>(&update_json)?,
        update
    );

    // 2b. `expected_id` + `expected_version` without `expected_updated_at` is valid;
    // `expected_version` and `expected_updated_at` are strictly distinct fields.
    let id_ver_only: UpsertDocRequest = serde_json::from_str(
        r##"{"title":"Power Tree","body_md":"# Updated","expected_id":42,"expected_version":3}"##,
    )?;
    assert_eq!(
        id_ver_only.check()?,
        DocWriteCondition::ExpectedDoc {
            id: 42,
            version: 3,
            updated_at: None,
        }
    );
    assert_eq!(id_ver_only.expected_updated_at, None);

    // 3. Unguarded, timestamp-only, partial, zero, or contradictory requests are rejected.
    for bad_json in [
        r##"{"title":"Power Tree","body_md":"# Stale"}"##,
        r##"{"title":"Power Tree","body_md":"# TsOnly","expected_updated_at":1765200200}"##,
        r##"{"title":"Power Tree","body_md":"# VerOnly","expected_version":3}"##,
        r##"{"title":"Power Tree","body_md":"# IdOnly","expected_id":42}"##,
        r##"{"title":"Power Tree","body_md":"# ZeroId","expected_id":0,"expected_version":3}"##,
        r##"{"title":"Power Tree","body_md":"# ZeroVer","expected_id":42,"expected_version":0}"##,
        r##"{"title":"Power Tree","body_md":"# BothId","create_only":true,"expected_id":42}"##,
        r##"{"title":"Power Tree","body_md":"# BothVer","create_only":true,"expected_version":3}"##,
        r##"{"title":"Power Tree","body_md":"# BothTs","create_only":true,"expected_updated_at":1765200200}"##,
    ] {
        let req: UpsertDocRequest = serde_json::from_str(bad_json)?;
        assert!(
            matches!(req.check(), Err(Error::Invalid(_))),
            "expected Invalid for {bad_json}"
        );
    }
    let empty_title = UpsertDocRequest::create("   ", "# Body");
    assert!(matches!(empty_title.check(), Err(Error::Invalid(_))));

    // 4. Identity + version-guarded delete query formats
    // `?expected_id=<id>&expected_version=<ver>&expected_updated_at=<ts>` and refuses
    // missing, zero, or timestamp-only preconditions.
    let del = DeleteDocQuery::if_doc(42, 3, 1_765_200_200);
    assert_eq!(
        del.check()?,
        DocPrecondition {
            id: 42,
            version: 3,
            updated_at: Some(1_765_200_200),
        }
    );
    assert_eq!(
        del.append_to_path("/v1/projects/acme/flight-ctrl/docs/power-tree"),
        "/v1/projects/acme/flight-ctrl/docs/power-tree?expected_id=42&expected_version=3&expected_updated_at=1765200200"
    );
    let del_id_ver_only: DeleteDocQuery =
        serde_json::from_str(r#"{"expected_id":42,"expected_version":3}"#)?;
    assert_eq!(
        del_id_ver_only.check()?,
        DocPrecondition {
            id: 42,
            version: 3,
            updated_at: None,
        }
    );
    assert_eq!(
        del_id_ver_only.append_to_path("/v1/projects/acme/flight-ctrl/docs/power-tree"),
        "/v1/projects/acme/flight-ctrl/docs/power-tree?expected_id=42&expected_version=3"
    );
    for bad_del in [
        DeleteDocQuery::default(),
        DeleteDocQuery {
            expected_id: None,
            expected_version: None,
            expected_updated_at: Some(1_765_200_200),
        },
        DeleteDocQuery {
            expected_id: Some(42),
            expected_version: None,
            expected_updated_at: Some(1_765_200_200),
        },
        DeleteDocQuery {
            expected_id: None,
            expected_version: Some(3),
            expected_updated_at: Some(1_765_200_200),
        },
        DeleteDocQuery::if_doc(0, 3, 1_765_200_200),
        DeleteDocQuery::if_doc(42, 0, 1_765_200_200),
    ] {
        assert!(
            matches!(bad_del.check(), Err(Error::Invalid(_))),
            "expected Invalid for {bad_del:?}"
        );
    }

    Ok(())
}
