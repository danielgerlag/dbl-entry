use super::*;

const OPEN: &str = "CREATE RATE Quote; SET RATE Quote 15 2024-01-01;
    CREATE ACCOUNT @fund ASSET UNITS 'Quote'; CREATE ACCOUNT @cash ASSET; CREATE ACCOUNT @gain INCOME;";
const EARLY: &str = "CREATE JOURNAL 2024-02-01, 40, 'first' FOR Desk='A/Sub'
    DEBIT @fund 4 UNITS AT 10, CREDIT @cash;";
const FUTURE: &str = "CREATE JOURNAL 2024-08-01, 30, 'later' FOR Desk='B'
    DEBIT @fund 1 UNITS AT 30, CREDIT @cash;";
const SALE: &str = "SELL 2 UNITS OF @fund AT 15 ON 2024-03-01 FOR Desk='A/Sub'
    METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'sale';";
const SPLIT: &str = "SPLIT @fund 2 FOR 1 2024-04-01;";
const CREDIT: &str = "CREATE JOURNAL 2024-05-01, 20, 'out' FOR Desk='A/Sub'
    DEBIT @cash, CREDIT @fund 4 UNITS AT 5;";

fn position(exec: &StatementExecutor, ctx: &mut ExecutionContext, date: &str, expected: [&str; 4]) {
    let r = run_batch(
        exec,
        ctx,
        &format!(
            "GET units(@fund,{date},Desk='A') AS units,
        cost_basis(@fund,{date},Desk='A') AS basis, market_value(@fund,{date},Desk='A') AS market,
        unrealized_gain(@fund,{date},Desk='A') AS gain, lots(@fund,{date},Desk='A') AS holdings;"
        ),
    );
    let vars = &r[0].variables;
    for (key, amount) in ["units", "basis", "market", "gain"]
        .into_iter()
        .zip(expected)
    {
        assert_money(&vars[key], amount, &format!("{key} on {date}"));
    }
    let DataValue::Lots(lots) = &vars["holdings"] else {
        panic!("missing lots")
    };
    if expected[0] == "0" {
        assert!(lots.is_empty());
    } else {
        assert_eq!(lots.len(), 1);
        assert_eq!(lots[0].date.to_string(), "2024-02-01");
        assert_money(&DataValue::Money(lots[0].units), expected[0], "lot size");
        assert_money(
            &DataValue::Money(lots[0].cost_per_unit),
            expected[1],
            "lot price",
        );
    }
}

fn history(exec: &StatementExecutor, ctx: &mut ExecutionContext) {
    position(exec, ctx, "2024-01-31", ["0", "0", "0", "0"]);
    position(exec, ctx, "2024-02-01", ["4", "10", "60", "20"]);
    position(exec, ctx, "2024-02-29", ["4", "10", "60", "20"]);
    position(exec, ctx, "2024-03-01", ["2", "10", "30", "10"]);
    position(exec, ctx, "2024-04-01", ["4", "5", "60", "40"]);
    position(exec, ctx, "2024-05-01", ["0", "0", "0", "0"]);
    let r = run_batch(
        exec,
        ctx,
        "GET units(@fund,2024-07-31) AS before, units(@fund,2024-08-01) AS after,
        cost_basis(@fund,2024-08-01) AS price;",
    );
    for (key, v) in [("before", "0"), ("after", "1"), ("price", "30")] {
        assert_money(&r[0].variables[key], v, key);
    }
}

fn post(exec: &StatementExecutor, ctx: &mut ExecutionContext) {
    run_batch(
        exec,
        ctx,
        &format!("{OPEN}{FUTURE}{EARLY}{SALE}{SPLIT}{CREDIT}"),
    );
}

backend_test!(
    dated_reports_restore_closed_lots,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        post(exec, ctx);
        history(exec, ctx);
    }
);

backend_test!(
    future_purchases_cannot_fund_sales_or_credits,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{FUTURE}"));
        for method in ["FIFO", "LIFO", "AVERAGE"] {
            let sql = format!(
                "SELL 1 UNITS OF @fund AT 30 ON 2024-07-31 METHOD {method}
            PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'early';"
            );
            let err = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .expect_err(&sql);
            assert!(err.to_string().contains("Insufficient units"), "{err}");
        }
        let sql = "CREATE JOURNAL 2024-07-31, 30, 'out' DEBIT @cash, CREDIT @fund 1 UNITS AT 30;";
        assert!(exec
            .execute_script(ctx, &lexer::parse(sql).unwrap())
            .is_err());
        let r = run_batch(
            exec,
            ctx,
            "GET units(@fund,2024-08-01) AS u, balance(@fund,2024-08-01) AS b;",
        );
        assert_money(&r[0].variables["u"], "1", "units after failed postings");
        assert_money(&r[0].variables["b"], "30", "book after failed postings");
    }
);

backend_test!(
    split_only_applies_to_existing_lots,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{FUTURE}"));
        let invalid = lexer::parse("SPLIT @fund 2 FOR 1 123;").unwrap();
        assert!(exec.execute_script(ctx, &invalid).is_err());
        run_batch(
            exec,
            ctx,
            &format!("{SPLIT}{EARLY}SPLIT @fund 3 FOR 1 2024-06-01;"),
        );
        let r = run_batch(
            exec,
            ctx,
            "GET units(@fund,2024-01-01) AS before,units(@fund,2024-05-31) AS original,
       units(@fund,2024-06-01) AS adjusted, units(@fund,2024-08-01) AS later;",
        );
        for (key, v) in [
            ("before", "0"),
            ("original", "4"),
            ("adjusted", "12"),
            ("later", "13"),
        ] {
            assert_money(&r[0].variables[key], v, key);
        }
    }
);

backend_test!(
    same_day_and_rollback_preserve_history,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{EARLY}"));
        let bad =
            format!("{SPLIT}CREATE JOURNAL 2024-05-01, 1, 'bad' DEBIT @cash, CREDIT @missing;");
        assert!(exec
            .execute_script(ctx, &lexer::parse(&bad).unwrap())
            .is_err());
        run_batch(
            exec,
            ctx,
            &format!("{SALE}{}", SPLIT.replace("04-01", "03-01")),
        );
        position(exec, ctx, "2024-02-29", ["4", "10", "60", "20"]);
        position(exec, ctx, "2024-03-01", ["4", "5", "60", "40"]);
        let early = lexer::parse("SPLIT @fund 2 FOR 1 2024-02-15;").unwrap();
        assert!(exec.execute_script(ctx, &early).is_err());
        let earlier = lexer::parse(&SALE.replace("03-01", "02-15")).unwrap();
        assert!(exec.execute_script(ctx, &earlier).is_err());
        position(exec, ctx, "2024-03-01", ["4", "5", "60", "40"]);
    }
);

fn check_upgraded_history(exec: &StatementExecutor, ctx: &mut ExecutionContext) {
    history(exec, ctx);
    // The last change was the May credit. The August purchase is not a mutation.
    let earlier = lexer::parse(&EARLY.replace("02-01", "04-30")).unwrap();
    let error = exec.execute_script(ctx, &earlier).unwrap_err();
    assert!(error.to_string().contains("backdate"), "{error}");
    run_batch(exec, ctx, &EARLY.replace("02-01", "05-01"));
}

const DROP_CHANGE_DATE: &str = "ALTER TABLE accounts DROP COLUMN last_lot_change;";

#[test]
fn sqlite_history_survives_reopen() {
    let path = std::env::temp_dir().join(format!("history-{}.db", uuid::Uuid::new_v4()));
    let db = path.to_str().unwrap();
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        post(&exec, &mut ctx);
    }
    rusqlite::Connection::open(db)
        .unwrap()
        .execute_batch(DROP_CHANGE_DATE)
        .unwrap();
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        check_upgraded_history(&exec, &mut ctx);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn postgres_history_survives_reopen() {
    if !postgres_available() {
        return;
    }
    {
        let (exec, mut ctx) = setup_postgres();
        post(&exec, &mut ctx);
    }
    postgres::Client::connect(&pg_connection_string(), postgres::NoTls)
        .unwrap()
        .batch_execute(DROP_CHANGE_DATE)
        .unwrap();
    let (exec, mut ctx) = setup_with_storage(Arc::new(
        dblentry_postgres::PostgresStorage::new(&pg_connection_string()).unwrap(),
    ));
    check_upgraded_history(&exec, &mut ctx);
}

backend_test!(
    historical_weighted_cost_and_filters,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}
            CREATE JOURNAL 2024-01-01, 10, 'first' FOR Desk='A/Sub', Fund='X'
              DEBIT @fund 1 UNITS AT 10, CREDIT @cash;
            CREATE JOURNAL 2024-02-01, 80, 'second' FOR Desk='A/Sub', Fund='X'
              DEBIT @fund 2 UNITS AT 40, CREDIT @cash;
            {FUTURE}
            SELL 1 UNITS OF @fund AT 30 ON 2024-03-01 FOR Desk='A', Fund='X'
              METHOD AVERAGE PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'partial';
            SELL 2 UNITS OF @fund AT 30 ON 2024-04-01 FOR Desk='A', Fund='X'
              METHOD LIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'final';"
            ),
        );
        let r = run_batch(
            exec,
            ctx,
            "GET cost_basis(@fund,2024-01-31) AS first,
            cost_basis(@fund,2024-02-29) AS average, cost_basis(@fund,2024-03-01) AS partial,
            lots(@fund,2024-03-01,Desk='A') AS held, units(@fund,2024-04-01) AS sold;",
        );
        let vars = &r[0].variables;
        for (key, v) in [
            ("first", "10"),
            ("average", "30"),
            ("partial", "30"),
            ("sold", "0"),
        ] {
            assert_money(&vars[key], v, key);
        }
        let DataValue::Lots(lots) = &vars["held"] else {
            panic!("missing historical lots")
        };
        assert_eq!(lots.len(), 2);
        assert!(lots.iter().all(|lot| lot.dimensions.len() == 2));
        assert_eq!(lots[0].total_cost + lots[1].total_cost, 60.into());
    }
);

backend_test!(
    late_acquisitions_cannot_rewrite_sales_credits_or_splits,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        for (index, action) in [
            "SELL 1 UNITS OF @fund AT 30 ON 2024-04-01 METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'sale';",
            "SPLIT @fund 2 FOR 1 2024-04-01;",
            "CREATE JOURNAL 2024-04-01, 20, 'out' DEBIT @cash, CREDIT @fund 1 UNITS AT 20;",
        ].into_iter().enumerate() {
            run_batch(exec,ctx,&format!("CREATE ENTITY 'book{index}'; USE ENTITY 'book{index}'; {OPEN}
                CREATE JOURNAL 2024-03-01, 20, 'March' DEBIT @fund 1 UNITS AT 20, CREDIT @cash; {action}"));
            let backfill = lexer::parse("
                CREATE JOURNAL 2024-02-01, 1, 'must roll back' DEBIT @cash, CREDIT @gain;
                CREATE JOURNAL 2024-02-01, 10, 'late' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;").unwrap();
            let error = exec.execute_script(ctx,&backfill).unwrap_err();
            assert!(error.to_string().contains("backdate"),"{error}");
            let rows=run_batch(exec,ctx,"GET units(@fund,2024-04-01) AS qty, balance(@fund,2024-04-01) AS book,
                balance(@gain,2024-04-01) AS gain, units(@fund,2024-02-28) AS february;");
            let vars=&rows[0].variables;
            assert_money(&vars["february"], "0","no backfill");
            assert_money(&vars["qty"], if index==1 {"2"} else {"0"},"quantity unchanged");
            assert_money(&vars["book"], if index==1 {"20"} else {"0"},"basis unchanged");
            assert_money(&vars["gain"], if index==0 {"10"} else {"0"},"batch rollback");
            // Same-day operations follow the already committed lot change.
            run_batch(exec,ctx,"CREATE JOURNAL 2024-04-01, 10, 'later' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;");
        }
    }
);

backend_test!(
    ordinary_unit_credits_require_the_actual_fifo_basis,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}
            CREATE JOURNAL 2024-02-01, 10, 'first' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;
            CREATE JOURNAL 2024-02-02, 20, 'second' DEBIT @fund 1 UNITS AT 20, CREDIT @cash;"
            ),
        );
        for (qty, price, amount) in [(1, 30, 30), (1, 5, 5), (2, 10, 20)] {
            let bad = lexer::parse(&format!(
                "CREATE JOURNAL 2024-03-01, {amount}, 'out'
                DEBIT @cash, CREDIT @fund {qty} UNITS AT {price};"
            ))
            .unwrap();
            let err = exec.execute(ctx, &bad[0]).unwrap_err();
            assert!(err.to_string().contains("carrying cost"), "{err}");
            let r = run_batch(
                exec,
                ctx,
                "GET balance(@fund,2024-03-01) AS book, units(@fund,2024-03-01) AS qty,
                balance(@cash,2024-03-01) AS cash;",
            );
            for (k, v) in [("book", "30"), ("qty", "2"), ("cash", "-30")] {
                assert_money(&r[0].variables[k], v, k);
            }
        }
        let rows = run_batch(
            exec,
            ctx,
            "CREATE JOURNAL 2024-03-01, 30, 'out'
            DEBIT @cash, CREDIT @fund 2 UNITS AT 15;
            GET balance(@fund,2024-03-01) AS book, units(@fund,2024-03-01) AS qty,
                unrealized_gain(@fund,2024-03-01) AS unrealized;",
        );
        for key in ["book", "qty", "unrealized"] {
            assert_money(&rows.last().unwrap().variables[key], "0", key);
        }
    }
);

backend_test!(
    parent_sales_preserve_child_cost_proceeds_and_gain,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        for method in ["FIFO", "LIFO", "AVERAGE"] {
            run_batch(exec,ctx,&format!("CREATE ENTITY '{method}'; USE ENTITY '{method}'; {OPEN}
                CREATE JOURNAL 2024-02-01, 20, 'A' FOR Client='P/A', Desk=1 DEBIT @fund 2 UNITS AT 10, CREDIT @cash;
                CREATE JOURNAL 2024-02-02, 40, 'B' FOR Client='P/B', Desk=2 DEBIT @fund 2 UNITS AT 20, CREDIT @cash;"));
            let wrong=lexer::parse("CREATE JOURNAL 2024-03-01, 10, 'out' FOR Client='P' DEBIT @cash, CREDIT @fund 1 UNITS AT 10;").unwrap();
            assert!(exec.execute_script(ctx, &wrong).is_err());
            let sale = |qty| {
                format!(
                    "SELL {qty} UNITS OF @fund AT 15 ON 2024-04-01 FOR Client='P'
                METHOD {method} PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'sale';"
                )
            };
            let first = run_batch(exec, ctx, &sale(2));
            let (a, b) = match method {
                "FIFO" => (2, 0),
                "LIFO" => (0, 2),
                _ => (1, 1),
            };
            assert_eq!(
                first[0].journals_created,
                if method == "AVERAGE" { 2 } else { 1 }
            );
            for (tag, sold, cost) in [
                ("Client='P/A'", a, 10),
                ("Desk=1", a, 10),
                ("Client='P/B'", b, 20),
                ("Desk=2", b, 20),
            ] {
                let rows=run_batch(exec,ctx,&format!("GET units(@fund,2024-04-01,{tag}) AS qty,
                    balance(@fund,2024-04-01,{tag}) AS book, balance(@cash,2024-04-01,{tag}) AS cash,
                    balance(@gain,2024-04-01,{tag}) AS gain,unrealized_gain(@fund,2024-04-01,{tag}) AS unrealized;"));
                for (key, expected) in [
                    ("qty", 2 - sold),
                    ("book", (2 - sold) * cost),
                    ("cash", sold * 15 - 2 * cost),
                    ("gain", sold * (15 - cost)),
                    ("unrealized", (2 - sold) * (15 - cost)),
                ] {
                    assert_money(&rows[0].variables[key], &expected.to_string(), tag);
                }
            }
            run_batch(exec, ctx, &sale(2));
            for tag in ["P", "P/A", "P/B"] {
                let rows=run_batch(exec,ctx,&format!("GET balance(@fund,2024-04-01,Client='{tag}') AS book,
                    units(@fund,2024-04-01,Client='{tag}') AS qty, unrealized_gain(@fund,2024-04-01,Client='{tag}') AS unrealized;"));
                for k in ["book", "qty", "unrealized"] {
                    assert_money(&rows[0].variables[k], "0", tag);
                }
            }
        }
    }
);

backend_test!(
    failed_second_sale_group_restores_first_posting_and_lot_history,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN}{EARLY}
            CREATE JOURNAL 2024-08-01, 0.01, 'later' FOR Desk='B'
            DEBIT @fund 1 UNITS AT 0.01, CREDIT @cash;"
            ),
        );
        // Destination checks now precede depletion. Force a failure inside
        // the second posting instead. Only its 0.01 cost loses precision.
        let sale = lexer::parse(
            "SELL 5 UNITS OF @fund AT 1000000000000000000000000000.0 ON 2024-09-01
            METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'sale';",
        )
        .unwrap();
        let error = exec.execute(ctx, &sale[0]).unwrap_err();
        assert!(error.to_string().contains("precision"), "{error}");
        position(exec, ctx, "2024-09-01", ["4", "10", "60", "20"]);
        let rows = run_batch(
            exec,
            ctx,
            "GET balance(@cash,2024-09-01) AS cash,
            balance(@fund,2024-09-01) AS book, units(@fund,2024-09-01) AS qty;",
        );
        for (key, expected) in [("cash", "-40.01"), ("book", "40.01"), ("qty", "5")] {
            assert_money(&rows[0].variables[key], expected, key);
        }
        // An abandoned sale must not block a subsequent purchase before its date.
        run_batch(
            exec,
            ctx,
            "CREATE JOURNAL 2024-06-01, 10, 'new' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;",
        );
    }
);

backend_test!(
    duplicate_dimensions_reject_the_script,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN}{EARLY}{FUTURE}"));
        for second in ["'A/Sub'", "'B'"] {
            let tags = format!("FOR Desk='A/Sub', Desk={second}");
            for sql in [
                format!("CREATE JOURNAL 2024-09-01, 10, 'tag' {tags} DEBIT @cash, CREDIT @gain;"),
                format!("DISTRIBUTE 10 FROM 2024-09-01 TO 2024-09-30 PERIOD MONTHLY {tags} DESCRIPTION 'tag' DEBIT @cash, CREDIT @gain;"),
                format!("SELL 1 UNITS OF @fund AT 50 ON 2024-09-01 {tags} METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'sale';"),
            ] {
                assert!(lexer::parse(&sql).is_err(),"{sql}");
            }
        }
        let rows = run_batch(
            exec,
            ctx,
            "GET units(@fund,2024-09-01) AS qty, balance(@gain,2024-09-01) AS gain;",
        );
        assert_money(&rows[0].variables["qty"], "5", "no depletion");
        assert_money(&rows[0].variables["gain"], "0", "no posting");
    }
);

backend_test!(
    unit_accounts_require_quantity,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!("{OPEN}{EARLY} CREATE ACCOUNT @other ASSET UNITS 'Quote';"),
        );
        for invalid in [
            "CREATE JOURNAL 2024-02-02, 40, 'out' DEBIT @cash, CREDIT @fund;".to_string(),
            "CREATE JOURNAL 2024-02-02, 2, 'fee' DEBIT @fund, CREDIT @cash;".to_string(),
            "DISTRIBUTE 10 FROM 2024-02-01 TO 2024-02-29 PERIOD MONTHLY DESCRIPTION 'bad' DEBIT @fund, CREDIT @gain;".to_string(),
            SALE.replace("@cash","@fund"), SALE.replace("@gain","@fund"),
            SALE.replace("@cash","@other"), SALE.replace("@gain","@other"),
            SALE.replace("@gain","@fund").replace("AT 15","AT 10"),
        ] {
            let sql=format!("CREATE JOURNAL 2024-02-02, 1, 'prior' DEBIT @cash, CREDIT @gain; {invalid}");
            exec.execute_script(ctx,&lexer::parse(&sql).unwrap()).expect_err(&invalid);
            let rows=run_batch(exec,ctx,"GET units(@fund,2024-03-01) AS qty, balance(@fund,2024-03-01) AS book,
                balance(@cash,2024-03-01) AS cash, balance(@gain,2024-03-01) AS gain;");
            for (key,expected) in [("qty","4"),("book","40"),("cash","-40"),("gain","0")] {
                assert_money(&rows[0].variables[key],expected,&invalid);
            }
        }
        run_batch(exec, ctx, &format!("{SALE}{SALE}"));
        let rows=run_batch(exec,ctx,"GET balance(@fund,2024-03-01) AS book, units(@fund,2024-03-01) AS qty, balance(@gain,2024-03-01) AS gain;");
        for (key, expected) in [("book", "0"), ("qty", "0"), ("gain", "20")] {
            assert_money(&rows[0].variables[key], expected, key);
        }
    }
);

backend_test!(
    unrealized_uses_historical_lot_cost,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec,ctx,&format!("{OPEN}
            CREATE ACCOUNT @loan LIABILITY UNITS 'Quote';
            CREATE JOURNAL 2024-01-01, 20, 'one' FOR Desk='A/a' DEBIT @loan 2 UNITS AT 10, CREDIT @cash;
            CREATE JOURNAL 2024-01-01, 12, 'two' FOR Desk='A/b' DEBIT @loan 1 UNITS AT 12, CREDIT @cash;
            CREATE JOURNAL 2024-01-01, 30, 'other' FOR Desk='B' DEBIT @loan 1 UNITS AT 30, CREDIT @cash;
            SELL 1 UNITS OF @loan AT 15 ON 2024-02-01 FOR Desk='A' METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'partial';
            SELL 2 UNITS OF @loan AT 15 ON 2024-03-01 FOR Desk='A' METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'rest';"));
        let rows = run_batch(
            exec,
            ctx,
            "GET unrealized_gain(@loan,2024-01-01,Desk='A') AS start,
            unrealized_gain(@loan,2024-02-01,Desk='A') AS partial,
            unrealized_gain(@loan,2024-03-01,Desk='A') AS closed,
            unrealized_gain(@loan,2024-03-01) AS remaining;",
        );
        for (key, expected) in [
            ("start", "13"),
            ("partial", "8"),
            ("closed", "0"),
            ("remaining", "-15"),
        ] {
            assert_money(&rows[0].variables[key], expected, key);
        }
    }
);

backend_test!(
    split_requires_a_unit_account,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        use dblentry::evaluator::EvaluationError;
        use dblentry::storage::StorageError;
        run_batch(exec, ctx, OPEN);
        // An empty position and a position containing only later lots are valid.
        run_batch(exec, ctx, &format!("{SPLIT} {FUTURE} {SPLIT}"));
        for account in ["missing", "cash"] {
            let script =
                lexer::parse(&format!("{EARLY} SPLIT @{account} 2 FOR 1 2024-04-01;")).unwrap();
            let err = exec.execute_script(ctx, &script).unwrap_err();
            match account {
                "missing" => assert!(
                    matches!(
                        err,
                        EvaluationError::StorageError(StorageError::AccountNotFound(_))
                    ),
                    "{err}"
                ),
                _ => assert!(err.to_string().contains("not a unit account"), "{err}"),
            }
            position(exec, ctx, "2024-04-01", ["0", "0", "0", "0"]);
        }
        let rows = run_batch(
            exec,
            ctx,
            "GET units(@fund,2024-12-31) AS held, balance(@cash,2024-12-31) AS cash;",
        );
        assert_money(&rows[0].variables["held"], "1", "later lot unchanged");
        assert_money(
            &rows[0].variables["cash"],
            "-30",
            "earlier write rolled back",
        );
    }
);
