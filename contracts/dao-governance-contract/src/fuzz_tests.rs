/// fuzz_tests.rs — Property-based tests for the DAO Governance Soroban contract.
///
/// Uses `proptest` to drive thousands of iterations of randomized
/// lock / extend / withdraw / propose / snapshot / vote / finalise sequences,
/// asserting:
///   - Voting-power inflation guard: snapshot power never exceeds live power
///     at the snapshot ledger (would have caught the audit bug)
///   - Token conservation: contract GP balance == sum of active locks
///   - Vote-power consistency: votes_for + votes_against == sum of snapshot powers
///   - Lock expiry consistency
///
/// Run:
///   cargo test --features testutils -- fuzz
#[cfg(all(test, feature = "testutils"))]
mod fuzz {
    use crate::{
        DaoGovernanceContract, DaoGovernanceContractClient, Config, ProposalStage,
        MAX_LOCK_LEDGERS, MIN_LOCK_LEDGERS, MIN_VOTING_WINDOW,
    };
    use proptest::prelude::*;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        token::StellarAssetClient,
        Address, Bytes, Env, String as SorobanString, Symbol,
    };

    const QUORUM: i128 = 1_000;
    const TIMELOCK: u32 = 10_000;
    const MAX_FUZZ_AMOUNT: i128 = 500_000;
    const NUM_VOTERS: usize = 3;

    /// Possible actions the fuzz suite can attempt.
    #[derive(Clone, Debug)]
    enum Action {
        Lock(usize, i128, u32),
        Extend(usize, u32),
        Withdraw(usize),
        CreateProposal(usize),
        AdvanceSnapshot(usize, u64),
        CastVote(usize, u64, bool),
        Finalise(u64),
        Execute(u64),
    }

    fn action_strategy() -> impl Strategy<Value = Action> {
        let voter = 0usize..NUM_VOTERS;
        prop_oneof![
            3 => (voter.clone(), 1i128..=MAX_FUZZ_AMOUNT, MIN_LOCK_LEDGERS..=MAX_LOCK_LEDGERS)
                .prop_map(|(v, a, d)| Action::Lock(v, a, d)),
            2 => (voter.clone(), 1u32..=100_000u32)
                .prop_map(|(v, e)| Action::Extend(v, e)),
            2 => voter.clone().prop_map(Action::Withdraw),
            2 => voter.clone().prop_map(Action::CreateProposal),
            1 => (voter.clone(), 1u64..=5u64)
                .prop_map(|(v, p)| Action::AdvanceSnapshot(v, p)),
            2 => (voter.clone(), 1u64..=5u64, proptest::bool::ANY)
                .prop_map(|(v, p, a)| Action::CastVote(v, p, a)),
            1 => (1u64..=5u64).prop_map(Action::Finalise),
            1 => (1u64..=5u64).prop_map(Action::Execute),
        ]
    }

    /// Deploy a fresh DAO governance contract.
    fn deploy() -> (
        Env,
        DaoGovernanceContractClient<'static>,
        Config,
        StellarAssetClient<'static>,
        Vec<Address>,
        Address,
    ) {
        let env = Env::default();
        env.mock_all_auths();

        let admin = Address::generate(&env);
        let token_admin = Address::generate(&env);
        let token = env
            .register_stellar_asset_contract_v2(token_admin)
            .address();
        let token_client = StellarAssetClient::new(&env, &token);

        let cid = env.register_contract(None, DaoGovernanceContract);
        let client = DaoGovernanceContractClient::new(&env, &cid);
        client.initialize(&token, &QUORUM, &MIN_VOTING_WINDOW, &TIMELOCK, &admin);

        let config = Config {
            gp_token: token,
            quorum: QUORUM,
            voting_period_ledgers: MIN_VOTING_WINDOW,
            timelock_ledgers: TIMELOCK,
            dao_admin: admin,
        };

        #[contract]
        struct Noop;
        #[contractimpl]
        impl Noop {
            pub fn noop(_env: Env, _data: Bytes) {}
        }
        let noop_target = env.register_contract(None, Noop);
        env.as_contract(&noop_target, || {
            env.storage().instance().extend_ttl(1_000_000, 1_000_000);
        });

        let mut voters = Vec::new();
        for _ in 0..NUM_VOTERS {
            let v = Address::generate(&env);
            token_client.mint(&v, &(MAX_FUZZ_AMOUNT * 10));
            voters.push(v);
        }

        (env, client, config, token_client, voters, noop_target)
    }

    fn advance_ledger(env: &Env, delta: u32) {
        let cur = env.ledger().sequence();
        env.ledger().set_sequence_number(cur + delta);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1_000))]

        #[test]
        fn prop_governance_invariants(
            actions in prop::collection::vec(action_strategy(), 0..12),
        ) {
            let (env, client, config, token_client, voters, noop_target) = deploy();
            let balance_client = token::Client::new(&env, &config.gp_token);
            let contract_addr = env.current_contract_address();

            let mut snapshot_powers: Vec<(u64, usize, i128)> = Vec::new();
            let mut proposal_stages: Vec<(u64, ProposalStage)> = Vec::new();

            for action in &actions {
                advance_ledger(&env, 1);

                match action {
                    Action::Lock(voter_idx, amount, duration) => {
                        let v = &voters[voter_idx % NUM_VOTERS];
                        let _ = client.try_lock_tokens(v, amount, duration);
                    }
                    Action::Extend(voter_idx, extra) => {
                        let v = &voters[voter_idx % NUM_VOTERS];
                        let lock = client.get_lock(v);
                        if lock.amount > 0 {
                            let new_unlock = lock.unlock_ledger.saturating_add(*extra);
                            let _ = client.try_extend_lock(v, &new_unlock);
                        }
                    }
                    Action::Withdraw(voter_idx) => {
                        let v = &voters[voter_idx % NUM_VOTERS];
                        let _ = client.try_withdraw(v);
                    }
                    Action::CreateProposal(voter_idx) => {
                        let v = &voters[voter_idx % NUM_VOTERS];
                        let result = client.try_create_proposal(
                            v,
                            &SorobanString::from_str(&env, "Fuzz"),
                            &SorobanString::from_str(&env, "Desc"),
                            &noop_target,
                            &Symbol::new(&env, "noop"),
                            &Bytes::new(&env),
                        );
                        if let Ok(pid) = result {
                            proposal_stages.push((pid, ProposalStage::Discussion));
                        }
                    }
                    Action::AdvanceSnapshot(voter_idx, proposal_id) => {
                        let v = &voters[voter_idx % NUM_VOTERS];
                        let _ = client.try_advance_to_snapshot(v, proposal_id);
                        for (pid, stage) in proposal_stages.iter_mut() {
                            if *pid == *proposal_id && *stage == ProposalStage::Discussion {
                                *stage = ProposalStage::SnapshotVote;
                            }
                        }
                    }
                    Action::CastVote(voter_idx, proposal_id, approve) => {
                        let v = &voters[voter_idx % NUM_VOTERS];
                        let in_voting = proposal_stages.iter()
                            .any(|(pid, s)| *pid == *proposal_id && *s == ProposalStage::SnapshotVote);
                        if in_voting {
                            let result = client.try_cast_vote(v, proposal_id, approve);
                            if let Ok(()) = result {
                                let snap_power = client.get_snapshot_power(v, proposal_id);
                                snapshot_powers.push((*proposal_id, *voter_idx, snap_power));
                            }
                        }
                    }
                    Action::Finalise(proposal_id) => {
                        let _ = client.try_finalise_vote(proposal_id);
                        let proposal = client.get_proposal(*proposal_id);
                        for (pid, stage) in proposal_stages.iter_mut() {
                            if *pid == *proposal_id {
                                *stage = proposal.stage.clone();
                            }
                        }
                    }
                    Action::Execute(proposal_id) => {
                        let _ = client.try_execute_proposal(*proposal_id);
                        let proposal = client.get_proposal(*proposal_id);
                        for (pid, stage) in proposal_stages.iter_mut() {
                            if *pid == *proposal_id {
                                *stage = proposal.stage.clone();
                            }
                        }
                    }
                }
            }

            // ── INVARIANT 1: Voting-power inflation guard ──
            for (proposal_id, voter_idx, recorded_power) in &snapshot_powers {
                let v = &voters[*voter_idx % NUM_VOTERS];
                let proposal = client.get_proposal(*proposal_id);
                if proposal.snapshot_ledger > 0 {
                    let live_power = client.get_voting_power(v, &proposal.snapshot_ledger);
                    prop_assert!(
                        *recorded_power <= live_power,
                        "VOTING POWER INFLATION: voter {} snapshot_power={} but \
                         live_power_at_snapshot={} (snapshot_ledger={})",
                        voter_idx, recorded_power, live_power, proposal.snapshot_ledger
                    );
                    prop_assert!(*recorded_power >= 0,
                        "negative snapshot power: {}", recorded_power);
                }
            }

            // ── INVARIANT 2: Token conservation ──
            let contract_balance = balance_client.balance(&contract_addr);
            let mut expected_balance: i128 = 0;
            for v in voters.iter() {
                let lock = client.get_lock(v);
                if lock.amount > 0 {
                    expected_balance += lock.amount;
                }
            }
            prop_assert_eq!(contract_balance, expected_balance,
                "TOKEN CONSERVATION: contract has {} but sum of active locks is {}",
                contract_balance, expected_balance);

            // ── INVARIANT 3: Vote-power consistency ──
            for (pid, _stage) in &proposal_stages {
                let proposal = client.get_proposal(*pid);
                if matches!(proposal.stage, ProposalStage::Execution | ProposalStage::Defeated) {
                    let total_recorded: i128 = snapshot_powers.iter()
                        .filter(|(p, _, _)| p == pid)
                        .map(|(_, _, power)| power)
                        .sum();
                    let on_chain_total = proposal.votes_for + proposal.votes_against;
                    prop_assert_eq!(on_chain_total, total_recorded,
                        "VOTE POWER CONSISTENCY: proposal {} has on_chain_total={} but recorded_total={}",
                        pid, on_chain_total, total_recorded);
                }
            }

            // ── INVARIANT 4: Lock expiry consistency ──
            let current_ledger = env.ledger().sequence();
            for v in voters.iter() {
                let lock = client.get_lock(v);
                if lock.amount > 0 && current_ledger >= lock.unlock_ledger {
                    prop_assert!(lock.unlock_ledger > 0,
                        "active lock with zero unlock_ledger");
                }
            }
        }
    }
}
