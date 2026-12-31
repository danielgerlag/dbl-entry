use super::*;

fn must_reject(exec: &StatementExecutor, ctx: &mut ExecutionContext, script: &str) {
    let statements = lexer::parse(script).unwrap();
    let error = exec.execute_script(ctx, &statements).expect_err(script);
    assert!(error.to_string().contains("precision"), "{script}: {error}");
}

#[test]
fn rejects_inexact_literals_and_arithmetic_before_posting() {
    let (exec, mut ctx) = setup();
    run_batch(&exec, &mut ctx, OPEN_BOOKS);
    for expression in [
        "0.00000000000000000000000000001",
        "79228162514264337593543950336.0",
        "10.0 + 0.0000000000000000000000000001",
        "10.0 - 0.0000000000000000000000000001",
        "0.0000000000000000000000000001 * 0.1",
    ] {
        must_reject(&exec, &mut ctx, &format!(
            "{DEPOSIT} CREATE JOURNAL 2024-01-02, {expression}, 'Inexact' DEBIT @bank, CREDIT @equity;"
        ));
    }
    must_reject(&exec, &mut ctx,
        "CREATE JOURNAL 2024-01-02, 0, 'Fractional' DEBIT @bank 0.0000000000000000000000000001 UNITS AT 0.1, CREDIT @equity;");
    let rows = run_batch(
        &exec,
        &mut ctx,
        "GET balance(@bank, 2024-12-31) AS bank, 1.00000000000000000000000000000 AS one",
    );
    assert_money(&rows[0].variables["bank"], "0", "batch rollback");
    assert_money(&rows[0].variables["one"], "1", "redundant trailing zeros");
}

backend_test!(
    same_day_balances_follow_posting_order,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        use rust_decimal::Decimal;
        let results = run_batch(exec, ctx, &format!("{OPEN_BOOKS}
            CREATE JOURNAL 2024-01-01, 79228162514264337593543950335.0, 'Maximum' DEBIT @bank, CREDIT @equity;
            CREATE JOURNAL 2024-01-01, 1, 'Withdrawal' CREDIT @bank, DEBIT @equity;
            CREATE JOURNAL 2024-01-01, 1, 'Refund' DEBIT @bank, CREDIT @equity;
            GET statement(@bank, 2024-01-01, 2024-01-01) AS stmt;"));
        let DataValue::Statement(rows) = &results.last().unwrap().variables["stmt"] else {
            panic!("expected statement")
        };
        assert_eq!(
            rows.iter().map(|row| row.balance).collect::<Vec<_>>(),
            [Decimal::MAX, Decimal::MAX - Decimal::ONE, Decimal::MAX]
        );
    }
);

backend_test!(
    exact_ledger_aggregation,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let tiny = "0.0000000000000000000000000001";
        run_batch(exec, ctx, &format!("{OPEN_BOOKS}
            CREATE JOURNAL 2024-01-01, 10, 'Deposit' FOR Region='West/City' DEBIT @bank, CREDIT @equity;
            CREATE JOURNAL 2024-01-01, {tiny}, 'Fraction' FOR Region='West/City' DEBIT @bank, CREDIT @equity;"));
        for query in [
            "balance(@bank, 2024-01-01)",
            "balance(@bank, 2024-01-01, Region='West')",
            "statement(@bank, 2024-01-01, 2024-01-01)",
            "statement(@bank, 2024-01-02, 2024-01-02)",
        ] {
            let statements = lexer::parse(&format!("GET {query} AS result")).unwrap();
            assert!(
                exec.execute_script(ctx, &statements).is_err(),
                "rounded {query}"
            );
        }
        let results = run_batch(exec, ctx, "
            CREATE JOURNAL 2024-01-02, 10, 'Refund' FOR Region='West/City' CREDIT @bank, DEBIT @equity;
            GET balance(@bank, 2024-01-02) AS total,
                balance(@bank, 2024-01-02, Region='West') AS parent,
                balance(@bank, 2024-01-02, Region='West/City') AS exact");
        for key in ["total", "parent", "exact"] {
            assert_money(&results.last().unwrap().variables[key], tiny, key);
        }
    }
);

backend_test!(
    statement_opening_overflow_is_not_zero,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let max = "79228162514264337593543950335.0";
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN_BOOKS}
            CREATE JOURNAL 2024-01-01, {max}, 'Maximum' DEBIT @bank, CREDIT @equity;
            CREATE JOURNAL 2024-01-02, 1, 'Extra' DEBIT @bank, CREDIT @equity;
            CREATE JOURNAL 2024-01-03, 1, 'Cancel' CREDIT @bank, DEBIT @equity;"
            ),
        );
        let query = lexer::parse("GET statement(@bank, 2024-01-03, 2024-01-03) AS stmt").unwrap();
        assert!(
            exec.execute_script(ctx, &query).is_err(),
            "opening balance exceeds Decimal::MAX"
        );
        let valid = run_batch(exec, ctx, "GET balance(@bank, 2024-01-03) AS total");
        assert_eq!(
            valid[0].variables["total"],
            DataValue::Money(rust_decimal::Decimal::MAX)
        );
    }
);
