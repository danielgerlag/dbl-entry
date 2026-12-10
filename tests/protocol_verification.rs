use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use dblentry::api::v1::handlers::fql_handler_v1;
use dblentry::ast::AccountType;
use dblentry::evaluator::{EvaluationError, ExpressionEvaluator, QueryVariables};
use dblentry::function_registry::{Function, FunctionRegistry};
use dblentry::functions::{Balance, Statement, TrialBalance};
use dblentry::lexer;
use dblentry::models::DataValue;
use dblentry::statement_executor::{ExecutionContext, StatementExecutor};
use dblentry::storage::{IdempotencyClaim, StorageBackend, StorageError};
use dblentry::tla_trace::{IdemTraceEvent, IdemTraceRecorder, TxTraceEvent, TxTraceRecorder};
use dblentry_memory::InMemoryStorage;
use dblentry_sqlite::SqliteStorage;
use rust_decimal::Decimal;
use time::{Date, Month};

fn build_executor(storage: Arc<dyn StorageBackend>) -> Arc<StatementExecutor> {
    let registry = FunctionRegistry::new();
    registry.register_function(
        "balance",
        Function::Scalar(Arc::new(Balance::new(storage.clone()))),
    );
    registry.register_function(
        "statement",
        Function::Scalar(Arc::new(Statement::new(storage.clone()))),
    );
    registry.register_function(
        "trial_balance",
        Function::Scalar(Arc::new(TrialBalance::new(storage.clone()))),
    );
    let evaluator = Arc::new(ExpressionEvaluator::new(
        Arc::new(registry),
        storage.clone(),
    ));
    Arc::new(StatementExecutor::new(evaluator, storage))
}

fn new_ctx() -> ExecutionContext {
    ExecutionContext::new(
        Date::from_calendar_date(2024, Month::January, 1).unwrap(),
        QueryVariables::new(),
    )
}

fn run_fql(
    exec: &StatementExecutor,
    fql: &str,
) -> Result<Vec<dblentry::statement_executor::ExecutionResult>, EvaluationError> {
    let stmts = lexer::parse(fql).expect("valid FQL");
    let mut ctx = new_ctx();
    exec.execute_script(&mut ctx, &stmts)
}

fn get_balance(exec: &StatementExecutor, acct: &str) -> Decimal {
    let res = run_fql(exec, &format!("GET balance(@{acct}, 2024-12-31) AS b;")).unwrap();
    match res[0].variables.get("b").unwrap() {
        DataValue::Money(d) => *d,
        other => panic!("expected Money, got {other:?}"),
    }
}

fn assert_trial_balance_zero_sum(exec: &StatementExecutor) {
    let res = run_fql(exec, "GET trial_balance(2024-12-31) AS tb;").unwrap();
    match res[0].variables.get("tb").unwrap() {
        DataValue::TrialBalance(items) => {
            let mut debits = Decimal::ZERO;
            let mut credits = Decimal::ZERO;
            for item in items {
                match item.account_type {
                    AccountType::Asset | AccountType::Expense => debits += item.balance,
                    AccountType::Liability | AccountType::Equity | AccountType::Income => {
                        credits += item.balance
                    }
                }
            }
            assert_eq!(debits, credits, "trial balance out of balance: {items:?}");
        }
        other => panic!("expected TrialBalance, got {other:?}"),
    }
}

// ============================================================================
// 1. Concurrent Transaction Isolation & No Lost Commits
// ============================================================================

fn verify_concurrent_scripts_no_lost_commits(storage: Arc<dyn StorageBackend>) {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    let writer_threads = 6;
    let commits_per_writer = 20;
    let rollbacks_per_writer = 20;
    let barrier = Arc::new(Barrier::new(writer_threads + 1));

    let mut handles = Vec::new();
    for tid in 0..writer_threads {
        let exec = exec.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..(commits_per_writer + rollbacks_per_writer) {
                if i % 2 == 0 {
                    // Committing two-journal script: +10 total to @bank
                    let script = format!(
                        "CREATE JOURNAL 2024-03-01, 4, 't{tid}-a{i}' DEBIT @bank, CREDIT @equity;
                         CREATE JOURNAL 2024-03-01, 6, 't{tid}-b{i}' DEBIT @bank, CREDIT @equity;"
                    );
                    run_fql(&exec, &script).expect("committing script must succeed");
                } else {
                    // Failing script that writes +999999 then fails -> must roll back
                    // without erasing any peer commits!
                    let script = format!(
                        "CREATE JOURNAL 2024-03-01, 999999, 't{tid}-dirty{i}' DEBIT @bank, CREDIT @equity;
                         CREATE JOURNAL 2024-03-01, 1, 'boom' DEBIT @nonexistent, CREDIT @bank;"
                    );
                    assert!(run_fql(&exec, &script).is_err());
                }
            }
        }));
    }

    // Concurrent reader checking for dirty reads (must NEVER see partial +4 or +999999)
    let reader_exec = exec.clone();
    let reader_barrier = barrier.clone();
    let reader = thread::spawn(move || {
        reader_barrier.wait();
        for _ in 0..80 {
            let bal = get_balance(&reader_exec, "bank");
            assert_eq!(
                bal % Decimal::from(10),
                Decimal::ZERO,
                "dirty read detected! observed non-multiple-of-10 balance: {bal}"
            );
            assert!(
                bal < Decimal::from(999_999),
                "dirty read of uncommitted failing script detected: {bal}"
            );
        }
    });

    for h in handles {
        h.join().unwrap();
    }
    reader.join().unwrap();

    let expected = Decimal::from((writer_threads * commits_per_writer * 10) as i64);
    assert_eq!(
        get_balance(&exec, "bank"),
        expected,
        "lost commit or leaked rollback detected"
    );
    assert_eq!(get_balance(&exec, "equity"), expected);
    assert_trial_balance_zero_sum(&exec);
}

#[test]
fn test_concurrent_scripts_no_lost_commits_memory() {
    verify_concurrent_scripts_no_lost_commits(Arc::new(InMemoryStorage::new()));
}

#[test]
fn test_concurrent_scripts_no_lost_commits_sqlite() {
    verify_concurrent_scripts_no_lost_commits(Arc::new(SqliteStorage::new(":memory:").unwrap()));
}

// ============================================================================
// 2. Nested Savepoints (Explicit BEGIN / COMMIT / ROLLBACK inside scripts)
// ============================================================================

fn verify_nested_savepoints(storage: Arc<dyn StorageBackend>) {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    // Inner ROLLBACK undoes only the nested block; outer writes survive and commit.
    run_fql(
        &exec,
        "CREATE JOURNAL 2024-01-01, 100, 'outer1' DEBIT @bank, CREDIT @equity;
         BEGIN;
         CREATE JOURNAL 2024-01-02, 500, 'inner_undo' DEBIT @bank, CREDIT @equity;
         ROLLBACK;
         CREATE JOURNAL 2024-01-03, 50, 'outer2' DEBIT @bank, CREDIT @equity;",
    )
    .unwrap();
    assert_eq!(get_balance(&exec, "bank"), Decimal::from(150));

    // Inner COMMIT merges into outer tx; later outer error rolls back BOTH outer and inner.
    let res = run_fql(
        &exec,
        "BEGIN;
         CREATE JOURNAL 2024-01-04, 200, 'inner_commit_then_outer_fail' DEBIT @bank, CREDIT @equity;
         COMMIT;
         CREATE JOURNAL 2024-01-05, 10, 'boom' DEBIT @missing, CREDIT @bank;",
    );
    assert!(res.is_err());
    assert_eq!(
        get_balance(&exec, "bank"),
        Decimal::from(150),
        "outer error must roll back inner-committed savepoint too"
    );
    assert_trial_balance_zero_sum(&exec);
}

#[test]
fn test_nested_savepoints_memory() {
    verify_nested_savepoints(Arc::new(InMemoryStorage::new()));
}

#[test]
fn test_nested_savepoints_sqlite() {
    verify_nested_savepoints(Arc::new(SqliteStorage::new(":memory:").unwrap()));
}

// ============================================================================
// 3. Durable Crash-Safe Idempotency (Concurrency, Crashes, Stale Fencing)
// ============================================================================

fn verify_idempotency_concurrent_duplicates(storage: Arc<dyn StorageBackend>) {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();

    for _ in 0..threads {
        let exec = exec.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            let now_ms = 10_000;
            match exec
                .storage()
                .claim_idempotency_key("dup-key-1", 30_000, 86_400_000, now_ms)
                .unwrap()
            {
                IdempotencyClaim::Claimed { token } => {
                    let stmts = lexer::parse(
                        "CREATE JOURNAL 2024-02-01, 250, 'Once' DEBIT @bank, CREDIT @equity;",
                    )
                    .unwrap();
                    let mut ctx = new_ctx();
                    exec.execute_script_fenced(
                        &mut ctx,
                        &stmts,
                        "dup-key-1",
                        token,
                        now_ms,
                        |_| (r#"{"success":true}"#.to_string(), 200),
                    )
                    .unwrap();
                    "claimed"
                }
                IdempotencyClaim::InFlight => "in_flight",
                IdempotencyClaim::Cached { .. } => "cached",
            }
        }));
    }

    let outcomes: Vec<&str> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let claimed_count = outcomes.iter().filter(|&&o| o == "claimed").count();
    assert_eq!(
        claimed_count, 1,
        "exactly one worker must claim and execute"
    );
    assert_eq!(
        get_balance(&exec, "bank"),
        Decimal::from(250),
        "at-most-once posting violated!"
    );

    // Subsequent retry returns Cached with exact response
    assert_eq!(
        exec.storage()
            .claim_idempotency_key("dup-key-1", 30_000, 86_400_000, 10_500)
            .unwrap(),
        IdempotencyClaim::Cached {
            response_body: r#"{"success":true}"#.to_string(),
            status_code: 200,
        }
    );
}

#[test]
fn test_durable_idempotency_concurrent_duplicates_memory() {
    verify_idempotency_concurrent_duplicates(Arc::new(InMemoryStorage::new()));
}

#[test]
fn test_durable_idempotency_concurrent_duplicates_sqlite() {
    verify_idempotency_concurrent_duplicates(Arc::new(SqliteStorage::new(":memory:").unwrap()));
}

fn verify_idempotency_crash_and_stale_fencing(storage: Arc<dyn StorageBackend>) {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    // 1. Worker 1 claims k1 at t=1000 (lease 5000ms -> expires at 6000) and crashes/stalls.
    let tok1 = match exec
        .storage()
        .claim_idempotency_key("k-fence", 5_000, 86_400_000, 1_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected Claimed, got {other:?}"),
    };

    // 2. While lease is live (t=3000), Worker 2 gets InFlight.
    assert_eq!(
        exec.storage()
            .claim_idempotency_key("k-fence", 5_000, 86_400_000, 3_000)
            .unwrap(),
        IdempotencyClaim::InFlight
    );

    // 3. After lease expiry (t=7000), Worker 2 reclaims with a strictly higher fencing token.
    let tok2 = match exec
        .storage()
        .claim_idempotency_key("k-fence", 5_000, 86_400_000, 7_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected reclaim after lease expiry, got {other:?}"),
    };
    assert!(tok2 > tok1, "fencing tokens must be strictly monotonic");

    // 4. Stale Worker 1 wakes up and tries to execute & commit with tok1.
    //    The fencing check MUST reject it AND roll back its journal!
    let stmts =
        lexer::parse("CREATE JOURNAL 2024-02-01, 100, 'Pay' DEBIT @bank, CREDIT @equity;").unwrap();
    let mut ctx1 = new_ctx();
    let stale_err = exec
        .execute_script_fenced(&mut ctx1, &stmts, "k-fence", tok1, 7_100, |_| {
            (r#"{"worker":1}"#.to_string(), 200)
        })
        .unwrap_err();
    assert!(
        matches!(
            stale_err,
            EvaluationError::StorageError(StorageError::StaleFencingToken(_))
        ),
        "expected StaleFencingToken, got {stale_err:?}"
    );
    assert_eq!(
        get_balance(&exec, "bank"),
        Decimal::ZERO,
        "stale worker journal must be rolled back completely"
    );

    // 5. Worker 2 executes & commits with tok2 -> succeeds atomically!
    let mut ctx2 = new_ctx();
    exec.execute_script_fenced(&mut ctx2, &stmts, "k-fence", tok2, 7_200, |_| {
        (r#"{"worker":2}"#.to_string(), 200)
    })
    .unwrap();

    assert_eq!(
        get_balance(&exec, "bank"),
        Decimal::from(100),
        "exactly one journal must be posted"
    );

    // 6. Retry returns Worker 2's cached response.
    assert_eq!(
        exec.storage()
            .claim_idempotency_key("k-fence", 5_000, 86_400_000, 8_000)
            .unwrap(),
        IdempotencyClaim::Cached {
            response_body: r#"{"worker":2}"#.to_string(),
            status_code: 200,
        }
    );
    assert_trial_balance_zero_sum(&exec);
}

#[test]
fn test_durable_idempotency_crash_and_stale_fencing_memory() {
    verify_idempotency_crash_and_stale_fencing(Arc::new(InMemoryStorage::new()));
}

#[test]
fn test_durable_idempotency_crash_and_stale_fencing_sqlite() {
    verify_idempotency_crash_and_stale_fencing(Arc::new(SqliteStorage::new(":memory:").unwrap()));
}

#[tokio::test]
async fn test_http_v1_idempotency_text_and_errors_never_stranded() {
    let exec = build_executor(Arc::new(SqliteStorage::new(":memory:").unwrap()));
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    // Non-JSON (text mode) request with Idempotency-Key must complete and replay as 208
    let mut text_headers = HeaderMap::new();
    text_headers.insert("Idempotency-Key", HeaderValue::from_static("text-key-1"));
    let query =
        "CREATE JOURNAL 2024-03-01, 75, 'TextMode' DEBIT @bank, CREDIT @equity;".to_string();

    let resp1 = fql_handler_v1(State(exec.clone()), text_headers.clone(), query.clone())
        .await
        .into_response();
    assert_eq!(resp1.status(), StatusCode::OK);

    // Previously this got stranded in 409 Conflict! Now it must replay 208 without reposting.
    let resp2 = fql_handler_v1(State(exec.clone()), text_headers, query)
        .await
        .into_response();
    assert_eq!(resp2.status(), StatusCode::ALREADY_REPORTED);
    assert_eq!(get_balance(&exec, "bank"), Decimal::from(75));

    // Non-JSON parse error with Idempotency-Key must also finalize and replay as 208
    let mut err_headers = HeaderMap::new();
    err_headers.insert("Idempotency-Key", HeaderValue::from_static("parse-err-key"));
    let bad = "NOT VALID FQL !!!".to_string();

    let err1 = fql_handler_v1(State(exec.clone()), err_headers.clone(), bad.clone())
        .await
        .into_response();
    assert_eq!(err1.status(), StatusCode::BAD_REQUEST);

    let err2 = fql_handler_v1(State(exec.clone()), err_headers, bad)
        .await
        .into_response();
    assert_eq!(err2.status(), StatusCode::ALREADY_REPORTED);
}

#[test]
fn test_sqlite_idempotency_persists_across_reopen() {
    let db_path =
        std::env::temp_dir().join(format!("dblentry_idem_persist_{}.db", uuid::Uuid::new_v4()));
    let db_path_str = db_path.to_str().unwrap().to_string();

    // Process 1: create accounts, claim key, commit journal + idempotency atomically, then drop.
    let tok1 = {
        let storage = Arc::new(SqliteStorage::new(&db_path_str).unwrap());
        let exec = build_executor(storage);
        run_fql(
            &exec,
            "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
        )
        .unwrap();

        let tok = match exec
            .storage()
            .claim_idempotency_key("persist-key", 30_000, 86_400_000, 100_000)
            .unwrap()
        {
            IdempotencyClaim::Claimed { token } => token,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let stmts =
            lexer::parse("CREATE JOURNAL 2024-04-01, 420, 'Durable' DEBIT @bank, CREDIT @equity;")
                .unwrap();
        let mut ctx = new_ctx();
        exec.execute_script_fenced(&mut ctx, &stmts, "persist-key", tok, 100_050, |_| {
            (r#"{"persisted":true}"#.to_string(), 200)
        })
        .unwrap();
        tok
    };

    // Process 2 (simulated restart): reopen same SQLite file, verify cache hit & monotonic token.
    {
        let storage = Arc::new(SqliteStorage::new(&db_path_str).unwrap());
        let exec = build_executor(storage);
        assert_eq!(get_balance(&exec, "bank"), Decimal::from(420));

        assert_eq!(
            exec.storage()
                .claim_idempotency_key("persist-key", 30_000, 86_400_000, 101_000)
                .unwrap(),
            IdempotencyClaim::Cached {
                response_body: r#"{"persisted":true}"#.to_string(),
                status_code: 200,
            }
        );

        let tok2 = match exec
            .storage()
            .claim_idempotency_key("next-key", 30_000, 86_400_000, 101_000)
            .unwrap()
        {
            IdempotencyClaim::Claimed { token } => token,
            other => panic!("expected Claimed, got {other:?}"),
        };
        assert!(
            tok2 > tok1,
            "fencing token must stay monotonic across restarts: tok1={tok1}, tok2={tok2}"
        );
    }

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
    let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
}

// ============================================================================
// 4. TLA+ Execution Trace Generation (validated by TLC against specs/tla/)
// ============================================================================

fn run_traced_tx_workload(storage: Arc<dyn StorageBackend>) -> String {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET;
         CREATE ACCOUNT @loans ASSET;
         CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    let rec = TxTraceRecorder::new();

    // Session s1: invests 10, opens nested savepoint, posts 5, rolls back savepoint, reads balance, commits.
    {
        let mut ctx = new_ctx();
        let outer = exec.storage().begin_transaction().unwrap();
        ctx.push_tx(outer);
        rec.record(TxTraceEvent::BeginScript {
            session: "s1".into(),
        });

        let stmts1 =
            lexer::parse("CREATE JOURNAL 2024-01-01, 10, 's1-inv' DEBIT @bank, CREDIT @equity;")
                .unwrap();
        exec.execute(&mut ctx, &stmts1[0]).unwrap();
        rec.record(TxTraceEvent::PostJournal {
            session: "s1".into(),
            debit: "bank".into(),
            credit: "equity".into(),
            amount: 10,
        });

        let sp = exec.storage().begin_transaction().unwrap();
        ctx.push_tx(sp);
        rec.record(TxTraceEvent::ExplicitBegin {
            session: "s1".into(),
        });

        let stmts2 =
            lexer::parse("CREATE JOURNAL 2024-01-02, 5, 's1-undo' DEBIT @loans, CREDIT @bank;")
                .unwrap();
        exec.execute(&mut ctx, &stmts2[0]).unwrap();
        rec.record(TxTraceEvent::PostJournal {
            session: "s1".into(),
            debit: "loans".into(),
            credit: "bank".into(),
            amount: 5,
        });

        let popped = ctx.pop_tx().unwrap();
        exec.storage().rollback_transaction(popped).unwrap();
        rec.record(TxTraceEvent::ExplicitRollback {
            session: "s1".into(),
        });

        let bal = exec
            .storage()
            .get_balance(
                "default",
                "bank",
                Date::from_calendar_date(2024, Month::December, 31).unwrap(),
                None,
            )
            .unwrap();
        rec.record(TxTraceEvent::ReadBalance {
            session: "s1".into(),
            account: "bank".into(),
            observed: bal.to_string().parse::<i64>().unwrap(),
        });

        let outer_pop = ctx.pop_tx().unwrap();
        exec.storage().commit_transaction(outer_pop).unwrap();
        rec.record(TxTraceEvent::ScriptCommit {
            session: "s1".into(),
        });
    }

    // Session s2: posts 4 inside an explicit BEGIN..COMMIT savepoint, then aborts on an outer error.
    {
        let mut ctx = new_ctx();
        let outer = exec.storage().begin_transaction().unwrap();
        ctx.push_tx(outer);
        rec.record(TxTraceEvent::BeginScript {
            session: "s2".into(),
        });

        let sp = exec.storage().begin_transaction().unwrap();
        ctx.push_tx(sp);
        rec.record(TxTraceEvent::ExplicitBegin {
            session: "s2".into(),
        });

        let stmts =
            lexer::parse("CREATE JOURNAL 2024-01-03, 4, 's2-loan' DEBIT @loans, CREDIT @bank;")
                .unwrap();
        exec.execute(&mut ctx, &stmts[0]).unwrap();
        rec.record(TxTraceEvent::PostJournal {
            session: "s2".into(),
            debit: "loans".into(),
            credit: "bank".into(),
            amount: 4,
        });

        let sp_pop = ctx.pop_tx().unwrap();
        exec.storage().commit_transaction(sp_pop).unwrap();
        rec.record(TxTraceEvent::ExplicitCommit {
            session: "s2".into(),
        });

        // Outer failure rolls back everything s2 wrote
        let bad = lexer::parse("CREATE JOURNAL 2024-01-04, 1, 'bad' DEBIT @missing, CREDIT @bank;")
            .unwrap();
        assert!(exec.execute(&mut ctx, &bad[0]).is_err());
        let outer_pop = ctx.pop_tx().unwrap();
        exec.storage().rollback_transaction(outer_pop).unwrap();
        rec.record(TxTraceEvent::ScriptAbort {
            session: "s2".into(),
        });
    }

    // Session s3: reads @bank, issues a loan of 4 (@loans debit, @bank credit), commits.
    {
        let mut ctx = new_ctx();
        let outer = exec.storage().begin_transaction().unwrap();
        ctx.push_tx(outer);
        rec.record(TxTraceEvent::BeginScript {
            session: "s3".into(),
        });

        let bal = exec
            .storage()
            .get_balance(
                "default",
                "bank",
                Date::from_calendar_date(2024, Month::December, 31).unwrap(),
                None,
            )
            .unwrap();
        rec.record(TxTraceEvent::ReadBalance {
            session: "s3".into(),
            account: "bank".into(),
            observed: bal.to_string().parse::<i64>().unwrap(),
        });

        let stmts =
            lexer::parse("CREATE JOURNAL 2024-01-05, 4, 's3-loan' DEBIT @loans, CREDIT @bank;")
                .unwrap();
        exec.execute(&mut ctx, &stmts[0]).unwrap();
        rec.record(TxTraceEvent::PostJournal {
            session: "s3".into(),
            debit: "loans".into(),
            credit: "bank".into(),
            amount: 4,
        });

        let outer_pop = ctx.pop_tx().unwrap();
        exec.storage().commit_transaction(outer_pop).unwrap();
        rec.record(TxTraceEvent::ScriptCommit {
            session: "s3".into(),
        });
    }

    // Convert observed Rust balances into debit-normal signed ledger for TLA+ comparison
    let mut final_ledger = BTreeMap::new();
    final_ledger.insert(
        "bank".to_string(),
        get_balance(&exec, "bank")
            .to_string()
            .parse::<i64>()
            .unwrap(),
    );
    final_ledger.insert(
        "loans".to_string(),
        get_balance(&exec, "loans")
            .to_string()
            .parse::<i64>()
            .unwrap(),
    );
    final_ledger.insert(
        "equity".to_string(),
        -get_balance(&exec, "equity")
            .to_string()
            .parse::<i64>()
            .unwrap(),
    );

    assert_eq!(final_ledger["bank"], 6);
    assert_eq!(final_ledger["loans"], 4);
    assert_eq!(final_ledger["equity"], -10);

    rec.to_tla_module("TxTraceData", &["bank", "loans", "equity"], &final_ledger)
}

fn run_traced_idem_workload(storage: Arc<dyn StorageBackend>) -> String {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    let rec = IdemTraceRecorder::new();
    let stmts =
        lexer::parse("CREATE JOURNAL 2024-01-01, 1, 'Idem' DEBIT @bank, CREDIT @equity;").unwrap();

    // Key k1: w1 claims -> stalls past lease -> w2 reclaims -> stale w1 fails fencing -> w2 commits -> replay hit
    let tok1 = match exec
        .storage()
        .claim_idempotency_key("k1", 5_000, 86_400_000, 1_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected Claimed, got {other:?}"),
    };
    rec.record(IdemTraceEvent::ReceiveRequest {
        worker: "w1".into(),
        key: "k1".into(),
    });

    // Live duplicate rejected (409)
    assert_eq!(
        exec.storage()
            .claim_idempotency_key("k1", 5_000, 86_400_000, 2_000)
            .unwrap(),
        IdempotencyClaim::InFlight
    );
    rec.record(IdemTraceEvent::ReceiveRequest {
        worker: "w2".into(),
        key: "k1".into(),
    });

    // Premature lease expiry while w1 is still alive (t advances to 7_000)
    rec.record(IdemTraceEvent::ExpireSlowLease { key: "k1".into() });

    let tok2 = match exec
        .storage()
        .claim_idempotency_key("k1", 5_000, 86_400_000, 7_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected reclaim, got {other:?}"),
    };
    rec.record(IdemTraceEvent::ReceiveRequest {
        worker: "w2".into(),
        key: "k1".into(),
    });

    // Stale w1 attempts commit -> fencing check rejects & rolls back
    let mut ctx1 = new_ctx();
    let stale_res = exec.execute_script_fenced(&mut ctx1, &stmts, "k1", tok1, 7_100, |_| {
        ("ok".to_string(), 200)
    });
    assert!(matches!(
        stale_res,
        Err(EvaluationError::StorageError(
            StorageError::StaleFencingToken(_)
        ))
    ));
    rec.record(IdemTraceEvent::CommitSuccess {
        worker: "w1".into(),
    });

    // w2 commits cleanly and sends response
    let mut ctx2 = new_ctx();
    exec.execute_script_fenced(&mut ctx2, &stmts, "k1", tok2, 7_200, |_| {
        ("ok".to_string(), 200)
    })
    .unwrap();
    rec.record(IdemTraceEvent::CommitSuccess {
        worker: "w2".into(),
    });
    rec.record(IdemTraceEvent::SendResponse {
        worker: "w2".into(),
    });

    // Cached replay hit for k1
    assert!(matches!(
        exec.storage()
            .claim_idempotency_key("k1", 5_000, 86_400_000, 7_500)
            .unwrap(),
        IdempotencyClaim::Cached { .. }
    ));
    rec.record(IdemTraceEvent::ReceiveRequest {
        worker: "w1".into(),
        key: "k1".into(),
    });

    // Key k2: w1 claims -> crashes -> lease expires -> w2 reclaims -> deterministic error completes
    let _tok3 = match exec
        .storage()
        .claim_idempotency_key("k2", 5_000, 86_400_000, 8_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected Claimed, got {other:?}"),
    };
    rec.record(IdemTraceEvent::ReceiveRequest {
        worker: "w1".into(),
        key: "k2".into(),
    });
    rec.record(IdemTraceEvent::CrashWorker {
        worker: "w1".into(),
    });
    rec.record(IdemTraceEvent::ExpireCrashedLease { key: "k2".into() });

    let tok4 = match exec
        .storage()
        .claim_idempotency_key("k2", 5_000, 86_400_000, 14_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected Claimed after crash lease expiry, got {other:?}"),
    };
    rec.record(IdemTraceEvent::ReceiveRequest {
        worker: "w2".into(),
        key: "k2".into(),
    });
    exec.storage()
        .complete_idempotency_key("k2", tok4, r#"{"error":"bad"}"#, 400, 14_100)
        .unwrap();
    rec.record(IdemTraceEvent::CommitError {
        worker: "w2".into(),
    });
    rec.record(IdemTraceEvent::SendResponse {
        worker: "w2".into(),
    });

    // Verify observed journal count via statement(@bank)
    let stmt_res = run_fql(&exec, "GET statement(@bank, 2024-01-01, 2024-12-31) AS s;").unwrap();
    let observed_journal_count = match stmt_res[0].variables.get("s").unwrap() {
        DataValue::Statement(rows) => rows.len(),
        other => panic!("expected Statement, got {other:?}"),
    };
    assert_eq!(observed_journal_count, 1);

    rec.to_tla_module("IdemTraceData", observed_journal_count)
}

fn emit_traces_for_backend(
    name: &str,
    tx_storage: Arc<dyn StorageBackend>,
    idem_storage: Arc<dyn StorageBackend>,
) {
    let tx_tla = run_traced_tx_workload(tx_storage);
    let idem_tla = run_traced_idem_workload(idem_storage);

    assert!(tx_tla.contains("MODULE TxTraceData"));
    assert!(idem_tla.contains("MODULE IdemTraceData"));

    if let Ok(dir) = std::env::var("DBLENTRY_TRACE_DIR") {
        let out_dir = PathBuf::from(dir).join(name);
        std::fs::create_dir_all(&out_dir).expect("create trace output dir");
        std::fs::write(out_dir.join("TxTraceData.tla"), tx_tla).expect("write TxTraceData.tla");
        std::fs::write(out_dir.join("IdemTraceData.tla"), idem_tla)
            .expect("write IdemTraceData.tla");
    }
}

#[test]
fn test_emit_tla_traces_memory() {
    emit_traces_for_backend(
        "memory",
        Arc::new(InMemoryStorage::new()),
        Arc::new(InMemoryStorage::new()),
    );
}

#[test]
fn test_emit_tla_traces_sqlite() {
    emit_traces_for_backend(
        "sqlite",
        Arc::new(SqliteStorage::new(":memory:").unwrap()),
        Arc::new(SqliteStorage::new(":memory:").unwrap()),
    );
}

// ============================================================================
// 5. Regression tests for review findings (panic unwind, unmatched tx control,
//    multi-connection SQLite atomic claims)
// ============================================================================

fn verify_script_panic_rolls_back_and_releases_gate(storage: Arc<dyn StorageBackend>) {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    // Trigger integer division overflow panic inside a script after writing a journal.
    let exec_for_panic = exec.clone();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _ = run_fql(
            &exec_for_panic,
            "CREATE JOURNAL 2024-01-01, 500, 'BeforePanic' DEBIT @bank, CREDIT @equity;
             GET -9223372036854775808 / -1 AS bad;",
        );
    }));
    assert!(panicked.is_err(), "expected integer overflow panic");

    // Another thread must NOT deadlock on TxGate, and the journal must be rolled back.
    let exec_peer = exec.clone();
    let peer_bal = thread::spawn(move || {
        run_fql(
            &exec_peer,
            "CREATE JOURNAL 2024-01-02, 25, 'AfterPanic' DEBIT @bank, CREDIT @equity;",
        )
        .unwrap();
        get_balance(&exec_peer, "bank")
    })
    .join()
    .expect("peer thread must not deadlock or panic");

    assert_eq!(
        peer_bal,
        Decimal::from(25),
        "panicked script write must be rolled back"
    );
    assert_trial_balance_zero_sum(&exec);
}

#[test]
fn test_script_panic_rolls_back_and_releases_gate_memory() {
    verify_script_panic_rolls_back_and_releases_gate(Arc::new(InMemoryStorage::new()));
}

#[test]
fn test_script_panic_rolls_back_and_releases_gate_sqlite() {
    verify_script_panic_rolls_back_and_releases_gate(Arc::new(
        SqliteStorage::new(":memory:").unwrap(),
    ));
}

fn verify_unmatched_commit_rollback_rejected(storage: Arc<dyn StorageBackend>) {
    let exec = build_executor(storage);
    run_fql(
        &exec,
        "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
    )
    .unwrap();

    // Unmatched COMMIT inside execute_script must error and roll back earlier writes.
    let err = run_fql(
        &exec,
        "CREATE JOURNAL 2024-01-01, 100, 'Sneaky' DEBIT @bank, CREDIT @equity;
         COMMIT;",
    )
    .unwrap_err();
    assert!(matches!(
        err,
        EvaluationError::StorageError(StorageError::NoActiveTransaction)
    ));
    assert_eq!(
        get_balance(&exec, "bank"),
        Decimal::ZERO,
        "unmatched COMMIT must not persist writes"
    );

    // Unmatched ROLLBACK inside execute_script must also error and roll back earlier writes.
    let err = run_fql(
        &exec,
        "CREATE JOURNAL 2024-01-01, 100, 'SneakyRb' DEBIT @bank, CREDIT @equity;
         ROLLBACK;",
    )
    .unwrap_err();
    assert!(matches!(
        err,
        EvaluationError::StorageError(StorageError::NoActiveTransaction)
    ));
    assert_eq!(get_balance(&exec, "bank"), Decimal::ZERO);

    // Unmatched COMMIT inside execute_script_fenced with a stale token must NEVER persist.
    let tok1 = match exec
        .storage()
        .claim_idempotency_key("fenced-unmatched", 5_000, 86_400_000, 1_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected Claimed, got {other:?}"),
    };
    let _tok2 = match exec
        .storage()
        .claim_idempotency_key("fenced-unmatched", 5_000, 86_400_000, 10_000)
        .unwrap()
    {
        IdempotencyClaim::Claimed { token } => token,
        other => panic!("expected reclaim, got {other:?}"),
    };

    let stmts = lexer::parse(
        "CREATE JOURNAL 2024-01-01, 300, 'StaleUnmatched' DEBIT @bank, CREDIT @equity;
         COMMIT;",
    )
    .unwrap();
    let mut ctx = new_ctx();
    assert!(exec
        .execute_script_fenced(&mut ctx, &stmts, "fenced-unmatched", tok1, 10_100, |_| (
            "ok".to_string(),
            200
        ))
        .is_err());
    assert_eq!(
        get_balance(&exec, "bank"),
        Decimal::ZERO,
        "stale fenced worker with unmatched COMMIT must not persist writes"
    );
}

#[test]
fn test_unmatched_commit_rollback_rejected_memory() {
    verify_unmatched_commit_rollback_rejected(Arc::new(InMemoryStorage::new()));
}

#[test]
fn test_unmatched_commit_rollback_rejected_sqlite() {
    verify_unmatched_commit_rollback_rejected(Arc::new(SqliteStorage::new(":memory:").unwrap()));
}

#[test]
fn test_sqlite_multi_connection_atomic_idempotency_claim() {
    let db_path = std::env::temp_dir().join(format!(
        "dblentry_multi_conn_idem_{}.db",
        uuid::Uuid::new_v4()
    ));
    let db_path_str = db_path.to_str().unwrap().to_string();

    // Bootstrap schema & accounts via initial connection.
    {
        let storage = Arc::new(SqliteStorage::new(&db_path_str).unwrap());
        let exec = build_executor(storage);
        run_fql(
            &exec,
            "CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @equity EQUITY;",
        )
        .unwrap();
    }

    // Open 6 independent SqliteStorage connections to the same file and race on one key.
    let conn_count = 6;
    let barrier = Arc::new(Barrier::new(conn_count));
    let mut handles = Vec::new();
    for _ in 0..conn_count {
        let path = db_path_str.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let storage = Arc::new(SqliteStorage::new(&path).unwrap());
            let exec = build_executor(storage);
            barrier.wait();
            match exec
                .storage()
                .claim_idempotency_key("shared-file-key", 30_000, 86_400_000, 50_000)
                .unwrap()
            {
                IdempotencyClaim::Claimed { token } => {
                    let stmts = lexer::parse(
                        "CREATE JOURNAL 2024-05-01, 125, 'MultiConn' DEBIT @bank, CREDIT @equity;",
                    )
                    .unwrap();
                    let mut ctx = new_ctx();
                    exec.execute_script_fenced(
                        &mut ctx,
                        &stmts,
                        "shared-file-key",
                        token,
                        50_010,
                        |_| (r#"{"ok":true}"#.to_string(), 200),
                    )
                    .unwrap();
                    "claimed"
                }
                IdempotencyClaim::InFlight => "in_flight",
                IdempotencyClaim::Cached { .. } => "cached",
            }
        }));
    }

    let outcomes: Vec<&str> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        outcomes.iter().filter(|&&o| o == "claimed").count(),
        1,
        "exactly one SQLite connection must claim the key: {outcomes:?}"
    );

    // A fresh connection must see Cached and must NOT overwrite the completed row.
    let checker = Arc::new(SqliteStorage::new(&db_path_str).unwrap());
    let exec = build_executor(checker);
    assert_eq!(get_balance(&exec, "bank"), Decimal::from(125));
    assert_eq!(
        exec.storage()
            .claim_idempotency_key("shared-file-key", 30_000, 86_400_000, 51_000)
            .unwrap(),
        IdempotencyClaim::Cached {
            response_body: r#"{"ok":true}"#.to_string(),
            status_code: 200,
        }
    );

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{db_path_str}-wal"));
    let _ = std::fs::remove_file(format!("{db_path_str}-shm"));
}
