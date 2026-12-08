//! Session handler for net electrical characterization (`rules.net_profiles`,
//! Slice P1 / Wave 3).
use super::Session;
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::ids::Id;
use sparksmith_core::plan::profiles::{NetProfile, NetUnknown, PairProfile, compute_net_profiles};
use std::collections::BTreeSet;

/// Parameters for `rules.net_profiles`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetProfilesParams {
    /// Optional net IDs to filter by; when empty, returns every net and differential pair.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    /// When true, omits detailed net and pair rows and returns only unresolved unknowns.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknowns_only: bool,
}

/// Reply for `rules.net_profiles`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetProfilesReply {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<NetProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<PairProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknowns: Vec<NetUnknown>,
}

impl Session {
    pub(super) fn net_profiles(&self, params: NetProfilesParams) -> Result<Value> {
        let _context = self.engine.enter_context();
        let mut report = compute_net_profiles(self.engine.project());

        if !params.nets.is_empty() {
            let filter: BTreeSet<Id> = params.nets.iter().copied().collect();
            report.nets.retain(|n| filter.contains(&n.net));
            report
                .pairs
                .retain(|p| filter.contains(&p.positive) || filter.contains(&p.negative));
            let pair_ids: BTreeSet<_> = report.pairs.iter().map(|p| p.pair).collect();
            report.unknowns.retain(|u| {
                u.net.is_some_and(|n| filter.contains(&n))
                    || u.pair.is_some_and(|pid| pair_ids.contains(&pid))
            });
        }

        if params.unknowns_only {
            report.nets.clear();
            report.pairs.clear();
        }

        Ok(serde_json::to_value(NetProfilesReply {
            revision: self.engine.revision(),
            nets: report.nets,
            pairs: report.pairs,
            unknowns: report.unknowns,
        })?)
    }
}
