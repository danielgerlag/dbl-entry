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
