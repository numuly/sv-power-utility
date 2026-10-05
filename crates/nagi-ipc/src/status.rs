//! Observability shapes shared by the governor and (M4) executor.
//!
//! `HwStatus` deliberately exposes only two kinds of information: the
//! executor's **claims** (`observed`, `mode`, `spp`) and a write **hint**
//! (`last_write`). There is no "current EC curve" field because that is not
//! observable (DESIGN.md §4.3).

use nagi_core::{Curve, Observed, Spp, WriteCause};
use serde::{Deserialize, Serialize};

/// A write hint as exposed on the wire: age is computed server-side relative to
/// the status request so the serialized form matches DESIGN.md appendix B.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct LastWriteWire {
    pub curve: Curve,
    pub cause: WriteCause,
    pub age_s: u64,
}

/// The executor's status snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HwStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spp: Option<Spp>,
    pub observed: Observed,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_write: Option<LastWriteWire>,
}

impl HwStatus {
    #[must_use]
    pub fn new(observed: Observed) -> Self {
        Self {
            mode: None,
            spp: None,
            observed,
            last_write: None,
        }
    }
}
