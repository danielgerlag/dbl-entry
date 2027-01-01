use super::*;
use dblentry_core::{CreateJournalCommand, LedgerEntryCommand, StorageBackend};
use rust_decimal::Decimal;

backend_test!(
    standalone_postings_roll_back,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, OPEN_BOOKS);
        let partial_distribution = "DISTRIBUTE 1 FROM 2024-01-01 TO 2024-03-31
            PERIOD MONTHLY DESCRIPTION 'bad' DEBIT @bank, CREDIT @equity 0.33;";
        // Two valid 0.33 journals precede an unbalanced 0.34 journal.
        for sql in [BAD_DEPOSIT, partial_distribution] {
            let stmts = lexer::parse(sql).unwrap();
            assert!(exec.execute(ctx, &stmts[0]).is_err());
            let result = run_batch(exec, ctx, CHECK_BANK);
            assert_money(&result[0].variables["bank"], "0", sql);
        }
        execute_script(exec, ctx, "BEGIN;");
        let id = ctx.transaction_id;
        execute_script(exec, ctx, DEPOSIT);
        let fail = lexer::parse(&DEPOSIT.replace("@equity", "@missing")).unwrap();
        assert!(exec.execute(ctx, &fail[0]).is_err());
        assert_eq!(ctx.transaction_id, id);
        execute_script(exec, ctx, "COMMIT;");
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
        date: ctx.effective_date,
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
