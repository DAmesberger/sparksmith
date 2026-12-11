//! `library.publish_to_registry`: a published project revision and its
//! closure to the online library (registry design §4.1 steps 2–3,
//! `docs/parts-contract.md`, "Publishing").
//!
//! The same steps as `library.publish_to_folder`, with the registry as the
//! library: every member's publish findings must pass, the bundle is
//! `library.promote_preview`'s, the entry manifest names it, the host signs
//! the manifest with the publisher key it keeps and uploads it, and then
//! `library.promote` records the origins as one undo step. The session holds
//! no key and no HTTP client: both are the host's [`OnlineSource`].
//!
//! The call is Ask-class: an agent may propose it and the person confirms,
//! asked in the words of [`confirmation`], which say plainly whether the
//! part becomes public and under which licence.
use super::Session;
use super::online::{NO_REGISTRY, OnlineSource, Publication, refused};
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_core::diagnostics::Stage;
use sparksmith_core::ids::{
    ContentHash, DefinitionKind, DefinitionRef, LibraryId, SourceLineageId,
};
use sparksmith_core::library::bundle::{self, Bundle};
use sparksmith_core::library::registry::{
    Content, ContentAsset, EntryId, EntryKind, GeneratorPin, MANIFEST_FORMAT, Manifest, Signatures,
    Signed,
};
use sparksmith_core::library::{Definition, Library, publish_findings};
use sparksmith_core::{LibraryCommand, Operation, Query, QueryResult};
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::limits::{MAX_LABEL, MAX_SUMMARY, MAX_TITLE};
use sparksmith_hub_contract::publish::{
    EntryName, EntryVersion, PublisherSlug, Spdx, Text, Visibility,
};
use sparksmith_hub_contract::sign::{Ed25519Key, Ed25519Signature};

/// The data licence a part carries unless the person chooses another
/// (founder decision, 7 December 2026): public domain, so anyone may use the
/// part's data without conditions.
pub const DEFAULT_LICENCE: &str = "CC0-1.0";

/// `library.publish_to_registry`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegistryPublishParams {
    pub expected_revision: u64,
    /// The published project revision to publish, with its closure: a
    /// component, a part or a package.
    pub root: DefinitionRef,
    /// The entry's name under the account's publisher: by convention the
    /// folded MPN, a series or a family (`tlv75733pdbvr`).
    pub name: EntryName,
    /// `major.minor.patch`. A published version never changes; a fix is a
    /// new version.
    pub version: EntryVersion,
    /// public: anyone finds and downloads it, and it is withdrawn, never
    /// deleted; private: the owner only, within the plan's allowance; link:
    /// unlisted, on plans that allow it.
    pub visibility: Visibility,
    /// Search text; the root's name when omitted.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    /// The data's SPDX licence: CC0-1.0 when omitted, or another permissive
    /// one (CC-BY-4.0, MIT, Apache-2.0, MIT OR Apache-2.0, ...). The
    /// registry refuses a copyleft licence.
    #[serde(default)]
    pub licence: Option<Spdx>,
    /// The account's publisher name, needed on its first publish only and
    /// fixed once chosen.
    #[serde(default)]
    pub publisher: Option<PublisherSlug>,
    /// Lineage ids for lineages new to the registry, as for
    /// `library.publish_to_folder`; derived from the entry when omitted, so
    /// asking again uploads the same bytes.
    #[serde(default)]
    pub fresh: Option<Vec<SourceLineageId>>,
}

impl RegistryPublishParams {
    fn licence(&self) -> Result<Spdx> {
        match &self.licence {
            Some(licence) => Ok(licence.clone()),
            None => Spdx::parse(DEFAULT_LICENCE)
                .ok_or_else(|| invalid("the default licence does not parse".into())),
        }
    }
}

fn invalid(message: String) -> crate::Error {
    crate::Error::Document(sparksmith_core::Error::Invalid(message))
}

/// What the person is asked before `params` runs: where the part goes, who
/// will see it and under which licence.
pub fn confirmation(params: &RegistryPublishParams, registry: &str) -> String {
    let entry = format!("{}@{}", params.name, params.version);
    let licence = params
        .licence
        .as_ref()
        .map_or(DEFAULT_LICENCE, Spdx::as_str);
    match params.visibility {
        Visibility::Public => format!(
            "Publishing makes {entry} public on {registry} under {licence}: anyone can find and \
             download it, and it cannot be deleted later, only withdrawn."
        ),
        Visibility::Private => format!(
            "Publishing uploads {entry} to {registry} as a private part: only your account sees \
             it, and it counts against your plan's private parts. It stays private until you \
             make it public."
        ),
        Visibility::Link => format!(
            "Publishing uploads {entry} to {registry} as an unlisted part under {licence}: anyone \
             with its address can download it, and search does not show it."
        ),
    }
}

/// Lineage ids for the registry's new lineages, derived from the entry and
/// the registry and skipping those the project already copied to it:
/// asking again for the same entry gives the same ids, so a call repeated
/// after a wait uploads the same bytes.
fn derived_fresh(
    project: &Library,
    library: LibraryId,
    name: &EntryName,
    count: usize,
) -> Vec<SourceLineageId> {
    let taken: std::collections::BTreeSet<SourceLineageId> = project
        .origins
        .iter()
        .filter(|o| o.origin.library == library)
        .map(|o| o.origin.lineage)
        .collect();
    (0u64..)
        .map(|i| {
            let digest = bytes_hash(format!("sparksmith-publish {library} {name} {i}").as_bytes());
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&digest.0[..16]);
            SourceLineageId(u128::from_be_bytes(bytes))
        })
        .filter(|id| !taken.contains(id))
        .take(count)
        .collect()
}

/// The publish findings of every member of the closure, as the app says
/// them: the blocking ones refuse before anything is uploaded.
fn findings(library: &Library, members: &[DefinitionRef]) -> (Vec<String>, Vec<Value>) {
    let mut blocking = Vec::new();
    let mut advisory = Vec::new();
    for member in members {
        for finding in publish_findings(library, *member) {
            let what = library.describe(*member);
            if finding.blocks_stage(Stage::Publish) {
                blocking.push(format!("{what}: {} ({})", finding.message, finding.code));
            } else {
                advisory.push(json!({
                    "item": what,
                    "code": finding.code.to_string(),
                    "message": finding.message,
                }));
            }
        }
    }
    (blocking, advisory)
}

/// What kind of entry `root` makes; other roots are refused.
fn kind_of(root: DefinitionRef) -> Result<EntryKind> {
    match root.kind {
        DefinitionKind::Component | DefinitionKind::Part => Ok(EntryKind::Part),
        DefinitionKind::Package => Ok(EntryKind::Package),
        _ => Err(invalid(
            "only a component, a part or a package is published to the online library".into(),
        )),
    }
}

impl Session {
    /// `library.publish_to_registry`.
    pub(super) fn publish_to_registry(&mut self, params: RegistryPublishParams) -> Result<Value> {
        let Some(online) = self.online.clone() else {
            return Err(refused(NO_REGISTRY.into()));
        };
        let kind = kind_of(params.root)?;
        let licence = params.licence()?;
        let (blocking, advisory) = {
            let library = &self.engine.project().library;
            let members = bundle::closure(library, params.root)?;
            findings(library, &members)
        };
        if !blocking.is_empty() {
            return Err(invalid(format!(
                "{} cannot be published until its publish findings pass: {}",
                params.name,
                blocking.join("; ")
            )));
        }
        let at = |why: String| refused(format!("{}: {why}", online.name()));
        let publishing = online.publishing(params.publisher.as_ref()).map_err(at)?;
        let members =
            sparksmith_core::library::bundle::closure(&self.engine.project().library, params.root)?;
        let fresh = match &params.fresh {
            Some(fresh) => fresh.clone(),
            None => derived_fresh(
                &self.engine.project().library,
                publishing.library,
                &params.name,
                members.len(),
            ),
        };
        let plan = match self.engine.query(Query::PromotePreview {
            root: params.root,
            library: publishing.library,
            name: online.name(),
            fresh,
        })? {
            QueryResult::Promote(plan) => plan,
            _ => {
                return Err(invalid(
                    "library.promote_preview gave another report".into(),
                ));
            }
        };
        let manifest =
            self.manifest(&params, kind, licence, &publishing.publisher, &plan.bundle)?;
        let digest = manifest.digest()?;
        let root = plan.bundle.root;
        let part = online
            .publish(Publication {
                manifest,
                bundle: plan.bundle,
                visibility: params.visibility,
            })
            .map_err(|why| refused(format!("{}: {why}", online.name())))?;
        let operation = Operation::Library(LibraryCommand::Promote {
            root: params.root,
            library: publishing.library,
            name: online.name(),
            fresh: plan.used,
        });
        let mut reply = self.apply(params.expected_revision, operation)?;
        reply["root"] = serde_json::to_value(root)?;
        reply["digest"] = json!(digest.to_string());
        reply["registry"] = serde_json::to_value(&part)?;
        if !advisory.is_empty() {
            reply["publish_findings"] = Value::Array(advisory);
        }
        Ok(reply)
    }

    /// A dry run: the findings and what publishing would do, without the
    /// network and without a change.
    pub(super) fn rehearse_publish_to_registry(
        &self,
        params: &RegistryPublishParams,
    ) -> Result<Value> {
        let Some(online) = &self.online else {
            return Err(refused(NO_REGISTRY.into()));
        };
        kind_of(params.root)?;
        params.licence()?;
        let library = &self.engine.project().library;
        let members = bundle::closure(library, params.root)?;
        let (blocking, advisory) = findings(library, &members);
        Ok(json!({
            "dry_run": true,
            "accepted": blocking.is_empty(),
            "confirm": confirmation(params, &online.name()),
            "blocking": blocking,
            "publish_findings": advisory,
            "revision": self.engine.revision(),
            "can_undo": self.engine.can_undo(),
            "can_redo": self.engine.can_redo(),
        }))
    }

    /// The entry manifest of `bundle`, its publisher signature still to be
    /// made by the host.
    fn manifest(
        &self,
        params: &RegistryPublishParams,
        kind: EntryKind,
        licence: Spdx,
        publisher: &PublisherSlug,
        bundle: &Bundle,
    ) -> Result<Manifest> {
        let library = &self.engine.project().library;
        let (meta, body) = library.definition(params.root).ok_or_else(|| {
            invalid(format!(
                "{} is missing from the project",
                library.describe(params.root)
            ))
        })?;
        let title_text = params.title.clone().unwrap_or_else(|| meta.name.clone());
        let title = Text::<MAX_TITLE>::new(title_text.trim())
            .ok_or_else(|| invalid(format!("a title has at most {MAX_TITLE} characters")))?;
        let summary = match &params.summary {
            Some(text) => Text::<MAX_SUMMARY>::new(text.trim()).ok_or_else(|| {
                invalid(format!("a summary has at most {MAX_SUMMARY} characters"))
            })?,
            None => Text::<MAX_SUMMARY>::new(meta.description.trim()).unwrap_or_default(),
        };
        let label = |text: &str, what: &str| -> Result<Option<Text<MAX_LABEL>>> {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            Text::<MAX_LABEL>::new(text)
                .map(Some)
                .ok_or_else(|| invalid(format!("{what} has at most {MAX_LABEL} characters")))
        };
        let (manufacturer, mpn) = match &body {
            Definition::Part(part) => (
                label(&part.manufacturer, "a manufacturer")?,
                label(&part.mpn, "an MPN")?,
            ),
            _ => (None, None),
        };
        let manifest = Manifest {
            format: MANIFEST_FORMAT,
            id: EntryId {
                publisher: publisher.clone(),
                name: params.name.clone(),
            },
            version: params.version,
            kind,
            title,
            summary,
            aliases: Vec::new(),
            manufacturer,
            mpn,
            content: Content {
                root: bundle.root,
                records: bundle
                    .records
                    .iter()
                    .map(bundle::content_hash)
                    .collect::<sparksmith_core::Result<Vec<ContentHash>>>()?,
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
            generators: self.generator_pins(bundle)?,
            reference_blocks: Vec::new(),
            licence,
            derived: None,
            review: None,
            // The host signs: these are replaced before the upload.
            signatures: Signatures {
                publisher: Signed {
                    key: Ed25519Key([0; 32]),
                    sig: Ed25519Signature([0; 64]),
                },
                registry: None,
            },
        };
        manifest.check()?;
        manifest.check_content(bundle)?;
        Ok(manifest)
    }

    /// The shipped generator bundle behind each generator a record's recipe
    /// names: what the registry's gate makes the content again with.
    fn generator_pins(&self, bundle: &Bundle) -> Result<Vec<GeneratorPin>> {
        let mut named: Vec<&str> = bundle
            .records
            .iter()
            .filter_map(|r| r.generated.as_ref().map(|g| g.generator.as_str()))
            .collect();
        named.sort_unstable();
        named.dedup();
        if named.is_empty() {
            return Ok(Vec::new());
        }
        let report = self.generators_report()?;
        named
            .into_iter()
            .map(|generator| {
                let shipped = report
                    .shipped
                    .iter()
                    .find(|g| {
                        g.description
                            .as_ref()
                            .is_some_and(|d| d.generator == generator)
                    })
                    .ok_or_else(|| {
                        invalid(format!(
                            "generator {generator} is not one of the shipped generators, so the \
                             online library could not make its parts again"
                        ))
                    })?;
                Ok(GeneratorPin {
                    generator: Text::new(generator).ok_or_else(|| {
                        invalid(format!("a generator id has at most {MAX_LABEL} characters"))
                    })?,
                    bundle_hash: shipped.bundle,
                })
            })
            .collect()
    }
}

/// The question's words for a request that asks a person.
pub(crate) fn ask_words(
    online: Option<&dyn OnlineSource>,
    params: &RegistryPublishParams,
) -> String {
    let registry = online.map_or_else(|| "the online library".to_owned(), |o| o.name());
    confirmation(params, &registry)
}

#[cfg(test)]
#[path = "online_publish_tests.rs"]
mod tests;
