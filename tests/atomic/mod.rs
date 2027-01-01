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
    let absent = format!("{name}missing");
    let rate = dblentry_core::CreateRateCommand { id: "Price".into() };
    let account = dblentry_core::AccountExpression {
        id: "bank".into(),
        account_type: dblentry_core::AccountType::Asset,
        unit_rate_id: None,
    };
    let mut unit_journal = journal.clone();
    unit_journal.ledger_entries[0] = LedgerEntryCommand::Debit {
        account_id: "fund".into(),
        amount: Decimal::ONE,
        units: Some(Decimal::ONE),
    };
    for result in [
        storage.create_account(&absent, &account),
        storage.create_rate(&absent, &rate),
        storage.create_journal(&absent, &journal),
        storage.create_journal(&absent, &unit_journal),
    ] {
        assert!(
            matches!(&result, Err(dblentry_core::StorageError::EntityNotFound(id)) if id == &absent),
            "{result:?}"
        );
    }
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
    // CREATE ENTITY now checks accounts for orphan rows. Use a rate so
    // the write succeeds and only the subsequent read hits the table lock.
    let name = format!("rate{}", uuid::Uuid::new_v4().simple());
    let has_rate = |id: &str| {
        storage
            .try_list_rates("default")
            .unwrap()
            .iter()
            .any(|rate| rate.as_ref() == id)
    };
    let mut lock = blocker.transaction().unwrap();
    lock.batch_execute("LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    for query in [
        format!("CREATE RATE {name}; GET account_count() AS count;"),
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
    // GET must isolate a real SQL failure in a savepoint. The earlier
    // creation can still be committed by the interactive caller.
    let kept = format!("rate{}", uuid::Uuid::new_v4().simple());
    let mut manual = exec.begin_transaction(&mut ctx).unwrap();
    manual
        .execute(&lexer::parse(&format!("CREATE RATE {kept}")).unwrap()[0])
        .unwrap();
    let query = lexer::parse("GET account_count() AS count").unwrap();
    assert!(manual.execute(&query[0]).is_err());
    manual.commit().unwrap();
    assert!(has_rate(&kept));

    // Even if the low-level caller ignores an SQL failure, COMMIT must fail.
    let tx = storage.begin_transaction().unwrap();
    assert!(storage
        .get_balance("default", "missing", ctx.effective_date, None)
        .is_err());
    assert!(storage.commit_transaction(tx).is_err());
    lock.rollback().unwrap();
    assert!(!has_rate(&name));
    run_batch(&exec, &mut ctx, &format!("CREATE RATE {name};"));
    assert!(has_rate(&name));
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

backend_test!(
    manual_writes_stay_in_the_initial_entity,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, &format!("{OPEN_BOOKS} CREATE ENTITY 'second';"));
        let mut other = ctx.clone();
        run_batch(
            exec,
            &mut other,
            &format!("USE ENTITY 'second'; {OPEN_BOOKS}"),
        );
        let deposit = lexer::parse(DEPOSIT).unwrap();
        let mut tx = exec.begin_transaction(ctx).unwrap();
        tx.execute(&deposit[0]).unwrap();
        tx.execute(&lexer::parse("USE ENTITY 'second'").unwrap()[0])
            .unwrap();
        let error = tx.execute(&deposit[0]).unwrap_err();
        assert!(error.to_string().contains("initial entity"), "{error}");
        tx.rollback().unwrap();
        assert_eq!(ctx.entity_id.as_ref(), "default");
        let rows = run_batch(exec, &mut other, CHECK_BANK);
        assert_money(&rows[0].variables["bank"], "0", "no second write");
        // A complete script can lock both entities before either posting.
        run_batch(
            exec,
            ctx,
            &format!("{DEPOSIT} USE ENTITY 'second'; {DEPOSIT}"),
        );
        let rows = run_batch(exec, &mut other, CHECK_BANK);
        assert_money(&rows[0].variables["bank"], "100", "multi-book script");
    }
);

#[test]
fn manual_sqlite_transaction_cannot_resume_after_automatic_rollback() {
    let path = std::env::temp_dir().join(format!("dblentry-{}.db", uuid::Uuid::new_v4()));
    let (exec, mut ctx) = setup_sqlite_at(path.to_str().unwrap());
    run_batch(&exec, &mut ctx, OPEN_BOOKS);
    // RAISE(ROLLBACK) deterministically exercises the same autocommit
    // transition as a full disk, without exhausting the filesystem.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER lose_transaction BEFORE INSERT ON accounts
         BEGIN SELECT RAISE(ROLLBACK, 'forced automatic rollback'); END;",
        )
        .unwrap();
    let deposit = lexer::parse(DEPOSIT).unwrap();
    let mut tx = exec.begin_transaction(&mut ctx).unwrap();
    tx.execute(&deposit[0]).unwrap();
    assert!(tx
        .execute(&lexer::parse("CREATE ACCOUNT @fail ASSET").unwrap()[0])
        .is_err());
    assert!(tx.execute(&deposit[0]).is_err());
    assert!(tx.commit().is_err());
    let rows = run_batch(&exec, &mut ctx, CHECK_BANK);
    assert_money(&rows[0].variables["bank"], "0", "automatic rollback");
    run_batch(&exec, &mut ctx, DEPOSIT);
    drop(exec);
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn manual_postgres_snapshot_survives_concurrent_commit() {
    if !postgres_available() {
        return;
    }
    let (exec, mut ctx) = setup_postgres();
    run_batch(&exec, &mut ctx, OPEN_BOOKS);
    let mut other = ctx.clone();
    let mut tx = exec.begin_transaction(&mut ctx).unwrap();
    let read = lexer::parse(CHECK_BANK).unwrap();
    let before = tx.execute(&read[0]).unwrap();
    assert_money(&before.variables["bank"], "0", "snapshot start");
    std::thread::scope(|scope| {
        scope
            .spawn(|| run_batch(&exec, &mut other, DEPOSIT))
            .join()
            .unwrap();
    });
    let after = tx.execute(&read[0]).unwrap();
    assert_money(&after.variables["bank"], "0", "same snapshot");
    tx.commit().unwrap();
    let latest = run_batch(&exec, &mut ctx, CHECK_BANK);
    assert_money(&latest[0].variables["bank"], "100", "new snapshot");
}

#[test]
#[ignore]
fn manual_postgres_rejects_writes_after_losing_its_session() {
    if !postgres_available() {
        return;
    }
    use dblentry_postgres::PostgresStorage;
    let url = pg_connection_string();
    let mut control = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    // Identify only this test's own dedicated connection.
    let name = format!("manual_{}", uuid::Uuid::new_v4().simple());
    let tagged = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("{url}{sep}application_name={name}")
    } else {
        format!("{url} application_name={name}")
    };
    let storage = Arc::new(PostgresStorage::with_pool_size(&tagged, 1).unwrap());
    let (exec, mut ctx) = setup_with_storage(storage.clone());
    run_batch(
        &exec,
        &mut ctx,
        &format!("CREATE ENTITY '{name}'; USE ENTITY '{name}'; {OPEN_BOOKS}"),
    );
    let mut tx = exec.begin_transaction(&mut ctx).unwrap();
    let deposit = lexer::parse(DEPOSIT).unwrap();
    tx.execute(&deposit[0]).unwrap();
    let nested = storage.begin_transaction().unwrap();
    let stopped: bool = control
        .query_one(
            "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity
         WHERE application_name = $1 AND datname = current_database() AND usename = current_user",
            &[&name],
        )
        .unwrap()
        .get(0);
    assert!(stopped);
    assert!(storage.rollback_transaction(nested).is_err());
    assert!(!storage.session_in_use_on_current_thread());
    assert!(tx.execute(&deposit[0]).is_err());
    assert!(tx.rollback().is_err());
    let rows = run_batch(&exec, &mut ctx, CHECK_BANK);
    assert_money(
        &rows[0].variables["bank"],
        "0",
        "lost session cannot commit a later write",
    );
}

backend_test!(
    rollback_discarded_entity,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        let discard = "BEGIN; CREATE ENTITY 'temp'; USE ENTITY 'temp'; ROLLBACK;";
        for next in [
            format!("{OPEN_BOOKS} {DEPOSIT}"),
            "CREATE RATE RateX;".to_string(),
            "GET account_count() AS n;".to_string(),
        ] {
            let script = lexer::parse(&format!("{discard} {next}")).unwrap();
            let err = exec.execute_script(ctx, &script).unwrap_err();
            assert_eq!(
                dblentry::api::v1::mappers::map_evaluation_error(&err).code,
                "ENTITY_NOT_FOUND"
            );
            assert_eq!(&*ctx.entity_id, "default");
            assert_eq!(
                run_batch(exec, ctx, "GET account_count() AS n;")[0].variables["n"],
                DataValue::Int(0)
            );
        }
        run_batch(exec, ctx, discard);
        assert_eq!(&*ctx.entity_id, "default");
        run_batch(
            exec,
            ctx,
            &format!("{discard} USE ENTITY 'default'; {OPEN_BOOKS}"),
        );
        let created = run_batch(
            exec,
            ctx,
            "BEGIN; CREATE ENTITY 'temp'; USE ENTITY 'temp'; COMMIT; GET account_count() AS n;",
        );
        assert_eq!(created.last().unwrap().variables["n"], DataValue::Int(0));
        assert_eq!(&*ctx.entity_id, "temp");
        // An existing selection survives a rollback, matching writer lock discovery.
        run_batch(
            exec,
            ctx,
            &format!("BEGIN; USE ENTITY 'default'; ROLLBACK; {DEPOSIT}"),
        );
        assert_money(
            &run_batch(exec, ctx, CHECK_BANK)[0].variables["bank"],
            "100",
            "existing selection",
        );
    }
);
