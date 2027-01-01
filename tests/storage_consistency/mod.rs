use super::*;
use dblentry_core::{StorageBackend, StorageError};

const BOOK: &str = "CREATE ACCOUNT @cash ASSET; CREATE ACCOUNT @capital EQUITY;";

backend_test!(
    units_on_an_ordinary_account_reject_the_whole_script,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, BOOK);
        for legs in [
            "DEBIT @cash 2 UNITS AT 10, CREDIT @capital",
            "DEBIT @cash, CREDIT @capital 2 UNITS AT 10",
        ] {
            let script = lexer::parse(&format!(
                "CREATE JOURNAL 2024-01-01, 10, 'rollback' DEBIT @cash, CREDIT @capital;
                 CREATE JOURNAL 2024-01-02, 20, 'bad' {legs};"
            ))
            .unwrap();
            let err = exec.execute_script(ctx, &script).unwrap_err();
            assert!(err.to_string().contains("not a unit account"), "{err}");
            let rows = run_batch(
                exec,
                ctx,
                "GET balance(@cash,2024-01-02) AS cash,
                balance(@capital,2024-01-02) AS capital;",
            );
            for name in ["cash", "capital"] {
                assert_money(&rows[0].variables[name], "0", name);
            }
        }
    }
);

backend_test!(
    exact_report_overflow_is_a_client_error,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec,ctx,&format!("{BOOK}
            CREATE JOURNAL 2024-01-01, 7000000000000000000000000000.0, 'large' DEBIT @cash, CREDIT @capital;
            CREATE JOURNAL 2024-01-02, 0.01, 'cent' DEBIT @cash, CREDIT @capital;"));
        for query in [
            "trial_balance(2024-12-31)",
            "balance(@cash,2024-01-02)",
            "statement(@cash,2024-01-03,2024-12-31)",
        ] {
            let stmt = lexer::parse(&format!("GET {query} AS result;")).unwrap();
            let err = exec.execute_script(ctx, &stmt).unwrap_err();
            assert_eq!(
                dblentry::api::evaluation_status(&err).as_u16(),
                422,
                "{query} {err}"
            );
            assert_eq!(
                dblentry::api::v1::mappers::map_evaluation_error(&err).code,
                "AMOUNT_PRECISION"
            );
        }
        let r = run_batch(
            exec,
            ctx,
            "CREATE JOURNAL 2024-01-03, 0.01, 'reverse' DEBIT @capital, CREDIT @cash;
            GET balance(@cash,2024-01-03) AS exact;",
        );
        assert_money(
            &r.last().unwrap().variables["exact"],
            "7000000000000000000000000000",
            "restored",
        );
    }
);

fn declarations(store: Arc<dyn StorageBackend>) {
    let (exec, mut ctx) = setup_with_storage(store.clone());
    for operation in [
        "SET RATE Quote 1 2024-01-01;",
        "GET fx_rate('Quote',2024-01-01) AS price;",
    ] {
        let err = exec
            .execute_script(&mut ctx, &lexer::parse(operation).unwrap())
            .unwrap_err();
        assert_eq!(
            dblentry::api::v1::mappers::map_evaluation_error(&err).code,
            "RATE_NOT_FOUND"
        );
    }
    let failed = lexer::parse("CREATE RATE Aborted; SET RATE Missing 1 2024-01-01;").unwrap();
    assert!(exec.execute_script(&mut ctx, &failed).is_err());
    assert!(store.try_list_rates("default").unwrap().is_empty());
    run_batch(&exec, &mut ctx, "CREATE RATE Quote; CREATE RATE Quote;");
    assert_eq!(
        store.try_list_rates("default").unwrap(),
        vec![Arc::<str>::from("Quote")]
    );
    assert!(matches!(
        store.get_rate("default", "Quote", ctx.effective_date),
        Err(StorageError::NoRateFound)
    ));
    run_batch(
        &exec,
        &mut ctx,
        "SET RATE Quote 1 2024-01-01; SET RATE Quote 2 2024-02-01;
        CREATE RATE Quote; CREATE ENTITY 'another';",
    );
    assert!(store.try_list_rates("another").unwrap().is_empty());
    let bad = lexer::parse("USE ENTITY 'another'; SET RATE Quote 3 2024-01-01;").unwrap();
    assert!(exec.execute_script(&mut ctx, &bad).is_err());
    verify_prices(store.as_ref());
}

fn verify_prices(store: &dyn StorageBackend) {
    let day = |month| time::Date::from_calendar_date(2024, month, 1).unwrap();
    for (month, value) in [(time::Month::January, 1), (time::Month::February, 2)] {
        assert_eq!(
            store.get_rate("default", "Quote", day(month)).unwrap(),
            rust_decimal::Decimal::from(value)
        );
    }
}

fn upgraded(store: Arc<dyn StorageBackend>) {
    verify_prices(store.as_ref());
    let (exec, mut ctx) = setup_with_storage(store);
    run_batch(
        &exec,
        &mut ctx,
        "SET RATE Quote 3 2024-03-01; CREATE RATE Empty;",
    );
}

fn reopened(store: Arc<dyn StorageBackend>) {
    verify_prices(store.as_ref());
    assert_eq!(store.try_list_rates("default").unwrap().len(), 2);
    let (exec, mut ctx) = setup_with_storage(store);
    let rows = run_batch(
        &exec,
        &mut ctx,
        "SET RATE Empty 4 2024-01-01;
        GET fx_rate('Empty',2024-03-01) AS initial, fx_rate('Quote',2024-03-01) AS saved;",
    );
    assert_money(
        &rows.last().unwrap().variables["initial"],
        "4",
        "empty declaration persisted",
    );
    assert_money(
        &rows.last().unwrap().variables["saved"],
        "3",
        "latest price",
    );
}

#[test]
fn rate_declarations_memory() {
    declarations(Arc::new(InMemoryStorage::new()));
}

#[test]
fn rate_declarations_sqlite() {
    let path = std::env::temp_dir().join(format!("rates-{}.db", uuid::Uuid::new_v4()));
    let open = || Arc::new(dblentry_sqlite::SqliteStorage::new(path.to_str().unwrap()).unwrap());
    declarations(open());
    // Simulate a legacy database with dated values only.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE rate_definitions")
        .unwrap();
    upgraded(open());
    reopened(open());
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn rate_declarations_postgres() {
    if !postgres_available() {
        return;
    }
    drop(setup_postgres());
    let url = pg_connection_string();
    let open = || Arc::new(dblentry_postgres::PostgresStorage::new(&url).unwrap());
    declarations(open());
    postgres::Client::connect(&url, postgres::NoTls)
        .unwrap()
        .batch_execute("DROP TABLE rate_definitions")
        .unwrap();
    upgraded(open());
    reopened(open());
}

// Simulate records left by a writer that continued after rolling back CREATE ENTITY.
const ORPHANS: &str = "
    INSERT INTO accounts (id,account_type,entity_id) VALUES ('bank','asset','lostaccount');
    INSERT INTO rate_definitions (id,entity_id) VALUES ('Price','lostrate');";

fn check_reserved_names(store: &dyn StorageBackend) {
    for name in ["lostaccount", "lostrate"] {
        assert!(matches!(
            store.create_entity(name),
            Err(StorageError::EntityAlreadyExists(_))
        ));
        assert!(!store.try_entity_exists(name).unwrap());
    }
    store.create_entity("clean").unwrap();
}

#[test]
fn orphan_names_sqlite() {
    let path = std::env::temp_dir().join(format!("orphan-{}.db", uuid::Uuid::new_v4()));
    let open = || dblentry_sqlite::SqliteStorage::new(path.to_str().unwrap()).unwrap();
    drop(open());
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(ORPHANS)
        .unwrap();
    check_reserved_names(&open());
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn orphan_names_postgres() {
    if !postgres_available() {
        return;
    }
    drop(setup_postgres());
    let url = pg_connection_string();
    postgres::Client::connect(&url, postgres::NoTls)
        .unwrap()
        .batch_execute(ORPHANS)
        .unwrap();
    check_reserved_names(&dblentry_postgres::PostgresStorage::new(&url).unwrap());
}
