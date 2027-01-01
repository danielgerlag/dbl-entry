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

#[test]
fn sqlite_history_survives_reopen() {
    let path = std::env::temp_dir().join(format!("history-{}.db", uuid::Uuid::new_v4()));
    let db = path.to_str().unwrap();
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        post(&exec, &mut ctx);
    }
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        history(&exec, &mut ctx);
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
    let (exec, mut ctx) = setup_with_storage(Arc::new(
        dblentry_postgres::PostgresStorage::new(&pg_connection_string()).unwrap(),
    ));
    history(&exec, &mut ctx);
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
