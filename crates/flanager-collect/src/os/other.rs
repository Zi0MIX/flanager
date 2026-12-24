//! Native provider (stub: baseline data only).

use crate::CollectorConfig;
use flanager_proto::types::*;

pub(crate) struct OsProvider {}

impl OsProvider {
    pub fn new(_cfg: &CollectorConfig) -> Self {
        Self {}
    }

    pub fn refine_static(&mut self, _info: &mut HostStaticInfo) {}

    pub fn refresh_gpus(&mut self) -> bool {
        false
    }

    pub fn native_network(&self) -> bool {
        false
    }

    pub fn summary(
        &mut self,
        _s: &mut HostSummary,
        _elapsed: Option<f64>,
        _procs_fresh: bool,
        _detail_follows: bool,
    ) {
    }

    pub fn native_processes(&mut self) -> Option<Vec<ProcessRow>> {
        None
    }

    pub fn detail(&mut self, _d: &mut HostDetail, _elapsed: Option<f64>) {}
}
