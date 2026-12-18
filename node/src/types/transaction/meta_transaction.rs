mod meta_deploy;
mod meta_evm;
mod meta_transaction_v1;
use casper_execution_engine::engine_state::{SessionDataDeploy, SessionDataV1, SessionInputData};
use casper_types::{
    account::AccountHash, bytesrepr::ToBytes, Approval, Chainspec, Digest, EvmTransaction,
    ExecutableDeployItem, Gas, GasLimited, HashAddr, InitiatorAddr, InvalidDeploy,
    InvalidTransaction, InvalidTransactionV1, Phase, PricingHandling, PricingMode, TimeDiff,
    Timestamp, Transaction, TransactionArgs, TransactionEntryPoint, TransactionHash,
    TransactionTarget, INSTALL_UPGRADE_LANE_ID,
};
use core::fmt::{self, Debug, Display, Formatter};
use meta_deploy::MetaDeploy;
use meta_evm::MetaEvmTransaction;
pub(crate) use meta_transaction_v1::MetaTransactionV1;
use serde::Serialize;
use std::{borrow::Cow, collections::BTreeSet};

#[cfg(test)]
use super::fields_container::{ARGS_MAP_KEY, ENTRY_POINT_MAP_KEY, TARGET_MAP_KEY};

#[derive(Clone, Debug, Serialize)]
pub(crate) enum MetaTransaction {
    Deploy(MetaDeploy),
    Evm(MetaEvmTransaction),
    V1(MetaTransactionV1),
}

impl MetaTransaction {
    /// Returns the `TransactionHash` identifying this transaction.
    pub(crate) fn hash(&self) -> TransactionHash {
        match self {
            MetaTransaction::Deploy(meta_deploy) => {
                TransactionHash::from(*meta_deploy.deploy().hash())
            }
            MetaTransaction::Evm(evm) => evm.hash(),
            MetaTransaction::V1(txn) => TransactionHash::from(*txn.hash()),
        }
    }

    /// Timestamp.
    pub(crate) fn timestamp(&self) -> Timestamp {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.deploy().header().timestamp(),
            MetaTransaction::Evm(evm) => evm.timestamp(),
            MetaTransaction::V1(v1) => v1.timestamp(),
        }
    }

    /// Time to live.
    pub(crate) fn ttl(&self) -> TimeDiff {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.deploy().header().ttl(),
            MetaTransaction::Evm(evm) => evm.ttl(),
            MetaTransaction::V1(v1) => v1.ttl(),
        }
    }

    /// Returns the `Approval`s for this transaction.
    pub(crate) fn approvals(&self) -> BTreeSet<Approval> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.deploy().approvals().clone(),
            MetaTransaction::Evm(evm) => evm.approval().cloned().into_iter().collect(),
            MetaTransaction::V1(v1) => v1.approvals().clone(),
        }
    }

    /// Returns the Casper initiator address.
    pub(crate) fn initiator_addr(&self) -> InitiatorAddr {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.initiator_addr().clone(),
            MetaTransaction::Evm(evm) => evm.initiator_addr(),
            MetaTransaction::V1(txn) => txn.initiator_addr().clone(),
        }
    }

    /// Returns the set of account hashes corresponding to the public keys of the approvals.
    pub(crate) fn signers(&self) -> BTreeSet<AccountHash> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy
                .deploy()
                .approvals()
                .iter()
                .map(|approval| approval.signer().to_account_hash())
                .collect(),
            MetaTransaction::Evm(evm) => evm
                .approval()
                .into_iter()
                .map(|approval| approval.signer().to_account_hash())
                .collect(),
            MetaTransaction::V1(txn) => txn
                .approvals()
                .iter()
                .map(|approval| approval.signer().to_account_hash())
                .collect(),
        }
    }

    /// Returns `true` if `self` represents a native transfer deploy or a native V1 transaction.
    pub(crate) fn is_native(&self) -> bool {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.deploy().is_transfer(),
            MetaTransaction::Evm(_) => false,
            MetaTransaction::V1(v1_txn) => *v1_txn.target() == TransactionTarget::Native,
        }
    }

    pub(crate) fn is_wasm(&self) -> bool {
        match self {
            MetaTransaction::Deploy(meta_deploy) => !meta_deploy.deploy().is_transfer(),
            MetaTransaction::V1(v1_txn) => *v1_txn.target() != TransactionTarget::Native,
            MetaTransaction::Evm(_) => false,
        }
    }

    /// Should this transaction use standard payment processing?
    pub(crate) fn is_standard_payment(&self) -> bool {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy
                .deploy()
                .payment()
                .is_standard_payment(Phase::Payment),
            MetaTransaction::Evm(_) => true,
            MetaTransaction::V1(v1) => {
                if let PricingMode::PaymentLimited {
                    standard_payment, ..
                } = v1.pricing_mode()
                {
                    *standard_payment
                } else {
                    true
                }
            }
        }
    }

    /// Should this transaction use custom payment processing?
    pub(crate) fn is_custom_payment(&self) -> bool {
        match self {
            MetaTransaction::Deploy(meta_deploy) => !meta_deploy
                .deploy()
                .payment()
                .is_standard_payment(Phase::Payment),
            MetaTransaction::Evm(_) => false,
            MetaTransaction::V1(v1) => {
                if let PricingMode::PaymentLimited {
                    standard_payment, ..
                } = v1.pricing_mode()
                {
                    !*standard_payment
                } else {
                    false
                }
            }
        }
    }

    /// Authorization keys.
    pub(crate) fn authorization_keys(&self) -> BTreeSet<AccountHash> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy
                .deploy()
                .approvals()
                .iter()
                .map(|approval| approval.signer().to_account_hash())
                .collect(),
            MetaTransaction::Evm(evm) => evm
                .approval()
                .into_iter()
                .map(|approval| approval.signer().to_account_hash())
                .collect(),
            MetaTransaction::V1(transaction_v1) => transaction_v1
                .approvals()
                .iter()
                .map(|approval| approval.signer().to_account_hash())
                .collect(),
        }
    }

    /// The session args.
    pub(crate) fn session_args(&self) -> Cow<'_, TransactionArgs> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => Cow::Owned(TransactionArgs::Named(
                meta_deploy.deploy().session().args().clone(),
            )),
            MetaTransaction::Evm(_) => {
                unreachable!("EVM transactions do not have Casper session args")
            }
            MetaTransaction::V1(transaction_v1) => Cow::Borrowed(transaction_v1.args()),
        }
    }

    /// The entry point.
    pub(crate) fn entry_point(&self) -> TransactionEntryPoint {
        match self {
            MetaTransaction::Deploy(meta_deploy) => {
                meta_deploy.deploy().session().entry_point_name().into()
            }
            MetaTransaction::Evm(_) => {
                unreachable!("EVM transactions do not have Casper entry points")
            }
            MetaTransaction::V1(transaction_v1) => transaction_v1.entry_point().clone(),
        }
    }

    /// The transaction lane.
    pub(crate) fn transaction_lane(&self) -> u8 {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.lane_id(),
            MetaTransaction::Evm(evm) => evm.lane_id(),
            MetaTransaction::V1(v1) => v1.lane_id(),
        }
    }

    /// Returns the gas price tolerance.
    pub(crate) fn gas_price_tolerance(&self) -> Result<u8, InvalidTransaction> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy
                .deploy()
                .gas_price_tolerance()
                .map_err(InvalidTransaction::from),
            MetaTransaction::Evm(evm) => Ok(evm.gas_price_tolerance()),
            MetaTransaction::V1(v1) => Ok(v1.gas_price_tolerance()),
        }
    }

    pub(crate) fn gas_limit(&self, chainspec: &Chainspec) -> Result<Gas, InvalidTransaction> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy
                .deploy()
                .gas_limit(chainspec)
                .map_err(InvalidTransaction::from),
            MetaTransaction::Evm(evm) => {
                chainspec
                    .evm_config
                    .validate_transaction_gas_limit(evm.transaction().gas_limit())?;
                Ok(evm.gas_limit())
            }
            MetaTransaction::V1(v1) => v1.gas_limit(chainspec),
        }
    }

    /// Is the transaction the original transaction variant.
    pub(crate) fn is_deploy_transaction(&self) -> bool {
        match self {
            MetaTransaction::Deploy(_) => true,
            MetaTransaction::Evm(_) => false,
            MetaTransaction::V1(_) => false,
        }
    }

    /// Does this transaction provide the hash addr for a specific contract to invoke directly?
    pub(crate) fn is_contract_by_hash_invocation(&self) -> bool {
        self.contract_direct_address().is_some()
    }

    /// Returns a `hash_addr` for a targeted contract, if known.
    pub(crate) fn contract_direct_address(&self) -> Option<(HashAddr, String)> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => {
                if let ExecutableDeployItem::StoredContractByHash {
                    hash, entry_point, ..
                } = meta_deploy.session()
                {
                    return Some((hash.value(), entry_point.clone()));
                }
            }
            MetaTransaction::V1(v1) => {
                return v1.contract_direct_address();
            }
            MetaTransaction::Evm(_) => {}
        }
        None
    }

    /// Create a new `MetaTransaction` from a `Transaction`.
    pub(crate) fn from_transaction(
        transaction: &Transaction,
        pricing_handling: PricingHandling,
        chainspec: &Chainspec,
    ) -> Result<Self, InvalidTransaction> {
        match transaction {
            Transaction::Deploy(deploy) => MetaDeploy::from_deploy(
                deploy.clone(),
                pricing_handling,
                &chainspec.transaction_config.transaction_v1_config,
            )
            .map(MetaTransaction::Deploy),
            Transaction::V1(v1) => {
                MetaTransactionV1::from_transaction_v1(v1, chainspec).map(MetaTransaction::V1)
            }
            Transaction::Evm(evm) => {
                MetaEvmTransaction::from_evm_transaction(evm, &chainspec.evm_config)
                    .map(MetaTransaction::Evm)
            }
        }
    }

    pub(crate) fn is_config_compliant(
        &self,
        chainspec: &Chainspec,
        timestamp_leeway: TimeDiff,
        at: Timestamp,
    ) -> Result<(), InvalidTransaction> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy
                .deploy()
                .is_config_compliant(chainspec, timestamp_leeway, at)
                .map_err(InvalidTransaction::from),
            MetaTransaction::Evm(evm) => evm.is_config_compliant(chainspec).map_err(Into::into),
            MetaTransaction::V1(v1) => v1
                .is_config_compliant(chainspec, timestamp_leeway, at)
                .map_err(InvalidTransaction::from),
        }
    }

    /// Checks that no runtime argument name is used more than once.
    ///
    /// For a `Transaction::V1` this inspects the (named) transaction args; for a
    /// `Transaction::Deploy` it inspects both the payment and the session args of the contained
    /// `ExecutableDeployItem`.
    pub(crate) fn ensure_no_duplicate_args(&self) -> Result<(), InvalidTransaction> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => {
                let deploy = meta_deploy.deploy();
                for args in [deploy.payment().args(), deploy.session().args()] {
                    if let Some(arg_name) = args.find_duplicate_name() {
                        return Err(InvalidTransaction::Deploy(InvalidDeploy::DuplicateArg {
                            arg_name: arg_name.to_string(),
                        }));
                    }
                }
            }
            MetaTransaction::V1(v1) => {
                if let Some(arg_name) = v1
                    .args()
                    .as_named()
                    .and_then(|args| args.find_duplicate_name())
                {
                    return Err(InvalidTransaction::V1(InvalidTransactionV1::DuplicateArg {
                        arg_name: arg_name.to_string(),
                    }));
                }
            }
            // EVM transactions carry calldata, not named Casper runtime args.
            MetaTransaction::Evm(_) => {}
        }
        Ok(())
    }

    pub(crate) fn payload_hash(&self) -> Digest {
        match self {
            MetaTransaction::Deploy(meta_deploy) => *meta_deploy.deploy().body_hash(),
            MetaTransaction::Evm(evm) => evm.payload_hash(),
            MetaTransaction::V1(v1) => *v1.payload_hash(),
        }
    }

    pub(crate) fn to_session_input_data(&self) -> SessionInputData<'_> {
        let is_standard_payment = self.is_standard_payment();
        match self {
            MetaTransaction::Deploy(meta_deploy) => {
                let deploy = meta_deploy.deploy();
                let initiator_addr = meta_deploy.initiator_addr();
                let data = SessionDataDeploy::new(
                    deploy.hash(),
                    deploy.session(),
                    initiator_addr,
                    self.signers().clone(),
                    is_standard_payment,
                );
                SessionInputData::DeploySessionData { data }
            }
            MetaTransaction::Evm(_) => {
                unreachable!("EVM transactions do not have Casper session input data")
            }
            MetaTransaction::V1(v1) => {
                let initiator_addr = v1.initiator_addr();
                let data = SessionDataV1::new(
                    v1.args().as_named().expect("V1 wasm args should be named and validated at the transaction acceptor level"),
                    v1.target(),
                    v1.entry_point(),
                    v1.lane_id() == INSTALL_UPGRADE_LANE_ID,
                    v1.hash(),
                    v1.pricing_mode(),
                    initiator_addr,
                    self.signers().clone(),
                    is_standard_payment,
                );
                SessionInputData::SessionDataV1 { data }
            }
        }
    }

    /// Returns the `SessionInputData` for a payment code if present.
    pub(crate) fn to_payment_input_data(&self) -> SessionInputData<'_> {
        match self {
            MetaTransaction::Deploy(meta_deploy) => {
                let initiator_addr = meta_deploy.initiator_addr();
                let is_standard_payment = matches!(meta_deploy.deploy().payment(), ExecutableDeployItem::ModuleBytes { module_bytes, .. } if module_bytes.is_empty());
                let deploy = meta_deploy.deploy();
                let data = SessionDataDeploy::new(
                    deploy.hash(),
                    deploy.payment(),
                    initiator_addr,
                    self.signers().clone(),
                    is_standard_payment,
                );
                SessionInputData::DeploySessionData { data }
            }
            MetaTransaction::Evm(_) => {
                unreachable!("EVM transactions do not have Casper payment input data")
            }
            MetaTransaction::V1(v1) => {
                let initiator_addr = v1.initiator_addr();

                let is_standard_payment = if let PricingMode::PaymentLimited {
                    standard_payment,
                    ..
                } = v1.pricing_mode()
                {
                    *standard_payment
                } else {
                    true
                };

                // Under V1 transaction we don't have a separate payment code, and custom payment is
                // executed as session code with a phase set to Payment.
                let data = SessionDataV1::new(
                    v1.args().as_named().expect("V1 wasm args should be named and validated at the transaction acceptor level"),
                    v1.target(),
                    v1.entry_point(),
                    v1.lane_id() == INSTALL_UPGRADE_LANE_ID,
                    v1.hash(),
                    v1.pricing_mode(),
                    initiator_addr,
                    self.signers().clone(),
                    is_standard_payment,
                );
                SessionInputData::SessionDataV1 { data }
            }
        }
    }

    /// Size estimate.
    pub(crate) fn size_estimate(&self) -> usize {
        match self {
            MetaTransaction::Deploy(meta_deploy) => meta_deploy.deploy().serialized_length(),
            MetaTransaction::Evm(evm) => evm.serialized_length(),
            MetaTransaction::V1(v1) => v1.serialized_length(),
        }
    }

    pub(crate) fn is_v1_wasm(&self) -> bool {
        match self {
            MetaTransaction::Deploy(_) => true,
            MetaTransaction::Evm(_) => false,
            MetaTransaction::V1(v1) => v1.is_v1_wasm(),
        }
    }

    pub(crate) fn is_v2_wasm(&self) -> bool {
        match self {
            MetaTransaction::Deploy(_) => false,
            MetaTransaction::Evm(_) => false,
            MetaTransaction::V1(v1) => v1.is_v2_wasm(),
        }
    }

    pub(crate) fn seed(&self) -> Option<[u8; 32]> {
        match self {
            MetaTransaction::Deploy(_) => None,
            MetaTransaction::Evm(_) => None,
            MetaTransaction::V1(v1) => v1.seed(),
        }
    }

    pub(crate) fn is_install_or_upgrade(&self) -> bool {
        match self {
            MetaTransaction::Deploy(_) => false,
            MetaTransaction::Evm(_) => false,
            MetaTransaction::V1(meta_transaction_v1) => {
                meta_transaction_v1.lane_id() == INSTALL_UPGRADE_LANE_ID
            }
        }
    }

    pub(crate) fn transferred_value(&self) -> Option<u64> {
        match self {
            MetaTransaction::Deploy(_) => None,
            MetaTransaction::Evm(_) => None,
            MetaTransaction::V1(v1) => Some(v1.transferred_value()),
        }
    }

    pub(crate) fn target(&self) -> Option<TransactionTarget> {
        match self {
            MetaTransaction::Deploy(_) => None,
            MetaTransaction::Evm(_) => None,
            MetaTransaction::V1(v1) => Some(v1.target().clone()),
        }
    }

    pub(crate) fn as_evm(&self) -> Option<&EvmTransaction> {
        match self {
            MetaTransaction::Evm(evm) => Some(evm.transaction()),
            _ => None,
        }
    }
}

impl Display for MetaTransaction {
    fn fmt(&self, formatter: &mut Formatter) -> fmt::Result {
        match self {
            MetaTransaction::Deploy(meta_deploy) => Display::fmt(meta_deploy.deploy(), formatter),
            MetaTransaction::Evm(evm) => Display::fmt(evm, formatter),
            MetaTransaction::V1(txn) => Display::fmt(txn, formatter),
        }
    }
}

#[cfg(test)]
/// Calculates the laned based on properties of the transaction
pub(crate) fn calculate_transaction_lane_for_transaction(
    transaction: &Transaction,
    chainspec: &Chainspec,
) -> Result<u8, InvalidTransaction> {
    use casper_types::calculate_transaction_lane;

    match transaction {
        Transaction::Deploy(_) => {
            let meta = MetaTransaction::from_transaction(
                transaction,
                chainspec.core_config.pricing_handling,
                chainspec,
            )?;
            Ok(meta.transaction_lane())
        }
        Transaction::Evm(_) => {
            let meta = MetaTransaction::from_transaction(
                transaction,
                chainspec.core_config.pricing_handling,
                chainspec,
            )?;
            Ok(meta.transaction_lane())
        }
        Transaction::V1(v1) => {
            let args_binary_len = v1
                .payload()
                .fields()
                .get(&ARGS_MAP_KEY)
                .map(|field| field.len())
                .unwrap_or(0);
            let target: TransactionTarget =
                v1.deserialize_field(TARGET_MAP_KEY).map_err(|error| {
                    InvalidTransaction::V1(InvalidTransactionV1::CouldNotDeserializeField { error })
                })?;
            let entry_point: TransactionEntryPoint =
                v1.deserialize_field(ENTRY_POINT_MAP_KEY).map_err(|error| {
                    InvalidTransaction::V1(InvalidTransactionV1::CouldNotDeserializeField { error })
                })?;
            let serialized_length = v1.serialized_length();
            let pricing_mode = v1.payload().pricing_mode();
            calculate_transaction_lane(
                &entry_point,
                &target,
                pricing_mode,
                &chainspec.transaction_config.transaction_v1_config,
                serialized_length as u64,
                args_binary_len as u64,
            )
            .map_err(InvalidTransaction::V1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TransactionHeader;
    use alloy_consensus::{
        SignableTransaction, TxEip1559, TxEip2930, TxEip7702, TxEnvelope, TxLegacy,
    };
    use alloy_eips::{
        eip2718::Encodable2718,
        eip2930::{AccessList, AccessListItem},
        eip7702::Authorization as AlloyAuthorization,
    };
    use alloy_primitives::{Address as AlloyAddress, Signature, TxKind, B256, U256};
    use casper_types::{
        evm, EvmTransactionError, InitiatorAddr, TransactionLaneDefinition, DEFAULT_WEI_PER_MOTE,
    };

    const CHAIN_ID: u64 = 7;
    const BASE_FEE: u64 = 1_000_000;
    const BASE_FEE_WEI: u128 = BASE_FEE as u128 * DEFAULT_WEI_PER_MOTE as u128;
    // An arbitrary id for a test EVM lane; the numeric value carries no special meaning.
    const EVM_LANE: u8 = 100;

    #[test]
    fn evm_from_transaction_exposes_metadata() {
        let chainspec = chainspec();
        let evm_transaction = legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, 21_000);
        let transaction = Transaction::from_evm(evm_transaction.clone());
        let meta = MetaTransaction::from_transaction(
            &transaction,
            chainspec.core_config.pricing_handling,
            &chainspec,
        )
        .expect("EVM transaction metadata should be created");

        assert_eq!(meta.hash(), transaction.hash());
        assert_eq!(meta.timestamp(), evm_transaction.timestamp());
        assert_eq!(meta.ttl(), evm_transaction.ttl());
        assert_eq!(
            meta.approvals(),
            evm_transaction.approval().cloned().into_iter().collect()
        );
        assert_eq!(meta.initiator_addr(), evm_transaction.initiator_addr());
        assert_eq!(meta.transaction_lane(), EVM_LANE);
        assert_eq!(meta.gas_limit(&chainspec).unwrap(), Gas::new(21_000));
        assert_eq!(meta.gas_price_tolerance().unwrap(), u8::MAX);
        assert_eq!(meta.size_estimate(), evm_transaction.serialized_length());
        assert!(meta.is_standard_payment());
        assert!(!meta.is_custom_payment());
        assert!(!meta.is_v1_wasm());
        assert!(!meta.is_v2_wasm());
        assert!(meta.seed().is_none());
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("valid EVM transaction should be config compliant");
    }

    #[test]
    fn evm_transaction_header_keeps_initiator_addr() {
        let evm_transaction = legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, 21_000);
        let expected_initiator_addr = InitiatorAddr::Eoa(evm_transaction.from());

        assert_eq!(
            Transaction::from_evm(evm_transaction.clone()).initiator_addr(),
            expected_initiator_addr
        );

        let header = TransactionHeader::from(&evm_transaction);
        let TransactionHeader::Evm(metadata) = header else {
            panic!("expected EVM transaction header");
        };
        assert_eq!(metadata.initiator_addr(), &expected_initiator_addr);
    }

    #[test]
    fn evm_from_transaction_requires_lane() {
        let mut chainspec = chainspec();
        chainspec.evm_config.set_transaction_lanes(vec![]);
        let transaction =
            Transaction::from_evm(legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, 21_000));
        let error = MetaTransaction::from_transaction(
            &transaction,
            chainspec.core_config.pricing_handling,
            &chainspec,
        )
        .expect_err("EVM transaction should need a lane");
        assert!(matches!(
            error,
            InvalidTransaction::Evm(EvmTransactionError::MissingTransactionLane)
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_disabled_evm() {
        let mut chainspec = chainspec();
        chainspec.evm_config.enabled = false;
        let meta = evm_meta(
            &chainspec,
            legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, 21_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::Disabled))
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_unprotected_legacy_transaction() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, legacy_transaction(None, BASE_FEE_WEI, 21_000));
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("Osaka permits unprotected legacy transactions");
    }

    #[test]
    fn evm_config_compliance_rejects_mismatched_chain_id() {
        let chainspec = chainspec();
        for gas_price in [BASE_FEE_WEI, BASE_FEE_WEI - 1] {
            let meta = evm_meta(
                &chainspec,
                legacy_transaction(Some(CHAIN_ID + 1), gas_price, 21_000),
            );
            assert!(matches!(
                meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
                Err(InvalidTransaction::Evm(EvmTransactionError::ChainIdMismatch {
                    expected: CHAIN_ID,
                    actual
                })) if actual == CHAIN_ID + 1
            ));
        }
    }

    #[test]
    fn evm_config_compliance_rejects_gas_price_below_base_fee() {
        let chainspec = chainspec();
        for chain_id in [Some(CHAIN_ID), None] {
            let meta = evm_meta(
                &chainspec,
                legacy_transaction(chain_id, BASE_FEE_WEI - 1, 21_000),
            );
            assert!(matches!(
                meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
                Err(InvalidTransaction::Evm(EvmTransactionError::GasPriceBelowBaseFee {
                    gas_price,
                    base_fee
                })) if gas_price == BASE_FEE_WEI - 1 && base_fee == BASE_FEE_WEI
            ));
        }
    }

    #[test]
    fn evm_config_compliance_rejects_legacy_positive_effective_priority_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI + 1, 21_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::PositiveEffectivePriorityFeePerGas {
                    priority_fee_per_gas: 1
                }
            ))
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_legacy_priority_fee() {
        let chainspec = chainspec();
        let transaction = legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, 21_000);
        let mut transaction =
            serde_json::to_value(transaction).expect("transaction should serialize");
        transaction["max_priority_fee_per_gas"] = serde_json::Value::from(1);
        let transaction =
            serde_json::from_value(transaction).expect("transaction should deserialize");
        let meta = evm_meta(&chainspec, transaction);

        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::UnexpectedMaxPriorityFeePerGas {
                    max_priority_fee_per_gas
                }
            )) if max_priority_fee_per_gas == 1
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_eip2930_at_base_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, eip2930_transaction(BASE_FEE_WEI, 21_000));

        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("EIP-2930 gas price equal to base fee should be accepted");
    }

    #[test]
    fn evm_config_compliance_accepts_eip2930_with_access_list() {
        let chainspec = chainspec();
        // Intrinsic gas: 21,000 base plus one 2,400 address and one 1,900
        // storage key prepayment.
        let meta = evm_meta(
            &chainspec,
            eip2930_transaction_with_access_list(
                BASE_FEE_WEI,
                21_000 + 2_400 + 1_900,
                AccessList(vec![AccessListItem {
                    address: AlloyAddress::from([2u8; 20]),
                    storage_keys: vec![B256::from([3u8; 32])],
                }]),
            ),
        );

        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("access-list transaction with sufficient gas limit should be accepted");
    }

    #[test]
    fn evm_config_compliance_rejects_access_list_intrinsic_gas_above_gas_limit() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip2930_transaction_with_access_list(
                BASE_FEE_WEI,
                21_000 + 2_400 + 1_900 - 1,
                AccessList(vec![AccessListItem {
                    address: AlloyAddress::from([2u8; 20]),
                    storage_keys: vec![B256::from([3u8; 32])],
                }]),
            ),
        );

        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::IntrinsicGasExceedsGasLimit {
                    intrinsic_gas,
                    gas_limit
                }
            )) if intrinsic_gas == 21_000 + 2_400 + 1_900 && gas_limit == 21_000 + 2_400 + 1_900 - 1
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_eip2930_positive_effective_priority_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, eip2930_transaction(BASE_FEE_WEI + 1, 21_000));

        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::PositiveEffectivePriorityFeePerGas {
                    priority_fee_per_gas: 1
                }
            ))
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_unsigned_call() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, unsigned_call(CHAIN_ID, BASE_FEE_WEI, 21_000));
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("unsigned EVM call should be config compliant");
    }

    #[test]
    fn evm_config_compliance_allows_unsigned_call_gas_price_above_base_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            unsigned_call(CHAIN_ID, BASE_FEE_WEI + 1, 21_000),
        );
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("unsigned EVM call should not be subject to the tip policy");
    }

    #[test]
    fn evm_config_compliance_rejects_unsigned_call_mismatched_chain_id() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            unsigned_call(CHAIN_ID + 1, BASE_FEE_WEI, 21_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::ChainIdMismatch {
                expected: CHAIN_ID,
                actual
            })) if actual == CHAIN_ID + 1
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_unsigned_call_gas_price_below_base_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            unsigned_call(CHAIN_ID, BASE_FEE_WEI - 1, 21_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::GasPriceBelowBaseFee {
                gas_price,
                base_fee
            })) if gas_price == BASE_FEE_WEI - 1 && base_fee == BASE_FEE_WEI
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_signed_fractional_mote_value() {
        let chainspec = chainspec();
        let transaction =
            legacy_transaction_with_value(Some(CHAIN_ID), BASE_FEE_WEI, 21_000, U256::from(1u64));
        let meta = evm_meta(&chainspec, transaction);

        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::ValueNotRepresentable {
                    value,
                    wei_per_mote
                }
            )) if value == casper_types::U256::from(1u64)
                && wei_per_mote == DEFAULT_WEI_PER_MOTE
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_unsigned_fractional_mote_value() {
        let chainspec = chainspec();
        let transaction = unsigned_call_with_value(
            CHAIN_ID,
            BASE_FEE_WEI,
            21_000,
            casper_types::U256::from(1u64),
        );
        let meta = evm_meta(&chainspec, transaction);

        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("unsigned simulations should preserve arbitrary wei values");
    }

    #[test]
    fn evm_config_compliance_rejects_max_fee_below_base_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, eip1559_transaction(BASE_FEE_WEI - 1, 0, 60_000));
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::MaxFeePerGasBelowBaseFee {
                max_fee_per_gas,
                base_fee
            })) if max_fee_per_gas == BASE_FEE_WEI - 1 && base_fee == BASE_FEE_WEI
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_metamask_zero_effective_priority_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, eip1559_transaction(BASE_FEE_WEI, 1, 60_000));
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("a non-zero cap with no fee headroom should have zero effective tip");
    }

    #[test]
    fn evm_config_compliance_accepts_zero_tip_with_max_fee_headroom() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip1559_transaction(BASE_FEE_WEI + 100, 0, 60_000),
        );
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("a zero priority cap should allow max-fee headroom");
    }

    #[test]
    fn evm_config_compliance_rejects_positive_effective_priority_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(&chainspec, eip1559_transaction(BASE_FEE_WEI + 1, 1, 60_000));
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::PositiveEffectivePriorityFeePerGas {
                    priority_fee_per_gas: 1
                }
            ))
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_priority_cap_above_max_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip1559_transaction(BASE_FEE_WEI, BASE_FEE_WEI + 1, 60_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::MaxPriorityFeePerGasExceedsMaxFeePerGas {
                    max_priority_fee_per_gas,
                    max_fee_per_gas
                }
            )) if max_priority_fee_per_gas == BASE_FEE_WEI + 1
                && max_fee_per_gas == BASE_FEE_WEI
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_eip7702() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip7702_transaction(CHAIN_ID, BASE_FEE_WEI, 0, 60_000),
        );
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("valid EIP-7702 transaction should be config compliant");
    }

    #[test]
    fn evm_config_compliance_rejects_eip7702_mismatched_chain_id() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip7702_transaction(CHAIN_ID + 1, BASE_FEE_WEI, 0, 60_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::ChainIdMismatch {
                expected: CHAIN_ID,
                actual
            })) if actual == CHAIN_ID + 1
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_eip7702_max_fee_below_base_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip7702_transaction(CHAIN_ID, BASE_FEE_WEI - 1, 0, 60_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::MaxFeePerGasBelowBaseFee {
                max_fee_per_gas,
                base_fee
            })) if max_fee_per_gas == BASE_FEE_WEI - 1 && base_fee == BASE_FEE_WEI
        ));
    }

    #[test]
    fn evm_config_compliance_accepts_eip7702_zero_effective_priority_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip7702_transaction(CHAIN_ID, BASE_FEE_WEI, 1, 60_000),
        );
        meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero())
            .expect("a non-zero EIP-7702 cap with no headroom should be accepted");
    }

    #[test]
    fn evm_config_compliance_rejects_eip7702_positive_effective_priority_fee() {
        let chainspec = chainspec();
        let meta = evm_meta(
            &chainspec,
            eip7702_transaction(CHAIN_ID, BASE_FEE_WEI + 1, 1, 60_000),
        );
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::PositiveEffectivePriorityFeePerGas {
                    priority_fee_per_gas: 1
                }
            ))
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_gas_limit_above_block_limit() {
        let mut chainspec = chainspec();
        let gas_limit = 100_001;
        let meta = evm_meta(
            &chainspec,
            legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, gas_limit),
        );
        // Exercise the block check below Osaka's protocol transaction cap.
        chainspec.evm_config.block_gas_limit = 100_000;
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::GasLimitExceedsBlockGasLimit {
                gas_limit: actual_gas_limit,
                block_gas_limit
            })) if actual_gas_limit == gas_limit && block_gas_limit == chainspec.evm_config.block_gas_limit
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_eip7702_gas_limit_above_block_limit() {
        let mut chainspec = chainspec();
        let gas_limit = 100_001;
        let meta = evm_meta(
            &chainspec,
            eip7702_transaction(CHAIN_ID, BASE_FEE_WEI, 0, gas_limit),
        );
        // Exercise the block check below Osaka's protocol transaction cap.
        chainspec.evm_config.block_gas_limit = 100_000;
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(EvmTransactionError::GasLimitExceedsBlockGasLimit {
                gas_limit: actual_gas_limit,
                block_gas_limit
            })) if actual_gas_limit == gas_limit && block_gas_limit == chainspec.evm_config.block_gas_limit
        ));
    }

    #[test]
    fn evm_config_compliance_rejects_invalid_approval() {
        let chainspec = chainspec();
        let evm_transaction =
            legacy_transaction(Some(CHAIN_ID), BASE_FEE_WEI, 21_000).with_evm_approval(None);
        let meta = evm_meta(&chainspec, evm_transaction);
        assert!(matches!(
            meta.is_config_compliant(&chainspec, TimeDiff::from_seconds(0), Timestamp::zero()),
            Err(InvalidTransaction::Evm(
                EvmTransactionError::MissingApproval
            ))
        ));
    }

    fn chainspec() -> Chainspec {
        let mut chainspec = Chainspec::default();
        chainspec.evm_config.enabled = true;
        chainspec.evm_config.chain_id = CHAIN_ID;
        chainspec.evm_config.base_fee = BASE_FEE;
        chainspec.evm_config.block_gas_limit = 30_000_000;
        chainspec
            .evm_config
            .set_transaction_lanes(vec![TransactionLaneDefinition::new(
                EVM_LANE,
                u64::MAX,
                10_000,
                u64::MAX,
                10,
            )]);
        chainspec
    }

    fn evm_meta(chainspec: &Chainspec, evm_transaction: EvmTransaction) -> MetaTransaction {
        MetaTransaction::from_transaction(
            &Transaction::from_evm(evm_transaction),
            chainspec.core_config.pricing_handling,
            chainspec,
        )
        .expect("EVM transaction metadata should be created")
    }

    fn unsigned_call(chain_id: u64, gas_price: u128, gas_limit: u64) -> EvmTransaction {
        unsigned_call_with_value(chain_id, gas_price, gas_limit, casper_types::U256::zero())
    }

    fn unsigned_call_with_value(
        chain_id: u64,
        gas_price: u128,
        gas_limit: u64,
        value: casper_types::U256,
    ) -> EvmTransaction {
        EvmTransaction::new_unsigned_call(
            Timestamp::zero(),
            TimeDiff::from_seconds(60),
            chain_id,
            evm::Address::new([1u8; 20]),
            Some(evm::Address::new([2u8; 20])),
            value,
            Default::default(),
            gas_limit,
            gas_price,
        )
    }

    fn legacy_transaction(
        chain_id: Option<u64>,
        gas_price: u128,
        gas_limit: u64,
    ) -> EvmTransaction {
        legacy_transaction_with_value(chain_id, gas_price, gas_limit, U256::ZERO)
    }

    fn legacy_transaction_with_value(
        chain_id: Option<u64>,
        gas_price: u128,
        gas_limit: u64,
        value: U256,
    ) -> EvmTransaction {
        // Ethereum legacy transactions are the original, untyped transaction
        // envelope. With EIP-155 replay protection they include a chain ID,
        // but they still use a single fixed `gas_price` instead of separate
        // base-fee and priority-fee fields.
        let tx = TxLegacy {
            chain_id,
            nonce: 0,
            gas_price,
            gas_limit,
            to: TxKind::Call(AlloyAddress::from([1u8; 20])),
            value,
            input: Default::default(),
        };
        signed_transaction(tx.into_signed(Signature::test_signature()).into())
    }

    fn eip1559_transaction(
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        gas_limit: u64,
    ) -> EvmTransaction {
        // EIP-1559 transactions are typed dynamic-fee transactions. Casper
        // currently accepts this envelope for tooling compatibility, but
        // requires an effective priority fee of zero because transactions are
        // not packed by priority fee. The cap itself may be non-zero when
        // `max_fee_per_gas == base_fee`.
        let tx = TxEip1559 {
            chain_id: CHAIN_ID,
            nonce: 0,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(AlloyAddress::from([1u8; 20])),
            value: U256::ZERO,
            access_list: Default::default(),
            input: Default::default(),
        };
        signed_transaction(tx.into_signed(Signature::test_signature()).into())
    }

    fn eip2930_transaction(gas_price: u128, gas_limit: u64) -> EvmTransaction {
        eip2930_transaction_with_access_list(gas_price, gas_limit, AccessList::default())
    }

    fn eip2930_transaction_with_access_list(
        gas_price: u128,
        gas_limit: u64,
        access_list: AccessList,
    ) -> EvmTransaction {
        let tx = TxEip2930 {
            chain_id: CHAIN_ID,
            nonce: 0,
            gas_price,
            gas_limit,
            to: TxKind::Call(AlloyAddress::from([1u8; 20])),
            value: U256::ZERO,
            access_list,
            input: Default::default(),
        };
        signed_transaction(tx.into_signed(Signature::test_signature()).into())
    }

    fn eip7702_transaction(
        chain_id: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        gas_limit: u64,
    ) -> EvmTransaction {
        let authorization = AlloyAuthorization {
            chain_id: U256::from(chain_id),
            address: AlloyAddress::from([2u8; 20]),
            nonce: 0,
        }
        .into_signed(Signature::test_signature());
        let tx = TxEip7702 {
            chain_id,
            nonce: 0,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: AlloyAddress::from([1u8; 20]),
            value: U256::ZERO,
            access_list: Default::default(),
            authorization_list: vec![authorization],
            input: Default::default(),
        };
        signed_transaction(tx.into_signed(Signature::test_signature()).into())
    }

    fn signed_transaction(envelope: TxEnvelope) -> EvmTransaction {
        EvmTransaction::from_signed_rlp(
            envelope.encoded_2718(),
            Timestamp::zero(),
            TimeDiff::from_seconds(60),
        )
        .expect("EVM transaction should decode")
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use casper_types::{gens::legal_transaction_arb, TransactionLaneDefinition};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn construction_roundtrip(transaction in legal_transaction_arb()) {
            let mut chainspec = Chainspec::default();
            // These min/max values are in no way legal for running the node, but they should be
            // considered for the structural integrity of the serialization itself
            chainspec.vacancy_config.min_gas_price = 0;
            chainspec.vacancy_config.max_gas_price = u8::MAX;
            // Enable both runtimes so the proptest covers VmCasperV1 and VmCasperV2 transactions.
            chainspec.transaction_config.runtime_config.vm_casper_v1 = true;
            chainspec.transaction_config.runtime_config.vm_casper_v2 = true;
            chainspec.transaction_config.transaction_v1_config.set_wasm_lanes(vec![
                TransactionLaneDefinition::new(3, u64::MAX / 2, 10000, u64::MAX / 2, 10),
                TransactionLaneDefinition::new(4, u64::MAX, 10000, u64::MAX, 10),
                ]);
            let maybe_transaction = MetaTransaction::from_transaction(&transaction, PricingHandling::PaymentLimited, &chainspec);
            prop_assert!(maybe_transaction.is_ok(), "{:?}", maybe_transaction);
        }
    }
}
