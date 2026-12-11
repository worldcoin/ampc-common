use eyre::{ensure, Result};
use uuid::Uuid;

/// Identity fields reported by a party during a planned handoff.
#[derive(Clone, Copy)]
pub struct HandoffPeerIdentity {
    pub protocol: u32,
    pub party_id: usize,
    pub deployment: Uuid,
    pub process: Uuid,
    pub common_config: [u8; 32],
}

impl HandoffPeerIdentity {
    /// Validate a report against its configured party and the local protocol.
    pub fn validate(&self, protocol: u32, party_id: usize) -> Result<()> {
        ensure!(
            self.protocol == protocol && self.party_id == party_id && !self.process.is_nil(),
            "incompatible handoff participant at party {party_id}"
        );
        Ok(())
    }

    /// Check that three individually validated reports describe one cohort.
    pub fn validate_cohort(peers: &[Self; 3]) -> Result<()> {
        ensure!(
            peers
                .iter()
                .all(|peer| peer.common_config == peers[0].common_config
                    && peer.deployment == peers[0].deployment),
            "handoff cell configuration or deployment differs across parties"
        );
        ensure!(
            peers[0].process != peers[1].process
                && peers[0].process != peers[2].process
                && peers[1].process != peers[2].process,
            "handoff process identities are not distinct"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cohort() -> [HandoffPeerIdentity; 3] {
        std::array::from_fn(|party_id| HandoffPeerIdentity {
            protocol: 2,
            party_id,
            deployment: Uuid::from_u128(10),
            process: Uuid::from_u128(party_id as u128 + 1),
            common_config: [1; 32],
        })
    }

    #[test]
    fn validates_protocol_party_and_process() -> Result<()> {
        let peer = cohort()[1];
        peer.validate(2, 1)?;
        assert!(peer.validate(3, 1).is_err());
        assert!(peer.validate(2, 0).is_err());
        assert!(HandoffPeerIdentity {
            process: Uuid::nil(),
            ..peer
        }
        .validate(2, 1)
        .is_err());
        Ok(())
    }

    #[test]
    fn requires_agreement_and_distinct_processes() -> Result<()> {
        let peers = cohort();
        HandoffPeerIdentity::validate_cohort(&peers)?;

        let mut different_deployment = peers;
        different_deployment[1].deployment = Uuid::from_u128(20);
        assert!(HandoffPeerIdentity::validate_cohort(&different_deployment).is_err());

        let mut different_config = peers;
        different_config[2].common_config = [2; 32];
        assert!(HandoffPeerIdentity::validate_cohort(&different_config).is_err());

        for (first, second) in [(0, 1), (0, 2), (1, 2)] {
            let mut repeated_process = peers;
            repeated_process[second].process = peers[first].process;
            assert!(HandoffPeerIdentity::validate_cohort(&repeated_process).is_err());
        }
        Ok(())
    }
}
