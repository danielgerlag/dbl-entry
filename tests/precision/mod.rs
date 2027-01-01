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

const FUND: &str =
    "CREATE RATE Price; CREATE ACCOUNT @fund ASSET UNITS 'Price'; CREATE ACCOUNT @cash ASSET;";

backend_test!(
    fractional_unit_totals,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let result = run_batch(
            exec,
            ctx,
            &format!(
                "{FUND}
            CREATE JOURNAL 2024-01-01, 10000000000000, 'Large' FOR Desk='US/West'
                DEBIT @fund 10000000000000 UNITS AT 1, CREDIT @cash;
            CREATE JOURNAL 2024-01-02, 0.01, 'Fraction' FOR Desk='US/West'
                DEBIT @fund 0.01 UNITS AT 1, CREDIT @cash;
            GET units(@fund, 2024-01-03) AS total,
                units(@fund, 2024-01-03, Desk='US') AS filtered;"
            ),
        );
        for key in ["total", "filtered"] {
            assert_money(
                &result.last().unwrap().variables[key],
                "10000000000000.01",
                key,
            );
        }
    }
);

backend_test!(
    exact_lot_splits,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let result = run_batch(
            exec,
            ctx,
            &format!(
                "{FUND}
            CREATE JOURNAL 2024-01-01, 30000000000000.03, 'Purchase'
                DEBIT @fund 3 UNITS AT 10000000000000.01, CREDIT @cash;
            SPLIT @fund 1 FOR 3 2024-01-02;
            GET units(@fund, 2024-01-02) AS remaining, lots(@fund, 2024-01-02) AS merged;
            SPLIT @fund 3 FOR 1 2024-01-03;
            GET lots(@fund, 2024-01-03) AS original;"
            ),
        );
        let merged = &result[result.len() - 3].variables;
        assert_money(&merged["remaining"], "1", "three units consolidate to one");
        for (value, price) in [
            (&merged["merged"], "30000000000000.03"),
            (
                &result.last().unwrap().variables["original"],
                "10000000000000.01",
            ),
        ] {
            let DataValue::Lots(lots) = value else {
                panic!("expected lots")
            };
            assert_eq!(lots.len(), 1);
            assert_money(&DataValue::Money(lots[0].cost_per_unit), price, "price");
            assert_money(
                &DataValue::Money(lots[0].total_cost),
                "30000000000000.03",
                "total cost",
            );
        }
    }
);

backend_test!(
    split_errors_leave_all_lots_unchanged,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{FUND}
            CREATE JOURNAL 2024-01-01, 9, 'First' DEBIT @fund 3 UNITS AT 3, CREDIT @cash;
            CREATE JOURNAL 2024-01-02, 1, 'Second' DEBIT @fund 1 UNITS AT 1, CREDIT @cash;"
            ),
        );
        // Exercise standalone storage calls too. Only the second lot needs a
        // recurring unit quantity, so the first must not be partially updated.
        for ratio in ["1 FOR 3", "0 FOR 1", "1 FOR 0", "1 FOR -2"] {
            let split = lexer::parse(&format!("SPLIT @fund {ratio} 2024-01-03")).unwrap();
            assert!(exec.execute(ctx, &split[0]).is_err(), "{ratio}");
            let current = run_batch(exec, ctx, "GET lots(@fund, 2024-01-03) AS holdings");
            let DataValue::Lots(lots) = &current[0].variables["holdings"] else {
                panic!("expected lots")
            };
            assert_eq!(lots.len(), 2);
            assert_eq!((lots[0].units, lots[0].cost_per_unit), (3.into(), 3.into()));
            assert_eq!((lots[1].units, lots[1].cost_per_unit), (1.into(), 1.into()));
        }
        let valid = run_batch(
            exec,
            ctx,
            "SPLIT @fund 3 FOR 1 2024-01-04;
            GET units(@fund, 2024-01-04) AS total",
        );
        assert_money(
            &valid[1].variables["total"],
            "12",
            "valid split after errors",
        );
    }
);

backend_test!(
    inexact_unit_products_fail_before_depletion,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let tiny = "0.0000000000000000000000000001";
        run_batch(
            exec,
            ctx,
            &format!(
                "{FUND}
            CREATE ACCOUNT @gain INCOME;
            SET RATE Price 0.1 2024-01-01;
            CREATE JOURNAL 2024-01-01, {tiny}, 'Buy'
                DEBIT @fund {tiny} UNITS AT 1, CREDIT @cash;"
            ),
        );
        for function in [
            "market_value(@fund",
            "unrealized_gain(@fund",
            &format!("convert({tiny}, 'Price'"),
        ] {
            must_reject(exec, ctx, &format!("GET {function}, 2024-01-02) AS value"));
        }
        must_reject(
            exec,
            ctx,
            &format!(
                "SELL {tiny} UNITS OF @fund AT 0.1 ON 2024-01-02
            METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'Too small';"
            ),
        );
        let result = run_batch(exec, ctx, "GET units(@fund, 2024-01-03) AS remaining");
        assert_money(&result[0].variables["remaining"], tiny, "rejected sale");
    }
);

backend_test!(
    standalone_sale_rolls_back_depletion_on_error,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let tiny = "0.0000000000000000000000000001";
        run_batch(
            exec,
            ctx,
            &format!(
                "{FUND}
            CREATE ACCOUNT @gain INCOME;
            CREATE JOURNAL 2024-01-01, {tiny}, 'Buy'
                DEBIT @fund 1 UNITS AT {tiny}, CREDIT @cash;"
            ),
        );
        let sale = |price: &str, cash: &str| {
            lexer::parse(&format!(
                "SELL 1 UNITS OF @fund AT {price} ON 2024-01-02
             METHOD FIFO PROCEEDS @{cash} GAIN_LOSS @gain DESCRIPTION 'Sale';"
            ))
            .unwrap()
            .remove(0)
        };
        for (price, cash, expected) in [
            ("10", "cash", "precision"),
            (tiny, "missing", "account not found"),
        ] {
            let error = exec.execute(ctx, &sale(price, cash)).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            let check = lexer::parse(
                "GET units(@fund, 2024-01-03) AS remaining,
                balance(@cash, 2024-01-03) AS cash, balance(@fund, 2024-01-03) AS basis",
            )
            .unwrap();
            let result = exec.execute(ctx, &check[0]).unwrap();
            assert_money(
                &result.variables["remaining"],
                "1",
                "holding after failed sale",
            );
            assert_money(
                &result.variables["cash"],
                &format!("-{tiny}"),
                "cash after failed sale",
            );
            assert_money(&result.variables["basis"], tiny, "basis after failed sale");
        }
        let mut tx = exec.begin_transaction(ctx).unwrap();
        assert!(tx.execute(&sale("10", "cash")).is_err());
        tx.execute(&sale(tiny, "cash")).unwrap();
        tx.rollback().unwrap();
        // Rolling back the caller's transaction restores the successfully sold lot.
        exec.execute(ctx, &sale(tiny, "cash")).unwrap();
        let result = run_batch(exec, ctx, "GET units(@fund, 2024-01-03) AS remaining");
        assert_money(&result[0].variables["remaining"], "0", "successful retry");
    }
);

backend_test!(
    balance_threshold_and_conditional_posting,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let rows = run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN_BOOKS}
            CREATE ACCOUNT @fee EXPENSE;
            CREATE JOURNAL 2024-01-01, 12000, 'Opening' DEBIT @bank, CREDIT @equity;
            GET CASE WHEN balance(@bank, 2024-01-01) > 10000 THEN 'Healthy'
                WHEN balance(@bank, 2024-01-01) > 0 THEN 'Low'
                ELSE 'Overdrawn' END AS status;
            CREATE JOURNAL 2024-01-02,
                CASE WHEN balance(@bank, 2024-01-01) > 10000 THEN 100 ELSE 1 END,
                'Fee' DEBIT @fee, CREDIT @bank;
            GET balance(@fee, 2024-12-31) AS fee, balance(@bank, 2024-12-31) AS bank;"
            ),
        );
        let report = &rows[rows.len() - 3].variables;
        assert_eq!(report["status"], DataValue::String("Healthy".into()));
        let balances = &rows.last().unwrap().variables;
        assert_money(&balances["fee"], "100", "conditional fee");
        assert_money(&balances["bank"], "11900", "after fee");
    }
);

backend_test!(
    exact_numeric_comparisons,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        for expression in [
            "12.0 = 12",
            "12 = 12.0",
            "12.5 != 12",
            "12 <> 12.5",
            "12.5 > 12",
            "12 > 11.5",
            "11.5 < 12",
            "12 < 12.5",
            "12.0 <= 12",
            "12 <= 12.0",
            "12.0 >= 12",
            "12 >= 12.0",
            "9007199254740993 > 9007199254740992.0",
            "12.0 IN [1, 12]",
            "12 IN [1.5, 12.0]",
            "[1] IN [[1]]",
            "CASE [1] WHEN [1] THEN TRUE ELSE FALSE END",
            "CASE 12.0 WHEN 12 THEN TRUE ELSE FALSE END",
            "CASE 12 WHEN 12.0 THEN TRUE ELSE FALSE END",
        ] {
            let rows = run_batch(exec, ctx, &format!("GET {expression} AS result"));
            assert_eq!(
                rows[0].variables["result"],
                DataValue::Bool(true),
                "{expression}"
            );
        }
        for expression in [
            "12.0 > 12",
            "12 != 12.0",
            "12.5 IN [12, 13]",
            "[1] IN [[2]]",
            "12 = 12.5",
        ] {
            let rows = run_batch(exec, ctx, &format!("GET {expression} AS result"));
            assert_eq!(
                rows[0].variables["result"],
                DataValue::Bool(false),
                "{expression}"
            );
        }
        for expression in [
            "12 < '13'",
            "12.0 = TRUE",
            "1 IN ['one']",
            "CASE 1 WHEN 'x' THEN 1 ELSE 0 END",
        ] {
            let statements = lexer::parse(&format!("GET {expression} AS result")).unwrap();
            assert!(
                matches!(
                    exec.execute_script(ctx, &statements),
                    Err(dblentry::evaluator::EvaluationError::InvalidType)
                ),
                "{expression}"
            );
        }
    }
);

backend_test!(
    overflow_rolls_back_the_whole_posting_batch,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        for expression in [
            "4000000000 * 3000000000",
            "9223372036854775807 + 1",
            "-9223372036854775808 - 1",
            "-9223372036854775808 / -1",
            "-9223372036854775808 % -1",
            "abs(-9223372036854775808)",
            "2 ^ 63",
            "2 ^ 4294967296",
            "79228162514264337593543950335.0 / 0.1",
            "10 / 0.0000000000000000000000000001",
            "10.0 ^ 100",
        ] {
            let statements = lexer::parse(&format!(
                "{DEPOSIT}
                CREATE JOURNAL 2024-01-02, {expression}, 'Overflow' DEBIT @bank, CREDIT @equity;"
            ))
            .unwrap();
            let err = exec.execute_script(ctx, &statements).expect_err(expression);
            assert!(err.to_string().contains("overflow"), "{expression}: {err}");
            let check = run_batch(exec, ctx, CHECK_BANK);
            assert_money(&check[0].variables["bank"], "0", expression);
        }
        for (base, exp, expected) in [
            (0, 4294967296_i64, 0),
            (1, 4294967296, 1),
            (-1, 4294967296, 1),
            (-1, 4294967297, -1),
        ] {
            let rows = run_batch(exec, ctx, &format!("GET ({base}) ^ {exp} AS result"));
            assert_eq!(rows[0].variables["result"], DataValue::Int(expected));
        }
        for expr in ["1 / 0", "1 % 0.0", "1.0 / 0", "1.0 % 0.0", "0 ^ -1"] {
            let stmt = lexer::parse(&format!("GET {expr} AS result")).unwrap();
            assert!(
                matches!(
                    exec.execute_script(ctx, &stmt),
                    Err(dblentry::evaluator::EvaluationError::DivideByZero)
                ),
                "{expr}"
            );
        }
        for places in ["-1", "4294967296"] {
            let stmt = lexer::parse(&format!("GET round(1.25, {places}) AS result")).unwrap();
            assert!(
                matches!(
                    exec.execute_script(ctx, &stmt),
                    Err(dblentry::evaluator::EvaluationError::InvalidArgument(_))
                ),
                "{places}"
            );
        }
        let rows = run_batch(exec, ctx, &format!("
            GET 9223372036854775806 + 1 AS high, -9223372036854775807 - 1 AS low, 7 / 2 AS quotient;
            CREATE JOURNAL 2024-01-01, 4000000000.0 * 3000000000, 'Exact' DEBIT @bank, CREDIT @equity;
            {CHECK_BANK}"));
        assert_eq!(rows[0].variables["high"], DataValue::Int(i64::MAX));
        assert_eq!(rows[0].variables["low"], DataValue::Int(i64::MIN));
        assert_eq!(rows[0].variables["quotient"], DataValue::Int(3));
        assert_money(
            &rows.last().unwrap().variables["bank"],
            "12000000000000000000",
            "exact decimal",
        );
    }
);

backend_test!(
    strict_posting_conditions,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        for condition in [
            "balance(@bank,2024-01-01)",
            "NULL",
            "$eligible",
            "NOT 1",
            "TRUE AND 1",
            "FALSE AND 1",
            "TRUE OR 'yes'",
            "FALSE OR 'yes'",
            "(balance(@bank,2024-01-01) * '2') IS NULL",
            "(TRUE - 2) IS NULL",
            "(1.0 + TRUE) IS NULL",
        ] {
            let sql = format!(
                "{DEPOSIT} CREATE JOURNAL 2024-01-02,
                CASE WHEN {condition} THEN 10 ELSE 999 END, 'test' DEBIT @bank, CREDIT @equity;"
            );
            let err = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .expect_err(condition);
            assert!(
                matches!(
                    err,
                    dblentry::evaluator::EvaluationError::InvalidType
                        | dblentry::evaluator::EvaluationError::UnknownIdentifier(_)
                ),
                "{condition}: {err}"
            );
            assert_money(
                &run_batch(exec, ctx, CHECK_BANK)[0].variables["bank"],
                "0",
                condition,
            );
        }
        ctx.variables
            .insert("eligible".into(), DataValue::Bool(true));
        let rows = run_batch(
            exec,
            ctx,
            "GET CASE WHEN $eligible AND NULL IS NULL THEN 10 ELSE 0 END AS val,
            CASE WHEN FALSE THEN 1 END IS NULL AS absent;",
        );
        assert_eq!(rows[0].variables["val"], DataValue::Int(10));
        assert_eq!(rows[0].variables["absent"], DataValue::Bool(true));
    }
);

backend_test!(
    exact_fractional_powers,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        for expr in [
            "(-4.0) ^ 0.5",
            "2.0 ^ 0.5",
            "2 ^ 0.0000000000000000000000000001",
            "4.0 ^ 100.5",
            "9.0 ^ -0.5",
        ] {
            let sql = format!(
                "{DEPOSIT} CREATE JOURNAL 2024-01-02, {expr}, 'power' DEBIT @bank, CREDIT @equity;"
            );
            exec.execute_script(ctx, &lexer::parse(&sql).unwrap())
                .expect_err(expr);
            assert_money(
                &run_batch(exec, ctx, CHECK_BANK)[0].variables["bank"],
                "0",
                expr,
            );
        }
        run_batch(exec,ctx,"CREATE JOURNAL 2024-01-01, 100000000.0 * (4.0 ^ 0.5), 'root' DEBIT @bank, CREDIT @equity;");
        assert_money(
            &run_batch(exec, ctx, CHECK_BANK)[0].variables["bank"],
            "200000000",
            "scaled square root",
        );
        for (expr, want) in [
            ("0.04 ^ 0.5", "0.2"),
            ("4 ^ -0.5", "0.5"),
            ("16 ^ 0.75", "8"),
            ("(-32) ^ 0.2", "-2"),
            ("(-32) ^ 0.4", "4"),
            ("0 ^ 0.5", "0"),
            ("(-4.0) ^ 2.0", "16"),
        ] {
            let rows = run_batch(exec, ctx, &format!("GET {expr} AS amount;"));
            assert_money(&rows[0].variables["amount"], want, expr);
        }
    }
);

backend_test!(
    get_projection_names,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        use dblentry::api::v1::mappers::map_execution_results;
        run_batch(
            exec,
            ctx,
            &format!("{OPEN_BOOKS} {DEPOSIT} CREATE ACCOUNT @empty ASSET;"),
        );
        let rows = run_batch(
            exec,
            ctx,
            "GET balance(@bank,2024-01-01), balance(@empty,2024-01-01);
             GET 15 AS a, 35 AS b;
             GET 1, 2 AS expression, 3 AS expression_2;
             GET 45 AS a;",
        );
        let raw = serde_json::to_value(map_execution_results(&rows)).unwrap();
        let entries = raw["results"].as_array().unwrap();
        assert_eq!(entries.len(), 8);
        assert_eq!(entries[0]["name"], "expression");
        assert_eq!(entries[1]["name"], "expression_2");
        assert_money(&rows[0].variables["expression"], "100", "first balance");
        assert_money(&rows[0].variables["expression_2"], "0", "second balance");
        assert_eq!(rows[1].variables["a"], DataValue::Int(15));
        assert_eq!(rows[1].variables["b"], DataValue::Int(35));
        assert_eq!(rows[2].variables["expression_3"], DataValue::Int(1));
        assert_eq!(rows[2].variables["expression"], DataValue::Int(2));
        assert_eq!(rows[2].variables["expression_2"], DataValue::Int(3));
        let bad = lexer::parse(&format!("{DEPOSIT} GET 15 AS a, 35 AS a;")).unwrap();
        let err = exec.execute_script(ctx, &bad).unwrap_err();
        assert!(err.to_string().contains("duplicate GET"), "{err}");
        assert_money(
            &run_batch(exec, ctx, CHECK_BANK)[0].variables["bank"],
            "100",
            "rollback",
        );
    }
);

backend_test!(
    calendar_tokens_are_not_subtraction,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        for invalid in [
            "2025-02-29",
            "2024-00-01",
            "2024-13-01",
            "2024-04-31",
            "2024-01-00",
        ] {
            for script in [
                format!("GET {invalid} AS bad;"),
                format!("GET balance(@bank,{invalid});"),
                format!("{DEPOSIT} CREATE JOURNAL 2024-01-01, {invalid}, 'bad' DEBIT @bank, CREDIT @equity;"),
            ] {
                assert!(lexer::parse(&script).is_err(), "{script}");
            }
        }
        let rows = run_batch(
            exec,
            ctx,
            "GET 2024-02-29 AS leap, 2025 - 02 - 29 AS diff, balance(@bank,2024-12-31) AS bank;",
        );
        assert_eq!(
            rows[0].variables["leap"],
            DataValue::Date(
                time::Date::from_calendar_date(2024, time::Month::February, 29).unwrap()
            )
        );
        assert_eq!(rows[0].variables["diff"], DataValue::Int(1994));
        assert_money(&rows[0].variables["bank"], "0", "no invalid posting");
    }
);

backend_test!(
    percentage_boolean_boundaries,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        for id in ["order", "or", "and", "as"] {
            ctx.variables.insert(id.into(), DataValue::Int(5));
        }
        for keyword in ["end", "then", "else", "when"] {
            ctx.variables.insert(keyword.into(), DataValue::Bool(true));
            let rows = run_batch(
                exec,
                ctx,
                &format!(
                    "GET 30% > 10% AND {keyword} AS flag,
                 CASE WHEN 30% > 10% AND {keyword} THEN 1 ELSE 0 END AS branch;"
                ),
            );
            assert_eq!(
                rows[0].variables["flag"],
                DataValue::Bool(true),
                "{keyword}"
            );
            assert_eq!(rows[0].variables["branch"], DataValue::Int(1), "{keyword}");
        }
        let branches = run_batch(
            exec,
            ctx,
            "GET CASE(1)WHEN 1 THEN 2 END AS compact,
                 CASE WHEN 30% > 10% AND then AND 0 < 17% or THEN -1 ELSE 0 END AS combined,
                 CASE WHEN 30% > 10% AND then AND 0 < 17% and THEN (1) ELSE 0 END AS parens;",
        );
        assert_eq!(branches[0].variables["compact"], DataValue::Int(2));
        assert_eq!(branches[0].variables["combined"], DataValue::Int(-1));
        assert_eq!(branches[0].variables["parens"], DataValue::Int(1));
        ctx.variables.insert(
            "end".into(),
            DataValue::Map([("enabled".into(), DataValue::Bool(true))].into()),
        );
        ctx.variables.insert("then".into(), DataValue::Int(5));
        let rows = run_batch(
            exec,
            ctx,
            "GET 30% > 10% AND 10% < 20% AS both,
                 30% < 10% or 10% < 20% AS either,
                 30% > 10% and (10% > 20%) AS neither,
                 30% < 10% OR 10% > 20% AS none,
                 17%5 AS rem, 17% order AS variable,
                 17% or > 0 AS positive, 17% and * 2 AS doubled,
                 17% or AS named, 17%and AS compact,
                 30% > 10% AND as > 0 AS keyword,
                 30% > 10% AND end.enabled AS property,
                 30% > 10% AND then IS NULL AS missing,
                 30% > 10% AND then IN [5] AS found,
                 30% > 10% AND then + 1 = 6 AS arithmetic,
                 17% or IN [2] AS member,
                 17% or -2 AS diff, 17% and -2 AS other,
                 0 < 17% or AS compared, 0 = 17% and -2 AS subtracted,
                 CASE WHEN 0 < 17% or THEN 1 ELSE 0 END AS matched,
                 CASE WHEN 0 < 17% or THEN -1 ELSE 0 END AS minus,
                 CASE WHEN 0 < 17% and THEN (1) ELSE 0 END AS parens,
                 CASE WHEN TRUE THEN 0 < 17% or END AS last,
                 CASE WHEN TRUE THEN 0 < 17% or ELSE (FALSE) END AS middle,
                 CASE 17% or WHEN 1 THEN 0 WHEN 2 THEN
                     CASE WHEN 0 < 17% and THEN -1 ELSE 1 END ELSE 2 END AS nested,
                 CASE WHEN TRUE THEN 17% or END AS branch,
                 CASE WHEN FALSE THEN 0 ELSE 17% and END AS alternate,
                 30% > 10% AND -2 < 0 AS negative,
                 30% < 10% OR -2% <= -1% AS negative_pct;",
        );
        let vars = &rows[0].variables;
        for (name, want) in [
            ("both", true),
            ("either", true),
            ("neither", false),
            ("none", false),
            ("property", true),
            ("missing", false),
            ("found", true),
            ("arithmetic", true),
        ] {
            assert_eq!(vars[name], DataValue::Bool(want), "{name}");
        }
        assert_eq!(vars["rem"], DataValue::Int(2));
        for id in ["variable", "named", "compact"] {
            assert_eq!(vars[id], DataValue::Int(2), "{id}");
        }
        assert_eq!(vars["doubled"], DataValue::Int(4));
        assert_eq!(vars["compared"], DataValue::Bool(true));
        assert_eq!(vars["subtracted"], DataValue::Bool(true));
        assert_eq!(vars["matched"], DataValue::Int(1));
        assert_eq!(vars["minus"], DataValue::Int(-1));
        assert_eq!(vars["parens"], DataValue::Int(1));
        assert_eq!(vars["last"], DataValue::Bool(true));
        assert_eq!(vars["middle"], DataValue::Bool(true));
        assert_eq!(vars["nested"], DataValue::Int(-1));
        for id in ["diff", "other"] {
            assert_eq!(vars[id], DataValue::Int(0), "{id}");
        }
        for id in ["branch", "alternate"] {
            assert_eq!(vars[id], DataValue::Int(2), "{id}");
        }
        for id in ["positive", "keyword", "member", "negative", "negative_pct"] {
            assert_eq!(vars[id], DataValue::Bool(true), "{id}");
        }
    }
);
