/// fuzz_tests.rs — Property-based tests for the Escrow Soroban contract.
///
/// Uses `proptest` to drive thousands of iterations of randomized job-lifecycle
/// sequences (create → release / dispute / resolve / cancel), asserting:
///   - Token conservation: contract balance == sum of escrowed amounts
///   - No double-release: funds transfer exactly once per terminal job
///   - Amount preservation: job.amount is never mutated after creation
///
/// Run:
///   cargo test --features testutils -- fuzz
#[cfg(all(test, feature = "testutils"))]
mod fuzz {
    use crate::{EscrowContract, EscrowContractClient, JobStatus};
    use proptest::prelude::*;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        token::{self, StellarAssetClient},
        Address, Env, String as SorobanString,
    };

    const MAX_AMOUNT: i128 = 100_000_000;
    const EXPIRY_WINDOW: u32 = 10_000;

    /// Possible actions the fuzz suite can attempt on a single job.
    #[derive(Clone, Debug)]
    enum Action {
        /// release_escrow — only valid from Escrowed, by client
        Release,
        /// dispute — only valid from Escrowed, by client or freelancer
        Dispute,
        /// resolve_dispute(to_freelancer) — only valid from Disputed, by admin
        ResolveRelease,
        /// resolve_dispute(to_client) — only valid from Disputed, by admin
        ResolveRefund,
        /// cancel_job — only valid from Escrowed, by client, after expiry
        Cancel,
    }

    fn action_strategy() -> impl Strategy<Value = Action> {
        prop_oneof![
            2 => Just(Action::Release),
            2 => Just(Action::Dispute),
            1 => Just(Action::ResolveRelease),
            1 => Just(Action::ResolveRefund),
            2 => Just(Action::Cancel),
        ]
    }

    /// Sets up a fresh contract, token, and one escrowed job.
    /// Returns (env, client, admin, client_addr, freelancer_addr, token, job_id, amount, expiry_ledger).
    fn setup(
        amount: i128,
        expiry_offset: u32,
    ) -> (
        Env,
        EscrowContractClient<'static>,
        Address,
        Address,
        Address,
        Address,
        SorobanString,
        i128,
        u32,
    ) {
        let env = Env::default();
        env.mock_all_auths();

        let cid = env.register_contract(None, EscrowContract);
        let client = EscrowContractClient::new(&env, &cid);

        let admin = Address::generate(&env);
        client.initialize(&admin);

        let client_addr = Address::generate(&env);
        let freelancer = Address::generate(&env);
        let token_admin = Address::generate(&env);
        let token = env
            .register_stellar_asset_contract_v2(token_admin)
            .address();
        let token_client = StellarAssetClient::new(&env, &token);
        token_client.mint(&client_addr, &(amount * 10));

        let job_id = SorobanString::from_str(&env, "fuzz-job");
        let expiry_ledger = env.ledger().sequence() + expiry_offset;
        client.create_job(&client_addr, &freelancer, &job_id, &token, &amount, &expiry_ledger);

        (
            env,
            client,
            admin,
            client_addr,
            freelancer,
            token,
            job_id,
            amount,
            expiry_ledger,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1_000))]

        /// Randomized action sequences on a single job must never violate
        /// token conservation or double-release invariants.
        #[test]
        fn prop_job_lifecycle_invariants(
            amount in 1i128..=MAX_AMOUNT,
            expiry_offset in 1u32..=EXPIRY_WINDOW,
            actions in prop::collection::vec(action_strategy(), 0..6),
        ) {
            let (env, client, admin, client_addr, freelancer, token, job_id, _amount, expiry_ledger) =
                setup(amount, expiry_offset);
            let mint_client = StellarAssetClient::new(&env, &token);
            let balance_client = token::Client::new(&env, &token);
            let contract_addr = env.current_contract_address();

            let mut released = false;
            let mut refunded = false;

            for action in &actions {
                // Skip actions on terminal states
                if released || refunded {
                    break;
                }

                let job = client.get_job(&job_id).clone().unwrap();

                match action {
                    Action::Release => {
                        if job.status == JobStatus::Escrowed {
                            client.release_escrow(&client_addr, &job_id);
                            released = true;
                        }
                    }
                    Action::Dispute => {
                        if job.status == JobStatus::Escrowed {
                            client.dispute(&freelancer, &job_id);
                        }
                    }
                    Action::ResolveRelease => {
                        if job.status == JobStatus::Disputed {
                            client.resolve_dispute(&admin, &job_id, &true);
                            released = true;
                        }
                    }
                    Action::ResolveRefund => {
                        if job.status == JobStatus::Disputed {
                            client.resolve_dispute(&admin, &job_id, &false);
                            refunded = true;
                        }
                    }
                    Action::Cancel => {
                        if job.status == JobStatus::Escrowed {
                            // Advance ledger past expiry so cancel is allowed
                            env.ledger().set_sequence_number(expiry_ledger + 1);
                            client.cancel_job(&client_addr, &job_id);
                            refunded = true;
                        }
                    }
                }
            }

            // ── Invariant 1: Token conservation ──
            // Contract balance must equal the amount still held in escrow.
            let contract_balance = balance_client.balance(&contract_addr);
            let final_job = client.get_job(&job_id).unwrap();
            let expected = match final_job.status {
                JobStatus::Escrowed | JobStatus::Disputed => _amount,
                _ => 0,
            };
            prop_assert_eq!(contract_balance, expected,
                "token conservation violated: contract has {} but expected {} (status {:?})",
                contract_balance, expected, final_job.status);

            // ── Invariant 2: No double-release ──
            // If the job ended as Released, the freelancer received exactly _amount.
            if final_job.status == JobStatus::Released {
                let freelancer_balance = balance_client.balance(&freelancer);
                prop_assert_eq!(freelancer_balance, _amount,
                    "freelancer got {} but job amount was {}", freelancer_balance, _amount);
            }

            // ── Invariant 3: Refunded jobs return funds to client ──
            if final_job.status == JobStatus::Refunded {
                let client_balance = balance_client.balance(&client_addr);
                // Client started with amount*10, spent _amount on create_job, got _amount back.
                prop_assert_eq!(client_balance, _amount * 9,
                    "client has {} after refund, expected {}", client_balance, _amount * 9);
            }

            // ── Invariant 4: Amount preservation ──
            prop_assert_eq!(final_job.amount, _amount,
                "job.amount mutated from {} to {}", _amount, final_job.amount);
        }
    }
}
