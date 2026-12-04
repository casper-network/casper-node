//! The resources reserved by transactions in flight.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use datasize::DataSize;
use tracing::{debug, warn};

use casper_types::{Timestamp, TransactionHash};

use crate::types::{AccountAddress, Reservation};

/// The block a transaction in flight is held for.
#[derive(Clone, Copy, PartialEq, Eq, DataSize, Debug)]
enum HeldFor {
    /// The proposal with this timestamp, which this node accepted or made.
    ///
    /// It may never be finalized: a block without the transaction may be finalized in its place,
    /// or another proposal including the transaction, which this node rejected, as it doesn't
    /// accept a second proposal with a transaction already in flight, but the other validators
    /// may have accepted.
    Proposal(Timestamp),
    /// The finalized block with this timestamp at this height, which has not executed yet.
    FinalizedBlock { timestamp: Timestamp, height: u64 },
}

impl HeldFor {
    fn timestamp(&self) -> Timestamp {
        match self {
            HeldFor::Proposal(timestamp) | HeldFor::FinalizedBlock { timestamp, .. } => *timestamp,
        }
    }
}

#[derive(DataSize, Debug)]
struct InFlight {
    reservation: Reservation,
    held_for: HeldFor,
}

/// Why a transaction can't be included in a proposal while other transactions are in flight.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Conflict {
    /// Another transaction in flight reserves the same account.
    Account {
        account: AccountAddress,
        reserved_by: TransactionHash,
    },
    /// The transaction itself is in flight, held for a block with another timestamp. At most one
    /// of the blocks including it can be finalized, so this node accepts only one of them while
    /// the transaction is in flight.
    Transaction { held_for: Timestamp },
}

/// The resources reserved by transactions in flight: in a block which was proposed, by this node
/// or by another one whose proposal this node accepted, or in a finalized block which has not
/// executed yet.
///
/// The state of the account such a transaction locks, e.g. its nonce, can't be known before the
/// transaction has executed, so no other transaction locking the account may be proposed
/// meanwhile, whatever the nonces involved. Nor may the transaction itself be in another proposal:
/// each transaction in flight is held for a single block.
///
/// That block is not necessarily the one which is finalized with the transaction. If another
/// proposal including it is finalized instead, the transaction is then held for that block. If a
/// block with a timestamp at or after that of the proposal it is held for is finalized without it,
/// that proposal was abandoned, and its reservation is released. Once the finalized block it is
/// held for has executed, so is the reservation.
#[derive(DataSize, Debug, Default)]
pub(super) struct InFlightReservations {
    by_transaction: HashMap<TransactionHash, InFlight>,
    by_account: BTreeMap<AccountAddress, BTreeSet<TransactionHash>>,
}

impl InFlightReservations {
    /// Records the `reservation` of `transaction_hash`, which was included in a proposal at
    /// `proposal_timestamp`, and in the finalized block at `finalized_height`, if any.
    ///
    /// If the transaction is already in flight, this records the inclusion as
    /// [`InFlightReservations::include`] does.
    pub(super) fn reserve(
        &mut self,
        transaction_hash: TransactionHash,
        reservation: Reservation,
        proposal_timestamp: Timestamp,
        finalized_height: Option<u64>,
    ) {
        if self.include(&transaction_hash, proposal_timestamp, finalized_height) {
            return;
        }
        let _ = self
            .by_account
            .entry(*reservation.account())
            .or_default()
            .insert(transaction_hash);
        let held_for = match finalized_height {
            Some(height) => HeldFor::FinalizedBlock {
                timestamp: proposal_timestamp,
                height,
            },
            None => HeldFor::Proposal(proposal_timestamp),
        };
        let _ = self.by_transaction.insert(
            transaction_hash,
            InFlight {
                reservation,
                held_for,
            },
        );
    }

    /// Takes the `reservation` of `transaction_hash` for a proposal at `proposal_timestamp` which
    /// is still being checked, and which [`InFlightReservations::conflict`] found no conflict for.
    ///
    /// Returns `false` if the transaction was already in flight, for this proposal, in which case
    /// it must not be given up by [`InFlightReservations::give_up`] if the check fails.
    pub(super) fn take(
        &mut self,
        transaction_hash: TransactionHash,
        reservation: Reservation,
        proposal_timestamp: Timestamp,
    ) -> bool {
        if self.by_transaction.contains_key(&transaction_hash) {
            return false;
        }
        self.reserve(transaction_hash, reservation, proposal_timestamp, None);
        true
    }

    /// Gives up the reservation taken for a proposal at `proposal_timestamp` which turned out
    /// invalid. It stays held if the transaction is now held for another block.
    pub(super) fn give_up(
        &mut self,
        transaction_hash: &TransactionHash,
        proposal_timestamp: Timestamp,
    ) {
        let still_held_for_proposal = self
            .by_transaction
            .get(transaction_hash)
            .is_some_and(|in_flight| in_flight.held_for == HeldFor::Proposal(proposal_timestamp));
        if still_held_for_proposal {
            self.release(transaction_hash);
        }
    }

    /// Records that a transaction already in flight was included in a block at
    /// `proposal_timestamp`, finalized at `finalized_height`, if any.
    ///
    /// The block the transaction is held for isn't necessarily the one finalized with it, so a
    /// finalized block including it takes its place. A proposal at another timestamp only replaces
    /// a proposal it is held for which is older, so that it stays held until neither can be
    /// finalized anymore. This node doesn't accept such a proposal, but it may be replayed, e.g.
    /// after a restart.
    ///
    /// Returns `false` if the transaction is not in flight.
    pub(super) fn include(
        &mut self,
        transaction_hash: &TransactionHash,
        proposal_timestamp: Timestamp,
        finalized_height: Option<u64>,
    ) -> bool {
        let Some(in_flight) = self.by_transaction.get_mut(transaction_hash) else {
            return false;
        };
        match (in_flight.held_for, finalized_height) {
            (HeldFor::Proposal(held_for), Some(height)) => {
                if held_for != proposal_timestamp {
                    debug!(
                        %transaction_hash,
                        %held_for,
                        finalized_timestamp = %proposal_timestamp,
                        "TransactionBuffer: transaction in flight finalized in another block than \
                        the proposal it was held for"
                    );
                }
                in_flight.held_for = HeldFor::FinalizedBlock {
                    timestamp: proposal_timestamp,
                    height,
                };
            }
            (HeldFor::FinalizedBlock { height: held, .. }, Some(height)) if held != height => {
                warn!(
                    %transaction_hash,
                    held_for_height = held,
                    height,
                    "TransactionBuffer: transaction in flight finalized in two blocks"
                );
            }
            (HeldFor::Proposal(held_for), None) if held_for < proposal_timestamp => {
                debug!(
                    %transaction_hash,
                    %held_for,
                    %proposal_timestamp,
                    "TransactionBuffer: transaction in flight included in another proposal"
                );
                in_flight.held_for = HeldFor::Proposal(proposal_timestamp);
            }
            (HeldFor::FinalizedBlock { .. }, _) | (HeldFor::Proposal(_), None) => {}
        }
        true
    }

    /// Releases the reservation of a transaction, e.g. once it has executed.
    pub(super) fn release(&mut self, transaction_hash: &TransactionHash) {
        let Some(in_flight) = self.by_transaction.remove(transaction_hash) else {
            return;
        };
        let account = in_flight.reservation.account();
        if let Some(holders) = self.by_account.get_mut(account) {
            let _ = holders.remove(transaction_hash);
            if holders.is_empty() {
                let _ = self.by_account.remove(account);
            }
        }
    }

    /// Releases the reservation of transactions held for a proposal with a timestamp no later
    /// than `finalized_timestamp`, the timestamp of a finalized block which didn't include them:
    /// that proposal was abandoned.
    ///
    /// The transactions of the finalized block itself must have been recorded as included in it
    /// first.
    pub(super) fn release_abandoned(&mut self, finalized_timestamp: Timestamp) {
        let abandoned: Vec<TransactionHash> = self
            .by_transaction
            .iter()
            .filter(|(_, in_flight)| match in_flight.held_for {
                HeldFor::Proposal(timestamp) => timestamp <= finalized_timestamp,
                HeldFor::FinalizedBlock { .. } => false,
            })
            .map(|(transaction_hash, _)| *transaction_hash)
            .collect();
        for transaction_hash in abandoned {
            debug!(
                %transaction_hash,
                "TransactionBuffer: releasing reservation of abandoned proposal"
            );
            self.release(&transaction_hash);
        }
    }

    /// Releases the reservation of transactions held for finalized blocks at or below
    /// `executed_height`, the height of an executed block: those blocks have executed too.
    pub(super) fn release_executed(&mut self, executed_height: u64) {
        let executed: Vec<TransactionHash> = self
            .by_transaction
            .iter()
            .filter(|(_, in_flight)| match in_flight.held_for {
                HeldFor::FinalizedBlock { height, .. } => height <= executed_height,
                HeldFor::Proposal(_) => false,
            })
            .map(|(transaction_hash, _)| *transaction_hash)
            .collect();
        for transaction_hash in executed {
            self.release(&transaction_hash);
        }
    }

    /// Returns why `transaction_hash`, which reserves `reservation`, can't be included in a
    /// proposal at `proposal_timestamp`, if it can't: because another transaction in flight
    /// reserves the same account, or because the transaction itself is in flight, held for a block
    /// with another timestamp.
    pub(super) fn conflict(
        &self,
        transaction_hash: &TransactionHash,
        reservation: Reservation,
        proposal_timestamp: Timestamp,
    ) -> Option<Conflict> {
        if let Some(in_flight) = self.by_transaction.get(transaction_hash) {
            let held_for = in_flight.held_for.timestamp();
            if held_for != proposal_timestamp {
                return Some(Conflict::Transaction { held_for });
            }
        }
        let account = *reservation.account();
        let reserved_by = self
            .by_account
            .get(&account)?
            .iter()
            .find(|holder| *holder != transaction_hash)?;
        Some(Conflict::Account {
            account,
            reserved_by: *reserved_by,
        })
    }

    /// Whether `transaction_hash` is in flight and holds the account it reserves.
    pub(super) fn holds_account(&self, transaction_hash: &TransactionHash) -> bool {
        self.by_transaction
            .get(transaction_hash)
            .is_some_and(|in_flight| {
                self.by_account
                    .get(in_flight.reservation.account())
                    .is_some_and(|holders| holders.contains(transaction_hash))
            })
    }

    /// Returns the reservation of `transaction_hash`, if in flight.
    #[cfg(test)]
    pub(super) fn get(&self, transaction_hash: &TransactionHash) -> Option<Reservation> {
        self.by_transaction
            .get(transaction_hash)
            .map(|in_flight| in_flight.reservation)
    }

    /// Whether `transaction_hash` is in flight.
    #[cfg(test)]
    pub(super) fn contains(&self, transaction_hash: &TransactionHash) -> bool {
        self.by_transaction.contains_key(transaction_hash)
    }

    /// The number of transactions in flight.
    pub(super) fn len(&self) -> usize {
        self.by_transaction.len()
    }
}

#[cfg(test)]
mod tests {
    use casper_types::{evm, testing::TestRng, TimeDiff};

    use super::*;

    fn account(byte: u8) -> AccountAddress {
        AccountAddress::Evm(evm::Address::new([byte; evm::ADDRESS_LENGTH]))
    }

    fn lock(byte: u8) -> Reservation {
        Reservation::Account(account(byte))
    }

    #[test]
    fn should_report_conflicts_with_other_transactions_and_other_blocks() {
        let mut rng = TestRng::new();
        let t0 = Timestamp::zero();
        let t1 = t0.saturating_add(TimeDiff::from_millis(1));
        let first = TransactionHash::random(&mut rng);
        let second = TransactionHash::random(&mut rng);
        let mut in_flight = InFlightReservations::default();
        in_flight.reserve(first, lock(2), t0, None);

        // The transaction itself, in the proposal it is held for.
        assert_eq!(in_flight.conflict(&first, lock(2), t0), None);
        // The transaction itself, in another proposal.
        assert_eq!(
            in_flight.conflict(&first, lock(2), t1),
            Some(Conflict::Transaction { held_for: t0 })
        );
        // Another transaction with the same account.
        assert_eq!(
            in_flight.conflict(&second, lock(2), t0),
            Some(Conflict::Account {
                account: account(2),
                reserved_by: first
            })
        );
        assert_eq!(in_flight.conflict(&second, lock(3), t1), None);

        in_flight.release(&first);
        assert_eq!(in_flight.conflict(&first, lock(2), t1), None);
        assert_eq!(in_flight.conflict(&second, lock(2), t0), None);
        assert_eq!(in_flight.len(), 0);
        assert!(in_flight.by_account.is_empty());
    }

    #[test]
    fn should_give_up_only_what_is_still_held_for_the_checked_proposal() {
        let mut rng = TestRng::new();
        let t0 = Timestamp::zero();
        let t1 = t0.saturating_add(TimeDiff::from_millis(1));
        let transaction = TransactionHash::random(&mut rng);
        let mut in_flight = InFlightReservations::default();

        assert!(in_flight.take(transaction, lock(1), t0));
        // Already held for this proposal: nothing more is taken.
        assert!(!in_flight.take(transaction, lock(1), t0));
        // Giving up another proposal doesn't release it.
        in_flight.give_up(&transaction, t1);
        assert!(in_flight.contains(&transaction));
        in_flight.give_up(&transaction, t0);
        assert!(!in_flight.contains(&transaction));
        assert!(in_flight.by_account.is_empty());

        // Once finalized, it stays held.
        assert!(in_flight.take(transaction, lock(1), t0));
        assert!(in_flight.include(&transaction, t0, Some(5)));
        in_flight.give_up(&transaction, t0);
        assert!(in_flight.contains(&transaction));
    }

    /// The proposal a transaction is held for may not be the one finalized with it.
    #[test]
    fn should_hold_transaction_for_the_block_finalized_with_it() {
        let mut rng = TestRng::new();
        let t0 = Timestamp::zero();
        let t1 = t0.saturating_add(TimeDiff::from_millis(1));
        let t2 = t1.saturating_add(TimeDiff::from_millis(1));
        let transaction = TransactionHash::random(&mut rng);
        let mut in_flight = InFlightReservations::default();
        in_flight.reserve(transaction, lock(1), t0, None);

        // Another proposal including it, which this node rejected, is finalized.
        assert!(in_flight.include(&transaction, t1, Some(5)));
        assert_eq!(
            in_flight.conflict(&transaction, lock(1), t1),
            None,
            "should be held for the finalized block"
        );
        assert_eq!(
            in_flight.conflict(&transaction, lock(1), t0),
            Some(Conflict::Transaction { held_for: t1 })
        );

        // The proposal it was held for is abandoned, but the finalized block keeps it.
        in_flight.release_abandoned(t2);
        assert!(in_flight.contains(&transaction));
        in_flight.release_executed(5);
        assert_eq!(in_flight.len(), 0);
        assert!(in_flight.by_account.is_empty());
    }

    /// A transaction replayed in another proposal, e.g. after a restart, stays held until neither
    /// proposal can be finalized.
    #[test]
    fn should_hold_transaction_for_the_later_of_two_proposals() {
        let mut rng = TestRng::new();
        let t0 = Timestamp::zero();
        let t1 = t0.saturating_add(TimeDiff::from_millis(1));
        let t2 = t1.saturating_add(TimeDiff::from_millis(1));
        let transaction = TransactionHash::random(&mut rng);
        let mut in_flight = InFlightReservations::default();
        in_flight.reserve(transaction, lock(1), t2, None);
        assert!(in_flight.include(&transaction, t0, None));

        in_flight.release_abandoned(t1);
        assert!(in_flight.contains(&transaction));
        in_flight.release_abandoned(t2);
        assert!(!in_flight.contains(&transaction));
    }

    #[test]
    fn should_release_only_abandoned_unfinalized_reservations() {
        let mut rng = TestRng::new();
        let t0 = Timestamp::zero();
        let t1 = t0.saturating_add(TimeDiff::from_millis(1));
        let t2 = t1.saturating_add(TimeDiff::from_millis(1));
        let proposed = TransactionHash::random(&mut rng);
        let later = TransactionHash::random(&mut rng);
        let finalized = TransactionHash::random(&mut rng);
        let mut in_flight = InFlightReservations::default();
        in_flight.reserve(proposed, lock(1), t0, None);
        in_flight.reserve(later, lock(2), t2, None);
        in_flight.reserve(finalized, lock(3), t0, Some(5));
        assert!(!in_flight.include(&TransactionHash::random(&mut rng), t2, Some(5)));

        in_flight.release_abandoned(t1);
        assert!(!in_flight.contains(&proposed));
        assert!(in_flight.contains(&later));
        assert!(in_flight.contains(&finalized));

        in_flight.release_abandoned(t2);
        assert!(!in_flight.contains(&later));
        assert!(in_flight.contains(&finalized));

        // The finalized block executing releases it.
        in_flight.release_executed(4);
        assert!(in_flight.contains(&finalized));
        in_flight.release_executed(5);
        assert_eq!(in_flight.len(), 0);
        assert!(in_flight.by_account.is_empty());
    }
}
