use super::*;
use dblentry::storage::StorageBackend;
use dblentry_postgres::PostgresStorage;
use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn rejects_zero_pool_capacity() {
    assert!(PostgresStorage::with_pool_size("", 0).is_err());
}

#[test]
#[ignore]
fn parallel_scripts_can_read_while_another_waits_on_postgres() {
    if !postgres_available() {
        return;
    }
    let (exec, mut ctx) = setup_postgres();
    run_batch(&exec, &mut ctx, OPEN_BOOKS);
    let mut db = postgres::Client::connect(&pg_connection_string(), postgres::NoTls).unwrap();
    let mut lock = db.transaction().unwrap();
    lock.batch_execute("LOCK TABLE ledger_entries IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    thread::scope(|scope| {
        let mut blocked_ctx = ctx.clone();
        let worker = &exec;
        scope.spawn(move || run_batch(worker, &mut blocked_ctx, CHECK_BANK));
        // Wait for the query to actually block, not an arbitrary scheduler delay.
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let waiting: bool = lock
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                WHERE relation = 'ledger_entries'::regclass AND NOT granted)",
                    &[],
                )
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            if Instant::now() >= deadline {
                lock.rollback().unwrap();
                panic!("balance query never waited for the lock");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            let result = run_batch(worker, &mut ctx, "GET account_count() AS count");
            tx.send(result[0].variables["count"].clone()).unwrap();
        });
        let result = rx.recv_timeout(TIMEOUT);
        lock.rollback().unwrap();
        assert_eq!(result.unwrap(), DataValue::Int(2));
    });
}

#[test]
#[ignore]
fn pinned_postgres_sessions_are_isolated_bounded_and_reused() {
    if !postgres_available() {
        return;
    }
    let db = PostgresStorage::with_pool_size(&pg_connection_string(), 2).unwrap();
    let entity = uuid::Uuid::new_v4().to_string();
    let outer = db.begin_transaction().unwrap();
    db.create_entity(&entity).unwrap();
    let inner = db.begin_transaction().unwrap();
    assert!(db.entity_exists(&entity));
    db.rollback_transaction(inner).unwrap();
    assert!(db.entity_exists(&entity));
    thread::scope(|scope| {
        let db = &db;
        let entity = &entity;
        let (ready, wait) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        scope.spawn(move || {
            let other = db.begin_transaction().unwrap();
            assert!(!db.entity_exists(entity));
            assert!(db.commit_transaction(outer).is_err());
            ready.send(()).unwrap();
            hold.recv_timeout(TIMEOUT).unwrap();
            db.commit_transaction(other).unwrap();
        });
        wait.recv_timeout(TIMEOUT).unwrap();
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            let third = db.begin_transaction().unwrap();
            tx.send(db.entity_exists(entity)).unwrap();
            db.rollback_transaction(third).unwrap();
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        release.send(()).unwrap();
        assert!(!rx.recv_timeout(TIMEOUT).unwrap());
    });
    db.commit_transaction(outer).unwrap();
    assert!(db.entity_exists(&entity));
}

#[test]
#[ignore]
fn concurrent_postgres_sales_cannot_consume_the_same_lot() {
    if !postgres_available() {
        return;
    }
    let (exec, mut ctx) = setup_postgres();
    run_batch(
        &exec,
        &mut ctx,
        "CREATE RATE Price; CREATE ACCOUNT @fund ASSET UNITS 'Price';
        CREATE ACCOUNT @cash ASSET; CREATE ACCOUNT @gain INCOME;
        CREATE JOURNAL 2024-01-01, 10, 'Buy' DEBIT @fund 1 UNITS AT 10, CREDIT @cash;",
    );
    let start = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let sale = || {
            let mut context = ctx.clone();
            let script = lexer::parse(
                "SELL 1 UNITS OF @fund AT 12 ON 2024-01-02
                METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'Sale';",
            )
            .unwrap();
            start.wait();
            exec.execute_script(&mut context, &script)
        };
        let a = scope.spawn(sale);
        let b = scope.spawn(sale);
        let outcomes = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(outcomes
            .into_iter()
            .find_map(Result::err)
            .unwrap()
            .to_string()
            .contains("Insufficient units"));
    });
    let result = run_batch(&exec, &mut ctx, "GET balance(@cash, 2024-01-02) AS cash");
    assert_money(&result[0].variables["cash"], "2", "one sale");
}

#[test]
#[ignore]
fn abandoned_postgres_transaction_is_not_recycled() {
    if !postgres_available() {
        return;
    }
    let db = PostgresStorage::with_pool_size(&pg_connection_string(), 1).unwrap();
    let entity = uuid::Uuid::new_v4().to_string();
    thread::scope(|scope| {
        let (ready, acquired) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let db = &db;
        let entity = &entity;
        scope.spawn(move || {
            db.begin_transaction().unwrap();
            db.create_entity(entity).unwrap();
            assert!(db.entity_exists(entity));
            ready.send(()).unwrap();
            wait.recv_timeout(TIMEOUT).unwrap();
            // A low-level worker exits without resolving its transaction.
        });
        acquired.recv_timeout(TIMEOUT).unwrap();
        let (done, result) = mpsc::channel();
        scope.spawn(move || {
            let next = db.begin_transaction().unwrap();
            assert!(!db.entity_exists(entity));
            db.commit_transaction(next).unwrap();
            done.send(()).unwrap();
        });
        assert_eq!(
            result.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        release.send(()).unwrap();
        result.recv_timeout(TIMEOUT).unwrap();
    });
}

use dblentry_core::CostMethod;
use rust_decimal::Decimal;

fn seed_lots(first: &str) -> (PostgresStorage, postgres::Client, String) {
    let url = pg_connection_string();
    let db = PostgresStorage::new(&url).unwrap();
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let entity = uuid::Uuid::new_v4().to_string();
    // Deliberately insert in reverse date order.
    client
        .execute(
            "INSERT INTO lots (entity_id,account_id,date,units_remaining,cost_per_unit,journal_id)
        VALUES ($1,'fund','2024-01-02','1','3','later'),($1,'fund','2024-01-01',$2,'2','earlier')",
            &[&entity, &first],
        )
        .unwrap();
    (db, client, entity)
}

#[test]
#[ignore]
fn postgres_small_sale_from_wide_holding() {
    if !postgres_available() {
        return;
    }
    for (method, cost) in [(CostMethod::Fifo, 2), (CostMethod::Lifo, 3)] {
        let (db, _, entity) = seed_lots(&Decimal::MAX.to_string());
        let basis = db
            .deplete_lots(&entity, "fund", Decimal::ONE, &method, &Default::default())
            .unwrap();
        assert_eq!(basis, Decimal::from(cost));
    }
}

#[test]
#[ignore]
fn postgres_lifo_locks_oldest_first_but_sells_newest() {
    if !postgres_available() {
        return;
    }
    let (db, mut client, entity) = seed_lots("1");
    let mut lock = client.transaction().unwrap();
    lock.query_one(
        "SELECT id FROM lots WHERE entity_id=$1 AND journal_id='earlier' FOR UPDATE",
        &[&entity],
    )
    .unwrap();
    thread::scope(|scope| {
        let sale = scope.spawn(|| {
            db.deplete_lots(
                &entity,
                "fund",
                Decimal::ONE,
                &CostMethod::Lifo,
                &Default::default(),
            )
        });
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let waiting: bool = lock
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            if Instant::now() >= deadline {
                lock.rollback().unwrap();
                panic!("sale did not wait for the oldest lot");
            }
            thread::sleep(Duration::from_millis(10));
        }
        // The newer lot must still be free. Reverse locking would deadlock here.
        let free = lock.query_one(
            "SELECT id FROM lots WHERE entity_id=$1 AND journal_id='later' FOR UPDATE NOWAIT",
            &[&entity],
        );
        lock.rollback().unwrap();
        free.unwrap();
        assert_eq!(sale.join().unwrap().unwrap(), Decimal::from(3));
    });
}

#[test]
#[ignore]
fn overflowing_average_cost_releases_the_session_without_depleting() {
    if !postgres_available() {
        return;
    }
    let (db, _, entity) = seed_lots(&Decimal::MAX.to_string());
    let error = db
        .deplete_lots(
            &entity,
            "fund",
            Decimal::ONE,
            &CostMethod::Average,
            &Default::default(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("precision"));
    let basis = db
        .deplete_lots(
            &entity,
            "fund",
            Decimal::ONE,
            &CostMethod::Fifo,
            &Default::default(),
        )
        .unwrap();
    assert_eq!(basis, Decimal::from(2));
}

#[test]
#[ignore]
fn dated_mutations_see_history_committed_while_waiting() {
    use dblentry_core::{CreateJournalCommand, LedgerEntryCommand};
    if !postgres_available() {
        return;
    }
    let day = time::Date::from_calendar_date(2024, time::Month::February, 1).unwrap();
    for operation in ["sale", "split", "credit"] {
        let (db, mut client, entity) = seed_lots("3");
        db.create_entity(&entity).unwrap();
        for (name, rate) in [("fund", Some("Price")), ("cash", None)] {
            db.create_account(
                &entity,
                &dblentry_core::AccountExpression {
                    id: name.into(),
                    account_type: dblentry_core::AccountType::Asset,
                    unit_rate_id: rate.map(Into::into),
                },
            )
            .unwrap();
        }
        // Simulate a March posting holding both the script lock and a lot
        // lock. The February caller must read history after this commits.
        let mut later = client.transaction().unwrap();
        later
            .query_one(
                "SELECT id FROM entities WHERE id=$1 FOR NO KEY UPDATE",
                &[&entity],
            )
            .unwrap();
        later.execute("INSERT INTO lot_history (lot_id,changed_on,units_remaining,cost_per_unit,remaining_cost)
            SELECT id,'2024-03-01',units_remaining,cost_per_unit,remaining_cost FROM lots
            WHERE entity_id=$1 AND journal_id='earlier'",&[&entity]).unwrap();
        later
            .execute(
                "UPDATE lots SET units_remaining='2' WHERE entity_id=$1 AND journal_id='earlier'",
                &[&entity],
            )
            .unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| match operation {
                "sale" => db
                    .deplete_lots_at(
                        &entity,
                        "fund",
                        Some(day),
                        Decimal::ONE,
                        &CostMethod::Fifo,
                        &Default::default(),
                    )
                    .map(|_| ()),
                "split" => db.split_lots_at(&entity, "fund", Some(day), 2.into(), 1.into(), None),
                _ => db.create_journal(
                    &entity,
                    &CreateJournalCommand {
                        date: day,
                        description: "credit".into(),
                        amount: 2.into(),
                        dimensions: Default::default(),
                        ledger_entries: vec![
                            LedgerEntryCommand::Debit {
                                account_id: "cash".into(),
                                amount: 2.into(),
                                units: None,
                            },
                            LedgerEntryCommand::Credit {
                                account_id: "fund".into(),
                                amount: 2.into(),
                                units: Some(Decimal::ONE),
                            },
                        ],
                    },
                ),
            });
            let deadline = Instant::now() + TIMEOUT;
            loop {
                let waiting: bool = later
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                    WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
                        &[],
                    )
                    .unwrap()
                    .get(0);
                if waiting {
                    break;
                }
                if Instant::now() >= deadline {
                    later.rollback().unwrap();
                    panic!("{operation} did not wait");
                }
                thread::sleep(Duration::from_millis(10));
            }
            later.commit().unwrap();
            let error = worker.join().unwrap().expect_err(operation);
            assert!(
                error.to_string().contains("backdate"),
                "{operation}: {error}"
            );
        });
        assert_eq!(
            db.get_total_units_at(&entity, "fund", day, None).unwrap(),
            4.into()
        );
        assert_eq!(db.get_total_units(&entity, "fund", None).unwrap(), 3.into());
    }
}

#[test]
#[ignore]
fn postgres_split_preserves_legacy_basis() {
    if !postgres_available() {
        return;
    }
    let (db, mut client, entity) = seed_lots("1");
    db.create_entity(&entity).unwrap();
    db.create_account(
        &entity,
        &dblentry_core::AccountExpression {
            id: "fund".into(),
            account_type: dblentry_core::AccountType::Asset,
            unit_rate_id: Some("Price".into()),
        },
    )
    .unwrap();
    client
        .execute(
            "UPDATE lots SET cost_per_unit='1' WHERE entity_id=$1 AND journal_id='earlier'",
            &[&entity],
        )
        .unwrap();
    let day = time::Date::from_calendar_date(2024, time::Month::January, 1).unwrap();
    db.split_lots_at(&entity, "fund", Some(day), 3.into(), 1.into(), None)
        .unwrap();
    assert_eq!(
        db.get_lots_at(&entity, "fund", day, None).unwrap()[0].total_cost,
        Decimal::ONE
    );
    let basis = db
        .deplete_lots_at(
            &entity,
            "fund",
            Some(day),
            3.into(),
            &CostMethod::Fifo,
            &Default::default(),
        )
        .unwrap();
    assert_eq!(basis, Decimal::ONE);
}

#[test]
#[ignore]
fn independent_journals_commit_before_an_unrelated_manual_rollback() {
    if !postgres_available() {
        return;
    }
    let (exec, mut ctx) = setup_postgres();
    run_batch(&exec, &mut ctx, OPEN_BOOKS);
    let mut other = ctx.clone();
    run_batch(
        &exec,
        &mut other,
        &format!("CREATE ENTITY 'other'; USE ENTITY 'other'; {OPEN_BOOKS}"),
    );

    let mut tx = exec.begin_transaction(&mut ctx).unwrap();
    tx.execute(&lexer::parse(DEPOSIT).unwrap()[0]).unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            run_batch(&exec, &mut other, DEPOSIT);
            sender.send(()).unwrap();
        });
        // Always release the first writer before joining, even on regression.
        let completed = receiver.recv_timeout(TIMEOUT);
        tx.rollback().unwrap();
        worker.join().unwrap();
        completed.expect("independent writer waited for another entity's rollback");
    });
    for (ctx, expected) in [(&mut ctx, "0"), (&mut other, "100")] {
        let result = run_batch(&exec, ctx, CHECK_BANK);
        assert_money(&result[0].variables["bank"], expected, "independent commit");
    }
    run_batch(&exec, &mut ctx, DEPOSIT);
    let mut client = postgres::Client::connect(&pg_connection_string(), postgres::NoTls).unwrap();
    let numbers: Vec<i64> = client
        .query("SELECT sequence FROM journals ORDER BY sequence", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(
        numbers,
        [2, 3],
        "rolled-back allocations must not be reused"
    );
}

#[test]
#[ignore]
fn journal_sequence_upgrade_respects_counter_and_existing_journals() {
    if !postgres_available() {
        return;
    }
    for (old, counter, next) in [(40, 60, 61), (70, 60, 71)] {
        let (exec, mut ctx) = setup_postgres();
        run_batch(&exec, &mut ctx, &format!("{OPEN_BOOKS}{DEPOSIT}"));
        drop(exec);
        let url = pg_connection_string();
        let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        client
            .batch_execute(&format!(
                "DROP SEQUENCE dblentry_journal_seq;
            UPDATE journals SET sequence={old};
            CREATE TABLE sequence_counter(id INTEGER PRIMARY KEY, value BIGINT NOT NULL);
            INSERT INTO sequence_counter VALUES (1,{counter});"
            ))
            .unwrap();
        for expected in [next, next + 2] {
            let (exec, mut ctx) = setup_with_storage(Arc::new(PostgresStorage::new(&url).unwrap()));
            run_batch(&exec, &mut ctx, DEPOSIT);
            let value: i64 = client
                .query_one("SELECT MAX(sequence) FROM journals", &[])
                .unwrap()
                .get(0);
            assert_eq!(value, expected);
            // Reserve one more number and roll back. A reopen must not rewind it.
            run_batch(&exec, &mut ctx, &format!("BEGIN; {DEPOSIT} ROLLBACK;"));
        }
    }
}
