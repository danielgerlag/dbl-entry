use super::*;
use rust_decimal::Decimal;

const BOOK: &str = "CREATE ACCOUNT @cash ASSET; CREATE ACCOUNT @income INCOME;
    CREATE ACCOUNT @expense EXPENSE;";

backend_test!(
    inclusive_income_statement,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{BOOK}
            CREATE JOURNAL 2023-12-31, 1000, 'before' DEBIT @cash, CREDIT @income;
            CREATE JOURNAL 2024-01-01, 100, 'first' DEBIT @cash, CREDIT @income;
            CREATE JOURNAL 2024-01-01, 25, 'cost' DEBIT @expense, CREDIT @cash;
            CREATE JOURNAL 2024-01-31, 5, 'last' DEBIT @expense, CREDIT @cash;
            CREATE JOURNAL 2024-02-01, 50, 'after' DEBIT @cash, CREDIT @income;"
            ),
        );
        for (end, expense, net) in [("2024-01-01", 25, 75), ("2024-01-31", 30, 70)] {
            let r = run_batch(
                exec,
                ctx,
                &format!("GET income_statement(2024-01-01,{end}) AS pnl;"),
            );
            let DataValue::TrialBalance(items) = &r[0].variables["pnl"] else {
                panic!("expected report")
            };
            for (id, value) in [("income", 100), ("expense", expense), ("NET_INCOME", net)] {
                assert_eq!(
                    items
                        .iter()
                        .find(|row| row.account_id.as_ref() == id)
                        .unwrap()
                        .balance,
                    Decimal::from(value)
                );
            }
        }
        let invalid = lexer::parse("GET income_statement(2024-02-01,2024-01-01) AS pnl;").unwrap();
        assert!(exec.execute_script(ctx, &invalid).is_err());
    }
);

backend_test!(
    redeclaring_rate_preserves_values,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let r = run_batch(
            exec,
            ctx,
            "CREATE RATE Price; SET RATE Price 10 2024-01-01;
            SET RATE Price 15 2024-03-01; CREATE RATE Price;
            GET fx_rate('Price',2024-02-29) AS old, fx_rate('Price',2024-03-02) AS latest;",
        );
        let vars = &r.last().unwrap().variables;
        assert_money(&vars["old"], "10", "first rate");
        assert_money(&vars["latest"], "15", "second rate");
    }
);

backend_test!(
    simple_accrual_uses_only_posted_principal,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{BOOK} CREATE RATE DailyRate; SET RATE DailyRate 0.1 2024-01-01;
            CREATE JOURNAL 2024-01-01, 100, 'deposit' FOR Client='C' DEBIT @cash, CREDIT @income;
            CREATE JOURNAL 2024-01-03, 50, 'withdraw' FOR Client='C' DEBIT @expense, CREDIT @cash;
            ACCRUE @cash FROM 2024-01-01 TO 2024-01-03 WITH RATE DailyRate BY Client
              INTO JOURNAL 2024-01-04, 'simple' DEBIT @cash, CREDIT @income;"
            ),
        );
        let r = run_batch(exec, ctx, "GET balance(@cash,2024-01-04) AS cash;");
        assert_money(&r[0].variables["cash"], "75", "50 principal + 10 + 10 + 5");
    }
);

backend_test!(
    distributions_respect_sign_and_budget,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, BOOK);
        for (i, (total, mode)) in [
            ("0.06", ""),
            ("0.06", "PRORATE"),
            ("-0.06", ""),
            ("-0.06", "PRORATE"),
            ("0.004", "PRORATE"),
            ("0.009", ""),
            ("0.04", ""),
        ]
        .into_iter()
        .enumerate()
        {
            let sql = format!(
                "DISTRIBUTE {total} FROM 2024-01-01 TO 2024-10-31 PERIOD MONTHLY {mode}
                FOR Plan='P{i}' DESCRIPTION 'allocation' DEBIT @cash, CREDIT @income;
                GET statement(@cash,2024-01-01,2024-10-31,Plan='P{i}') AS schedule;"
            );
            let r = run_batch(exec, ctx, &sql);
            let DataValue::Statement(rows) = &r.last().unwrap().variables["schedule"] else {
                panic!("expected schedule")
            };
            let target = total.parse::<Decimal>().unwrap();
            assert_eq!(rows.len(), 10);
            for row in rows {
                assert!(
                    row.amount.is_zero()
                        || row.amount.is_sign_negative() == target.is_sign_negative(),
                    "{sql} {row:?}"
                );
                assert!(row.balance.abs() <= target.abs(), "{sql} {row:?}");
                assert!(row.amount.abs() <= Decimal::new(1, 2), "{sql} {row:?}");
            }
            assert_eq!(rows.last().unwrap().balance, target);
        }
    }
);

backend_test!(
    distribution_rounds_cumulative_weights_to_even,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, BOOK);
        for (plan, total, dates, expected_cents) in [
            (
                "equal",
                "0.05",
                "2024-01-01 TO 2024-10-31 PERIOD MONTHLY",
                &[0, 1, 2, 2, 2, 3, 4, 4, 4, 5][..],
            ),
            (
                "negative",
                "-0.05",
                "2024-01-01 TO 2024-10-31 PERIOD MONTHLY",
                &[0, -1, -2, -2, -2, -3, -4, -4, -4, -5][..],
            ),
            // One day in January, 29 in leap-year February, ten in March.
            // The first target is 2.5 cents and the next is 30/40 of a dollar.
            (
                "daily",
                "1.00",
                "2024-01-31 TO 2024-03-10 PERIOD MONTHLY PRORATE",
                &[2, 75, 100][..],
            ),
        ] {
            let r = run_batch(
                exec,
                ctx,
                &format!(
                    "DISTRIBUTE {total} FROM {dates}
                FOR Plan='{plan}' DESCRIPTION 'allocation' DEBIT @cash, CREDIT @income;
                GET statement(@cash,2024-01-01,2024-10-31,Plan='{plan}') AS schedule;"
                ),
            );
            let DataValue::Statement(rows) = &r.last().unwrap().variables["schedule"] else {
                panic!("expected schedule")
            };
            assert_eq!(rows.len(), expected_cents.len());
            for (row, cents) in rows.iter().zip(expected_cents) {
                assert_eq!(
                    row.balance,
                    Decimal::new(*cents, 2),
                    "{plan} on {}",
                    row.date
                );
            }
        }
    }
);
