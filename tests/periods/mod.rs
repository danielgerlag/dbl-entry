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

backend_test!(
    period_report_never_sums_unrelated_history,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        // The opening balance cannot fit Decimal. Only the in-period postings matter.
        let r = run_batch(exec, ctx, &format!("{BOOK}
            CREATE JOURNAL 2023-12-01, 7000000000000000000000000000.0, 'before' DEBIT @cash, CREDIT @income;
            CREATE JOURNAL 2023-12-02, 7.11, 'before' DEBIT @cash, CREDIT @income;
            CREATE JOURNAL 2024-01-01, 0.01, 'today' DEBIT @cash, CREDIT @income;
            GET income_statement(2024-01-01,2024-01-01) AS pnl;"));
        let DataValue::TrialBalance(items) = &r.last().unwrap().variables["pnl"] else {
            panic!()
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].account_id.as_ref(), "income");
        assert_eq!(items[1].account_id.as_ref(), "NET_INCOME");
        assert!(items.iter().all(|row| row.balance == Decimal::new(1, 2)));
    }
);

backend_test!(
    grouped_trial_balance_and_journal_sides,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let r = run_batch(exec, ctx, &format!("{BOOK}
            CREATE ACCOUNT @loan LIABILITY; CREATE ACCOUNT @capital EQUITY; CREATE ACCOUNT @unused ASSET;
            CREATE JOURNAL 2024-01-01, 9007199254740993.01, 'capital' DEBIT @cash, CREDIT @capital;
            CREATE JOURNAL 2024-01-01, 3, 'loan' DEBIT @cash, CREDIT @loan;
            CREATE JOURNAL 2024-01-01, 0.02, 'sale' DEBIT @cash, CREDIT @income;
            CREATE JOURNAL 2024-01-01, 1, 'cost' CREDIT @cash, DEBIT @expense;
            CREATE JOURNAL 2024-01-02, 7, 'future' DEBIT @unused, CREDIT @cash;
            CREATE ENTITY 'other'; USE ENTITY 'other'; {BOOK}
            CREATE JOURNAL 2024-01-01, 42, 'other' DEBIT @cash, CREDIT @income;
            USE ENTITY 'default'; GET trial_balance(2024-01-01) AS tb;"));
        let DataValue::TrialBalance(items) = &r.last().unwrap().variables["tb"] else {
            panic!()
        };
        let expected = [
            ("capital", "9007199254740993.01"),
            ("cash", "9007199254740995.03"),
            ("expense", "1"),
            ("income", "0.02"),
            ("loan", "3"),
            ("unused", "0"),
        ];
        assert_eq!(items.len(), expected.len());
        for (row, (id, amount)) in items.iter().zip(expected) {
            assert_eq!(row.account_id.as_ref(), id);
            assert_money(&DataValue::Money(row.balance), amount, id);
        }
    }
);

backend_test!(
    purchase_quantities_are_positive,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec,ctx,"CREATE RATE Quote; CREATE ACCOUNT @fund ASSET UNITS 'Quote'; CREATE ACCOUNT @cash ASSET;");
        for units in ["-1", "0"] {
            let script = lexer::parse(&format!("CREATE JOURNAL 2024-01-01, {units}, 'invalid' DEBIT @fund {units} UNITS AT 1, CREDIT @cash;")).unwrap();
            assert!(exec
                .execute_script(ctx, &script)
                .unwrap_err()
                .to_string()
                .contains("units must be positive"));
        }
        let r = run_batch(
            exec,
            ctx,
            "GET units(@fund,2024-01-01) AS held, balance(@cash,2024-01-01) AS cash;",
        );
        for key in ["held", "cash"] {
            assert_money(&r[0].variables[key], "0", key);
        }
    }
);

backend_test!(
    accrual_conventions_include_both_days_and_round_once,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{BOOK} CREATE RATE R;
            CREATE JOURNAL 2024-02-28, 100, 'start' FOR Client='A' DEBIT @cash, CREDIT @income;"
            ),
        );
        for (mode, rate, expected) in [
            ("", "0.1", "20"),
            ("COMPOUND DAILY", "36.5", "21"),
            ("COMPOUND CONTINUOUS", "0.1", "21"),
            ("", "0.000025", "0"),
        ] {
            let r = run_batch(
                exec,
                ctx,
                &format!(
                    "SET RATE R {rate} 2024-02-28;
                BEGIN; ACCRUE @cash FROM 2024-02-28 TO 2024-02-29 WITH RATE R {mode} BY Client
                INTO JOURNAL 2024-03-01, 'interest' DEBIT @expense, CREDIT @income;
                GET balance(@expense,2024-03-01) AS interest; ROLLBACK;"
                ),
            );
            assert_money(&r[3].variables["interest"], expected, mode);
        }
    }
);

backend_test!(
    income_summary_is_distinct_from_a_real_net_income_account,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let rows = run_batch(
            exec,
            ctx,
            "CREATE ACCOUNT @bank ASSET;
            CREATE ACCOUNT @NET_INCOME INCOME; CREATE ACCOUNT @fee EXPENSE;
            CREATE JOURNAL 2024-01-01, 100, 'sales' DEBIT @bank, CREDIT @NET_INCOME;
            CREATE JOURNAL 2024-01-01, 25, 'expense' CREDIT @bank, DEBIT @fee;
            GET income_statement(2024-01-01, 2024-12-31) AS report;",
        );
        let DataValue::TrialBalance(items) = &rows.last().unwrap().variables["report"] else {
            panic!()
        };
        assert_eq!(items.len(), 3);
        assert_eq!(items.iter().filter(|i| i.is_net_income).count(), 1);
        let net = items.iter().find(|i| i.is_net_income).unwrap();
        assert_eq!(net.balance, rust_decimal::Decimal::from(75));
        let sales = items
            .iter()
            .find(|i| !i.is_net_income && i.account_id.as_ref() == "NET_INCOME")
            .unwrap();
        assert_eq!(sales.balance, rust_decimal::Decimal::from(100));
    }
);

backend_test!(
    generated_journals_must_match_the_calculated_amount,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN_BOOKS} CREATE ACCOUNT @gain INCOME;
            CREATE RATE Daily; SET RATE Daily 0.1 2024-01-01;
            CREATE JOURNAL 2024-01-01, 100, 'base' FOR Client='A' DEBIT @bank, CREDIT @equity;"
            ),
        );
        let accrue = "ACCRUE @bank FROM 2024-01-01 TO 2024-01-02 WITH RATE Daily BY Client
            INTO JOURNAL 2024-02-01, 'interest'";
        let distribute =
            "DISTRIBUTE 100 FROM 2024-01-01 TO 2024-02-29 PERIOD MONTHLY DESCRIPTION 'allocation'";
        for generated in [accrue, distribute] {
            let sql = format!("{DEPOSIT} {generated} DEBIT @bank 300, CREDIT @gain 300;");
            let error = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .unwrap_err();
            assert!(error.to_string().contains("calculated amount"), "{error}");
            let rows = run_batch(exec, ctx, CHECK_BANK);
            assert_money(
                &rows[0].variables["bank"],
                "100",
                "invalid override rolls back batch",
            );
        }
        let rows = run_batch(
            exec,
            ctx,
            &format!(
                "
            {accrue} DEBIT @bank, CREDIT @gain 15, CREDIT @equity 5;
            {distribute} DEBIT @bank 50, CREDIT @gain 25, CREDIT @equity 25;
            GET balance(@bank,2024-12-31) AS bank, balance(@gain,2024-12-31) AS gain;"
            ),
        );
        let result = &rows.last().unwrap().variables;
        assert_money(
            &result["bank"],
            "220",
            "20 interest plus two 50 installments",
        );
        assert_money(&result["gain"], "65", "explicit split legs");
    }
);

backend_test!(
    reject_extra_or_malformed_report_filters,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        use dblentry::evaluator::EvaluationError;
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN_BOOKS} CREATE RATE Price; SET RATE Price 10 2024-01-01;
            CREATE ACCOUNT @fund ASSET UNITS 'Price';
            CREATE JOURNAL 2024-01-01, 10, 'buy' FOR Client='A', Project='X'
                DEBIT @fund 1 UNITS AT 10, CREDIT @bank;"
            ),
        );
        for prefix in [
            "balance(@bank,2024-12-31",
            "statement(@bank,2024-01-01,2024-12-31",
            "units(@fund,2024-12-31",
            "lots(@fund,2024-12-31",
            "market_value(@fund,2024-12-31",
            "cost_basis(@fund,2024-12-31",
            "unrealized_gain(@fund,2024-12-31",
        ] {
            for filter in ["'A'", "Client='A',Project='X'"] {
                let sql = format!("{DEPOSIT} GET {prefix},{filter}) AS report;");
                let error = exec
                    .execute_script(ctx, &lexer::parse(&sql).unwrap())
                    .unwrap_err();
                assert!(
                    matches!(
                        error,
                        EvaluationError::InvalidArgument(_)
                            | EvaluationError::InvalidArgumentCount(_)
                    ),
                    "{sql}: {error}"
                );
            }
            run_batch(exec, ctx, &format!("GET {prefix},Client='A') AS report;"));
        }
        for query in [
            "trial_balance(2024-01-01,Client='A')",
            "income_statement(2024-01-01,2024-01-02,Client='A')",
            "account_count(Client='A')",
        ] {
            let sql = format!("GET {query} AS result;");
            assert!(matches!(
                exec.execute_script(ctx, &lexer::parse(&sql).unwrap()),
                Err(EvaluationError::InvalidArgumentCount(_))
            ));
        }
        let rows = run_batch(exec, ctx, CHECK_BANK);
        assert_money(
            &rows[0].variables["bank"],
            "-10",
            "failed filters roll back batch",
        );
    }
);

backend_test!(
    missing_accounts_do_not_look_like_empty_accounts,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{OPEN_BOOKS} CREATE RATE Price; SET RATE Price 10 2024-01-01;
            CREATE ACCOUNT @fund ASSET UNITS 'Price';"
            ),
        );
        for name in [
            "units",
            "lots",
            "market_value",
            "cost_basis",
            "unrealized_gain",
        ] {
            for account in ["missing", "bank"] {
                let sql = format!("GET {name}(@{account},2024-01-01) AS result;");
                let err = exec
                    .execute_script(ctx, &lexer::parse(&sql).unwrap())
                    .expect_err(&sql);
                if account == "missing" {
                    assert!(
                        matches!(
                            err,
                            dblentry::evaluator::EvaluationError::StorageError(
                                dblentry_core::StorageError::AccountNotFound(_)
                            )
                        ),
                        "{err}"
                    );
                } else {
                    assert!(err.to_string().contains("not a unit account"), "{err}");
                }
            }
            let rows = run_batch(
                exec,
                ctx,
                &format!("GET {name}(@fund,2024-01-01) AS result;"),
            );
            let value = &rows[0].variables["result"];
            if name == "lots" {
                assert_eq!(*value, DataValue::Lots(vec![]));
            } else {
                assert_money(value, "0", name);
            }
        }
        let accrue = "ACCRUE @missing FROM 2024-01-01 TO 2024-01-02 WITH RATE Price BY Client
            INTO JOURNAL 2024-02-01, 'interest' DEBIT @bank, CREDIT @equity;";
        let stmts = lexer::parse(&format!("{DEPOSIT} {accrue}")).unwrap();
        assert!(matches!(
            exec.execute_script(ctx, &stmts),
            Err(dblentry::evaluator::EvaluationError::StorageError(
                dblentry_core::StorageError::AccountNotFound(_)
            ))
        ));
        let rows = run_batch(
            exec,
            ctx,
            &format!("{} {CHECK_BANK}", accrue.replace("@missing", "@bank")),
        );
        assert_eq!(rows[0].journals_created, 0);
        assert_money(
            &rows.last().unwrap().variables["bank"],
            "0",
            "missing accrual rollback",
        );
    }
);

backend_test!(
    reversed_statement_and_final_calendar_period,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, BOOK);
        let invalid = lexer::parse(
            "CREATE JOURNAL 2024-01-01, 1, 'rollback' DEBIT @cash, CREDIT @income;
            GET statement(@cash,2024-01-02,2024-01-01) AS bad;",
        )
        .unwrap();
        let err = exec.execute_script(ctx, &invalid).unwrap_err();
        assert!(
            err.to_string().contains("statement end precedes start"),
            "{err}"
        );
        for frequency in ["MONTHLY", "QUARTERLY", "YEARLY"] {
            let rows = run_batch(
                exec,
                ctx,
                &format!(
                    "DISTRIBUTE 40 FROM 9999-12-01 TO 9999-12-31 PERIOD {frequency}
                DESCRIPTION 'last' DEBIT @cash, CREDIT @income;"
                ),
            );
            assert_eq!(rows[0].journals_created, 1);
        }
        let r = run_batch(
            exec,
            ctx,
            "GET balance(@cash,9999-12-30) AS before,
            balance(@cash,9999-12-31) AS after,
            statement(@cash,9999-12-31,9999-12-31) AS final_day;",
        );
        let vars = &r[0].variables;
        assert_money(&vars["before"], "0", "rollback and date");
        assert_money(&vars["after"], "120", "final day");
        assert!(matches!(&vars["final_day"],DataValue::Statement(items) if items.len()==3));
    }
);

backend_test!(
    percentage_splits_preserve_binary_modulo,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{BOOK} CREATE ACCOUNT @other INCOME;"));
        for (first, second, day, a, b) in [
            ("70%", "30%", 1, "700", "300"),
            ("12.5%", "87.5%", 2, "825", "1175"),
        ] {
            let rows = run_batch(
                exec,
                ctx,
                &format!(
                    "CREATE JOURNAL 2024-03-0{day}, 1000, 'split'
                DEBIT @cash, CREDIT @income {first}, CREDIT @other {second};
                GET balance(@income,2024-03-0{day}) AS a, balance(@other,2024-03-0{day}) AS b;"
                ),
            );
            let vars = &rows.last().unwrap().variables;
            assert_money(&vars["a"], a, "income");
            assert_money(&vars["b"], b, "other");
        }
        let rows = run_batch(
            exec,
            ctx,
            "CREATE RATE Tax; SET RATE Tax 7.5% 2024-01-01;
            GET 17%5 AS compact, 17 % 5 AS spaced, 17%(2+3) AS nested, 17.5%5 AS decimal_mod,
            fx_rate('Tax',2024-01-01) AS tax, 25% AS fraction;",
        );
        let vars = &rows.last().unwrap().variables;
        for name in ["compact", "spaced", "nested"] {
            assert_eq!(vars[name], DataValue::Int(2));
        }
        assert_money(&vars["decimal_mod"], "2.5", "decimal modulo");
        assert_money(&vars["tax"], "0.075", "rate");
        assert_eq!(vars["fraction"], DataValue::Percentage(Decimal::new(25, 2)));
        let invalid = lexer::parse("GET 0.0000000000000000000000000001% AS tiny;").unwrap();
        assert!(exec.execute_script(ctx, &invalid).is_err());
    }
);

backend_test!(
    percentage_boundaries_and_keyword_modulo_operands,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        ctx.variables.insert("end".into(), DataValue::Int(5));
        ctx.variables.insert("as".into(), DataValue::Int(5));
        let rows = run_batch(
            exec,
            ctx,
            &format!(
                "{BOOK}
            CREATE JOURNAL 2024-01-01, 8, 'tagged' FOR Share=25% DEBIT @cash, CREDIT @income;
            GET 25% = 25% AS same, 25% IN [25%] AS found, 20% < 25% AS smaller,
                balance(@cash,2024-01-01,Share=25%) AS tagged,
                CASE WHEN TRUE THEN 15% ELSE 0% END AS chosen,
                17%end AS compact, 17 % end AS spaced, 17% end AS right_space, 17%as AS alias_mod;"
            ),
        );
        let vars = &rows.last().unwrap().variables;
        for key in ["same", "found", "smaller"] {
            assert_eq!(vars[key], DataValue::Bool(true), "{key}");
        }
        assert_money(&vars["tagged"], "8", "percentage dimension");
        assert_eq!(vars["chosen"], DataValue::Percentage(Decimal::new(15, 2)));
        for key in ["compact", "spaced", "right_space", "alias_mod"] {
            assert_eq!(vars[key], DataValue::Int(2), "{key}");
        }
    }
);

backend_test!(
    grouped_accrual_snapshot,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let accrue = "ACCRUE @cash FROM 2024-01-01 TO 2024-01-01 WITH RATE Daily BY Client
            INTO JOURNAL 2024-02-01, 'interest' DEBIT @cash,
            CREDIT @income CASE WHEN balance(@income,2024-02-01) = 0 THEN (100%) ELSE 0 END,
            CREDIT @extra CASE WHEN balance(@income,2024-02-01) = 0 THEN 0 ELSE (100%) END;";
        for (name, keys) in [
            ("forward", ["1", "1.0", "'1'"]),
            ("reverse", ["'1'", "1.0", "1"]),
        ] {
            let mut script = format!(
                "CREATE ENTITY '{name}'; USE ENTITY '{name}'; {BOOK}
                CREATE ACCOUNT @extra INCOME; CREATE ACCOUNT @capital EQUITY;
                CREATE RATE Daily; SET RATE Daily 0.1 2024-01-01;"
            );
            for key in keys {
                let amount = match key {
                    "1" => 10,
                    "1.0" => 20,
                    _ => 30,
                };
                script.push_str(&format!(
                    "CREATE JOURNAL 2024-01-01, {amount}, 'opening'
                    FOR Client={key} DEBIT @cash, CREDIT @capital;"
                ));
            }
            run_batch(exec, ctx, &script);
            let failed = accrue.replace("THEN (100%)", "THEN 1");
            assert!(exec
                .execute_script(ctx, &lexer::parse(&failed).unwrap())
                .is_err());
            assert_eq!(run_batch(exec, ctx, accrue)[0].journals_created, 3);
            let rows = run_batch(
                exec,
                ctx,
                "GET balance(@income,2024-02-01) AS total,
                balance(@extra,2024-02-01) AS other,
                balance(@income,2024-02-01,Client=1) AS num,
                balance(@income,2024-02-01,Client=1.0) AS money,
                balance(@income,2024-02-01,Client='1') AS text,
                statement(@income,2024-02-01,2024-02-01) AS entries;",
            );
            let vars = &rows[0].variables;
            for (key, amount) in [
                ("total", "6"),
                ("other", "0"),
                ("num", "1"),
                ("money", "2"),
                ("text", "3"),
            ] {
                assert_money(&vars[key], amount, key);
            }
            let DataValue::Statement(entries) = &vars["entries"] else {
                panic!("expected statement")
            };
            assert_eq!(
                entries.iter().map(|row| row.amount).collect::<Vec<_>>(),
                vec![Decimal::ONE, Decimal::from(2), Decimal::from(3)]
            );
            // A later statement sees the completed first accrual.
            run_batch(exec, ctx, accrue);
            let rows = run_batch(exec, ctx, "GET balance(@extra,2024-02-01) AS other;");
            assert_money(&rows[0].variables["other"], "6", "next statement");
        }
    }
);

backend_test!(
    accrual_subcent_boundaries,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(
            exec,
            ctx,
            &format!(
                "{BOOK} CREATE RATE R;
            CREATE JOURNAL 2024-01-01, 0.05, 'base' FOR Client='A' DEBIT @cash, CREDIT @income;"
            ),
        );
        for (mode, rates) in [
            (
                "",
                [
                    "0.0999999999999999999999999999",
                    "0.1",
                    "0.1000000000000000000000000001",
                ],
            ),
            (
                "COMPOUND CONTINUOUS",
                [
                    "0.0999999999999999999999999999",
                    "0.1",
                    "0.1000000000000000000000000001",
                ],
            ),
            (
                "COMPOUND DAILY",
                [
                    "36.499999999999999999999999999",
                    "36.5",
                    "36.500000000000000000000000001",
                ],
            ),
        ] {
            for (rate, want) in rates.into_iter().zip(["0", "0", "0.01"]) {
                let rows = run_batch(
                    exec,
                    ctx,
                    &format!(
                        "BEGIN; SET RATE R {rate} 2024-01-01;
                     ACCRUE @cash FROM 2024-01-01 TO 2024-01-01 WITH RATE R {mode} BY Client
                     INTO JOURNAL 2024-02-01, 'interest' DEBIT @expense, CREDIT @income;
                     GET balance(@expense,2024-02-01) AS earned; ROLLBACK;"
                    ),
                );
                assert_money(
                    &rows[3].variables["earned"],
                    want,
                    &format!("{mode} {rate}"),
                );
            }
        }
        // The second rate is just above 1/21. Reinvesting 0.0025 takes the
        // two-day accrual just above 0.005, even though both days alone round to zero.
        let rows = run_batch(
            exec,
            ctx,
            "SET RATE R 0.05 2024-01-01;
             SET RATE R 0.0476190476190476190476190477 2024-01-02;
             ACCRUE @cash FROM 2024-01-01 TO 2024-01-02 WITH RATE R COMPOUND CONTINUOUS BY Client
             INTO JOURNAL 2024-02-01, 'interest' DEBIT @expense, CREDIT @income;
             GET balance(@expense,2024-02-01) AS earned;",
        );
        assert_money(
            &rows[3].variables["earned"],
            "0.01",
            "compound before rounding",
        );
    }
);

backend_test!(
    accrual_overflow_rolls_back,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{BOOK} CREATE RATE R;"));
        for end in ["2024-01-02", "2024-01-05"] {
            let sql = format!(
                "SET RATE R 10000000000000000000000000000.0 2024-01-01;
                 CREATE JOURNAL 2024-01-01, 1, 'base' FOR Client='A' DEBIT @cash, CREDIT @income;
                 ACCRUE @cash FROM 2024-01-01 TO {end} WITH RATE R COMPOUND CONTINUOUS BY Client
                 INTO JOURNAL 2024-02-01, 'interest' DEBIT @expense, CREDIT @income;"
            );
            let err = exec
                .execute_script(ctx, &lexer::parse(&sql).unwrap())
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    dblentry::evaluator::EvaluationError::StorageError(
                        dblentry::storage::StorageError::AmountPrecision
                    )
                ),
                "{err}"
            );
            let rows = run_batch(exec, ctx, "GET balance(@cash,2024-02-01) AS cash;");
            assert_money(&rows[0].variables["cash"], "0", "accrual rollback");
        }
    }
);
