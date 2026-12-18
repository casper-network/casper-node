//! Support for applying upgrades on the execution engine.
use blake2::{
    digest::{Update, VariableOutput},
    Blake2bVar,
};
use num_rational::Ratio;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::{
    global_state::state::StateProvider,
    system::evm::{should_upsert_system_predeploys, upsert_preinstalls, upsert_system_predeploys},
    tracking_copy::{AddResult, TrackingCopy, TrackingCopyEntityExt, TrackingCopyExt},
    AddressGenerator,
};
use casper_types::{
    addressable_entity::{
        ActionThresholds, AssociatedKeys, EntityKind, NamedKeyAddr, NamedKeyValue,
    },
    bytesrepr::{self, Bytes, ToBytes},
    contracts::{ContractHash, ContractPackageStatus, NamedKeys},
    system::{
        auction::{
            BidAddr, BidAddrTag, BidKind, DelegatorBid, DelegatorKind,
            SeigniorageRecipientsSnapshotV1, SeigniorageRecipientsSnapshotV2,
            SeigniorageRecipientsV2, Unbond, UnbondEra, UnbondKind, ValidatorBid,
            AUCTION_DELAY_KEY, DEFAULT_SEIGNIORAGE_RECIPIENTS_SNAPSHOT_VERSION,
            ERA_END_TIMESTAMP_MILLIS_KEY, ERA_ID_KEY, LOCKED_FUNDS_PERIOD_KEY,
            MINIMUM_DELEGATION_RATE_KEY, SEIGNIORAGE_RECIPIENTS_SNAPSHOT_KEY,
            SEIGNIORAGE_RECIPIENTS_SNAPSHOT_VERSION_KEY, UNBONDING_DELAY_KEY, VALIDATOR_SLOTS_KEY,
        },
        handle_payment::{ACCUMULATION_PURSE_KEY, PAYMENT_PURSE_KEY},
        mint::{
            MINT_GAS_HOLD_HANDLING_KEY, MINT_GAS_HOLD_INTERVAL_KEY, MINT_SUSTAIN_PURSE_KEY,
            ROUND_SEIGNIORAGE_RATE_KEY, TOTAL_SUPPLY_KEY,
        },
        SystemEntityType, AUCTION, HANDLE_PAYMENT, MINT,
    },
    AccessRights, Account, AddressableEntity, AddressableEntityHash, BlockGlobalAddr, ByteCode,
    ByteCodeAddr, ByteCodeHash, ByteCodeKind, CLValue, CLValueError, Contract, Digest, EntityAddr,
    EntityMigrationMode, EntityVersionKey, EntityVersions, EntryPointAddr, EntryPointValue,
    EntryPoints, EraId, FeeHandling, Groups, HashAddr, Key, KeyTag, Motes, Package, PackageHash,
    PackageStatus, Phase, ProtocolUpgradeConfig, ProtocolVersion, PublicKey, RewardsHandling,
    StoredValue, SystemHashRegistry, URef, URefAddr, REWARDS_HANDLING_RATIO_TAG, U512,
};

const NO_CARRY_FORWARD: bool = false;
const CARRY_FORWARD: bool = true;

/// Represents outcomes of a failed protocol upgrade.
#[derive(Clone, Error, Debug)]
pub enum ProtocolUpgradeError {
    /// Protocol version used in the deploy is invalid.
    #[error("Invalid protocol version: {0}")]
    InvalidProtocolVersion(ProtocolVersion),
    /// Error validating a protocol upgrade config.
    #[error("Invalid upgrade config")]
    InvalidUpgradeConfig,
    /// Unable to retrieve a system contract.
    #[error("Unable to retrieve system contract: {0}")]
    UnableToRetrieveSystemContract(String),
    /// Unable to retrieve a system contract package.
    #[error("Unable to retrieve system contract package: {0}")]
    UnableToRetrieveSystemContractPackage(String),
    /// Unable to disable previous version of a system contract.
    #[error("Failed to disable previous version of system contract: {0}")]
    FailedToDisablePreviousVersion(String),
    /// (De)serialization error.
    #[error("Bytesrepr error: {0}")]
    Bytesrepr(String),
    /// Failed to create system entity registry.
    #[error("Failed to insert system entity registry")]
    FailedToCreateSystemRegistry,
    /// Found unexpected variant of a key.
    #[error("Unexpected key variant")]
    UnexpectedKeyVariant,
    /// Found unexpected variant of a stored value.
    #[error("Unexpected stored value variant")]
    UnexpectedStoredValueVariant,
    /// Failed to convert into a CLValue.
    #[error("{0}")]
    CLValue(String),
    /// Missing system contract hash.
    #[error("Missing system contract hash: {0}")]
    MissingSystemEntityHash(String),
    /// Tracking copy error.
    #[error("{0}")]
    TrackingCopy(crate::tracking_copy::TrackingCopyError),
    /// Missing stored value expected to be in global state.
    #[error("Missing expected stored value: {0}")]
    MissingStoredValue(String),
    /// Failed to install an EVM predeploy.
    #[error("EVM predeploy error: {0}")]
    EvmPredeploy(String),
    /// Failed to install an EVM preinstall.
    #[error("EVM preinstall error: {0}")]
    EvmPreinstall(String),
}

impl From<CLValueError> for ProtocolUpgradeError {
    fn from(v: CLValueError) -> Self {
        Self::CLValue(v.to_string())
    }
}

impl From<crate::tracking_copy::TrackingCopyError> for ProtocolUpgradeError {
    fn from(err: crate::tracking_copy::TrackingCopyError) -> Self {
        ProtocolUpgradeError::TrackingCopy(err)
    }
}

impl From<bytesrepr::Error> for ProtocolUpgradeError {
    fn from(error: bytesrepr::Error) -> Self {
        ProtocolUpgradeError::Bytesrepr(error.to_string())
    }
}

/// Addresses for system entities.
pub struct SystemHashAddresses {
    mint: HashAddr,
    auction: HashAddr,
    handle_payment: HashAddr,
}

impl SystemHashAddresses {
    /// Creates a new instance of system entity addresses.
    pub fn new(mint: HashAddr, auction: HashAddr, handle_payment: HashAddr) -> Self {
        SystemHashAddresses {
            mint,
            auction,
            handle_payment,
        }
    }

    /// Mint address.
    pub fn mint(&self) -> HashAddr {
        self.mint
    }

    /// Auction address.
    pub fn auction(&self) -> HashAddr {
        self.auction
    }

    /// Handle payment address.
    pub fn handle_payment(&self) -> HashAddr {
        self.handle_payment
    }
}

/// The system upgrader deals with conducting an actual protocol upgrade.
pub struct ProtocolUpgrader<S>
where
    S: StateProvider,
{
    config: ProtocolUpgradeConfig,
    address_generator: Rc<RefCell<AddressGenerator>>,
    tracking_copy: TrackingCopy<<S as StateProvider>::Reader>,
}

impl<S> ProtocolUpgrader<S>
where
    S: StateProvider,
{
    /// Creates new system upgrader instance.
    pub fn new(
        config: ProtocolUpgradeConfig,
        protocol_upgrade_config_hash: Digest,
        tracking_copy: TrackingCopy<<S as StateProvider>::Reader>,
    ) -> Self {
        let phase = Phase::System;
        let protocol_upgrade_config_hash_bytes = protocol_upgrade_config_hash.as_ref();

        let address_generator = {
            let generator = AddressGenerator::new(protocol_upgrade_config_hash_bytes, phase);
            Rc::new(RefCell::new(generator))
        };
        ProtocolUpgrader {
            config,
            address_generator,
            tracking_copy,
        }
    }

    /// Apply a protocol upgrade.
    pub fn upgrade(
        mut self,
    ) -> Result<TrackingCopy<<S as StateProvider>::Reader>, ProtocolUpgradeError> {
        self.check_next_protocol_version_validity()?;
        self.handle_global_state_updates();
        self.handle_evm_predeploys()?;
        self.handle_evm_preinstalls()?;
        self.handle_block_global_addressable_entity(self.config.enable_addressable_entity())?;
        let system_entity_addresses = self.handle_system_hashes()?;

        self.read_only_system_purse(system_entity_addresses.mint)?;

        if self.config.enable_addressable_entity() {
            self.create_accumulation_purse_if_required(
                &system_entity_addresses.handle_payment(),
                self.config.fee_handling(),
            )?;
            self.migrate_system_account(system_entity_addresses.mint())?;
            self.migrate_or_refresh_system_entities(&system_entity_addresses)?;
            if let EntityMigrationMode::AtProtocolUpgrade = self.config.entity_migration_mode() {
                self.handle_accounts_migration()?;
                self.handle_contracts_migration()?;
            }
        } else {
            self.create_accumulation_purse_if_required_by_contract(
                &system_entity_addresses.handle_payment(),
                self.config.fee_handling(),
            )?;
            self.refresh_system_contracts(&system_entity_addresses)?;
        }

        self.handle_payment_purse_check(
            system_entity_addresses.handle_payment(),
            system_entity_addresses.mint(),
        )?;
        self.handle_new_gas_hold_config(system_entity_addresses.mint())?;
        self.handle_new_validator_slots(system_entity_addresses.auction())?;
        self.handle_new_auction_delay(system_entity_addresses.auction())?;
        self.handle_new_locked_funds_period_millis(system_entity_addresses.auction())?;
        self.handle_new_unbonding_delay(system_entity_addresses.auction())?;
        self.handle_new_round_seigniorage_rate(system_entity_addresses.mint())?;
        self.handle_unbonds_migration()?;
        self.handle_bids_migration(
            self.config.validator_minimum_bid_amount(),
            self.config.minimum_delegation_amount(),
            self.config.maximum_delegation_amount(),
            system_entity_addresses.auction(),
        )?;
        self.handle_era_info_migration()?;
        self.handle_seignorage_snapshot_migration(system_entity_addresses.auction())?;
        self.handle_total_supply_calc(system_entity_addresses.mint())?;
        self.handle_rewards_handling(system_entity_addresses.mint())?;
        self.handle_minimum_delegation_rate(system_entity_addresses.auction())?;

        Ok(self.tracking_copy)
    }

    /// Determine if the next protocol version is a legitimate semver progression.
    pub fn check_next_protocol_version_validity(&self) -> Result<(), ProtocolUpgradeError> {
        debug!("check next protocol version validity");
        let current_protocol_version = self.config.current_protocol_version();
        let new_protocol_version = self.config.new_protocol_version();

        let upgrade_check_result =
            current_protocol_version.check_next_version(&new_protocol_version);

        if upgrade_check_result.is_invalid() {
            Err(ProtocolUpgradeError::InvalidProtocolVersion(
                new_protocol_version,
            ))
        } else {
            Ok(())
        }
    }

    fn system_hash_registry(&self) -> Result<SystemHashRegistry, ProtocolUpgradeError> {
        debug!("system entity registry");
        let registry = if let Ok(registry) = self.tracking_copy.get_system_entity_registry() {
            registry
        } else {
            // Check the upgrade config for the registry
            let upgrade_registry = self
                .config
                .global_state_update()
                .get(&Key::SystemEntityRegistry)
                .ok_or_else(|| {
                    error!("Registry is absent in upgrade config");
                    ProtocolUpgradeError::FailedToCreateSystemRegistry
                })?
                .to_owned();
            if let StoredValue::CLValue(cl_registry) = upgrade_registry {
                CLValue::into_t::<SystemHashRegistry>(cl_registry).map_err(|error| {
                    let error_msg = format!("Conversion to system registry failed: {:?}", error);
                    error!("{}", error_msg);
                    ProtocolUpgradeError::Bytesrepr(error_msg)
                })?
            } else {
                error!("Failed to create registry as StoreValue in upgrade config is not CLValue");
                return Err(ProtocolUpgradeError::FailedToCreateSystemRegistry);
            }
        };
        Ok(registry)
    }

    /// Handle system entities.
    pub fn handle_system_hashes(&mut self) -> Result<SystemHashAddresses, ProtocolUpgradeError> {
        debug!("handle system entities");
        let mut registry = self.system_hash_registry()?;

        let mint = *registry.get(MINT).ok_or_else(|| {
            error!("Missing system mint entity hash");
            ProtocolUpgradeError::MissingSystemEntityHash(MINT.to_string())
        })?;
        let auction = *registry.get(AUCTION).ok_or_else(|| {
            error!("Missing system auction entity hash");
            ProtocolUpgradeError::MissingSystemEntityHash(AUCTION.to_string())
        })?;
        let handle_payment = *registry.get(HANDLE_PAYMENT).ok_or_else(|| {
            error!("Missing system handle payment entity hash");
            ProtocolUpgradeError::MissingSystemEntityHash(HANDLE_PAYMENT.to_string())
        })?;
        if let Some(standard_payment_hash) = registry.remove_standard_payment() {
            // Write the chainspec registry to global state
            let cl_value_chainspec_registry = CLValue::from_t(registry)
                .map_err(|error| ProtocolUpgradeError::Bytesrepr(error.to_string()))?;

            self.tracking_copy.write(
                Key::SystemEntityRegistry,
                StoredValue::CLValue(cl_value_chainspec_registry),
            );

            // Prune away standard payment from global state.
            self.tracking_copy.prune(Key::Hash(standard_payment_hash));
        };

        // Write the chainspec registry to global state
        let cl_value_chainspec_registry = CLValue::from_t(self.config.chainspec_registry().clone())
            .map_err(|error| ProtocolUpgradeError::Bytesrepr(error.to_string()))?;

        self.tracking_copy.write(
            Key::ChainspecRegistry,
            StoredValue::CLValue(cl_value_chainspec_registry),
        );

        let system_hash_addresses = SystemHashAddresses::new(mint, auction, handle_payment);

        let block_time = self.tracking_copy.get_block_time()?.unwrap_or_default();
        self.tracking_copy
            .add_system_message_topics(block_time)
            .map_err(ProtocolUpgradeError::TrackingCopy)?;

        Ok(system_hash_addresses)
    }

    /// Bump major version and/or update the entry points for system contracts.
    pub fn migrate_or_refresh_system_entities(
        &mut self,
        system_entity_addresses: &SystemHashAddresses,
    ) -> Result<(), ProtocolUpgradeError> {
        debug!("refresh system contracts");
        self.migrate_or_refresh_system_entity_entry_points(
            system_entity_addresses.mint(),
            SystemEntityType::Mint,
        )?;
        self.migrate_or_refresh_system_entity_entry_points(
            system_entity_addresses.auction(),
            SystemEntityType::Auction,
        )?;
        self.migrate_or_refresh_system_entity_entry_points(
            system_entity_addresses.handle_payment(),
            SystemEntityType::HandlePayment,
        )?;

        Ok(())
    }

    /// Bump major version and/or update the entry points for system contracts.
    pub fn refresh_system_contracts(
        &mut self,
        system_entity_addresses: &SystemHashAddresses,
    ) -> Result<(), ProtocolUpgradeError> {
        self.refresh_system_contract_entry_points(
            system_entity_addresses.mint(),
            SystemEntityType::Mint,
        )?;
        self.refresh_system_contract_entry_points(
            system_entity_addresses.auction(),
            SystemEntityType::Auction,
        )?;
        self.refresh_system_contract_entry_points(
            system_entity_addresses.handle_payment(),
            SystemEntityType::HandlePayment,
        )?;

        Ok(())
    }

    /// Refresh the system contracts with an updated set of entry points,
    /// and bump the contract version at a major version upgrade.
    fn migrate_or_refresh_system_entity_entry_points(
        &mut self,
        hash_addr: HashAddr,
        system_entity_type: SystemEntityType,
    ) -> Result<(), ProtocolUpgradeError> {
        debug!(%system_entity_type, "refresh system contract entry points");
        let entity_name = system_entity_type.entity_name();

        let (mut entity, maybe_named_keys, must_carry_forward) =
            match self.retrieve_system_entity(hash_addr, system_entity_type) {
                Ok(ret) => ret,
                Err(err) => {
                    error!("{:?}", err);
                    return Err(err);
                }
            };

        let mut package =
            self.retrieve_system_package(entity.package_hash(), system_entity_type)?;

        let entity_hash = AddressableEntityHash::new(hash_addr);
        let entity_addr = EntityAddr::new_system(entity_hash.value());
        package.disable_entity_version(entity_addr).map_err(|_| {
            ProtocolUpgradeError::FailedToDisablePreviousVersion(entity_name.to_string())
        })?;

        entity.set_protocol_version(self.config.new_protocol_version());

        let new_entity = AddressableEntity::new(
            entity.package_hash(),
            ByteCodeHash::default(),
            self.config.new_protocol_version(),
            URef::default(),
            AssociatedKeys::default(),
            ActionThresholds::default(),
            EntityKind::System(system_entity_type),
        );

        let byte_code_key = Key::byte_code_key(ByteCodeAddr::Empty);
        let byte_code = ByteCode::new(ByteCodeKind::Empty, vec![]);

        self.tracking_copy
            .write(byte_code_key, StoredValue::ByteCode(byte_code));

        let entity_key = new_entity.entity_key(entity_hash);

        self.tracking_copy
            .write(entity_key, StoredValue::AddressableEntity(new_entity));

        if let Some(named_keys) = maybe_named_keys {
            for (string, key) in named_keys.into_inner().into_iter() {
                let entry_addr = NamedKeyAddr::new_from_string(entity_addr, string.clone())
                    .map_err(|err| ProtocolUpgradeError::Bytesrepr(err.to_string()))?;

                let entry_key = Key::NamedKey(entry_addr);

                let named_key_value = NamedKeyValue::from_concrete_values(key, string)
                    .map_err(|error| ProtocolUpgradeError::CLValue(error.to_string()))?;

                self.tracking_copy
                    .write(entry_key, StoredValue::NamedKey(named_key_value));
            }
        }

        let entry_points = system_entity_type.entry_points();

        for entry_point in entry_points.take_entry_points() {
            let entry_point_addr =
                EntryPointAddr::new_v1_entry_point_addr(entity_addr, entry_point.name())
                    .map_err(|error| ProtocolUpgradeError::Bytesrepr(error.to_string()))?;
            self.tracking_copy.write(
                Key::EntryPoint(entry_point_addr),
                StoredValue::EntryPoint(EntryPointValue::V1CasperVm(entry_point)),
            );
        }

        package.insert_entity_version(
            self.config.new_protocol_version().value().major,
            entity_addr,
        );

        self.tracking_copy.write(
            Key::SmartContract(entity.package_hash().value()),
            StoredValue::SmartContract(package),
        );

        if must_carry_forward {
            // carry forward
            let package_key = Key::SmartContract(entity.package_hash().value());
            let uref = URef::default();
            let indirection = CLValue::from_t((package_key, uref))
                .map_err(|cl_error| ProtocolUpgradeError::CLValue(cl_error.to_string()))?;

            self.tracking_copy.write(
                Key::Hash(entity.package_hash().value()),
                StoredValue::CLValue(indirection),
            );

            let contract_wasm_key = Key::Hash(entity.byte_code_hash().value());
            let contract_wasm_indirection = CLValue::from_t(Key::ByteCode(ByteCodeAddr::Empty))
                .map_err(|cl_error| ProtocolUpgradeError::CLValue(cl_error.to_string()))?;
            self.tracking_copy.write(
                contract_wasm_key,
                StoredValue::CLValue(contract_wasm_indirection),
            );

            let contract_indirection = CLValue::from_t(Key::AddressableEntity(entity_addr))
                .map_err(|cl_error| ProtocolUpgradeError::CLValue(cl_error.to_string()))?;

            self.tracking_copy.write(
                Key::Hash(entity_addr.value()),
                StoredValue::CLValue(contract_indirection),
            )
        }

        Ok(())
    }

    fn retrieve_system_package(
        &mut self,
        package_hash: PackageHash,
        system_contract_type: SystemEntityType,
    ) -> Result<Package, ProtocolUpgradeError> {
        debug!(%system_contract_type, "retrieve system package");
        if let Some(StoredValue::SmartContract(system_entity)) = self
            .tracking_copy
            .read(&Key::SmartContract(package_hash.value()))
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContractPackage(
                    system_contract_type.to_string(),
                )
            })?
        {
            return Ok(system_entity);
        }

        if let Some(StoredValue::ContractPackage(contract_package)) = self
            .tracking_copy
            .read(&Key::Hash(package_hash.value()))
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContractPackage(
                    system_contract_type.to_string(),
                )
            })?
        {
            let versions: BTreeMap<EntityVersionKey, EntityAddr> = contract_package
                .versions()
                .iter()
                .map(|(version, contract_hash)| {
                    let entity_version = EntityVersionKey::new(2, version.contract_version());
                    let entity_hash = EntityAddr::System(contract_hash.value());
                    (entity_version, entity_hash)
                })
                .collect();

            let disabled_versions = contract_package
                .disabled_versions()
                .iter()
                .map(|contract_versions| {
                    EntityVersionKey::new(
                        contract_versions.protocol_version_major(),
                        contract_versions.contract_version(),
                    )
                })
                .collect();

            let lock_status = if contract_package.lock_status() == ContractPackageStatus::Locked {
                PackageStatus::Locked
            } else {
                PackageStatus::Unlocked
            };

            let groups = contract_package.take_groups();
            return Ok(Package::new(
                versions.into(),
                disabled_versions,
                groups,
                lock_status,
            ));
        }

        Err(ProtocolUpgradeError::UnableToRetrieveSystemContractPackage(
            system_contract_type.to_string(),
        ))
    }

    fn retrieve_system_entity(
        &mut self,
        hash_addr: HashAddr,
        system_contract_type: SystemEntityType,
    ) -> Result<(AddressableEntity, Option<NamedKeys>, bool), ProtocolUpgradeError> {
        debug!(%system_contract_type, "retrieve system entity");
        if let Some(StoredValue::AddressableEntity(system_entity)) = self
            .tracking_copy
            .read(&Key::AddressableEntity(EntityAddr::new_system(hash_addr)))
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContract(
                    system_contract_type.to_string(),
                )
            })?
        {
            return Ok((system_entity, None, NO_CARRY_FORWARD));
        }

        if let Some(StoredValue::Contract(system_contract)) = self
            .tracking_copy
            .read(&Key::Hash(hash_addr))
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContract(
                    system_contract_type.to_string(),
                )
            })?
        {
            let named_keys = system_contract.named_keys().clone();
            return Ok((system_contract.into(), Some(named_keys), CARRY_FORWARD));
        }

        Err(ProtocolUpgradeError::UnableToRetrieveSystemContract(
            system_contract_type.to_string(),
        ))
    }

    /// Refresh the system contracts with an updated set of entry points,
    /// and bump the contract version at a major version upgrade.
    fn refresh_system_contract_entry_points(
        &mut self,
        contract_hash: HashAddr,
        system_entity_type: SystemEntityType,
    ) -> Result<(), ProtocolUpgradeError> {
        let contract_name = system_entity_type.entity_name();
        let entry_points = system_entity_type.entry_points();

        let mut contract = if let StoredValue::Contract(contract) = self
            .tracking_copy
            .read(&Key::Hash(contract_hash))
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContract(contract_name.to_string())
            })?
            .ok_or_else(|| {
                ProtocolUpgradeError::UnableToRetrieveSystemContract(contract_name.to_string())
            })? {
            contract
        } else {
            return Err(ProtocolUpgradeError::UnableToRetrieveSystemContract(
                contract_name,
            ));
        };

        let is_major_bump = self
            .config
            .current_protocol_version()
            .check_next_version(&self.config.new_protocol_version())
            .is_major_version();

        let contract_entry_points: EntryPoints = contract.entry_points().clone().into();
        let entry_points_unchanged = contract_entry_points == entry_points;
        if entry_points_unchanged && !is_major_bump {
            // We don't need to do anything if entry points are unchanged, or there's no major
            // version bump.
            return Ok(());
        }

        let contract_package_key = Key::Hash(contract.contract_package_hash().value());

        let mut contract_package = if let StoredValue::ContractPackage(contract_package) = self
            .tracking_copy
            .read(&contract_package_key)
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContractPackage(
                    contract_name.to_string(),
                )
            })?
            .ok_or_else(|| {
                ProtocolUpgradeError::UnableToRetrieveSystemContractPackage(
                    contract_name.to_string(),
                )
            })? {
            contract_package
        } else {
            return Err(ProtocolUpgradeError::UnableToRetrieveSystemContractPackage(
                contract_name,
            ));
        };

        contract.set_protocol_version(self.config.new_protocol_version());

        let new_contract = Contract::new(
            contract.contract_package_hash(),
            contract.contract_wasm_hash(),
            contract.named_keys().clone(),
            entry_points.into(),
            self.config.new_protocol_version(),
        );
        self.tracking_copy.write(
            Key::Hash(contract_hash),
            StoredValue::Contract(new_contract),
        );

        contract_package.insert_contract_version(
            self.config.new_protocol_version().value().major,
            ContractHash::new(contract_hash),
        );

        self.tracking_copy.write(
            contract_package_key,
            StoredValue::ContractPackage(contract_package),
        );

        Ok(())
    }

    /// Migrates the system account to addressable entity.
    pub fn migrate_system_account(&mut self, mint: HashAddr) -> Result<(), ProtocolUpgradeError> {
        debug!("migrate system account");
        let account_hash = PublicKey::System.to_account_hash();
        let account_key = Key::Account(account_hash);
        let account = match self.get_account_repr(account_key)? {
            AccountRepr::Account(account) => account,
            AccountRepr::Entity(_) | AccountRepr::None => {
                // migration has already occurred or chain never used account / contract model
                return Ok(());
            }
        };

        let main_purse = account.main_purse().into_read();

        let system_account_balance = match self
            .tracking_copy
            .get_total_balance(Key::Balance(main_purse.addr()))
        {
            Ok(balance) => balance,
            Err(tce) => return Err(ProtocolUpgradeError::TrackingCopy(tce)),
        };

        if system_account_balance.value() > U512::zero() {
            warn!(
                "system account had balance at upgrade, burning {}",
                system_account_balance
            );

            self.burn(mint, system_account_balance.value(), main_purse.addr())?;
        }

        let mut address_generator = self.address_generator.borrow_mut();
        let package_hash = PackageHash::new(address_generator.new_hash_address());
        let associated_keys = account.associated_keys().clone().into();
        let byte_code_hash = ByteCodeHash::default();

        let system_account_entity = AddressableEntity::new(
            package_hash,
            byte_code_hash,
            self.config.new_protocol_version(),
            main_purse,
            associated_keys,
            ActionThresholds::default(),
            EntityKind::Account(account_hash),
        );

        let entity_hash = AddressableEntityHash::new(PublicKey::System.to_account_hash().value());
        let byte_code = ByteCode::new(ByteCodeKind::Empty, vec![]);

        let package = {
            let mut package = Package::new(
                EntityVersions::default(),
                BTreeSet::default(),
                Groups::default(),
                PackageStatus::default(),
            );
            package.insert_entity_version(
                self.config.new_protocol_version().value().major,
                EntityAddr::Account(entity_hash.value()),
            );
            package
        };

        let byte_code_key = Key::ByteCode(ByteCodeAddr::Empty);
        self.tracking_copy
            .write(byte_code_key, StoredValue::ByteCode(byte_code));

        let entity_key = system_account_entity.entity_key(entity_hash);

        self.tracking_copy.write(
            entity_key,
            StoredValue::AddressableEntity(system_account_entity),
        );

        self.tracking_copy
            .write(package_hash.into(), StoredValue::SmartContract(package));

        let entity_pointer = CLValue::from_t(entity_key)
            .map_err(|error| ProtocolUpgradeError::CLValue(error.to_string()))?;

        // this overwrites the original account with a pointer record to the new entity
        self.tracking_copy.write(
            Key::Account(account_hash),
            StoredValue::CLValue(entity_pointer),
        );

        Ok(())
    }

    /// Creates an accumulation purse in the handle payment system contract if it's not present.
    ///
    /// This can happen on older networks that did not have support for [`FeeHandling::Accumulate`]
    /// at the genesis. In such cases we have to check the state of handle payment contract and
    /// create an accumulation purse.
    pub fn create_accumulation_purse_if_required(
        &mut self,
        handle_payment_hash: &HashAddr,
        fee_handling: FeeHandling,
    ) -> Result<(), ProtocolUpgradeError> {
        debug!(?fee_handling, "create accumulation purse if required");
        match fee_handling {
            FeeHandling::PayToProposer | FeeHandling::Burn => return Ok(()),
            FeeHandling::Accumulate | FeeHandling::NoFee => {}
        }
        let mut address_generator = {
            let seed_bytes = (
                self.config.current_protocol_version(),
                self.config.new_protocol_version(),
            )
                .to_bytes()?;
            let phase = Phase::System;
            AddressGenerator::new(&seed_bytes, phase)
        };
        let system_contract = SystemEntityType::HandlePayment;

        let (addressable_entity, maybe_named_keys, _) =
            self.retrieve_system_entity(*handle_payment_hash, system_contract)?;

        let entity_addr = EntityAddr::new_system(*handle_payment_hash);

        if let Some(named_keys) = maybe_named_keys {
            for (string, key) in named_keys.into_inner().into_iter() {
                let entry_addr = NamedKeyAddr::new_from_string(entity_addr, string.clone())
                    .map_err(|err| ProtocolUpgradeError::Bytesrepr(err.to_string()))?;

                let named_key_value = NamedKeyValue::from_concrete_values(key, string)
                    .map_err(|error| ProtocolUpgradeError::CLValue(error.to_string()))?;

                let entry_key = Key::NamedKey(entry_addr);

                self.tracking_copy
                    .write(entry_key, StoredValue::NamedKey(named_key_value));
            }
        }

        let named_key_addr =
            NamedKeyAddr::new_from_string(entity_addr, ACCUMULATION_PURSE_KEY.to_string())
                .map_err(|err| ProtocolUpgradeError::Bytesrepr(err.to_string()))?;

        let requires_accumulation_purse = self
            .tracking_copy
            .read(&Key::NamedKey(named_key_addr))
            .map_err(|_| ProtocolUpgradeError::UnexpectedStoredValueVariant)?
            .is_none();

        if requires_accumulation_purse {
            let purse_uref = address_generator.new_uref(AccessRights::READ_ADD_WRITE);
            let balance_clvalue = CLValue::from_t(U512::zero())?;
            self.tracking_copy.write(
                Key::Balance(purse_uref.addr()),
                StoredValue::CLValue(balance_clvalue),
            );

            let purse_key = Key::URef(purse_uref);

            self.tracking_copy
                .write(purse_key, StoredValue::CLValue(CLValue::unit()));

            let purse =
                NamedKeyValue::from_concrete_values(purse_key, ACCUMULATION_PURSE_KEY.to_string())
                    .map_err(|cl_error| ProtocolUpgradeError::CLValue(cl_error.to_string()))?;

            self.tracking_copy
                .write(Key::NamedKey(named_key_addr), StoredValue::NamedKey(purse));

            let entity_key = Key::AddressableEntity(EntityAddr::System(*handle_payment_hash));

            self.tracking_copy.write(
                entity_key,
                StoredValue::AddressableEntity(addressable_entity),
            );
        }

        Ok(())
    }

    /// Creates an accumulation purse in the handle payment system contract if it's not present.
    ///
    /// This can happen on older networks that did not have support for [`FeeHandling::Accumulate`]
    /// at the genesis. In such cases we have to check the state of handle payment contract and
    /// create an accumulation purse.
    pub fn create_accumulation_purse_if_required_by_contract(
        &mut self,
        handle_payment_hash: &HashAddr,
        fee_handling: FeeHandling,
    ) -> Result<(), ProtocolUpgradeError> {
        if self.config.enable_addressable_entity() {
            return Err(ProtocolUpgradeError::InvalidUpgradeConfig);
        }

        match fee_handling {
            FeeHandling::PayToProposer | FeeHandling::Burn => return Ok(()),
            FeeHandling::Accumulate | FeeHandling::NoFee => {}
        }

        let mut address_generator = {
            let seed_bytes = (
                self.config.current_protocol_version(),
                self.config.new_protocol_version(),
            )
                .to_bytes()?;

            let phase = Phase::System;

            AddressGenerator::new(&seed_bytes, phase)
        };

        let system_contract = SystemEntityType::HandlePayment;
        let contract_name = system_contract.entity_name();
        let mut contract = if let StoredValue::Contract(contract) = self
            .tracking_copy
            .read(&Key::Hash(*handle_payment_hash))
            .map_err(|_| {
                ProtocolUpgradeError::UnableToRetrieveSystemContract(contract_name.to_string())
            })?
            .ok_or_else(|| {
                ProtocolUpgradeError::UnableToRetrieveSystemContract(contract_name.to_string())
            })? {
            contract
        } else {
            return Err(ProtocolUpgradeError::UnableToRetrieveSystemContract(
                contract_name,
            ));
        };

        if !contract.named_keys().contains(ACCUMULATION_PURSE_KEY) {
            let purse_uref = address_generator.new_uref(AccessRights::READ_ADD_WRITE);
            let balance_clvalue = CLValue::from_t(U512::zero())?;
            self.tracking_copy.write(
                Key::Balance(purse_uref.addr()),
                StoredValue::CLValue(balance_clvalue),
            );
            self.tracking_copy
                .write(Key::URef(purse_uref), StoredValue::CLValue(CLValue::unit()));

            let mut new_named_keys = NamedKeys::new();
            new_named_keys.insert(ACCUMULATION_PURSE_KEY.into(), Key::from(purse_uref));
            contract.named_keys_append(new_named_keys);

            self.tracking_copy.write(
                Key::Hash(*handle_payment_hash),
                StoredValue::Contract(contract),
            );
        }

        Ok(())
    }

    fn get_named_keys(
        &mut self,
        contract_hash: HashAddr,
    ) -> Result<NamedKeys, ProtocolUpgradeError> {
        if self.config.enable_addressable_entity() {
            let named_keys = self
                .tracking_copy
                .get_named_keys(EntityAddr::System(contract_hash))?;
            Ok(named_keys)
        } else {
            let named_keys = self
                .tracking_copy
                .read(&Key::Hash(contract_hash))?
                .ok_or_else(|| {
                    ProtocolUpgradeError::UnableToRetrieveSystemContract(format!(
                        "{:?}",
                        contract_hash
                    ))
                })?
                .as_contract()
                .map(|contract| contract.named_keys().clone())
                .ok_or(ProtocolUpgradeError::UnexpectedStoredValueVariant)?;

            Ok(named_keys)
        }
    }

    /// Check payment purse balance.
    pub fn handle_payment_purse_check(
        &mut self,
        handle_payment: HashAddr,
        mint: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        let payment_named_keys = self.get_named_keys(handle_payment)?;
        let payment_purse_key = payment_named_keys
            .get(PAYMENT_PURSE_KEY)
            .expect("payment purse key must exist in handle payment contract's named keys");
        let balance = self
            .tracking_copy
            .get_total_balance(*payment_purse_key)
            .expect("must be able to get payment purse balance");
        if balance <= Motes::zero() {
            return Ok(());
        }
        warn!("payment purse had remaining balance at upgrade {}", balance);

        let uref_addr = payment_purse_key
            .as_uref()
            .expect("payment purse key must be uref.")
            .addr();
        self.burn(mint, balance.value(), uref_addr)
    }

    /// Upsert gas hold interval to mint named keys.
    pub fn handle_new_gas_hold_config(
        &mut self,
        mint: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        if self.config.new_gas_hold_handling().is_none()
            && self.config.new_gas_hold_interval().is_none()
        {
            return Ok(());
        }

        let mint_addr = EntityAddr::System(mint);
        let named_keys = self.get_named_keys(mint)?;

        if let Some(new_gas_hold_handling) = self.config.new_gas_hold_handling() {
            debug!(%new_gas_hold_handling, "handle new gas hold handling");
            let stored_value =
                StoredValue::CLValue(CLValue::from_t(new_gas_hold_handling.tag()).map_err(
                    |_| ProtocolUpgradeError::Bytesrepr("new_gas_hold_handling".to_string()),
                )?);

            self.system_uref(
                mint_addr,
                MINT_GAS_HOLD_HANDLING_KEY,
                &named_keys,
                stored_value,
            )?;
        }

        if let Some(new_gas_hold_interval) = self.config.new_gas_hold_interval() {
            debug!(%new_gas_hold_interval, "handle new gas hold interval");
            let stored_value =
                StoredValue::CLValue(CLValue::from_t(new_gas_hold_interval).map_err(|_| {
                    ProtocolUpgradeError::Bytesrepr("new_gas_hold_interval".to_string())
                })?);

            self.system_uref(
                mint_addr,
                MINT_GAS_HOLD_INTERVAL_KEY,
                &named_keys,
                stored_value,
            )?;
        }
        Ok(())
    }

    fn system_uref(
        &mut self,
        entity_addr: EntityAddr,
        name: &str,
        named_keys: &NamedKeys,
        stored_value: StoredValue,
    ) -> Result<(), ProtocolUpgradeError> {
        let uref = {
            match named_keys.get(name) {
                Some(key) => match key.as_uref() {
                    Some(uref) => *uref,
                    None => {
                        return Err(ProtocolUpgradeError::UnexpectedKeyVariant);
                    }
                },
                None => self
                    .address_generator
                    .borrow_mut()
                    .new_uref(AccessRights::READ_ADD_WRITE),
            }
        };
        self.tracking_copy
            .upsert_uref_to_named_keys(entity_addr, name, named_keys, uref, stored_value)
            .map_err(ProtocolUpgradeError::TrackingCopy)
    }

    /// Handle new validator slots.
    pub fn handle_new_validator_slots(
        &mut self,
        auction: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        if let Some(new_validator_slots) = self.config.new_validator_slots() {
            debug!(%new_validator_slots, "handle new validator slots");
            // if new total validator slots is provided, update auction contract state
            let auction_named_keys = self.get_named_keys(auction)?;

            let validator_slots_key = auction_named_keys
                .get(VALIDATOR_SLOTS_KEY)
                .expect("validator_slots key must exist in auction contract's named keys");
            let value =
                StoredValue::CLValue(CLValue::from_t(new_validator_slots).map_err(|_| {
                    ProtocolUpgradeError::Bytesrepr("new_validator_slots".to_string())
                })?);
            self.tracking_copy.write(*validator_slots_key, value);
        }
        Ok(())
    }

    /// Applies the necessary changes if a new auction delay is part of the upgrade.
    pub fn handle_new_auction_delay(
        &mut self,
        auction: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        if let Some(new_auction_delay) = self.config.new_auction_delay() {
            debug!(%new_auction_delay, "handle new auction delay");
            let auction_named_keys = self.get_named_keys(auction)?;

            let auction_delay_key = auction_named_keys
                .get(AUCTION_DELAY_KEY)
                .expect("auction_delay key must exist in auction contract's named keys");
            let value =
                StoredValue::CLValue(CLValue::from_t(new_auction_delay).map_err(|_| {
                    ProtocolUpgradeError::Bytesrepr("new_auction_delay".to_string())
                })?);
            self.tracking_copy.write(*auction_delay_key, value);
        }
        Ok(())
    }

    /// Applies the necessary changes if a new locked funds period is part of the upgrade.
    pub fn handle_new_locked_funds_period_millis(
        &mut self,
        auction: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        if let Some(new_locked_funds_period) = self.config.new_locked_funds_period_millis() {
            debug!(%new_locked_funds_period,"handle new locked funds period millis");

            let auction_named_keys = self.get_named_keys(auction)?;

            let locked_funds_period_key = auction_named_keys
                .get(LOCKED_FUNDS_PERIOD_KEY)
                .expect("locked_funds_period key must exist in auction contract's named keys");
            let value =
                StoredValue::CLValue(CLValue::from_t(new_locked_funds_period).map_err(|_| {
                    ProtocolUpgradeError::Bytesrepr("new_locked_funds_period".to_string())
                })?);
            self.tracking_copy.write(*locked_funds_period_key, value);
        }
        Ok(())
    }

    /// Applies the necessary changes if a new unbonding delay is part of the upgrade.
    pub fn handle_new_unbonding_delay(
        &mut self,
        auction: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        // We insert the new unbonding delay once the purses to be paid out have been transformed
        // based on the previous unbonding delay.
        if let Some(new_unbonding_delay) = self.config.new_unbonding_delay() {
            debug!(%new_unbonding_delay,"handle new unbonding delay");

            let auction_named_keys = self.get_named_keys(auction)?;

            let unbonding_delay_key = auction_named_keys
                .get(UNBONDING_DELAY_KEY)
                .expect("unbonding_delay key must exist in auction contract's named keys");
            let value =
                StoredValue::CLValue(CLValue::from_t(new_unbonding_delay).map_err(|_| {
                    ProtocolUpgradeError::Bytesrepr("new_unbonding_delay".to_string())
                })?);
            self.tracking_copy.write(*unbonding_delay_key, value);
        }
        Ok(())
    }

    /// Applies the necessary changes if a new round seigniorage rate is part of the upgrade.
    pub fn handle_new_round_seigniorage_rate(
        &mut self,
        mint: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        if let Some(new_round_seigniorage_rate) = self.config.new_round_seigniorage_rate() {
            debug!(%new_round_seigniorage_rate,"handle new round seigniorage rate");
            let new_round_seigniorage_rate: Ratio<U512> = {
                let (numer, denom) = new_round_seigniorage_rate.into();
                Ratio::new(numer.into(), denom.into())
            };

            let mint_named_keys = self.get_named_keys(mint)?;

            let locked_funds_period_key = mint_named_keys
                .get(ROUND_SEIGNIORAGE_RATE_KEY)
                .expect("round_seigniorage_rate key must exist in mint contract's named keys");
            let value = StoredValue::CLValue(CLValue::from_t(new_round_seigniorage_rate).map_err(
                |_| ProtocolUpgradeError::Bytesrepr("new_round_seigniorage_rate".to_string()),
            )?);
            self.tracking_copy.write(*locked_funds_period_key, value);
        }
        Ok(())
    }

    /// Handle unbonds migration.
    pub fn handle_unbonds_migration(&mut self) -> Result<(), ProtocolUpgradeError> {
        debug!("handle unbonds migration");
        let tc = &mut self.tracking_copy;
        let existing_keys = match tc.get_keys(&KeyTag::Unbond) {
            Ok(keys) => keys,
            Err(err) => return Err(ProtocolUpgradeError::TrackingCopy(err)),
        };
        for key in existing_keys {
            if let Some(StoredValue::Unbonding(unbonding_purses)) =
                tc.get(&key).map_err(Into::<ProtocolUpgradeError>::into)?
            {
                // prune away the original record, we don't need it anymore
                tc.prune(key);

                // re-write records under Key::BidAddr , StoredValue::BidKind
                for unbonding_purse in unbonding_purses {
                    let validator = unbonding_purse.validator_public_key();
                    let unbonder = unbonding_purse.unbonder_public_key();
                    let new_key = Key::BidAddr(BidAddr::UnbondAccount {
                        validator: validator.to_account_hash(),
                        unbonder: unbonder.to_account_hash(),
                    });
                    let unbond = Box::new(Unbond::from(unbonding_purse));
                    let unbond_bid_kind = BidKind::Unbond(unbond.clone());
                    if !unbond.eras().is_empty() {
                        tc.write(new_key, StoredValue::BidKind(unbond_bid_kind));
                    }
                }
            }
        }

        Ok(())
    }

    /// Handle bids migration.
    pub fn handle_bids_migration(
        &mut self,
        validator_minimum: u64,
        validator_delegation_minimum: u64,
        validator_delegation_maximum: u64,
        auction_hash: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        if validator_delegation_maximum < validator_delegation_minimum {
            return Err(ProtocolUpgradeError::InvalidUpgradeConfig);
        }
        debug!("handle bids migration");
        let tc = &mut self.tracking_copy;
        let existing_bid_keys = match tc.get_keys(&KeyTag::Bid) {
            Ok(keys) => keys,
            Err(err) => return Err(ProtocolUpgradeError::TrackingCopy(err)),
        };
        for key in existing_bid_keys {
            if let Some(StoredValue::Bid(existing_bid)) =
                tc.get(&key).map_err(Into::<ProtocolUpgradeError>::into)?
            {
                // prune away the original record, we don't need it anymore
                tc.prune(key);

                if existing_bid.staked_amount().is_zero() {
                    // the previous logic enforces unbonding all delegators of
                    // a validator that reduced their personal stake to 0 (and we have
                    // various existent tests that prove this). thus there is no need
                    // to handle the complicated hypothetical case of one or more
                    // delegator stakes being > 0 if the validator stake is 0.
                    //
                    // tl;dr this is a "zombie" bid, and we don't need to continue
                    // carrying it forward at tip.
                    continue;
                }

                let validator_public_key = existing_bid.validator_public_key();
                let validator_bid_addr = BidAddr::from(validator_public_key.clone());
                let validator_bid = {
                    let validator_bid = ValidatorBid::from(*existing_bid.clone());
                    let inactive = validator_bid.staked_amount() < U512::from(validator_minimum);
                    validator_bid
                        .with_inactive(inactive)
                        .with_min_max_delegation_amount(
                            validator_delegation_maximum,
                            validator_delegation_minimum,
                        )
                };
                tc.write(
                    validator_bid_addr.into(),
                    StoredValue::BidKind(BidKind::Validator(Box::new(validator_bid))),
                );

                let delegators = existing_bid.delegators().clone();
                for (_, delegator) in delegators {
                    let delegator_bid_addr = BidAddr::new_delegator_kind(
                        validator_public_key,
                        &DelegatorKind::PublicKey(delegator.delegator_public_key().clone()),
                    );
                    // the previous code was removing a delegator bid from the embedded
                    // collection within their validator's bid when the delegator fully
                    // unstaked, so technically we don't need to check for 0 balance here.
                    // However, since it is low effort to check, doing it just to be sure.
                    if !delegator.staked_amount().is_zero() {
                        tc.write(
                            delegator_bid_addr.into(),
                            StoredValue::BidKind(BidKind::Delegator(Box::new(DelegatorBid::from(
                                delegator,
                            )))),
                        );
                    }
                }
            }
        }

        let validator_bid_keys = tc
            .get_by_byte_prefix(&[KeyTag::BidAddr as u8, BidAddrTag::Validator as u8])
            .map_err(|_| ProtocolUpgradeError::UnexpectedKeyVariant)?;
        for validator_bid_key in validator_bid_keys {
            if let Some(StoredValue::BidKind(BidKind::Validator(validator_bid))) = tc
                .get(&validator_bid_key)
                .map_err(Into::<ProtocolUpgradeError>::into)?
            {
                let is_bid_inactive = validator_bid.inactive();
                let has_less_than_validator_minimum =
                    validator_bid.staked_amount() < U512::from(validator_minimum);
                if !is_bid_inactive && has_less_than_validator_minimum {
                    let inactive_bid = validator_bid.with_inactive(true);
                    info!("marking bid inactive {validator_bid_key}");
                    tc.write(
                        validator_bid_key,
                        StoredValue::BidKind(BidKind::Validator(Box::new(inactive_bid))),
                    );
                    continue;
                }

                let validator_delegation_maximum =
                    U512::from(validator_bid.maximum_delegation_amount());
                let validator_delegation_minimum =
                    U512::from(validator_bid.minimum_delegation_amount());

                // Correct accounts over the max
                {
                    let validator_bid_addr = *validator_bid_key
                        .as_bid_addr()
                        .ok_or(ProtocolUpgradeError::UnexpectedKeyVariant)?;

                    let prefix = validator_bid_addr
                        .delegated_account_prefix()
                        .map_err(|_| ProtocolUpgradeError::UnexpectedKeyVariant)?;
                    let mut delegated_account_keys = tc
                        .get_by_byte_prefix(&prefix)
                        .map_err(|_| ProtocolUpgradeError::UnexpectedKeyVariant)?;

                    let prefix = validator_bid_addr
                        .delegated_purse_prefix()
                        .map_err(|_| ProtocolUpgradeError::UnexpectedKeyVariant)?;
                    let mut delegated_purse_keys = tc
                        .get_by_byte_prefix(&prefix)
                        .map_err(|_| ProtocolUpgradeError::UnexpectedKeyVariant)?;

                    delegated_account_keys.append(&mut delegated_purse_keys);

                    let mut delegators = vec![];
                    for delegator_key in delegated_account_keys {
                        if let Some(StoredValue::BidKind(BidKind::Delegator(delegator_bid))) = tc
                            .get(&delegator_key)
                            .map_err(|_| ProtocolUpgradeError::UnexpectedKeyVariant)?
                        {
                            delegators.push(*delegator_bid.clone())
                        }
                    }

                    for mut delegator in delegators {
                        let delegator_staked_amount = delegator.staked_amount();
                        let unbond_amount =
                            if delegator_staked_amount < validator_delegation_minimum {
                                // fully unbond the staked amount as it is below the min
                                delegator_staked_amount
                            } else if delegator_staked_amount > validator_delegation_maximum {
                                // partially unbond the staked amount to not exceed the max
                                delegator_staked_amount.saturating_sub(validator_delegation_maximum)
                            } else {
                                // nothing to unbond
                                U512::zero()
                            };
                        // skip delegators within the range
                        if unbond_amount.is_zero() {
                            continue;
                        }

                        let unbond_kind = delegator.unbond_kind();

                        let auction_named_keys =
                            tc.get_named_keys(EntityAddr::System(auction_hash))?;
                        let era_end = {
                            let key = auction_named_keys
                                .get(ERA_END_TIMESTAMP_MILLIS_KEY)
                                .expect("era end key must exist in mint contract's named keys");

                            tc.read(key)
                                .map_err(ProtocolUpgradeError::TrackingCopy)?
                                .ok_or(ProtocolUpgradeError::UnexpectedKeyVariant)?
                                .as_cl_value()
                                .ok_or(ProtocolUpgradeError::UnexpectedStoredValueVariant)?
                                .to_t::<u64>()
                                .map_err(|err| ProtocolUpgradeError::CLValue(err.to_string()))?
                        };

                        let current_era = {
                            let key = auction_named_keys
                                .get(ERA_ID_KEY)
                                .expect("era end key must exist in mint contract's named keys");

                            tc.read(key)
                                .map_err(ProtocolUpgradeError::TrackingCopy)?
                                .ok_or(ProtocolUpgradeError::UnexpectedKeyVariant)?
                                .as_cl_value()
                                .ok_or(ProtocolUpgradeError::UnexpectedStoredValueVariant)?
                                .to_t::<EraId>()
                                .map_err(|err| ProtocolUpgradeError::CLValue(err.to_string()))?
                        };

                        let validator_public_key = validator_bid.validator_public_key().clone();
                        let bid_addr = match &unbond_kind {
                            UnbondKind::Validator(_) => continue,
                            UnbondKind::DelegatedPublicKey(pk) => BidAddr::UnbondAccount {
                                validator: validator_public_key.to_account_hash(),
                                unbonder: pk.to_account_hash(),
                            },
                            UnbondKind::DelegatedPurse(addr) => BidAddr::UnbondPurse {
                                validator: validator_public_key.to_account_hash(),
                                unbonder: *addr,
                            },
                        };

                        let bonding_purse = *delegator.bonding_purse();
                        let unbond_era =
                            UnbondEra::new(bonding_purse, current_era, unbond_amount, None);

                        let unbond = match tc
                            .read(&Key::BidAddr(bid_addr))
                            .map_err(ProtocolUpgradeError::TrackingCopy)?
                        {
                            Some(StoredValue::BidKind(BidKind::Unbond(unbond))) => {
                                let mut eras = unbond.take_eras();
                                eras.push(unbond_era);
                                Unbond::new(validator_public_key, unbond_kind, eras)
                            }
                            Some(_) => continue,
                            None => {
                                Unbond::new(validator_public_key, unbond_kind, vec![unbond_era])
                            }
                        };

                        tc.write(
                            Key::BidAddr(bid_addr),
                            StoredValue::BidKind(BidKind::Unbond(Box::new(unbond))),
                        );

                        let updated_stake = match delegator.decrease_stake(unbond_amount, era_end) {
                            Ok(updated_stake) => updated_stake,
                            Err(error) => {
                                error!("could not decrease stake for validator; {:?}", error);
                                continue;
                            }
                        };

                        let delegator_bid_addr = delegator.bid_addr();
                        if updated_stake.is_zero() {
                            debug!("pruning delegator bid {delegator_bid_addr}");
                            tc.prune(Key::BidAddr(delegator_bid_addr));
                        } else {
                            debug!(
                "forced undelegation for {delegator_bid_addr} reducing {delegator_staked_amount} by {unbond_amount} to {updated_stake}",
            );
                            tc.write(
                                Key::BidAddr(delegator_bid_addr),
                                StoredValue::BidKind(BidKind::Delegator(Box::new(delegator))),
                            );
                        }
                    }
                };
            }
        }

        Ok(())
    }

    /// Handle era info migration.
    pub fn handle_era_info_migration(&mut self) -> Result<(), ProtocolUpgradeError> {
        // EraInfo migration
        if let Some(activation_point) = self.config.activation_point() {
            // The highest stored era is the immediate predecessor of the activation point.
            let highest_era_info_id = activation_point.saturating_sub(1);
            let highest_era_info_key = Key::EraInfo(highest_era_info_id);

            let get_result = self
                .tracking_copy
                .get(&highest_era_info_key)
                .map_err(ProtocolUpgradeError::TrackingCopy)?;

            match get_result {
                Some(stored_value @ StoredValue::EraInfo(_)) => {
                    self.tracking_copy.write(Key::EraSummary, stored_value);
                }
                Some(other_stored_value) => {
                    // This should not happen as we only write EraInfo variants.
                    error!(stored_value_type_name=%other_stored_value.type_name(),
                        "EraInfo key contains unexpected StoredValue variant");
                    return Err(ProtocolUpgradeError::UnexpectedStoredValueVariant);
                }
                None => {
                    // Can't find key
                    // Most likely this chain did not yet run an auction, or recently completed a
                    // prune
                }
            };
        }
        Ok(())
    }

    /// Handle seignorage snapshot migration to new version.
    pub fn handle_seignorage_snapshot_migration(
        &mut self,
        auction: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        let auction_named_keys = self.get_named_keys(auction)?;
        let maybe_snapshot_version_key =
            auction_named_keys.get(SEIGNIORAGE_RECIPIENTS_SNAPSHOT_VERSION_KEY);
        let snapshot_key = auction_named_keys
            .get(SEIGNIORAGE_RECIPIENTS_SNAPSHOT_KEY)
            .expect("snapshot key should already exist");

        // if version flag does not exist yet, set it and migrate snapshot
        if maybe_snapshot_version_key.is_none() {
            let auction_addr = EntityAddr::new_system(auction);

            // add new snapshot version named key
            let stored_value = StoredValue::CLValue(CLValue::from_t(
                DEFAULT_SEIGNIORAGE_RECIPIENTS_SNAPSHOT_VERSION,
            )?);
            self.system_uref(
                auction_addr,
                SEIGNIORAGE_RECIPIENTS_SNAPSHOT_VERSION_KEY,
                &auction_named_keys,
                stored_value,
            )?;

            // read legacy snapshot
            if let Some(snapshot_stored_value) = self.tracking_copy.read(snapshot_key)? {
                let snapshot_cl_value = match snapshot_stored_value.into_cl_value() {
                    Some(cl_value) => cl_value,
                    None => {
                        error!("seigniorage recipients snapshot is not a CLValue");
                        return Err(ProtocolUpgradeError::CLValue(
                            "seigniorage recipients snapshot is not a CLValue".to_string(),
                        ));
                    }
                };

                let legacy_snapshot: SeigniorageRecipientsSnapshotV1 =
                    snapshot_cl_value.into_t()?;

                let mut new_snapshot = SeigniorageRecipientsSnapshotV2::default();
                for (era_id, recipients) in legacy_snapshot.into_iter() {
                    let mut new_recipients = SeigniorageRecipientsV2::default();
                    for (pubkey, recipient) in recipients {
                        new_recipients.insert(pubkey, recipient.into());
                    }
                    new_snapshot.insert(era_id, new_recipients);
                }

                // store new snapshot
                self.tracking_copy.write(
                    *snapshot_key,
                    StoredValue::CLValue(CLValue::from_t(new_snapshot)?),
                );
            };
        }

        Ok(())
    }

    /// Handle total supply calculation.
    pub fn handle_total_supply_calc(&mut self, mint: HashAddr) -> Result<(), ProtocolUpgradeError> {
        debug!("handle total supply calculation");
        let mint_named_keys = self.get_named_keys(mint)?;
        let tc = &mut self.tracking_copy;
        let total_supply_key = mint_named_keys
            .get(TOTAL_SUPPLY_KEY)
            .expect("total supply key must exist in mint contract's named keys");

        let total_supply = match tc.read(total_supply_key) {
            Ok(Some(StoredValue::CLValue(cl_value))) => match cl_value.into_t::<U512>() {
                Ok(total_supply) => total_supply,
                Err(cve) => {
                    warn!("total_supply {} not a U512; {}", total_supply_key, cve);
                    return Err(ProtocolUpgradeError::CLValue(
                        "total supply is not U512".to_string(),
                    ));
                }
            },
            Ok(Some(_)) => {
                error!("total supply is unexpected stored value type");
                return Err(ProtocolUpgradeError::CLValue(
                    "total supply is unexpected stored value type".to_string(),
                ));
            }
            Ok(None) => {
                error!("total supply missing");
                return Err(ProtocolUpgradeError::CLValue(
                    "total supply missing".to_string(),
                ));
            }
            Err(err) => {
                error!("failure to retrieve total supply: {}", err);
                return Err(ProtocolUpgradeError::CLValue(
                    "failure to retrieve total supply".to_string(),
                ));
            }
        };

        let balance_keys = match tc.get_keys(&KeyTag::Balance) {
            Ok(keys) => keys,
            Err(err) => return Err(ProtocolUpgradeError::TrackingCopy(err)),
        };

        let mut running_balance = U512::zero();
        for balance_key in balance_keys {
            if let Some(StoredValue::CLValue(cl_value)) = tc
                .get(&balance_key)
                .map_err(Into::<ProtocolUpgradeError>::into)?
            {
                // need to shuck CLValue wrapper and get at interior value.
                match cl_value.into_t::<U512>() {
                    Ok(balance) => {
                        running_balance += balance;
                    }
                    Err(cve) => {
                        warn!("balance of {} not a U512; {}", balance_key, cve);
                    }
                }
            } else {
                // this should be unreachable. if it is reached the options are halt & catch fire,
                // or log and keep going. currently opting to log and keep going.
                error!("failed to find balance value for {}", balance_key);
            }
        }

        // compare stored total supply with calculated total
        // if same, no op
        if total_supply != running_balance {
            warn!(
                "adjusting total supply from {} to {}",
                total_supply, running_balance
            );

            let cl_value = CLValue::from_t(running_balance)
                .expect("new total supply must convert to CLValue.");

            self.tracking_copy
                .write(*total_supply_key, StoredValue::CLValue(cl_value));
        } else {
            debug!("total supply match");
        }

        Ok(())
    }

    /// Write or prune away the rewards handling entry in GS.
    pub fn handle_rewards_handling(&mut self, mint: HashAddr) -> Result<(), ProtocolUpgradeError> {
        let rewards_handling = self.config.rewards_handling();
        let rewards_handling_key = self
            .tracking_copy
            .read(&Key::RewardsHandling)
            .map_err(ProtocolUpgradeError::TrackingCopy)?;

        match rewards_handling {
            RewardsHandling::Standard => {
                if let Some(StoredValue::CLValue(_)) = rewards_handling_key {
                    self.tracking_copy.prune(Key::RewardsHandling);
                }
            }
            RewardsHandling::Sustain {
                ratio,
                purse_address,
            } => {
                let sustain_purse = URef::from_formatted_str(&purse_address).map_err(|_| {
                    ProtocolUpgradeError::CLValue("unable to create sustain purse".to_string())
                })?;

                let value = StoredValue::CLValue(
                    CLValue::from_t((MINT_SUSTAIN_PURSE_KEY.to_string(), Key::URef(sustain_purse)))
                        .map_err(|_| {
                            ProtocolUpgradeError::Bytesrepr("sustain purse".to_string())
                        })?,
                );

                if self.config.enable_addressable_entity() {
                    let named_key_addr = NamedKeyAddr::new_from_string(
                        EntityAddr::System(mint),
                        MINT_SUSTAIN_PURSE_KEY.to_string(),
                    )
                    .map_err(|_| {
                        ProtocolUpgradeError::CLValue(
                            "unable to add sustain purse as named key addr".to_string(),
                        )
                    })?;

                    let named_key_value = NamedKeyValue::from_concrete_values(
                        Key::URef(sustain_purse),
                        MINT_SUSTAIN_PURSE_KEY.to_string(),
                    )
                    .map_err(|cl_err| ProtocolUpgradeError::CLValue(cl_err.to_string()))?;

                    self.tracking_copy.write(
                        Key::NamedKey(named_key_addr),
                        StoredValue::NamedKey(named_key_value),
                    );
                } else {
                    let result = self.tracking_copy.add(Key::Hash(mint), value);
                    match result {
                        Ok(AddResult::Success) => {
                            info!("Successfully added sustain purse to mint named keys")
                        }
                        Ok(_) | Err(_) => {
                            return Err(ProtocolUpgradeError::CLValue(
                                "Unable to add sustain purse".to_string(),
                            ))
                        }
                    };
                };

                let rewards_ratio: Bytes = ratio
                    .to_bytes()
                    .map_err(|err| ProtocolUpgradeError::Bytesrepr(err.to_string()))?
                    .into();
                let rewards_handling_map = {
                    let mut ret = BTreeMap::new();
                    ret.insert(REWARDS_HANDLING_RATIO_TAG, rewards_ratio);
                    CLValue::from_t(ret)
                        .map_err(|cl| ProtocolUpgradeError::CLValue(cl.to_string()))?
                };
                self.tracking_copy.write(
                    Key::RewardsHandling,
                    StoredValue::CLValue(rewards_handling_map),
                );
            }
        }

        Ok(())
    }

    /// Handle global state updates.
    pub fn handle_global_state_updates(&mut self) {
        debug!("handle global state updates");
        for (key, value) in self.config.global_state_update() {
            self.tracking_copy.write(*key, value.clone());
        }
    }

    /// Handle EVM predeploy setup.
    pub fn handle_evm_predeploys(&mut self) -> Result<(), ProtocolUpgradeError> {
        if should_upsert_system_predeploys(self.config.evm_config()) {
            upsert_system_predeploys(&mut self.tracking_copy)
                .map_err(|error| ProtocolUpgradeError::EvmPredeploy(error.to_string()))?;
        }
        Ok(())
    }

    /// Upsert EVM utility contract preinstalls after predeploy setup.
    pub fn handle_evm_preinstalls(&mut self) -> Result<(), ProtocolUpgradeError> {
        if self.config.evm_config().enabled {
            upsert_preinstalls(
                &mut self.tracking_copy,
                &self.config.evm_config().preinstalls,
                self.config.evm_preinstall_bytecodes(),
            )
            .map_err(|error| ProtocolUpgradeError::EvmPreinstall(error.to_string()))?;
        }
        Ok(())
    }

    /// Handle the enable addressable entity flag setting value and write it to GS.
    pub fn handle_block_global_addressable_entity(
        &mut self,
        new_addressable_entity: bool,
    ) -> Result<(), ProtocolUpgradeError> {
        let key = Key::BlockGlobal(BlockGlobalAddr::AddressableEntity);
        match self
            .tracking_copy
            .read(&key)
            .map_err(ProtocolUpgradeError::TrackingCopy)?
        {
            Some(StoredValue::CLValue(cl_value)) => {
                let previous_flag: bool = cl_value
                    .to_t()
                    .map_err(|cl| ProtocolUpgradeError::CLValue(cl.to_string()))?;
                // AE cannot be enabled then disabled
                if previous_flag && !new_addressable_entity {
                    return Err(ProtocolUpgradeError::InvalidUpgradeConfig);
                }

                if previous_flag == new_addressable_entity {
                    return Ok(());
                }

                let new_ae_flag = CLValue::from_t(new_addressable_entity)
                    .map_err(|cl| ProtocolUpgradeError::CLValue(cl.to_string()))?;
                self.tracking_copy.write(
                    Key::BlockGlobal(BlockGlobalAddr::AddressableEntity),
                    StoredValue::CLValue(new_ae_flag),
                );
            }
            Some(_) | None => {
                let new_ae_flag = CLValue::from_t(new_addressable_entity)
                    .map_err(|cl| ProtocolUpgradeError::CLValue(cl.to_string()))?;
                self.tracking_copy.write(
                    Key::BlockGlobal(BlockGlobalAddr::AddressableEntity),
                    StoredValue::CLValue(new_ae_flag),
                );
            }
        }

        Ok(())
    }

    /// Handle setting up minimum_delegation_rate
    pub fn handle_minimum_delegation_rate(
        &mut self,
        auction: HashAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        let minimum_delegation_rate = self.config.new_minimum_delegation_rate().unwrap_or(0);
        let named_keys = self.get_named_keys(auction)?;
        let cl_value = CLValue::from_t(minimum_delegation_rate)
            .map_err(|cl_error| ProtocolUpgradeError::CLValue(cl_error.to_string()))?;
        let stored_value = StoredValue::CLValue(cl_value);
        let auction_addr = EntityAddr::System(auction);
        self.system_uref(
            auction_addr,
            MINIMUM_DELEGATION_RATE_KEY,
            &named_keys,
            stored_value,
        )?;
        Ok(())
    }

    /// Sets system purse to read only, if necessary.
    pub fn read_only_system_purse(&mut self, mint: HashAddr) -> Result<(), ProtocolUpgradeError> {
        debug!("set system purse to read only");
        let account_hash = PublicKey::System.to_account_hash();
        let key = Key::Account(account_hash);
        let main_purse_addr = match self.get_account_repr(key)? {
            AccountRepr::Account(account) => self.upsert_account_purse_read_only(key, account),
            AccountRepr::Entity(entity) => self.upsert_entity_purse_read_only(key, entity),
            AccountRepr::None => {
                // this applies on a network that never ran account / contract model
                let key = Key::AddressableEntity(EntityAddr::Account(account_hash.value()));
                if let AccountRepr::Entity(entity) = self.get_account_repr(key)? {
                    self.upsert_entity_purse_read_only(key, entity)
                } else {
                    // this should be unreachable under current reality as a network
                    // either genesis'd with account contract and never upgraded to ae,
                    // or genesis'd with a / c and upgraded to ae
                    // or genesis'd with ae and never had a / c
                    return Err(ProtocolUpgradeError::MissingStoredValue(
                        "system account and entity not found".to_string(),
                    ));
                }
            }
        };
        let system_account_balance = match self
            .tracking_copy
            .get_total_balance(Key::Balance(main_purse_addr))
        {
            Ok(balance) => balance,
            Err(tce) => return Err(ProtocolUpgradeError::TrackingCopy(tce)),
        };

        // if balance > 0, burn balance
        if system_account_balance.value() > U512::zero() {
            warn!(
                "system account had balance at upgrade, burning {}",
                system_account_balance
            );

            self.burn(mint, system_account_balance.value(), main_purse_addr)?;
        }
        Ok(())
    }

    /// Sets system purse of an account to read only, if necessary.
    fn upsert_account_purse_read_only(&mut self, key: Key, account: Account) -> URefAddr {
        let main_purse = account.main_purse();
        let main_purse_addr = main_purse.addr();
        if main_purse.is_addable() || main_purse.is_writeable() {
            let account_hash = PublicKey::System.to_account_hash();
            let read_only_purse = main_purse.into_read();
            let updated_account = Account::new(
                account_hash,
                account.named_keys().clone(),
                read_only_purse,
                account.associated_keys().clone(),
                account.action_thresholds().clone(),
            );
            self.tracking_copy
                .write(key, StoredValue::Account(updated_account));
        }
        main_purse_addr
    }

    /// Sets system purse of an entity to read only, if necessary.
    fn upsert_entity_purse_read_only(&mut self, key: Key, entity: AddressableEntity) -> URefAddr {
        let main_purse = entity.main_purse();
        let main_purse_addr = main_purse.addr();
        if main_purse.is_addable() || main_purse.is_writeable() {
            let read_only_purse = main_purse.into_read();
            let updated_entity = AddressableEntity::new(
                entity.package_hash(),
                entity.byte_code_hash(),
                entity.protocol_version(),
                read_only_purse,
                entity.associated_keys().clone(),
                entity.action_thresholds().clone(),
                entity.entity_kind(),
            );
            self.tracking_copy
                .write(key, StoredValue::AddressableEntity(updated_entity));
        }

        main_purse_addr
    }

    /// Returns account representation if available, or error.
    fn get_account_repr(&mut self, key: Key) -> Result<AccountRepr, ProtocolUpgradeError> {
        match self.tracking_copy.read(&key) {
            Ok(Some(StoredValue::Account(account))) => Ok(AccountRepr::Account(account)),
            Ok(Some(StoredValue::CLValue(cl_value))) => match cl_value.into_t::<Key>() {
                Ok(Key::AddressableEntity(entity_addr)) => {
                    let entity_key = Key::AddressableEntity(entity_addr);
                    if let Some(StoredValue::AddressableEntity(entity)) =
                        self.tracking_copy.read(&entity_key)?
                    {
                        Ok(AccountRepr::Entity(entity))
                    } else {
                        Err(ProtocolUpgradeError::UnexpectedStoredValueVariant)
                    }
                }
                Ok(_) => Err(ProtocolUpgradeError::UnexpectedStoredValueVariant),
                Err(cve) => Err(ProtocolUpgradeError::CLValue(cve.to_string())),
            },
            Ok(Some(StoredValue::AddressableEntity(entity))) => Ok(AccountRepr::Entity(entity)),
            Ok(Some(_)) => Err(ProtocolUpgradeError::UnexpectedStoredValueVariant),
            Ok(None) => Ok(AccountRepr::None), // not found is not necessarily an error
            Err(tce) => Err(ProtocolUpgradeError::TrackingCopy(tce)),
        }
    }

    /// Burns amount from target purse, and reduces total supply by the same amount.
    fn burn(
        &mut self,
        mint: HashAddr,
        burn_amount: U512,
        purse_to_burn_from: URefAddr,
    ) -> Result<(), ProtocolUpgradeError> {
        let mint_named_keys = self.get_named_keys(mint)?;
        let total_supply_key = mint_named_keys
            .get(TOTAL_SUPPLY_KEY)
            .expect("total supply key must exist in mint contract's named keys");
        let stored_value = self
            .tracking_copy
            .read(total_supply_key)
            .expect("must be able to read total supply")
            .expect("total supply must have a value");

        if let StoredValue::CLValue(value) = stored_value {
            // Only CLTyped instances should be stored as a CLValue.
            let total_supply: U512 =
                CLValue::into_t(value).expect("total supply must have expected type.");

            let new_total_supply = total_supply.saturating_sub(burn_amount);
            info!(
                "adjusting total supply from {} to {}",
                total_supply, new_total_supply
            );
            let cl_value = CLValue::from_t(new_total_supply)
                .expect("new total supply must convert to CLValue.");
            self.tracking_copy
                .write(*total_supply_key, StoredValue::CLValue(cl_value));

            let cl_value = CLValue::from_t(U512::zero()).expect("zero must convert to CLValue.");
            self.tracking_copy.write(
                Key::Balance(purse_to_burn_from),
                StoredValue::CLValue(cl_value),
            );
            Ok(())
        } else {
            Err(ProtocolUpgradeError::CLValue(
                "failure to retrieve total supply".to_string(),
            ))
        }
    }

    fn handle_accounts_migration(&mut self) -> Result<(), ProtocolUpgradeError> {
        let account_keys = self.tracking_copy.get_keys(&KeyTag::Account)?;

        let protocol_version = self.config.new_protocol_version();
        for account_key in account_keys.iter() {
            if let Key::Account(account_hash) = account_key {
                match self
                    .tracking_copy
                    .migrate_account(*account_hash, protocol_version)
                {
                    Ok(()) => {
                        debug!("successfully migrated account {}", account_hash)
                    }
                    Err(tc_error) => {
                        error!("failed to migrate userland account {}", tc_error);
                        return Err(ProtocolUpgradeError::TrackingCopy(tc_error));
                    }
                };
            }
        }

        Ok(())
    }

    fn handle_contracts_migration(&mut self) -> Result<(), ProtocolUpgradeError> {
        let hash_keys = self.tracking_copy.get_keys(&KeyTag::Hash)?;

        let protocol_version = self.config.new_protocol_version();
        for account_key in hash_keys.iter() {
            if let Ok(Some(StoredValue::ContractPackage(_))) = self.tracking_copy.read(account_key)
            {
                match self
                    .tracking_copy
                    .migrate_package(*account_key, protocol_version)
                {
                    Ok(()) => {
                        debug!("successfully migrated package")
                    }
                    Err(tc_error) => {
                        error!("unable to migrate package {}", tc_error)
                    }
                }
            }
        }

        Ok(())
    }
}

enum AccountRepr {
    None,
    Account(Account),
    Entity(AddressableEntity),
}

const DIGEST_LENGTH: usize = 32;

/// The 32-byte digest blake2b hash function
pub fn blake2b<T: AsRef<[u8]>>(data: T) -> [u8; DIGEST_LENGTH] {
    let mut result = [0; DIGEST_LENGTH];
    let mut hasher = Blake2bVar::new(DIGEST_LENGTH).expect("should create hasher");
    hasher.update(data.as_ref());
    hasher.finalize_variable(&mut result).ok();
    result
}
