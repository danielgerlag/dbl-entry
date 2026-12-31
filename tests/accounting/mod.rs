//! Model generated FQL sequences independently in integer cents.
use super::*;
use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestRunner};
use rust_decimal::Decimal;

fn money(cents: i64) -> Decimal {
    Decimal::new(cents, 2)
}

backend_test!(
    journal_invariants,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        // Replay identical histories on all backends, including the serial PostgreSQL job.
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 24,
            rng_seed: RngSeed::Fixed(20241231),
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        let split = (
            1i64..1_000_000,
            1i64..1_000_000,
            any::<bool>(),
            any::<bool>(),
        );
        runner
            .run(&prop::collection::vec(split, 1..10), |history| {
                let mut ctx = ctx.clone();
                let entity = uuid::Uuid::new_v4().simple();
                run_batch(
                    exec,
                    &mut ctx,
                    &format!(
                        "CREATE ENTITY 'Test{entity}'; USE ENTITY 'Test{entity}'; {OPEN_BOOKS}"
                    ),
                );
                let mut expected = Vec::new();
                let mut balance = 0;
                for (a, b, reverse, rollback) in history {
                    let (bank, equity, sign) = if reverse {
                        ("CREDIT", "DEBIT", -1)
                    } else {
                        ("DEBIT", "CREDIT", 1)
                    };
                    let journal = |total| {
                        format!(
                            "CREATE JOURNAL 2024-01-01, {}, 'Split' FOR Region='West/City'
                     {bank} @bank {}, {bank} @bank {}, {equity} @equity;",
                            money(total),
                            money(a),
                            money(b)
                        )
                    };
                    let valid = journal(a + b);
                    // A one-cent mismatch must roll back even the preceding valid posting.
                    let invalid = lexer::parse(&format!("{valid} {}", journal(a + b + 1))).unwrap();
                    let error = exec.execute_script(&mut ctx, &invalid).unwrap_err();
                    prop_assert!(error.to_string().contains("unbalanced journal"));
                    if rollback {
                        run_batch(exec, &mut ctx, &format!("BEGIN; {valid} ROLLBACK;"));
                    } else {
                        run_batch(exec, &mut ctx, &valid);
                        for amount in [a, b] {
                            balance += sign * amount;
                            expected.push((money(sign * amount), money(balance)));
                        }
                    }
                    let result = run_batch(
                        exec,
                        &mut ctx,
                        "
                    GET trial_balance(2024-01-01) AS tb,
                        balance(@bank, 2024-01-01) AS bank,
                        balance(@equity, 2024-01-01) AS equity,
                        statement(@bank, 2024-01-01, 2024-01-01) AS all_rows,
                        statement(@bank, 2024-01-01, 2024-01-01, Region='West') AS parent_rows,
                        statement(@bank, 2024-01-01, 2024-01-01, Region='West/City') AS exact_rows",
                    );
                    let vars = &result[0].variables;
                    assert_trial_balance_balanced(&vars["tb"], "generated journal");
                    for key in ["bank", "equity"] {
                        prop_assert_eq!(&vars[key], &DataValue::Money(money(balance)));
                    }
                    for key in ["all_rows", "parent_rows", "exact_rows"] {
                        let DataValue::Statement(rows) = &vars[key] else {
                            return Err(TestCaseError::fail("expected statement"));
                        };
                        let actual: Vec<_> = rows.iter().map(|r| (r.amount, r.balance)).collect();
                        prop_assert_eq!(&actual, &expected, "{}", key);
                    }
                }
                Ok(())
            })
            .unwrap();
    }
);

// Smallest failing history found by the generator. A map keyed by journal ID
// dropped the first of the two debits in unfiltered and ancestor statements.
#[test]
fn same_journal_keeps_both_legs_in_posting_order() {
    let (exec, mut ctx) = setup();
    let results = run_batch(
        &exec,
        &mut ctx,
        &format!(
            "{OPEN_BOOKS}
        CREATE JOURNAL 2024-01-01, 0.02, 'Two cents' FOR Region='West/City'
          DEBIT @bank 0.01, DEBIT @bank 0.01, CREDIT @equity;
        GET statement(@bank, 2024-01-01, 2024-01-01) AS entries,
            statement(@bank, 2024-01-01, 2024-01-01, Region='West') AS parent;"
        ),
    );
    for key in ["entries", "parent"] {
        let DataValue::Statement(rows) = &results.last().unwrap().variables[key] else {
            panic!("expected statement")
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].journal_id, rows[1].journal_id);
        assert_eq!((rows[0].balance, rows[1].balance), (money(1), money(2)));
    }
}
