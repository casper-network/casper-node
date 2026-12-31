use casper_types::{TimeDiff, Timestamp};
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::{
    components::{
        block_accumulator::{SyncIdentifier, SyncInstruction},
        consensus::ChainspecConsensusExt,
    },
    effect::{EffectBuilder, Effects},
    reactor::{
        self,
        main_reactor::{MainEvent, MainReactor},
    },
    storage::HighestOrphanedBlockResult,
    types::MaxTtl,
    NodeRng,
};

/// Cranking delay when encountered a non-switch block when checking the validator status.
const VALIDATION_STATUS_DELAY_FOR_NON_SWITCH_BLOCK: Duration = Duration::from_secs(2);

pub(super) enum ValidateInstruction {
    Do(Duration, Effects<MainEvent>),
    CheckLater(String, Duration),
    CatchUp,
    KeepUp,
    ShutdownForUpgrade,
    Fatal(String),
}

/// How the next block heights expected by consensus and by the contract runtime relate.
#[derive(Debug, PartialEq, Eq)]
enum HeightAlignment {
    Aligned,
    /// The contract runtime has executed a block which consensus hasn't been notified of yet.
    AwaitingAnnouncement,
    Misaligned,
}

impl HeightAlignment {
    /// Compares the next heights expected by consensus and by the contract runtime.
    ///
    /// The contract runtime moves on to the next height as soon as a block is executed, but
    /// consensus is only notified once that block has been stored and announced. Until then, the
    /// contract runtime is expected to be one block ahead.
    ///
    /// `behind_since` keeps track of when consensus was first seen to be behind, and at which
    /// height. The time since the last block must not be used for this, since it is also long when
    /// the network resumes after a stall.
    fn check(
        next_consensus_height: u64,
        next_runtime_height: u64,
        behind_since: &mut Option<(u64, Timestamp)>,
        now: Timestamp,
        tolerance: TimeDiff,
    ) -> Self {
        // Consensus doesn't expect any particular height until it is notified of a block.
        if next_consensus_height == 0 || next_consensus_height == next_runtime_height {
            *behind_since = None;
            return HeightAlignment::Aligned;
        }
        if next_consensus_height.checked_add(1) == Some(next_runtime_height) {
            let since = match *behind_since {
                Some((height, since)) if height == next_consensus_height => since,
                _ => now,
            };
            if now.saturating_diff(since) <= tolerance {
                *behind_since = Some((next_consensus_height, since));
                return HeightAlignment::AwaitingAnnouncement;
            }
        }
        *behind_since = None;
        HeightAlignment::Misaligned
    }
}

impl MainReactor {
    pub(super) fn validate_instruction(
        &mut self,
        effect_builder: EffectBuilder<MainEvent>,
        rng: &mut NodeRng,
    ) -> ValidateInstruction {
        if self.force_catchup {
            self.force_catchup = false;
            return ValidateInstruction::CatchUp;
        }
        let last_progress = self.consensus.last_progress();
        if last_progress > self.last_progress {
            self.last_progress = last_progress;
        }

        let execution_pre_state = self.contract_runtime.execution_pre_state();
        let next_consensus_height = self.consensus.next_executed_height();
        let next_runtime_height = execution_pre_state.next_block_height();
        match HeightAlignment::check(
            next_consensus_height,
            next_runtime_height,
            &mut self.consensus_behind_since,
            Timestamp::now(),
            self.idle_tolerance,
        ) {
            HeightAlignment::Aligned => {}
            HeightAlignment::AwaitingAnnouncement => {
                debug!(
                    next_consensus_height,
                    next_runtime_height, "Validate: consensus not notified of executed block yet"
                );
                return ValidateInstruction::CheckLater(
                    "allow time for consensus to be notified of executed block".to_string(),
                    self.control_logic_default_delay.into(),
                );
            }
            HeightAlignment::Misaligned => {
                warn!(
                    next_consensus_height,
                    next_runtime_height,
                    "Validate: misalignment of expected block height between consensus and contract runtime"
                );
                return ValidateInstruction::CatchUp;
            }
        }

        let queue_depth = self.contract_runtime.queue_depth();
        if queue_depth > 0 {
            let idleness = Timestamp::now().saturating_diff(last_progress);
            if idleness > self.idle_tolerance {
                warn!("Validate: idleness tolerance reached with backed up queue, switching to catch up");
                return ValidateInstruction::CatchUp;
            }

            warn!("Validate: should_validate queue_depth {}", queue_depth);
            return ValidateInstruction::CheckLater(
                "allow time for contract runtime execution to occur".to_string(),
                self.control_logic_default_delay.into(),
            );
        }

        match self.storage.get_highest_complete_block() {
            Ok(Some(highest_complete_block)) => {
                // If we're lagging behind the rest of the network, fall back out of Validate mode.
                let sync_identifier = SyncIdentifier::LocalTip(
                    *highest_complete_block.hash(),
                    highest_complete_block.height(),
                    highest_complete_block.era_id(),
                );

                if let SyncInstruction::Leap { .. } =
                    self.block_accumulator.sync_instruction(sync_identifier)
                {
                    return ValidateInstruction::CatchUp;
                }

                if !highest_complete_block.is_switch_block() {
                    return ValidateInstruction::CheckLater(
                        "tip is not a switch block, don't change from validate state".to_string(),
                        VALIDATION_STATUS_DELAY_FOR_NON_SWITCH_BLOCK,
                    );
                }
            }
            Ok(None) => {
                return ValidateInstruction::CheckLater(
                    "no complete block found in storage".to_string(),
                    self.control_logic_default_delay.into(),
                );
            }
            Err(error) => {
                return ValidateInstruction::Fatal(format!(
                    "Could not read highest complete block from storage due to storage error: {}",
                    error
                ));
            }
        }

        if self.should_shutdown_for_upgrade() {
            return ValidateInstruction::ShutdownForUpgrade;
        }

        match self.create_required_eras(effect_builder, rng) {
            Ok(Some(effects)) => {
                if effects.is_empty() {
                    ValidateInstruction::CheckLater(
                        "consensus state is up to date".to_string(),
                        self.control_logic_default_delay.into(),
                    )
                } else {
                    ValidateInstruction::Do(Duration::ZERO, effects)
                }
            }
            Ok(None) => ValidateInstruction::KeepUp,
            Err(msg) => ValidateInstruction::Fatal(msg),
        }
    }

    pub(super) fn create_required_eras(
        &mut self,
        effect_builder: EffectBuilder<MainEvent>,
        rng: &mut NodeRng,
    ) -> Result<Option<Effects<MainEvent>>, String> {
        let recent_switch_block_headers = self
            .storage
            .read_highest_switch_block_headers(self.chainspec.number_of_past_switch_blocks_needed())
            .map_err(|err| err.to_string())?;

        let highest_switch_block_header = match recent_switch_block_headers.last() {
            None => {
                debug!(
                    "{}: create_required_eras: recent_switch_block_headers is empty",
                    self.state
                );
                return Ok(None);
            }
            Some(header) => header,
        };
        debug!(
            era = highest_switch_block_header.era_id().value(),
            block_hash = %highest_switch_block_header.block_hash(),
            height = highest_switch_block_header.height(),
            "{}: highest_switch_block_header", self.state
        );

        let highest_era_weights = match highest_switch_block_header.next_era_validator_weights() {
            None => {
                return Err(format!(
                    "{}: highest switch block has no era end: {}",
                    self.state, highest_switch_block_header,
                ));
            }
            Some(weights) => weights,
        };
        if !highest_era_weights.contains_key(self.consensus.public_key()) {
            debug!(
                era = highest_switch_block_header.era_id().successor().value(),
                "{}: this is not a validating node in this era", self.state
            );
            return Ok(None);
        }

        // If the node was validating in the previous era there is a possibility that it didn't get
        // a chance to apply it's finality signature to the last (or some of the last)
        // blocks of that era. If that's true - it it might try to do that and for that it
        // needs to have the validator matrix updated with appropriate era data.
        // We stop saturating the validator matrix before we get to latest era, because there might
        // have been a chainspec override of the validators during activation.
        let number_of_switch_blocks = recent_switch_block_headers.len();
        for i in 0..(number_of_switch_blocks - 1) {
            if let Some(block) = recent_switch_block_headers.get(i) {
                if let Some(validator_weights) = block.next_era_validator_weights() {
                    self.validator_matrix.register_validator_weights(
                        block.era_id().successor(),
                        validator_weights.clone(),
                    );
                }
            }
        }

        if let HighestOrphanedBlockResult::Orphan(highest_orphaned_block_header) =
            self.storage.get_highest_orphaned_block_header()
        {
            let max_ttl: MaxTtl = self.chainspec.transaction_config.max_ttl.into();
            if max_ttl.synced_to_ttl(
                highest_switch_block_header.timestamp(),
                &highest_orphaned_block_header,
            ) {
                debug!(%self.state,"{}: sufficient TTL awareness to safely participate in consensus", self.state);
            } else {
                info!(
                    "{}: insufficient TTL awareness to safely participate in consensus",
                    self.state
                );
                return Ok(None);
            }
        } else {
            return Err("get_highest_orphaned_block_header failed to produce record".to_string());
        }

        let era_id = highest_switch_block_header.era_id();
        if self.upgrade_watcher.should_upgrade_after(era_id) {
            info!(
                "{}: upgrade required after era {}",
                self.state,
                era_id.value()
            );
            return Ok(None);
        }

        let create_required_eras =
            self.consensus
                .create_required_eras(effect_builder, rng, &recent_switch_block_headers);
        match &create_required_eras {
            Some(effects) => {
                if effects.is_empty() {
                    info!(state = %self.state,"create_required_eras is empty");
                } else {
                    info!(state = %self.state,"will attempt to create required eras for consensus");
                }
            }
            None => {
                info!(state = %self.state,"create_required_eras is none");
            }
        }
        Ok(
            create_required_eras
                .map(|effects| reactor::wrap_effects(MainEvent::Consensus, effects)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOLERANCE_SECS: u32 = 60;

    fn check(
        next_consensus_height: u64,
        next_runtime_height: u64,
        behind_since: &mut Option<(u64, Timestamp)>,
        now_secs: u32,
    ) -> HeightAlignment {
        HeightAlignment::check(
            next_consensus_height,
            next_runtime_height,
            behind_since,
            Timestamp::zero() + TimeDiff::from_seconds(now_secs),
            TimeDiff::from_seconds(TOLERANCE_SECS),
        )
    }

    #[test]
    fn should_be_aligned_if_heights_match_or_consensus_has_no_expectation() {
        let mut since = None;
        assert_eq!(check(10, 10, &mut since, 0), HeightAlignment::Aligned);
        assert_eq!(check(0, 10, &mut since, 0), HeightAlignment::Aligned);
        assert_eq!(since, None);
    }

    #[test]
    fn should_wait_for_announcement_of_executed_block() {
        let mut since = None;
        // The first check may be long after the previous block, e.g. if the network was stalled.
        let start = 10 * TOLERANCE_SECS;
        assert_eq!(
            check(10, 11, &mut since, start),
            HeightAlignment::AwaitingAnnouncement
        );
        assert_eq!(
            check(10, 11, &mut since, start + TOLERANCE_SECS),
            HeightAlignment::AwaitingAnnouncement
        );
        assert_eq!(
            check(11, 11, &mut since, start + TOLERANCE_SECS + 1),
            HeightAlignment::Aligned
        );
        // This is about the next block, so the time starts over.
        assert_eq!(
            check(11, 12, &mut since, start + 2 * TOLERANCE_SECS),
            HeightAlignment::AwaitingAnnouncement
        );
        // The same applies if no check happened to see the heights aligned in between.
        assert_eq!(
            check(12, 13, &mut since, start + 4 * TOLERANCE_SECS),
            HeightAlignment::AwaitingAnnouncement
        );
    }

    #[test]
    fn should_be_misaligned_if_announcement_is_overdue() {
        let mut since = None;
        assert_eq!(
            check(10, 11, &mut since, 0),
            HeightAlignment::AwaitingAnnouncement
        );
        assert_eq!(
            check(10, 11, &mut since, TOLERANCE_SECS + 1),
            HeightAlignment::Misaligned
        );
        assert_eq!(since, None);
    }

    #[test]
    fn should_be_misaligned_if_runtime_is_behind_or_several_blocks_ahead() {
        let mut since = None;
        assert_eq!(check(10, 9, &mut since, 0), HeightAlignment::Misaligned);
        assert_eq!(check(10, 12, &mut since, 0), HeightAlignment::Misaligned);
        assert_eq!(since, None);
    }
}
