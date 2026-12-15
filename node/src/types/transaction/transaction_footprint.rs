use crate::types::{subjective_ttl, AccountAddress, MetaTransaction, NonceUse, Reservation};
use casper_storage::block_store::types::has_subjective_expiration;
use casper_types::{
    evm, Approval, Chainspec, Digest, Gas, InvalidTransaction, InvalidTransactionV1, TimeDiff,
    Timestamp, Transaction, TransactionHash, AUCTION_LANE_ID, INSTALL_UPGRADE_LANE_ID,
    MINT_LANE_ID,
};
#[cfg(test)]
use casper_types::{testing::TestRng, U512};
use datasize::DataSize;
#[cfg(test)]
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, DataSize, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// The block footprint of a transaction.
pub(crate) struct TransactionFootprint {
    /// The identifying hash.
    transaction_hash: TransactionHash,
    /// Transaction payload hash.
    payload_hash: Digest,
    /// The estimated gas consumption.
    gas_limit: Gas,
    /// The gas tolerance.
    gas_price_tolerance: u8,
    /// The bytesrepr serialized length.
    size_estimate: usize,
    /// The transaction lane_id.
    lane_id: u8,
    /// Timestamp of the transaction.
    timestamp: Timestamp,
    /// Time to live for the transaction.
    ttl: TimeDiff,
    /// The approvals.
    approvals: BTreeSet<Approval>,
    /// The sender and nonce of an EVM transaction, used to keep a sender's transactions in
    /// nonce order when assembling a proposal.
    evm_sender_nonce: Option<(evm::Address, u64)>,
    /// The resource the transaction needs reserved before execution, if any.
    reservation: Option<Reservation>,
}

impl TransactionFootprint {
    /// Returns the footprint of `transaction`.
    ///
    /// A transaction with a subjective expiration carries no timestamp or TTL in its signed
    /// payload, so for one `subjective_expiration_data` should be the ones this node recorded for
    /// it. Without them, the transaction is treated as first learned about now, with the
    /// chainspec's TTL for its kind of transaction. `subjective_expiration_data` is ignored for
    /// other transactions.
    pub(crate) fn new(
        chainspec: &Chainspec,
        transaction: &Transaction,
        subjective_expiration_data: Option<(Timestamp, TimeDiff)>,
    ) -> Result<Self, InvalidTransaction> {
        let transaction = MetaTransaction::from_transaction(
            transaction,
            chainspec.core_config.pricing_handling,
            &chainspec.transaction_config,
            &chainspec.evm_config,
        )?;
        Self::new_from_meta_transaction(chainspec, &transaction, subjective_expiration_data)
    }

    fn new_from_meta_transaction(
        chainspec: &Chainspec,
        transaction: &MetaTransaction,
        subjective_expiration_data: Option<(Timestamp, TimeDiff)>,
    ) -> Result<Self, InvalidTransaction> {
        let gas_price_tolerance = transaction.gas_price_tolerance()?;
        let gas_limit = transaction.gas_limit(chainspec)?;
        let lane_id = transaction.transaction_lane();
        if !chainspec.is_supported(lane_id) {
            return Err(InvalidTransaction::V1(
                InvalidTransactionV1::InvalidTransactionLane(lane_id),
            ));
        }
        // A transaction fetched while validating a proposed block may not have passed through the
        // transaction acceptor. EVM chainspec compliance does not depend on the validation time,
        // so enforce it here before the transaction can enter a block or the transaction buffer.
        if matches!(transaction, MetaTransaction::Evm(_)) {
            transaction.is_config_compliant(chainspec, TimeDiff::ZERO, Timestamp::now())?;
        }
        let transaction_hash = transaction.hash();
        let size_estimate = transaction.size_estimate();
        let payload_hash = transaction.payload_hash();
        let (timestamp, ttl) = match (transaction.timestamp(), transaction.ttl()) {
            (Some(timestamp), Some(ttl)) => (timestamp, ttl),
            _ => subjective_expiration_data.unwrap_or_else(|| {
                let ttl = subjective_ttl(&chainspec.evm_config, &transaction_hash)
                    .unwrap_or(TimeDiff::ZERO);
                (Timestamp::now(), ttl)
            }),
        };
        let approvals = transaction.approvals();
        let (evm_sender_nonce, reservation) = match transaction.as_evm() {
            Some(evm_transaction) => (
                Some((evm_transaction.from(), evm_transaction.nonce())),
                Some(Reservation::of_evm_transaction(evm_transaction)),
            ),
            None => (None, None),
        };
        Ok(TransactionFootprint {
            transaction_hash,
            payload_hash,
            gas_limit,
            gas_price_tolerance,
            size_estimate,
            lane_id,
            timestamp,
            ttl,
            approvals,
            evm_sender_nonce,
            reservation,
        })
    }

    /// Sets approvals.
    pub(crate) fn with_approvals(mut self, approvals: BTreeSet<Approval>) -> Self {
        self.approvals = approvals;
        self
    }

    /// Sets the timestamp and TTL if this is the footprint of a transaction with a subjective
    /// expiration.
    ///
    /// Such a transaction carries no timestamp or TTL in its signed payload, so the result is a
    /// footprint of the same transaction, e.g. as a proposed block includes it rather than as this
    /// node recorded it.
    pub(crate) fn with_canonical_expiration(mut self, timestamp: Timestamp, ttl: TimeDiff) -> Self {
        if has_subjective_expiration(&self.transaction_hash) {
            self.timestamp = timestamp;
            self.ttl = ttl;
        }
        self
    }

    /// The identifying hash.
    pub(crate) fn transaction_hash(&self) -> TransactionHash {
        self.transaction_hash
    }

    /// Transaction payload hash.
    pub(crate) fn payload_hash(&self) -> &Digest {
        &self.payload_hash
    }

    /// The estimated gas consumption.
    pub(crate) fn gas_limit(&self) -> Gas {
        self.gas_limit
    }

    /// The bytesrepr serialized length.
    pub(crate) fn size_estimate(&self) -> usize {
        self.size_estimate
    }

    /// The transaction lane_id.
    pub(crate) fn lane_id(&self) -> u8 {
        self.lane_id
    }

    /// Timestamp of the transaction.
    pub(crate) fn timestamp(&self) -> Timestamp {
        self.timestamp
    }

    /// Time to live for the transaction.
    pub(crate) fn ttl(&self) -> TimeDiff {
        self.ttl
    }

    /// The approvals.
    pub(crate) fn approvals(&self) -> &BTreeSet<Approval> {
        &self.approvals
    }

    /// The sender and nonce, if this is an EVM transaction.
    pub(crate) fn evm_sender_nonce(&self) -> Option<(evm::Address, u64)> {
        self.evm_sender_nonce
    }

    /// The resource the transaction reserves while in flight, if any.
    pub(crate) fn reservation(&self) -> Option<Reservation> {
        self.reservation
    }

    /// The nonce of an account the transaction consumes, which must be the account's next one,
    /// if any.
    pub(crate) fn nonce_use(&self) -> Option<NonceUse> {
        self.evm_sender_nonce.map(|(sender, nonce)| NonceUse {
            account: AccountAddress::Evm(sender),
            nonce,
        })
    }

    /// The approval count, if known.
    pub(crate) fn approvals_count(&self) -> usize {
        self.approvals.len()
    }

    /// Is mint interaction.
    pub(crate) fn is_mint(&self) -> bool {
        if self.lane_id == MINT_LANE_ID {
            return true;
        }

        false
    }

    /// Is auction interaction.
    pub(crate) fn is_auction(&self) -> bool {
        if self.lane_id == AUCTION_LANE_ID {
            return true;
        }

        false
    }

    pub(crate) fn is_install_upgrade(&self) -> bool {
        if self.lane_id == INSTALL_UPGRADE_LANE_ID {
            return true;
        }

        false
    }

    pub(crate) fn is_wasm_based(&self) -> bool {
        if !self.is_mint() && !self.is_auction() && !self.is_install_upgrade() {
            return true;
        }

        false
    }

    pub(crate) fn gas_price_tolerance(&self) -> u8 {
        self.gas_price_tolerance
    }

    #[cfg(test)]
    pub(crate) fn set_gas_limit(&mut self, gas_limit: Gas) {
        self.gas_limit = gas_limit;
    }

    #[cfg(test)]
    pub(crate) fn set_size_estimate(&mut self, size_estimate: usize) {
        self.size_estimate = size_estimate;
    }

    #[cfg(test)]
    pub fn random_of_lane(lane_id: u8, rng: &mut TestRng) -> Self {
        let transaction_hash = TransactionHash::random(rng);
        let payload_hash = Digest::random(rng);
        let gas_limit = Gas::new(U512::from(1));
        let gas_price_tolerance = rng.gen();
        let size_estimate = rng.gen_range(1000..2000);
        let timestamp = Timestamp::now();
        let ttl = TimeDiff::from_millis(15000);
        let mut approvals = BTreeSet::new();
        approvals.insert(Approval::random(rng));
        TransactionFootprint {
            transaction_hash,
            payload_hash,
            gas_limit,
            gas_price_tolerance,
            size_estimate,
            lane_id,
            timestamp,
            ttl,
            approvals,
            evm_sender_nonce: None,
            reservation: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn random_evm(
        lane_id: u8,
        sender: evm::Address,
        nonce: u64,
        rng: &mut TestRng,
    ) -> Self {
        let mut footprint = Self::random_of_lane(lane_id, rng);
        footprint.gas_price_tolerance = u8::MAX;
        footprint.evm_sender_nonce = Some((sender, nonce));
        footprint.reservation = Some(Reservation::Account(AccountAddress::Evm(sender)));
        footprint
    }

    #[cfg(test)]
    pub(crate) fn with_timestamp(mut self, timestamp: Timestamp) -> Self {
        self.timestamp = timestamp;
        self
    }
}
