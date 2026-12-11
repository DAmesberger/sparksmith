use super::*;
use crate::catalog::synthetic;
use crate::ids::{DefinitionKind, DefinitionRef};
use crate::library::import::project_bundle;
use sparksmith_hub_contract::sign::sign_for_test;

type Fallible = std::result::Result<(), Box<dyn std::error::Error>>;

const PUBLISHER_SEED: [u8; 32] = [7; 32];
const REGISTRY_SEED: [u8; 32] = [9; 32];

fn bundle() -> std::result::Result<Bundle, Box<dyn std::error::Error>> {
    let project = synthetic::project_with_parts(1, &crate::NewBoard::fixture())?;
    let part = project.library.latest_parts()[0];
    let root = DefinitionRef {
        kind: DefinitionKind::Part,
        id: part.id,
        revision: part.revision,
    };
    Ok(project_bundle(&project.library, root, "Fixture")?)
}

fn text<const N: usize>(s: &str) -> std::result::Result<Text<N>, String> {
    Text::new(s).ok_or_else(|| format!("{s} is too long"))
}

/// A manifest of `bundle`, signed by the test publisher.
fn manifest(bundle: &Bundle) -> std::result::Result<Manifest, Box<dyn std::error::Error>> {
    let mut manifest = Manifest {
        format: MANIFEST_FORMAT,
        id: EntryId::parse("maker/ex-r0603").ok_or("id")?,
        version: EntryVersion::parse("1.0.0").ok_or("version")?,
        kind: EntryKind::Part,
        title: text("ExampleCo resistor 0603")?,
        summary: text("")?,
        aliases: vec![text("EX-R0603")?],
        manufacturer: Some(text("ExampleCo")?),
        mpn: Some(text("EX-R0603")?),
        content: Content {
            root: bundle.root,
            records: bundle
                .records
                .iter()
                .map(content_hash)
                .collect::<Result<_>>()?,
            assets: bundle
                .assets
                .iter()
                .map(|a| ContentAsset {
                    sha256: a.hash,
                    media_type: a.media_type.clone(),
                    bytes: a.data.as_slice().len() as u64,
                    licence: None,
                })
                .collect(),
        },
        generators: Vec::new(),
        reference_blocks: Vec::new(),
        licence: Spdx::parse("MIT OR Apache-2.0").ok_or("spdx")?,
        derived: None,
        review: None,
        signatures: Signatures {
            publisher: Signed {
                key: Ed25519Key([0; 32]),
                sig: Ed25519Signature([0; 64]),
            },
            registry: None,
        },
    };
    let (key, sig) = sign_for_test(PUBLISHER_SEED, &manifest.publisher_message()?);
    manifest.signatures.publisher = Signed { key, sig };
    Ok(manifest)
}

/// What the registry does after the gate: previews, review, countersign.
fn countersign(manifest: &mut Manifest) -> Fallible {
    manifest.derived = Some(Derived {
        glb: Some(bytes_hash(b"a model")),
        ..Derived::default()
    });
    manifest.review = Some(ManifestReview {
        trust: Trust::Community,
        at: 1_765_000_000,
    });
    let (key, sig) = sign_for_test(REGISTRY_SEED, &manifest.registry_message()?);
    manifest.signatures.registry = Some(Signed { key, sig });
    Ok(())
}

#[test]
fn a_manifest_has_one_encoding_and_reads_back() -> Fallible {
    let manifest = manifest(&bundle()?)?;
    let bytes = manifest.encode()?;
    assert_eq!(Manifest::decode(&bytes)?, manifest);
    let text = std::str::from_utf8(&bytes)?;
    assert!(text.starts_with("{\"aliases\":"), "keys sorted: {text}");
    assert!(
        !text.contains("\"summary\""),
        "an empty summary is left out"
    );
    // Spaces, another key order, an unknown field or a null are refused.
    let spaced = text.replacen(':', ": ", 1);
    assert!(Manifest::decode(spaced.as_bytes()).is_err());
    let unknown = text.replacen('{', "{\"zzz\":1,", 1);
    assert!(Manifest::decode(unknown.as_bytes()).is_err());
    let null = text.replacen('{', "{\"derived\":null,", 1);
    assert!(Manifest::decode(null.as_bytes()).is_err());
    Ok(())
}

#[test]
fn the_publisher_signs_the_core_and_the_registry_the_rest() -> Fallible {
    let mut manifest = manifest(&bundle()?)?;
    manifest.verify_publisher()?;
    let digest = manifest.digest()?;
    countersign(&mut manifest)?;
    // Previews, review and the countersignature leave the core and its
    // digest as the publisher signed them.
    manifest.verify_publisher()?;
    assert_eq!(manifest.digest()?, digest);
    let (registry, _) = sign_for_test(REGISTRY_SEED, b"");
    manifest.verify_registry(&[registry])?;
    let decoded = Manifest::decode(&manifest.encode()?)?;
    decoded.verify_registry(&[registry])?;
    // A key the client does not hold, or any change the registry signed,
    // is refused.
    let (other, _) = sign_for_test([1; 32], b"");
    assert!(manifest.verify_registry(&[other]).is_err());
    let mut changed = manifest.clone();
    changed.review = Some(ManifestReview {
        trust: Trust::Reviewed,
        at: 1_765_000_000,
    });
    assert!(changed.verify_publisher().is_ok());
    assert!(changed.verify_registry(&[registry]).is_err());
    // A change to the core breaks the publisher's signature.
    let mut changed = manifest.clone();
    changed.title = text("Another title")?;
    assert!(changed.verify_publisher().is_err());
    assert_ne!(changed.digest()?, digest);
    Ok(())
}

#[test]
fn the_manifest_names_exactly_its_bundle() -> Fallible {
    let bundle = bundle()?;
    let manifest = manifest(&bundle)?;
    manifest.check_content(&bundle)?;
    let mut other = bundle.clone();
    other.records.reverse();
    assert!(manifest.check_content(&other).is_err(), "record order");
    let mut other = bundle.clone();
    if let Some(record) = other.records.last_mut() {
        record.meta.description.push_str(" (changed)");
    }
    assert!(manifest.check_content(&other).is_err(), "a changed record");
    let mut fewer = manifest.clone();
    fewer.content.records.pop();
    assert!(fewer.check_content(&bundle).is_err());
    Ok(())
}

#[test]
fn a_manifest_out_of_bounds_is_refused() -> Fallible {
    let manifest = manifest(&bundle()?)?;
    let mut other = manifest.clone();
    other.format = 2;
    assert!(matches!(other.check(), Err(Error::Unsupported(m)) if m.contains('2')));
    let mut twice = manifest.clone();
    twice.content.records.push(twice.content.records[0]);
    assert!(twice.check().is_err());
    let mut none = manifest.clone();
    none.content.records.clear();
    assert!(matches!(none.check(), Err(Error::Limit(_))));
    let mut aliases = manifest.clone();
    aliases.aliases = vec![text("a")?; MAX_ALIASES + 1];
    assert!(matches!(aliases.check(), Err(Error::Limit(_))));
    let huge = vec![b' '; usize::try_from(MAX_MANIFEST_BYTES)? + 1];
    assert!(matches!(Manifest::decode(&huge), Err(Error::Limit(_))));
    // A title over its bound does not read at all.
    let long = manifest
        .encode()
        .map(|b| String::from_utf8_lossy(&b).into_owned())?
        .replace("ExampleCo resistor 0603", &"x".repeat(MAX_TITLE + 1));
    assert!(Manifest::decode(long.as_bytes()).is_err());
    Ok(())
}
