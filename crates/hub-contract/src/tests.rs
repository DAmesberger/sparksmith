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
        // Every write carries a sign-in but a legal notice and sign-in
        // itself; nothing an account owns is kept by a shared cache.
        if route.method() != Method::Get && !open.contains(&route) {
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

    assert_eq!((crate::version::MAJOR, crate::version::MINOR), (1, 8));

    // PlanLimits stays backward-compatible with 1.6 JSON (new fields default to 0).
    let legacy_limits: PlanLimits = serde_json::from_str(
        r#"{"private_parts":25,"private_projects":1,"link":false,"storage_bytes":1,"revision_bytes":1,"gate_per_day":20}"#,
    )?;
    assert_eq!(
        (
            legacy_limits.collab_rooms,
            legacy_limits.collab_editors,
            legacy_limits.collab_guest_links,
            legacy_limits.nl_search_per_month,
        ),
        (0, 0, 0, 0)
    );

    // AiSearchInfo stays Copy and backward-compatible with 1.4 JSON.
    fn assert_copy<T: Copy>() {}
    assert_copy::<AiSearchInfo>();
    let legacy_ai_search: AiSearchInfo = serde_json::from_str(r#"{"few_results":1}"#)?;
    assert!(!legacy_ai_search.semantic);
    assert_eq!(legacy_ai_search.included_per_month, None);
    assert_eq!(legacy_ai_search.included_remaining, None);

    // ShardEntry stays backward-compatible with 1.6 JSON and round-trips new fields.
    let legacy_entry: ShardEntry = serde_json::from_str(
        r#"{"lineage":"0000000000000000000000000000a008","id":"maker/ex-r0603","review":"reviewed"}"#,
    )?;
    assert_eq!(legacy_entry.category, None);
    assert!(legacy_entry.aliases.is_empty());
    let mut rich_entry = legacy_entry;
    rich_entry.category = Some("resistors".into());
    rich_entry.aliases = vec!["10k".into(), "0603-10k".into()];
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
    let asset_path = format!("/v1/projects/maker/blinky/collab/assets/{hash}");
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
    use crate::limits::{
        MAX_ACCOUNT_BYTES, MAX_BOM_BYTES, MAX_DOC_ASSET_BYTES, MAX_LIST_BYTES,
        MAX_RESEARCH_DOC_BYTES,
    };
    use crate::org::{BomFormat, OrgDetailReply, OrgSlug, ProgramDetail, ProgramSlug, RolledUpBom};
    use crate::project::ProjectRef;
    use crate::publish::{EntryName, PublisherSlug};
    use crate::review::{
        CreateNoteRequest, CreateReviewRequest, DocSlug, NoteStatus, NoteStatusFilter, NoteView,
        ProjectNote, ResearchDoc, ReviewDecision, ReviewDiscipline, RevisionReview, WorkspaceRole,
        WorkspaceSummary,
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

    // Committed 1.8 wire vectors round-trip cleanly.
    let ws: WorkspaceSummary = serde_json::from_slice(vectors::WORKSPACE_SUMMARY)?;
    assert_eq!(serde_json::to_vec(&ws)?, vectors::WORKSPACE_SUMMARY);
    let note: ProjectNote = serde_json::from_slice(vectors::PROJECT_NOTE)?;
    assert_eq!(serde_json::to_vec(&note)?, vectors::PROJECT_NOTE);
    assert_eq!(note.view, NoteView::Layout);
    assert_eq!(note.status, NoteStatus::Open);
    assert_eq!(note.resolved_at, None);
    let rev: RevisionReview = serde_json::from_slice(vectors::REVISION_REVIEW)?;
    assert_eq!(serde_json::to_vec(&rev)?, vectors::REVISION_REVIEW);
    let doc: ResearchDoc = serde_json::from_slice(vectors::RESEARCH_DOC)?;
    assert_eq!(serde_json::to_vec(&doc)?, vectors::RESEARCH_DOC);
    let org_detail: OrgDetailReply = serde_json::from_slice(vectors::ORG_DETAIL)?;
    assert_eq!(serde_json::to_vec(&org_detail)?, vectors::ORG_DETAIL);
    let prog_detail: ProgramDetail = serde_json::from_slice(vectors::PROGRAM_DETAIL)?;
    assert_eq!(serde_json::to_vec(&prog_detail)?, vectors::PROGRAM_DETAIL);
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

    // All Phase B, Phase C, and AI preference routes parse and round-trip target().
    let pref = ProjectRef {
        publisher: PublisherSlug::parse("acme").ok_or("pub")?,
        project: EntryName::parse("flight-ctrl").ok_or("proj")?,
    };
    let hash =
        ContentHash::parse("24c16ea177f9c605003e2ba4d65a4a287e419d817e4eb393b7a23074d94bfe93")
            .ok_or("hash")?;
    let slug = DocSlug::parse("power-tree").ok_or("doc slug")?;
    let org = OrgSlug::parse("acme-hw").ok_or("org slug")?;
    let prog = ProgramSlug::parse("drone-v2").ok_or("prog slug")?;

    let routes = [
        Route::ProjectWorkspace(pref.clone()),
        Route::ProjectNotes(pref.clone(), None),
        Route::ProjectNotes(pref.clone(), Some(NoteStatusFilter::Open)),
        Route::CreateProjectNote(pref.clone()),
        Route::CreateNoteReply(pref.clone(), 42),
        Route::UpdateNoteStatus(pref.clone(), 42),
        Route::DeleteProjectNote(pref.clone(), 42),
        Route::RevisionReviews(pref.clone(), hash),
        Route::CreateRevisionReview(pref.clone(), hash),
        Route::ProjectDocs(pref.clone()),
        Route::ProjectDoc(pref.clone(), slug.clone()),
        Route::UpsertProjectDoc(pref.clone(), slug.clone()),
        Route::DeleteProjectDoc(pref.clone(), slug.clone()),
        Route::UploadProjectDocAsset(pref.clone(), slug.clone()),
        Route::DownloadProjectDocAsset(pref.clone(), slug.clone(), 7),
        Route::Orgs,
        Route::CreateOrg,
        Route::OrgDetail(org.clone()),
        Route::InviteOrgMember(org.clone()),
        Route::RemoveOrgMember(org.clone(), 9),
        Route::CreateProgram(org.clone()),
        Route::ProgramDetail(org.clone(), prog.clone()),
        Route::AddProgramProject(org.clone(), prog.clone()),
        Route::RemoveProgramProject(org.clone(), prog.clone(), pref.clone()),
        Route::InviteProgramMember(org.clone(), prog.clone()),
        Route::RemoveProgramMember(org.clone(), prog.clone(), 11),
        Route::ProgramBom(org.clone(), prog.clone(), BomFormat::Json),
        Route::ProgramBom(org.clone(), prog.clone(), BomFormat::Csv),
        Route::ProgramDoc(org.clone(), prog.clone(), slug.clone()),
        Route::UpsertProgramDoc(org.clone(), prog.clone(), slug.clone()),
        Route::DeleteProgramDoc(org.clone(), prog.clone(), slug.clone()),
        Route::AccountAiPreferences,
        Route::UpdateAccountAiPreferences,
        Route::ProjectAiPreferences(pref.clone()),
        Route::UpdateProjectAiPreferences(pref.clone()),
    ];
    for route in &routes {
        let parsed = Route::parse(route.method().as_str(), &route.target())
            .map_err(|e| format!("{route:?}: {e:?}"))?;
        assert_eq!(&parsed, route);
        assert_eq!(route.auth(), Auth::Required);
        assert_eq!(route.caching(), Caching::Never);
    }

    // Specific bounds & media types
    let upsert = Route::UpsertProjectDoc(pref.clone(), slug.clone());
    assert_eq!(upsert.max_request(), MAX_RESEARCH_DOC_BYTES);
    assert_eq!(upsert.max_reply(), MAX_LIST_BYTES);
    let upload_asset = Route::UploadProjectDocAsset(pref.clone(), slug.clone());
    assert_eq!(upload_asset.max_request(), MAX_DOC_ASSET_BYTES);
    assert_eq!(upload_asset.max_reply(), MAX_ACCOUNT_BYTES);
    let dl_asset = Route::DownloadProjectDocAsset(pref, slug, 7);
    assert_eq!(dl_asset.max_reply(), MAX_DOC_ASSET_BYTES);
    assert_eq!(dl_asset.reply_media_type(), "application/octet-stream");
    let bom_json = Route::ProgramBom(org.clone(), prog.clone(), BomFormat::Json);
    assert_eq!(bom_json.max_reply(), MAX_BOM_BYTES);
    assert_eq!(bom_json.reply_media_type(), MEDIA_TYPE);
    let bom_csv = Route::ProgramBom(org, prog, BomFormat::Csv);
    assert_eq!(
        bom_csv.target(),
        "/v1/orgs/acme-hw/programs/drone-v2/bom?format=csv"
    );
    assert_eq!(bom_csv.reply_media_type(), CSV_MEDIA_TYPE);
    assert_eq!(bom_csv.method(), Method::Get);

    // Invalid query parameters are refused
    assert!(matches!(
        Route::parse("GET", "/v1/projects/acme/flight-ctrl/notes?status=bogus"),
        Err(Refused::Invalid(_))
    ));
    assert!(matches!(
        Route::parse("GET", "/v1/orgs/acme-hw/programs/drone-v2/bom?format=xml"),
        Err(Refused::Invalid(_))
    ));
    Ok(())
}
