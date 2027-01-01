use super::*;
use dblentry_core::{CreateJournalCommand, LedgerEntryCommand, StorageBackend};
use rust_decimal::Decimal;

backend_test!(
    standalone_postings_roll_back,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        let partial_distribution = "DISTRIBUTE 1 FROM 2024-01-01 TO 2024-03-31
            PERIOD MONTHLY DESCRIPTION 'bad' DEBIT @bank, CREDIT @equity 0.33;";
        // A valid 0.33 journal precedes an unbalanced 0.34 journal.
        for sql in [BAD_DEPOSIT, partial_distribution] {
            let stmts = lexer::parse(sql).unwrap();
            assert!(exec.execute(ctx, &stmts[0]).is_err());
            let result = run_batch(exec, ctx, CHECK_BANK);
            assert_money(&result[0].variables["bank"], "0", sql);
        }
        let mut tx = exec.begin_transaction(ctx).unwrap();
        tx.execute(&lexer::parse(DEPOSIT).unwrap()[0]).unwrap();
        let fail = lexer::parse(&DEPOSIT.replace("@equity", "@missing")).unwrap();
        assert!(tx.execute(&fail[0]).is_err());
        tx.commit().unwrap();
        let result = run_batch(exec, ctx, CHECK_BANK);
        assert_money(
            &result[0].variables["bank"],
            "100",
            "preserve caller's earlier work",
        );
    }
);

fn direct(storage: Arc<dyn StorageBackend>) {
    let (exec, mut ctx) = setup_with_storage(storage.clone());
    let name = uuid::Uuid::new_v4().simple().to_string();
    run_batch(
        &exec,
        &mut ctx,
        &format!("CREATE ENTITY '{name}'; USE ENTITY '{name}'; {OPEN_BOOKS}"),
    );
    let journal = CreateJournalCommand {
        date: time::Date::from_calendar_date(2024, time::Month::February, 1).unwrap(),
        description: "invalid".into(),
        amount: Decimal::ONE,
        dimensions: Default::default(),
        ledger_entries: vec![
            LedgerEntryCommand::Debit {
                account_id: "bank".into(),
                amount: Decimal::ONE,
                units: None,
            },
            LedgerEntryCommand::Credit {
                account_id: "missing".into(),
                amount: Decimal::ONE,
                units: None,
            },
        ],
    };
    assert!(storage.create_journal(&name, &journal).is_err());
    let tx = storage.begin_transaction().unwrap();
    assert!(storage.create_journal(&name, &journal).is_err());
    storage.commit_transaction(tx).unwrap();
    assert_eq!(
        storage
            .get_balance(&name, "bank", journal.date, None)
            .unwrap(),
        Decimal::ZERO
    );
    run_batch(
        &exec,
        &mut ctx,
        "CREATE RATE Price; CREATE ACCOUNT @fund ASSET UNITS 'Price';
        CREATE JOURNAL 2024-01-01, 10, 'buy' DEBIT @fund 1 UNITS AT 10, CREDIT @equity;",
    );
    let credit = LedgerEntryCommand::Credit {
        account_id: "fund".into(),
        amount: 10.into(),
        units: Some(Decimal::ONE),
    };
    let bad_credit = CreateJournalCommand {
        amount: 20.into(),
        ledger_entries: vec![
            LedgerEntryCommand::Debit {
                account_id: "bank".into(),
                amount: 20.into(),
                units: None,
            },
            credit.clone(),
            credit,
        ],
        ..journal
    };
    let original = storage.get_lots(&name, "fund", None).unwrap();
    for nested in [false, true] {
        let tx = nested.then(|| storage.begin_transaction().unwrap());
        let error = storage.create_journal(&name, &bad_credit).unwrap_err();
        assert!(error.to_string().contains("Insufficient units"), "{error}");
        if let Some(id) = tx {
            storage.commit_transaction(id).unwrap();
        }
        assert_eq!(storage.get_lots(&name, "fund", None).unwrap(), original);
        for (account, expected) in [("bank", 0), ("fund", 10)] {
            assert_eq!(
                storage
                    .get_balance(&name, account, bad_credit.date, None)
                    .unwrap(),
                Decimal::from(expected)
            );
        }
    }
}

#[test]
fn direct_journal_memory() {
    direct(Arc::new(InMemoryStorage::new()));
}
#[test]
fn direct_journal_sqlite() {
    direct(Arc::new(
        dblentry_sqlite::SqliteStorage::new(":memory:").unwrap(),
    ));
}
#[test]
#[ignore]
fn direct_journal_postgres() {
    if postgres_available() {
        direct(Arc::new(
            dblentry_postgres::PostgresStorage::new(&pg_connection_string()).unwrap(),
        ));
    }
}

#[test]
#[ignore]
fn postgres_timeout_cannot_acknowledge_an_aborted_transaction() {
    use dblentry_postgres::PostgresStorage;
    if !postgres_available() {
        return;
    }
    let url = pg_connection_string();
    let mut blocker = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let url = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("{url}{sep}options=-c%20lock_timeout%3D250ms")
    } else {
        format!("{url} options='-c lock_timeout=250ms'")
    };
    let storage = Arc::new(PostgresStorage::with_pool_size(&url, 1).unwrap());
    let (exec, mut ctx) = setup_with_storage(storage.clone());
    let name = uuid::Uuid::new_v4().simple().to_string();
    let mut lock = blocker.transaction().unwrap();
    lock.batch_execute("LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    for query in [
        format!("CREATE ENTITY '{name}'; GET account_count() AS count;"),
        "GET trial_balance(2024-01-01) AS report;".into(),
        "GET income_statement(2024-01-01,2024-01-31) AS report;".into(),
    ] {
        let statements = lexer::parse(&query).unwrap();
        let error = exec
            .execute_script(&mut ctx, &statements)
            .expect_err("database error must reach caller");
        assert!(
            matches!(
                error,
                dblentry::evaluator::EvaluationError::StorageError(
                    dblentry_core::StorageError::DatabaseError(_)
                )
            ),
            "{error}"
        );
    }
    // Even if the low-level caller ignores an SQL failure, COMMIT must fail.
    let tx = storage.begin_transaction().unwrap();
    assert!(storage
        .get_balance("default", "missing", ctx.effective_date, None)
        .is_err());
    assert!(storage.commit_transaction(tx).is_err());
    lock.rollback().unwrap();
    assert!(!storage.entity_exists(&name));
    run_batch(&exec, &mut ctx, &format!("CREATE ENTITY '{name}';"));
    assert!(storage.entity_exists(&name));
}

backend_test!(
    manual_rollback_isolates_independent_callers,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        use std::{sync::mpsc, time::Duration};

        run_batch(exec, ctx, OPEN_BOOKS);
        let mut other = ctx.clone();
        run_batch(
            exec,
            &mut other,
            &format!("CREATE ENTITY 'independent'; USE ENTITY 'independent'; {OPEN_BOOKS}"),
        );
        let mut reader = ctx.clone();
        let mut tx = exec.begin_transaction(ctx).unwrap();
        tx.execute(&lexer::parse(DEPOSIT).unwrap()[0]).unwrap();
        let check = lexer::parse(CHECK_BANK).unwrap();
        let pending = tx.execute(&check[0]).unwrap();
        assert_money(
            &pending.variables["bank"],
            "100",
            "owner can read pending deposit",
        );

        // Neither a reentrant store lock nor a thread-pinned connection
        // authorizes an independent context on this same thread.
        assert!(exec.execute(&mut reader, &check[0]).is_err());
        assert!(exec
            .execute_script(&mut other, &lexer::parse(DEPOSIT).unwrap())
            .is_err());
        assert!(exec.begin_transaction(&mut other).is_err());
        assert!(exec.try_list_entities().is_err());

        std::thread::scope(|scope| {
            let (ready, started) = mpsc::sync_channel(0);
            let (done, finished) = mpsc::channel();
            let worker = scope.spawn(move || {
                ready.send(()).unwrap();
                let observed = exec.execute(&mut reader, &check[0]).unwrap();
                run_batch(exec, &mut other, &DEPOSIT.replace("100", "50"));
                done.send(()).unwrap();
                (observed, other)
            });
            started.recv().unwrap();
            // A pooled reader can proceed with a committed snapshot. A
            // single-session store may block until rollback. Check the data
            // after joining either way, without asserting timing.
            let _ = finished.recv_timeout(Duration::from_millis(200));
            tx.rollback().unwrap();
            let (observed, mut other) = worker.join().unwrap();
            assert_money(&observed.variables["bank"], "0", "no dirty read");
            let kept = run_batch(exec, &mut other, CHECK_BANK);
            assert_money(
                &kept[0].variables["bank"],
                "50",
                "independent commit survives",
            );
        });
        let original = run_batch(exec, ctx, CHECK_BANK);
        assert_money(&original[0].variables["bank"], "0", "owner rolled back");
    }
);

backend_test!(
    manual_boundaries_and_abandoned_transactions,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        let boundaries = lexer::parse("BEGIN; COMMIT; ROLLBACK;").unwrap();
        for stmt in &boundaries {
            let err = exec.execute(ctx, stmt).unwrap_err();
            assert!(err.to_string().contains("execute_script"), "{err}");
            assert_eq!(ctx.transaction_id, None);
        }
        let deposit = lexer::parse(DEPOSIT).unwrap();
        let mut other = ctx.clone();
        {
            let mut tx = exec.begin_transaction(ctx).unwrap();
            tx.execute(&deposit[0]).unwrap();
            for stmt in &boundaries {
                assert!(tx.execute(stmt).is_err());
            }
            // Dropping without a boundary must roll back before releasing the session.
        }
        let discarded = run_batch(exec, &mut other, CHECK_BANK);
        assert_money(
            &discarded[0].variables["bank"],
            "0",
            "abandoned transaction",
        );

        let mut tx = exec.begin_transaction(ctx).unwrap();
        tx.execute(&deposit[0]).unwrap();
        tx.commit().unwrap();
        let kept = run_batch(exec, &mut other, CHECK_BANK);
        assert_money(&kept[0].variables["bank"], "100", "explicit commit");
    }
);
