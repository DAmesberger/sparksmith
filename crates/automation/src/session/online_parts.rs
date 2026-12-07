//! The account's own parts in the online library, for agents and the window
//! alike: `library.my_parts` lists them (the last list this computer read
//! when the registry cannot be reached), `library.set_part_visibility`
//! makes a private one public and `library.withdraw_part` withdraws one,
//! each after the person confirmed it in plain words.
use super::online::{NO_REGISTRY, OnlineSource, refused};
use super::{Request, Session};
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_parts_contract::publish::{EntryId, Visibility};

/// `library.set_part_visibility`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartVisibilityParams {
    /// One of the account's own entries, `publisher/name`.
    pub id: EntryId,
    /// `public`, the one change offered now: a private part made public,
    /// for good. A public part stays public; withdraw it instead.
    pub visibility: Visibility,
}

/// `library.withdraw_part`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WithdrawPartParams {
    /// One of the account's own entries, `publisher/name`.
    pub id: EntryId,
}

/// What the person confirms before `id` becomes public on `registry`.
pub fn make_public_words(id: &str, registry: &str) -> String {
    format!(
        "Make {id} public on {registry}? Anyone can then find and download it under its \
         licence, and it cannot be made private again, only withdrawn."
    )
}

/// What the person confirms before `id` is withdrawn from `registry`.
pub fn withdraw_words(id: &str, registry: &str) -> String {
    format!(
        "Withdraw {id} from {registry}? It leaves search and takes no new downloads; projects \
         that already use it keep their copy. A public part cannot be deleted."
    )
}

/// The question an agent's call of one of these entries asks the person.
pub(crate) fn ask_words(online: Option<&dyn OnlineSource>, request: &Request) -> Option<String> {
    let registry = online.map_or_else(|| "the online library".to_owned(), |o| o.name());
    match request {
        Request::SetPartVisibility(params) => {
            Some(make_public_words(&params.id.to_string(), &registry))
        }
        Request::WithdrawPart(params) => Some(withdraw_words(&params.id.to_string(), &registry)),
        _ => None,
    }
}

impl Session {
    fn registry(&self) -> Result<&std::sync::Arc<dyn OnlineSource>> {
        self.online
            .as_ref()
            .ok_or_else(|| refused(NO_REGISTRY.into()))
    }

    /// `library.my_parts`.
    pub(super) fn my_parts(&self) -> Result<Value> {
        let online = self.registry()?;
        let parts = online
            .my_parts()
            .map_err(|why| refused(format!("{}: {why}", online.name())))?;
        let mut reply = serde_json::to_value(&parts)?;
        reply["registry"] = json!(online.name());
        Ok(reply)
    }

    /// `library.set_part_visibility`.
    pub(super) fn set_part_visibility(&self, params: &PartVisibilityParams) -> Result<Value> {
        let online = self.registry()?;
        if params.visibility != Visibility::Public {
            return Err(refused(
                "Only making a private part public is offered now; a public part stays public \
                 (withdraw it instead)."
                    .into(),
            ));
        }
        online
            .set_visibility(&params.id, params.visibility)
            .map_err(|why| refused(format!("{}: {why}", online.name())))?;
        Ok(json!({
            "registry": online.name(),
            "id": params.id.to_string(),
            "visibility": params.visibility,
        }))
    }

    /// `library.withdraw_part`.
    pub(super) fn withdraw_part(&self, params: &WithdrawPartParams) -> Result<Value> {
        let online = self.registry()?;
        online
            .withdraw(&params.id)
            .map_err(|why| refused(format!("{}: {why}", online.name())))?;
        Ok(json!({
            "registry": online.name(),
            "id": params.id.to_string(),
            "withdrawn": true,
        }))
    }
}

#[cfg(test)]
#[path = "online_parts_tests.rs"]
mod tests;
