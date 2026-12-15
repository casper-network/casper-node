//! Resources a transaction reserves while it is in flight, i.e. the accounts it locks, and checking
//! that a sequence of transactions consumes account nonces in order.
//!
//! Reservations are not tied to a transaction kind: an account is an [`AccountAddress`], which for
//! now is only an EVM account.

use std::{
    collections::HashMap,
    fmt::{self, Display, Formatter},
};

use datasize::DataSize;
use serde::{Deserialize, Serialize};

use casper_types::{
    evm::{self, EvmTransaction},
    Transaction, TransactionHash,
};

/// An account whose resources a transaction may reserve.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, DataSize, Serialize, Deserialize,
)]
pub(crate) enum AccountAddress {
    /// An EVM account.
    Evm(evm::Address),
}

impl Display for AccountAddress {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            AccountAddress::Evm(address) => write!(formatter, "EVM account {}", address),
        }
    }
}

/// A resource a transaction reserves while it is in flight. A transaction reserves at most one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, DataSize, Serialize, Deserialize)]
pub(crate) enum Reservation {
    /// The transaction locks `account`: while it is in flight, no other transaction referring to
    /// the account may be proposed or accepted in a proposal, whatever its nonce.
    Account(AccountAddress),
}

impl Reservation {
    /// The account whose resource is reserved.
    pub(crate) fn account(&self) -> &AccountAddress {
        match self {
            Reservation::Account(account) => account,
        }
    }

    /// Returns the reservation of an EVM transaction: its sender's account.
    ///
    pub(crate) fn of_evm_transaction(transaction: &EvmTransaction) -> Reservation {
        Reservation::Account(AccountAddress::Evm(transaction.from()))
    }

    /// Returns the resource `transaction` reserves while in flight, if any. For now only EVM
    /// transactions reserve one.
    pub(crate) fn of_transaction(transaction: &Transaction) -> Option<Reservation> {
        transaction.as_evm().map(Self::of_evm_transaction)
    }
}

/// A proposed block's transaction which reserves resources or consumes an account nonce.
#[derive(Clone, Copy, PartialEq, Eq, Debug, DataSize)]
pub(crate) struct ProposedReservation {
    pub(crate) transaction_hash: TransactionHash,
    /// The resource the transaction reserves, i.e. the account it locks, if any.
    pub(crate) reservation: Option<Reservation>,
    /// The nonce the transaction consumes, which must be its account's next one, if any.
    pub(crate) nonce_use: Option<NonceUse>,
}

/// A proposed block's transactions which reserve resources or consume account nonces, in block
/// order.
pub(crate) type ProposedReservations = Vec<ProposedReservation>;

/// The resource a stored transaction reserves, read from storage without the rest of the
/// transaction.
#[derive(Clone, Copy, PartialEq, Eq, Debug, DataSize)]
pub(crate) struct TransactionReservation {
    /// The transaction.
    pub(crate) transaction_hash: TransactionHash,
    /// The resource it reserves.
    pub(crate) reservation: Reservation,
}

/// The nonce of an account a transaction consumes, which must be the account's next one.
///
/// This is independent of the transaction's [`Reservation`]s: the account is locked whatever the
/// nonce, and the nonce is only checked to be the account's next one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, DataSize, Serialize, Deserialize)]
pub(crate) struct NonceUse {
    /// The account.
    pub(crate) account: AccountAddress,
    /// The nonce consumed.
    pub(crate) nonce: u64,
}

impl NonceUse {
    /// Returns the nonce an EVM transaction consumes: its sender's.
    #[cfg(test)]
    pub(crate) fn of_evm_transaction(transaction: &EvmTransaction) -> Self {
        NonceUse {
            account: AccountAddress::Evm(transaction.from()),
            nonce: transaction.nonce(),
        }
    }
}

/// Whether the transaction with this hash may reserve resources, so that its reservations must be
/// looked up when it is not otherwise known. For now only EVM transactions reserve any.
pub(crate) fn may_reserve(transaction_hash: &TransactionHash) -> bool {
    matches!(transaction_hash, TransactionHash::Evm(_))
}

/// A transaction does not consume an account's next nonce.
#[derive(Clone, Copy, PartialEq, Eq, Debug, DataSize)]
pub(crate) struct NonceMismatch {
    /// The account.
    pub(crate) account: AccountAddress,
    /// The account's next nonce.
    pub(crate) expected: u64,
    /// The nonce of the account the transaction consumes.
    pub(crate) actual: u64,
}

impl Display for NonceMismatch {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "nonce {} of {} is not its next nonce {}",
            self.actual, self.account, self.expected
        )
    }
}

/// The next nonce of each account whose nonces a sequence of transactions consumed, e.g. the
/// transactions placed so far in a block.
#[derive(Clone, Default, Debug)]
pub(crate) struct NonceChain {
    next: HashMap<AccountAddress, u64>,
}

impl NonceChain {
    /// Whether an earlier transaction in the sequence consumed a nonce of `account`.
    pub(crate) fn covers(&self, account: &AccountAddress) -> bool {
        self.next.contains_key(account)
    }

    /// Checks that `nonce_use` consumes its account's next nonce.
    ///
    /// The next nonce of an account the chain doesn't cover is `state_nonce(account)`, which is
    /// only called for such an account.
    pub(crate) fn check(
        &self,
        nonce_use: NonceUse,
        state_nonce: impl FnOnce(&AccountAddress) -> u64,
    ) -> Result<(), NonceMismatch> {
        let expected = match self.next.get(&nonce_use.account) {
            Some(next) => *next,
            None => state_nonce(&nonce_use.account),
        };
        if nonce_use.nonce != expected {
            return Err(NonceMismatch {
                account: nonce_use.account,
                expected,
                actual: nonce_use.nonce,
            });
        }
        Ok(())
    }

    /// Appends a transaction's `nonce_use` to the chain, without checking it.
    pub(crate) fn advance(&mut self, nonce_use: NonceUse) {
        let _ = self
            .next
            .insert(nonce_use.account, nonce_use.nonce.saturating_add(1));
    }

    /// Checks `nonce_use` as [`NonceChain::check`] does and, if it passes, appends it.
    pub(crate) fn try_extend(
        &mut self,
        nonce_use: NonceUse,
        state_nonce: impl FnOnce(&AccountAddress) -> u64,
    ) -> Result<(), NonceMismatch> {
        self.check(nonce_use, state_nonce)?;
        self.advance(nonce_use);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    //! Signed EVM transactions for tests.

    use alloy_consensus::{
        crypto::secp256k1, SignableTransaction, TxEip1559, TxEip7702, TxEnvelope,
    };
    use alloy_eips::{
        eip2718::Encodable2718,
        eip7702::{Authorization, SignedAuthorization},
    };
    use alloy_primitives::{Address as AlloyAddress, TxKind, B256, U256 as AlloyU256};
    use k256::ecdsa::SigningKey;

    use casper_types::evm::{self, EvmTransaction};

    /// The chain ID of [`signed_evm_transaction`], that of the default EVM chainspec.
    const DEFAULT_CHAIN_ID: u64 = 0;

    fn secret(key: u8) -> B256 {
        B256::from([key; 32])
    }

    /// The EVM account of the test secret key whose bytes are all `key`.
    pub(crate) fn evm_address(key: u8) -> evm::Address {
        let signing_key =
            SigningKey::from_slice(secret(key).as_slice()).expect("test EVM key should be valid");
        let address = AlloyAddress::from_private_key(&signing_key);
        evm::Address::new(address.into_array())
    }

    /// A transaction with nonce `nonce` from the account of `key`, signed for the default EVM
    /// chainspec, with the `(key, nonce)` EIP-7702 `authorizations`. `salt` goes into its input,
    /// to tell otherwise equal transactions apart.
    pub(crate) fn signed_evm_transaction(
        key: u8,
        nonce: u64,
        authorizations: &[(u8, u64)],
        salt: u64,
    ) -> EvmTransaction {
        signed_evm_transaction_for(DEFAULT_CHAIN_ID, 0, key, nonce, authorizations, salt)
    }

    /// An EIP-7702 transaction with nonce `nonce` from the account of `key`, signed for the
    /// default EVM chainspec, whose single authorization's signature doesn't recover.
    pub(crate) fn evm_transaction_with_unrecoverable_authorization(
        key: u8,
        nonce: u64,
    ) -> EvmTransaction {
        let authorization = Authorization {
            chain_id: AlloyU256::from(DEFAULT_CHAIN_ID),
            address: AlloyAddress::from([0x42; evm::ADDRESS_LENGTH]),
            nonce: 0,
        };
        let transaction = TxEip7702 {
            chain_id: DEFAULT_CHAIN_ID,
            nonce,
            gas_limit: 100_000,
            max_fee_per_gas: 0,
            max_priority_fee_per_gas: 0,
            to: AlloyAddress::from([1; evm::ADDRESS_LENGTH]),
            value: AlloyU256::ZERO,
            access_list: Default::default(),
            authorization_list: vec![SignedAuthorization::new_unchecked(
                authorization,
                0,
                AlloyU256::ZERO,
                AlloyU256::ZERO,
            )],
            input: Default::default(),
        };
        let signature = secp256k1::sign_message(secret(key), transaction.signature_hash())
            .expect("test EVM transaction signing should succeed");
        let envelope: TxEnvelope = transaction.into_signed(signature).into();
        EvmTransaction::from_signed_rlp(envelope.encoded_2718())
            .expect("test EVM transaction should decode")
    }

    /// As [`signed_evm_transaction`], for chain `chain_id`, paying `gas_price` with no priority
    /// fee.
    ///
    /// Without authorizations, the transaction is an EIP-1559 one, otherwise an EIP-7702 one.
    pub(crate) fn signed_evm_transaction_for(
        chain_id: u64,
        gas_price: u128,
        key: u8,
        nonce: u64,
        authorizations: &[(u8, u64)],
        salt: u64,
    ) -> EvmTransaction {
        let to = AlloyAddress::from([1; evm::ADDRESS_LENGTH]);
        let input = salt.to_be_bytes().to_vec().into();
        let gas_limit = 100_000;
        let envelope: TxEnvelope = if authorizations.is_empty() {
            let transaction = TxEip1559 {
                chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: gas_price,
                max_priority_fee_per_gas: 0,
                to: TxKind::Call(to),
                value: AlloyU256::ZERO,
                access_list: Default::default(),
                input,
            };
            let signature = secp256k1::sign_message(secret(key), transaction.signature_hash())
                .expect("test EVM transaction signing should succeed");
            transaction.into_signed(signature).into()
        } else {
            let authorization_list = authorizations
                .iter()
                .map(|(authority_key, authority_nonce)| {
                    let authorization = Authorization {
                        chain_id: AlloyU256::from(chain_id),
                        address: AlloyAddress::from([0x42; evm::ADDRESS_LENGTH]),
                        nonce: *authority_nonce,
                    };
                    let signature = secp256k1::sign_message(
                        secret(*authority_key),
                        authorization.signature_hash(),
                    )
                    .expect("test EVM authorization signing should succeed");
                    authorization.into_signed(signature)
                })
                .collect();
            let transaction = TxEip7702 {
                chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: gas_price,
                max_priority_fee_per_gas: 0,
                to,
                value: AlloyU256::ZERO,
                access_list: Default::default(),
                authorization_list,
                input,
            };
            let signature = secp256k1::sign_message(secret(key), transaction.signature_hash())
                .expect("test EVM transaction signing should succeed");
            transaction.into_signed(signature).into()
        };
        EvmTransaction::from_signed_rlp(envelope.encoded_2718())
            .expect("test EVM transaction should decode")
    }
}

#[cfg(test)]
mod tests {
    use super::{test_utils::evm_address, *};

    fn account(key: u8) -> AccountAddress {
        AccountAddress::Evm(evm_address(key))
    }

    fn nonce_use(key: u8, nonce: u64) -> NonceUse {
        NonceUse {
            account: account(key),
            nonce,
        }
    }

    #[test]
    fn should_reserve_only_sender_account() {
        let transaction = test_utils::signed_evm_transaction(1, 3, &[], 0);
        assert_eq!(
            Reservation::of_evm_transaction(&transaction),
            Reservation::Account(account(1))
        );
        assert_eq!(NonceUse::of_evm_transaction(&transaction), nonce_use(1, 3));
    }

    #[test]
    fn should_reserve_nothing_for_authorizations() {
        // Whatever their nonces, and whether or not their signatures recover, the accounts of an
        // authorization list reserve nothing: only the sender's account is reserved, and only its
        // nonce is consumed.
        for authorizations in [
            &[(2, 7), (1, 4), (2, 8)][..],
            &[(1, 3)],
            &[(2, 2), (2, 0)],
            &[(2, 5), (2, 5)],
        ] {
            let transaction = test_utils::signed_evm_transaction(1, 3, authorizations, 0);
            assert_eq!(
                Reservation::of_evm_transaction(&transaction),
                Reservation::Account(account(1)),
                "{authorizations:?}"
            );
            assert_eq!(
                NonceUse::of_evm_transaction(&transaction),
                nonce_use(1, 3),
                "{authorizations:?}"
            );
        }
        let transaction = test_utils::evm_transaction_with_unrecoverable_authorization(1, 3);
        assert_eq!(
            Reservation::of_evm_transaction(&transaction),
            Reservation::Account(account(1))
        );
    }

    #[test]
    fn should_chain_consecutive_nonces() {
        let state = HashMap::from([(account(1), 3), (account(2), 7)]);

        let mut chain = NonceChain::default();
        assert!(!chain.covers(&account(1)));
        chain
            .try_extend(nonce_use(1, 3), |account| state[account])
            .unwrap();
        chain
            .try_extend(nonce_use(2, 7), |account| state[account])
            .unwrap();
        assert!(chain.covers(&account(1)) && chain.covers(&account(2)));
        // Covered accounts don't consult the state.
        chain
            .try_extend(nonce_use(2, 8), |_| panic!("should not read state"))
            .unwrap();
        chain
            .try_extend(nonce_use(1, 4), |_| panic!("should not read state"))
            .unwrap();
        assert_eq!(
            chain.check(nonce_use(1, 4), |_| panic!("should not read state")),
            Err(NonceMismatch {
                account: account(1),
                expected: 5,
                actual: 4,
            })
        );
    }

    #[test]
    fn should_report_mismatch_without_advancing() {
        let mut chain = NonceChain::default();
        assert_eq!(
            chain.try_extend(nonce_use(1, 2), |_| 1),
            Err(NonceMismatch {
                account: account(1),
                expected: 1,
                actual: 2,
            })
        );
        assert!(!chain.covers(&account(1)));
    }
}
