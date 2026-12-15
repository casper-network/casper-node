pub(crate) mod arg_handling;
mod deploy;
mod meta_transaction;
pub(crate) mod reservation;
mod transaction_footprint;
pub(crate) use deploy::LegacyDeploy;
#[cfg(test)]
pub(crate) use meta_transaction::calculate_transaction_lane_for_transaction;
pub(crate) use meta_transaction::MetaTransaction;
pub(crate) use reservation::{
    may_reserve, AccountAddress, NonceChain, NonceMismatch, NonceUse, ProposedReservation,
    ProposedReservations, Reservation, TransactionReservation,
};
pub(crate) use transaction_footprint::TransactionFootprint;

use casper_types::{EvmConfig, TimeDiff, TransactionHash};

pub(crate) fn subjective_ttl(
    evm_config: &EvmConfig,
    transaction_hash: &TransactionHash,
) -> Option<TimeDiff> {
    match transaction_hash {
        TransactionHash::Deploy(_) | TransactionHash::V1(_) => None,
        TransactionHash::Evm(_) => Some(evm_config.transaction_ttl),
    }
}
#[cfg(test)]
pub(crate) mod fields_container;
#[cfg(test)]
pub(crate) mod initiator_addr_and_secret_key;
#[cfg(test)]
pub(crate) mod transaction_v1_builder;
