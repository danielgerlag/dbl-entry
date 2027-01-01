use super::*;

const BOOK: &str = "CREATE RATE Price; SET RATE Price 0.1 2024-01-01;
    CREATE ACCOUNT @fund ASSET UNITS 'Price'; CREATE ACCOUNT @cash ASSET;
    CREATE ACCOUNT @income INCOME;";
const LEGACY: &str = "CREATE JOURNAL 2024-01-01, 10, 'old' FOR Client='1'
    DEBIT @fund 1 UNITS AT 10, CREDIT @cash;";

backend_test!(
    scalar_dimensions_reconcile_across_reports_and_inventory,
    |exec: &StatementExecutor, ctx: &mut ExecutionContext| {
        run_batch(exec, ctx, BOOK);
        for (key, qty) in [
            ("1", 1),
            ("'1'", 2),
            ("1.0", 3),
            ("1.00", 4),
            ("'1/child'", 5),
        ] {
            run_batch(
                exec,
                ctx,
                &format!(
                    "CREATE JOURNAL 2024-01-01, 0, 'buy' FOR Client={key}
                DEBIT @fund {qty} UNITS AT 10, CREDIT @cash {};",
                    qty * 10
                ),
            );
        }
        run_batch(
            exec,
            ctx,
            "ACCRUE @fund FROM 2024-01-01 TO 2024-01-01 WITH RATE Price BY Client
            INTO JOURNAL 2024-01-02, 'interest' DEBIT @cash, CREDIT @income;",
        );
        for (key, qty, count) in [
            ("1", 1, 1),
            ("'1'", 7, 2),
            ("1.000", 7, 2),
            ("'1/child'", 5, 1),
        ] {
            let rows = run_batch(
                exec,
                ctx,
                &format!(
                    "GET
                balance(@fund,2024-01-02,Client={key}) AS book,
                units(@fund,2024-01-02,Client={key}) AS qty,
                balance(@income,2024-01-02,Client={key}) AS interest,
                statement(@fund,2024-01-01,2024-01-02,Client={key}) AS stmt,
                lots(@fund,2024-01-02,Client={key}) AS lots;"
                ),
            );
            let vars = &rows[0].variables;
            assert_money(&vars["book"], &(qty * 10).to_string(), key);
            assert_money(&vars["qty"], &qty.to_string(), key);
            assert_money(&vars["interest"], &qty.to_string(), key);
            let DataValue::Statement(stmt) = &vars["stmt"] else {
                panic!()
            };
            assert_eq!(stmt.len(), count);
            let DataValue::Lots(lots) = &vars["lots"] else {
                panic!()
            };
            assert_eq!(lots.len(), count);
            let wire =
                serde_json::to_value(dblentry::api::v1::mappers::map_data_value(&vars["lots"]))
                    .unwrap();
            let expected_type = match key {
                "1" => "int",
                "1.000" => "money",
                _ => "string",
            };
            assert_eq!(
                wire["value"][0]["dimension_values"]["Client"]["type"],
                expected_type
            );
            let tag = lots[0].dimensions["Client"].as_ref();
            match key {
                "1" => assert_eq!(*tag, DataValue::Int(1)),
                "1.000" => assert_eq!(*tag, DataValue::Money(1.into())),
                _ => assert!(matches!(tag, DataValue::String(_))),
            }
        }
        run_batch(
            exec,
            ctx,
            "SELL 1 UNITS OF @fund AT 15 ON 2024-02-01 FOR Client=1 METHOD FIFO
            PROCEEDS @cash GAIN_LOSS @income DESCRIPTION 'sale';",
        );
        let rows=run_batch(exec,ctx,"GET units(@fund,2024-02-01,Client=1) AS number,
            units(@fund,2024-02-01,Client='1') AS text, balance(@income,2024-02-01,Client=1) AS gain;");
        assert_money(&rows[0].variables["number"], "0", "sold integer");
        assert_money(&rows[0].variables["text"], "7", "kept text");
        assert_money(&rows[0].variables["gain"], "6", "sale and interest");
    }
);

const DOWNGRADE: &str = "ALTER TABLE journal_dimensions DROP COLUMN dimension_type;
    ALTER TABLE ledger_entry_dimensions DROP COLUMN dimension_type;
    ALTER TABLE lot_dimensions DROP COLUMN dimension_type;";

fn check_after_upgrade(exec: &StatementExecutor, ctx: &mut ExecutionContext) {
    let rows = run_batch(
        exec,
        ctx,
        "GET balance(@fund,2024-01-02,Client='1') AS legacy,
        balance(@fund,2024-01-02,Client=1) AS new,
        units(@fund,2024-01-02,Client='1') AS old_units,
        units(@fund,2024-01-02,Client=1) AS new_units;",
    );
    for (key, val) in [
        ("legacy", "10"),
        ("new", "20"),
        ("old_units", "1"),
        ("new_units", "2"),
    ] {
        assert_money(&rows[0].variables[key], val, key);
    }
}

const NEW: &str = "CREATE JOURNAL 2024-01-02, 20, 'new' FOR Client=1
    DEBIT @fund 2 UNITS AT 10, CREDIT @cash;";

#[test]
fn sqlite_legacy_dimensions_stay_text_after_reopen() {
    let path = std::env::temp_dir().join(format!("dimensions-{}.db", uuid::Uuid::new_v4()));
    let db = path.to_str().unwrap();
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        run_batch(&exec, &mut ctx, &format!("{BOOK}{LEGACY}"));
    }
    rusqlite::Connection::open(db)
        .unwrap()
        .execute_batch(DOWNGRADE)
        .unwrap();
    {
        let (exec, mut ctx) = setup_sqlite_at(db);
        run_batch(&exec, &mut ctx, NEW);
        check_after_upgrade(&exec, &mut ctx);
    }
    let (exec, mut ctx) = setup_sqlite_at(db);
    check_after_upgrade(&exec, &mut ctx);
    drop(exec);
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore]
fn postgres_legacy_dimensions_stay_text_after_reopen() {
    if !postgres_available() {
        return;
    }
    {
        let (exec, mut ctx) = setup_postgres();
        run_batch(&exec, &mut ctx, &format!("{BOOK}{LEGACY}"));
    }
    let url = pg_connection_string();
    postgres::Client::connect(&url, postgres::NoTls)
        .unwrap()
        .batch_execute(DOWNGRADE)
        .unwrap();
    for first in [true, false] {
        let (exec, mut ctx) = setup_with_storage(Arc::new(
            dblentry_postgres::PostgresStorage::new(&url).unwrap(),
        ));
        if first {
            run_batch(&exec, &mut ctx, NEW);
        }
        check_after_upgrade(&exec, &mut ctx);
    }
}
