//! Preparation and publication of unit fingerprints and outputs.

mod prepare;
mod storage;
#[cfg(test)]
mod test_support;
mod write;

pub(in crate::compiler) use self::prepare::{PreparedUnit, RebuildPolicy, UnitPreparation};
pub(in crate::compiler) use self::storage::{
    UnitStoragePublisher, may_have_storage_output, prepare_fresh_storage,
};
#[cfg(test)]
pub(in crate::compiler) use self::test_support::{TestUnit, TestUnitOutputs};
pub(super) use self::write::UnitFingerprintPublisher;
pub(in crate::compiler) use self::write::{BuildWork, DirtyUnit, InvalidatedUnit};
