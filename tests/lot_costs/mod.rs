use super::*;

const OPEN: &str = "CREATE RATE Price; CREATE ACCOUNT @fund ASSET UNITS 'Price';
CREATE ACCOUNT @cash ASSET; CREATE ACCOUNT @gain INCOME;";
const BUY: &str =
    "CREATE JOURNAL 2024-01-01, 10, 'First' FOR Desk='A' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;";
const CHECK: &str = "GET units(@fund,2024-12-31) AS units, balance(@fund,2024-12-31) AS book,
    balance(@cash,2024-12-31) AS cash, balance(@gain,2024-12-31) AS gain,
    cost_basis(@fund,2024-12-31) AS basis;";

fn sell(qty: &str, method: &str, filter: &str) -> String {
    format!(
        "SELL {qty} UNITS OF @fund AT 30 ON 2024-04-01 {filter}
        METHOD {method} PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'Sale';"
    )
}

fn expect_position(exec: &StatementExecutor, ctx: &mut ExecutionContext, expected: [&str; 5]) {
    let result = run_batch(exec, ctx, CHECK);
    for (field, value) in ["units", "book", "cash", "gain", "basis"]
        .into_iter()
        .zip(expected)
    {
        assert_money(&result[0].variables[field], value, field);
    }
}

backend_test!(
    overselling_rolls_back,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{BUY}"));
        for method in ["FIFO", "LIFO", "AVERAGE"] {
            for (qty, filter) in [("2", ""), ("1", "FOR Desk='B'")] {
                let sql = sell(qty, method, filter);
                let err = exec
                    .execute_script(ctx, &lexer::parse(&sql).unwrap())
                    .expect_err(&sql);
                assert!(err.to_string().contains("Insufficient units"), "{err}");
                expect_position(exec, ctx, ["1", "10", "-10", "0", "10"]);
            }
        }
    }
);

backend_test!(
    unit_credit_checks_available_lots,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{BUY}"));
        for legs in [
            "CREDIT @fund 2 UNITS AT 10",
            "CREDIT @fund 1 UNITS AT 10, CREDIT @fund 1 UNITS AT 10",
        ] {
            let sql =
                format!("CREATE JOURNAL 2024-04-01, 20, 'out' FOR Desk='A' DEBIT @cash, {legs};");
            let err = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .expect_err(&sql);
            assert!(err.to_string().contains("Insufficient units"), "{err}");
            expect_position(exec, ctx, ["1", "10", "-10", "0", "10"]);
        }
    }
);

backend_test!(
    average_sales_clear_book_value,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}{BUY}
        CREATE JOURNAL 2024-02-01, 20, 'Second' DEBIT @fund 1 UNITS AT 20, CREDIT @cash;"
            ),
        );
        run_batch(exec, ctx, &sell("1", "AVERAGE", ""));
        expect_position(exec, ctx, ["1", "15", "0", "15", "15"]);
        run_batch(exec, ctx, &sell("1", "AVERAGE", ""));
        expect_position(exec, ctx, ["0", "0", "30", "30", "0"]);
    }
);

backend_test!(
    average_sale_only_depletes_matching_lots,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{BUY}
        CREATE JOURNAL 2024-01-02, 40, 'Second' FOR Desk='A' DEBIT @fund 2 UNITS AT 20, CREDIT @cash;
        CREATE JOURNAL 2024-01-03, 10, 'Other' FOR Desk='B' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;"));
        run_batch(exec, ctx, &sell("1.5", "AVERAGE", "FOR Desk='A'"));
        let out = run_batch(exec, ctx, "GET balance(@fund,2024-12-31,Desk='A') AS book, cost_basis(@fund,2024-12-31,Desk='B') AS other;");
        assert_money(&out[0].variables["book"], "25", "remaining half");
        assert_money(&out[0].variables["other"], "10", "unrelated lot");
        run_batch(exec, ctx, &sell("1.5", "AVERAGE", "FOR Desk='A'"));
        expect_position(exec, ctx, ["1", "10", "30", "40", "10"]);
    }
);

backend_test!(
    average_rounds_quantities_independently_of_money,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}{BUY}
        CREATE JOURNAL 2024-01-02, 80, 'Second' DEBIT @fund 2 UNITS AT 40, CREDIT @cash;"
            ),
        );
        for expected in [
            ["2", "60", "-60", "0", "30"],
            ["1", "30", "-30", "0", "30"],
            ["0", "0", "0", "0", "0"],
        ] {
            run_batch(exec, ctx, &sell("1", "AVERAGE", ""));
            expect_position(exec, ctx, expected);
        }
    }
);

backend_test!(
    unit_credit_cannot_borrow_from_another_desk,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{BUY}
        CREATE JOURNAL 2024-01-02, 20, 'Second' FOR Desk='B' DEBIT @fund 1 UNITS AT 20, CREDIT @cash;"));
        let sql = "CREATE JOURNAL 2024-04-01, 40, 'out' FOR Desk='B' DEBIT @cash, CREDIT @fund 2 UNITS AT 20;";
        let err = exec
            .execute_script(ctx, &lexer::parse(sql).unwrap())
            .expect_err(sql);
        assert!(err.to_string().contains("Insufficient units"), "{err}");
        expect_position(exec, ctx, ["2", "30", "-30", "0", "15"]);
        run_batch(exec, ctx, "CREATE JOURNAL 2024-04-01, 20, 'out' FOR Desk='B' DEBIT @cash, CREDIT @fund 1 UNITS AT 20;");
        expect_position(exec, ctx, ["1", "10", "-10", "0", "10"]);
    }
);

fn partial_sale(exec: &StatementExecutor, ctx: &mut ExecutionContext) {
    run_batch(
        exec,
        ctx,
        &format!(
            "{OPEN}{BUY}
        CREATE JOURNAL 2024-01-02, 80, 'Second' DEBIT @fund 2 UNITS AT 40, CREDIT @cash;"
        ),
    );
    run_batch(exec, ctx, &sell("1", "AVERAGE", ""));
}

fn finish_after_reopen(exec: &StatementExecutor, ctx: &mut ExecutionContext) {
    expect_position(exec, ctx, ["2", "60", "-60", "0", "30"]);
    run_batch(exec, ctx, &sell("2", "FIFO", ""));
    expect_position(exec, ctx, ["0", "0", "0", "0", "0"]);
}

#[test]
fn sqlite_carrying_cost_survives_reopen() {
    let path = std::env::temp_dir().join(format!("lots-{}.db", uuid::Uuid::new_v4()));
    let db = path.to_str().unwrap();
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        partial_sale(&exec, &mut ctx);
    }
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        finish_after_reopen(&exec, &mut ctx);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn postgres_carrying_cost_survives_reopen() {
    if !postgres_available() {
        return;
    }
    {
        let (exec, mut ctx) = setup_postgres();
        partial_sale(&exec, &mut ctx);
    }
    let storage = dblentry_postgres::PostgresStorage::new(&pg_connection_string()).unwrap();
    let (exec, mut ctx) = setup_with_storage(Arc::new(storage));
    finish_after_reopen(&exec, &mut ctx);
}

#[test]
#[ignore]
fn postgres_upgrades_old_lots_without_rewriting_history() {
    if !postgres_available() {
        return;
    }
    {
        let (exec, mut ctx) = setup_postgres();
        run_batch(&exec, &mut ctx, &format!("{OPEN}{BUY}"));
    }
    postgres::Client::connect(&pg_connection_string(), postgres::NoTls)
        .unwrap()
        .batch_execute("ALTER TABLE lots DROP COLUMN remaining_cost")
        .unwrap();
    let storage = dblentry_postgres::PostgresStorage::new(&pg_connection_string()).unwrap();
    let (exec, mut ctx) = setup_with_storage(Arc::new(storage));
    expect_position(&exec, &mut ctx, ["1", "10", "-10", "0", "10"]);
    run_batch(&exec, &mut ctx, &sell("0.5", "AVERAGE", ""));
    expect_position(&exec, &mut ctx, ["0.5", "5", "5", "10", "10"]);
}

backend_test!(
    unrepresentable_carrying_cost_leaves_lots_unchanged,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let tiny = "0.0000000000000000000000000001";
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}
            CREATE JOURNAL 2024-01-01, {tiny}, 'Buy' DEBIT @fund 1 UNITS AT {tiny}, CREDIT @cash;"
            ),
        );
        for method in ["FIFO", "LIFO", "AVERAGE"] {
            let sql = sell("0.5", method, "");
            let err = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .expect_err(&sql);
            assert!(err.to_string().contains("precision"), "{err}");
            expect_position(exec, ctx, ["1", tiny, &format!("-{tiny}"), "0", tiny]);
        }
    }
);

backend_test!(
    sale_requires_positive_quantity,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{BUY}"));
        for quantity in ["0", "-1"] {
            let sql = sell(quantity, "FIFO", "");
            let err = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .expect_err(&sql);
            assert!(err.to_string().contains("positive"), "{err}");
            expect_position(exec, ctx, ["1", "10", "-10", "0", "10"]);
        }
    }
);

backend_test!(
    hierarchy_does_not_supply_units_from_a_different_desk,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!("{OPEN}{}", BUY.replace("Desk='A'", "Desk='A/child'")),
        );
        let before = run_batch(
            exec,
            ctx,
            "GET units(@fund,2024-12-31,Desk='a') AS units,
            balance(@fund,2024-12-31,Desk='a') AS book;",
        );
        assert_money(&before[0].variables["units"], "0", "other units");
        assert_money(&before[0].variables["book"], "0", "other balance");
        let sql = sell("1", "FIFO", "FOR Desk='a'");
        let err = exec
            .execute_script(ctx, &lexer::parse(&sql).unwrap())
            .expect_err(&sql);
        assert!(err.to_string().contains("Insufficient units"), "{err}");
        expect_position(exec, ctx, ["1", "10", "-10", "0", "10"]);
        run_batch(exec, ctx, &sell("1", "FIFO", "FOR Desk='A'"));
        expect_position(exec, ctx, ["0", "0", "20", "20", "0"]);
    }
);

backend_test!(
    fifo_uses_acquisition_date_for_backfilled_lots,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}
            CREATE JOURNAL 2024-02-01, 20, 'Later' DEBIT @fund 1 UNITS AT 20, CREDIT @cash;
            {BUY}"
            ),
        );
        run_batch(exec, ctx, &sell("1", "FIFO", ""));
        expect_position(exec, ctx, ["1", "20", "0", "20", "20"]);
    }
);

backend_test!(
    liquidation_only_requires_the_final_totals_to_fit,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN);
        let tiny = "0.0000000000000000000000000001";
        let rest = "0.9999999999999999999999999999";
        // Reopen on the sale date so subsequent cases do not backdate across a sale.
        // 10 + tiny and 11 - tiny do not fit in Decimal. Both the entire
        // holding and its carrying amount are exactly representable.
        for (method, quantities, profit) in [
            ("AVERAGE", ["10", tiny, rest], "319"),
            ("FIFO", [tiny, "10", rest], "638"),
            ("LIFO", [rest, "10", tiny], "957"),
        ] {
            for qty in quantities {
                run_batch(
                    exec,
                    ctx,
                    &format!(
                        "CREATE JOURNAL 2024-04-01, {qty}, 'in'
                    DEBIT @fund {qty} UNITS AT 1, CREDIT @cash;"
                    ),
                );
            }
            run_batch(exec, ctx, &sell("11", method, ""));
            expect_position(exec, ctx, ["0", "0", profit, profit, "0"]);
        }
    }
);
