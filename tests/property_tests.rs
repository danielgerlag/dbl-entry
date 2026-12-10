use std::sync::Arc;

use dblentry::ast::AccountType;
use dblentry::evaluator::{ExpressionEvaluator, QueryVariables};
use dblentry::function_registry::{Function, FunctionRegistry};
use dblentry::functions::{
    Abs, AccountCount, Balance, Convert, CostBasis, FxRate, IncomeStatement, Lots, MarketValue,
    Max, Min, Round, Statement, TrialBalance, Units, UnrealizedGain,
};
use dblentry::lexer;
use dblentry::models::DataValue;
use dblentry::statement_executor::{ExecutionContext, StatementExecutor};
use dblentry::storage::StorageBackend;
use dblentry_memory::InMemoryStorage;
use dblentry_sqlite::SqliteStorage;
use proptest::prelude::*;
use rust_decimal::Decimal;
use time::{Date, Month};

fn build_engine(storage: Arc<dyn StorageBackend>) -> (StatementExecutor, ExecutionContext) {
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
    registry.register_function(
        "income_statement",
        Function::Scalar(Arc::new(IncomeStatement::new(storage.clone()))),
    );
    registry.register_function(
        "account_count",
        Function::Scalar(Arc::new(AccountCount::new(storage.clone()))),
    );
    registry.register_function(
        "convert",
        Function::Scalar(Arc::new(Convert::new(storage.clone()))),
    );
    registry.register_function(
        "fx_rate",
        Function::Scalar(Arc::new(FxRate::new(storage.clone()))),
    );
    registry.register_function("round", Function::Scalar(Arc::new(Round)));
    registry.register_function("abs", Function::Scalar(Arc::new(Abs)));
    registry.register_function("min", Function::Scalar(Arc::new(Min)));
    registry.register_function("max", Function::Scalar(Arc::new(Max)));
    registry.register_function(
        "units",
        Function::Scalar(Arc::new(Units::new(storage.clone()))),
    );
    registry.register_function(
        "market_value",
        Function::Scalar(Arc::new(MarketValue::new(storage.clone()))),
    );
    registry.register_function(
        "unrealized_gain",
        Function::Scalar(Arc::new(UnrealizedGain::new(storage.clone()))),
    );
    registry.register_function(
        "cost_basis",
        Function::Scalar(Arc::new(CostBasis::new(storage.clone()))),
    );
    registry.register_function(
        "lots",
        Function::Scalar(Arc::new(Lots::new(storage.clone()))),
    );

    let evaluator = Arc::new(ExpressionEvaluator::new(
        Arc::new(registry),
        storage.clone(),
    ));
    let exec = StatementExecutor::new(evaluator, storage);
    let eff_date = Date::from_calendar_date(2024, Month::January, 1).unwrap();
    let ctx = ExecutionContext::new(eff_date, QueryVariables::new());
    (exec, ctx)
}

fn setup_memory() -> (StatementExecutor, ExecutionContext) {
    build_engine(Arc::new(InMemoryStorage::new()))
}

fn setup_sqlite() -> (StatementExecutor, ExecutionContext) {
    build_engine(Arc::new(SqliteStorage::new(":memory:").unwrap()))
}

fn run_script(
    exec: &StatementExecutor,
    ctx: &mut ExecutionContext,
    fql: &str,
) -> Result<Vec<dblentry::statement_executor::ExecutionResult>, String> {
    let stmts = lexer::parse(fql).map_err(|e| format!("parse: {e}"))?;
    exec.execute_script(ctx, &stmts)
        .map_err(|e| format!("exec: {e}"))
}

fn query_money(exec: &StatementExecutor, ctx: &mut ExecutionContext, expr: &str) -> Decimal {
    let fql = format!("GET {expr} AS v;");
    let res = run_script(exec, ctx, &fql).expect("query_money failed");
    match res.last().unwrap().variables.get("v").unwrap() {
        DataValue::Money(d) => *d,
        other => panic!("expected Money for `{expr}`, got {other:?}"),
    }
}

fn assert_trial_balance_zero_sum(
    exec: &StatementExecutor,
    ctx: &mut ExecutionContext,
    date: &str,
    label: &str,
) -> Vec<(String, Decimal)> {
    let fql = format!("GET trial_balance({date}) AS tb;");
    let res = run_script(exec, ctx, &fql).expect("trial_balance query failed");
    match res.last().unwrap().variables.get("tb").unwrap() {
        DataValue::TrialBalance(items) => {
            let mut total_debit = Decimal::ZERO;
            let mut total_credit = Decimal::ZERO;
            let mut summary = Vec::new();
            for item in items {
                match item.account_type {
                    AccountType::Asset | AccountType::Expense => total_debit += item.balance,
                    AccountType::Liability | AccountType::Equity | AccountType::Income => {
                        total_credit += item.balance;
                    }
                }
                summary.push((item.account_id.to_string(), item.balance));
            }
            assert_eq!(
                total_debit, total_credit,
                "{label} ({date}): trial balance out of balance! debits={total_debit}, credits={total_credit}, items={items:?}"
            );
            summary.sort_by(|a, b| a.0.cmp(&b.0));
            summary
        }
        other => panic!("expected TrialBalance, got {other:?}"),
    }
}

fn day_offset_to_date(day_offset: u16) -> String {
    let base = Date::from_calendar_date(2024, Month::January, 1).unwrap();
    let d = base + time::Duration::days(day_offset as i64);
    format!("{:04}-{:02}-{:02}", d.year(), d.month() as u8, d.day())
}

fn cents_to_fql(cents: u32) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

const ACCOUNTS: [&str; 6] = ["bank", "loans", "payable", "equity", "revenue", "expense"];
const REGIONS: [&str; 4] = [
    "Americas/US/East",
    "Americas/US/West",
    "Americas/CA",
    "EMEA/UK",
];
const CUSTOMERS: [&str; 2] = ["Alice", "Bob"];

#[derive(Debug, Clone)]
enum LedgerOp {
    SimpleJournal {
        day: u16,
        cents: u32,
        debit_idx: usize,
        credit_idx: usize,
        region_idx: Option<usize>,
        customer_idx: Option<usize>,
    },
    MultiLegJournal {
        day: u16,
        part1_cents: u32,
        part2_cents: u32,
        debit1_idx: usize,
        debit2_idx: usize,
        credit_idx: usize,
    },
    UnbalancedJournal {
        day: u16,
        debit_cents: u32,
        credit_cents: u32,
    },
    SetRate {
        day: u16,
        bps: u32,
    },
    Distribute {
        start_month: u8,
        months: u8,
        cents: u32,
        prorate: bool,
    },
    Accrue {
        month: u8,
    },
    FailingScript {
        day: u16,
        cents: u32,
    },
}

fn ledger_op_strategy() -> impl Strategy<Value = LedgerOp> {
    prop_oneof![
        6 => (0u16..150, 1u32..50_000, 0usize..6, 0usize..6, prop::option::of(0usize..4), prop::option::of(0usize..2))
            .prop_filter("distinct accounts", |(_, _, d, c, _, _)| d != c)
            .prop_map(|(day, cents, debit_idx, credit_idx, region_idx, customer_idx)| {
                LedgerOp::SimpleJournal { day, cents, debit_idx, credit_idx, region_idx, customer_idx }
            }),
        2 => (0u16..150, 1u32..25_000, 1u32..25_000, 0usize..6, 0usize..6, 0usize..6)
            .prop_filter("distinct credit", |(_, _, _, d1, d2, c)| d1 != c && d2 != c && d1 != d2)
            .prop_map(|(day, part1_cents, part2_cents, debit1_idx, debit2_idx, credit_idx)| {
                LedgerOp::MultiLegJournal { day, part1_cents, part2_cents, debit1_idx, debit2_idx, credit_idx }
            }),
        1 => (0u16..150, 100u32..5_000, 5_001u32..10_000)
            .prop_map(|(day, debit_cents, credit_cents)| {
                LedgerOp::UnbalancedJournal { day, debit_cents, credit_cents }
            }),
        1 => (1u16..150, 100u32..1500)
            .prop_map(|(day, bps)| LedgerOp::SetRate { day, bps }),
        1 => (1u8..=4, 1u8..=3, 100u32..30_000, any::<bool>())
            .prop_map(|(start_month, months, cents, prorate)| {
                LedgerOp::Distribute { start_month, months, cents, prorate }
            }),
        1 => (1u8..=4).prop_map(|month| LedgerOp::Accrue { month }),
        1 => (0u16..150, 100u32..10_000)
            .prop_map(|(day, cents)| LedgerOp::FailingScript { day, cents }),
    ]
}

fn ledger_op_to_fql(op: &LedgerOp) -> (String, bool) {
    match op {
        LedgerOp::SimpleJournal {
            day,
            cents,
            debit_idx,
            credit_idx,
            region_idx,
            customer_idx,
        } => {
            let date = day_offset_to_date(*day);
            let amt = cents_to_fql(*cents);
            let mut dims = Vec::new();
            if let Some(ri) = region_idx {
                dims.push(format!("Region='{}'", REGIONS[*ri]));
            }
            if let Some(ci) = customer_idx {
                dims.push(format!("Customer='{}'", CUSTOMERS[*ci]));
            }
            let for_clause = if dims.is_empty() {
                String::new()
            } else {
                format!("FOR {} ", dims.join(", "))
            };
            (
                format!(
                    "CREATE JOURNAL {date}, {amt}, 'Txn' {for_clause}DEBIT @{}, CREDIT @{};",
                    ACCOUNTS[*debit_idx], ACCOUNTS[*credit_idx]
                ),
                true,
            )
        }
        LedgerOp::MultiLegJournal {
            day,
            part1_cents,
            part2_cents,
            debit1_idx,
            debit2_idx,
            credit_idx,
        } => {
            let date = day_offset_to_date(*day);
            let total = cents_to_fql(part1_cents + part2_cents);
            let p1 = cents_to_fql(*part1_cents);
            let p2 = cents_to_fql(*part2_cents);
            (
                format!(
                    "CREATE JOURNAL {date}, {total}, 'Multi' DEBIT @{} {p1}, DEBIT @{} {p2}, CREDIT @{} {total};",
                    ACCOUNTS[*debit1_idx], ACCOUNTS[*debit2_idx], ACCOUNTS[*credit_idx]
                ),
                true,
            )
        }
        LedgerOp::UnbalancedJournal {
            day,
            debit_cents,
            credit_cents,
        } => {
            let date = day_offset_to_date(*day);
            let d = cents_to_fql(*debit_cents);
            let c = cents_to_fql(*credit_cents);
            (
                format!("CREATE JOURNAL {date}, {d}, 'Bad' DEBIT @bank {d}, CREDIT @equity {c};"),
                false,
            )
        }
        LedgerOp::SetRate { day, bps } => {
            let date = day_offset_to_date(*day);
            let rate = format!("0.{:04}", bps);
            (format!("SET RATE prime {rate} {date};"), true)
        }
        LedgerOp::Distribute {
            start_month,
            months,
            cents,
            prorate,
        } => {
            let start = format!("2024-{:02}-01", start_month);
            let end_month = (*start_month + *months - 1).min(12);
            let end_day = match end_month {
                2 => 29,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            let end = format!("2024-{:02}-{:02}", end_month, end_day);
            let amt = cents_to_fql(*cents);
            let prorate_kw = if *prorate { " PRORATE" } else { "" };
            (
                format!(
                    "DISTRIBUTE {amt} FROM {start} TO {end} PERIOD MONTHLY{prorate_kw} DESCRIPTION 'Dist' DEBIT @expense, CREDIT @bank;"
                ),
                true,
            )
        }
        LedgerOp::Accrue { month } => {
            let start = format!("2024-{:02}-01", month);
            let end_day = match month {
                2 => 29,
                4 => 30,
                _ => 31,
            };
            let end = format!("2024-{:02}-{:02}", month, end_day);
            let post = format!("2024-{:02}-01", month + 1);
            (
                format!(
                    "ACCRUE @loans FROM {start} TO {end} WITH RATE prime COMPOUND DAILY BY Customer INTO JOURNAL {post}, 'Interest' DEBIT @loans, CREDIT @revenue;"
                ),
                true,
            )
        }
        LedgerOp::FailingScript { day, cents } => {
            let date = day_offset_to_date(*day);
            let amt = cents_to_fql(*cents);
            (
                format!(
                    "CREATE JOURNAL {date}, {amt}, 'WillRollback' DEBIT @bank, CREDIT @equity; \
                     CREATE JOURNAL {date}, {amt}, 'MissingAcct' DEBIT @nonexistent, CREDIT @bank;"
                ),
                false,
            )
        }
    }
}

const LEDGER_BOOTSTRAP: &str = "
    CREATE ACCOUNT @bank ASSET;
    CREATE ACCOUNT @loans ASSET;
    CREATE ACCOUNT @payable LIABILITY;
    CREATE ACCOUNT @equity EQUITY;
    CREATE ACCOUNT @revenue INCOME;
    CREATE ACCOUNT @expense EXPENSE;
    CREATE RATE prime;
    SET RATE prime 0.05 2024-01-01;
";

#[derive(Debug, Clone)]
enum LotOp {
    Buy {
        units: u32,
        price_cents: u32,
        portfolio: Option<usize>,
    },
    Sell {
        units: u32,
        price_cents: u32,
        method: u8,
        portfolio: Option<usize>,
    },
    Split {
        new_n: u32,
        old_n: u32,
    },
    SetPrice {
        price_cents: u32,
    },
}

const PORTFOLIOS: [&str; 2] = ["Growth", "Value"];

fn lot_op_strategy() -> impl Strategy<Value = LotOp> {
    prop_oneof![
        5 => (1u32..50, 100u32..50_000, prop::option::of(0usize..2))
            .prop_map(|(units, price_cents, portfolio)| LotOp::Buy { units, price_cents, portfolio }),
        4 => (1u32..60, 100u32..50_000, 0u8..3, prop::option::of(0usize..2))
            .prop_map(|(units, price_cents, method, portfolio)| LotOp::Sell { units, price_cents, method, portfolio }),
        1 => prop_oneof![Just((2u32, 1u32)), Just((4u32, 1u32)), Just((1u32, 2u32))]
            .prop_map(|(new_n, old_n)| LotOp::Split { new_n, old_n }),
        1 => (100u32..50_000).prop_map(|price_cents| LotOp::SetPrice { price_cents }),
    ]
}

const LOT_BOOTSTRAP: &str = "
    CREATE RATE AAPL;
    SET RATE AAPL 100.00 2024-01-01;
    CREATE ACCOUNT @bank ASSET;
    CREATE ACCOUNT @equity EQUITY;
    CREATE ACCOUNT @aapl ASSET UNITS 'AAPL';
    CREATE ACCOUNT @realized INCOME;
    CREATE JOURNAL 2024-01-01, 10000000, 'Seed' DEBIT @bank, CREDIT @equity;
";

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    /// Stateful + differential property test:
    /// Runs random sequences of journals, multi-leg journals, unbalanced rejections,
    /// rate changes, DISTRIBUTE, ACCRUE, and failing scripts against both InMemoryStorage
    /// and SqliteStorage, verifying zero-sum trial balance, hierarchical dimension rollups,
    /// statement consistency, and backend equivalence.
    #[test]
    fn prop_double_entry_and_differential_ledger_ops(
        ops in prop::collection::vec(ledger_op_strategy(), 5..25)
    ) {
        let (mem_exec, mut mem_ctx) = setup_memory();
        let (sql_exec, mut sql_ctx) = setup_sqlite();

        run_script(&mem_exec, &mut mem_ctx, LEDGER_BOOTSTRAP).unwrap();
        run_script(&sql_exec, &mut sql_ctx, LEDGER_BOOTSTRAP).unwrap();

        for op in &ops {
            let (fql, expected_ok) = ledger_op_to_fql(op);
            let mem_res = run_script(&mem_exec, &mut mem_ctx, &fql);
            let sql_res = run_script(&sql_exec, &mut sql_ctx, &fql);

            prop_assert_eq!(
                mem_res.is_ok(),
                expected_ok,
                "memory unexpected outcome for `{}`: {:?}",
                fql,
                mem_res
            );
            prop_assert_eq!(
                sql_res.is_ok(),
                expected_ok,
                "sqlite unexpected outcome for `{}`: {:?}",
                fql,
                sql_res
            );
        }

        for checkpoint in ["2024-02-15", "2024-04-30", "2024-12-31"] {
            let mem_tb = assert_trial_balance_zero_sum(&mem_exec, &mut mem_ctx, checkpoint, "memory");
            let sql_tb = assert_trial_balance_zero_sum(&sql_exec, &mut sql_ctx, checkpoint, "sqlite");
            prop_assert_eq!(mem_tb, sql_tb, "trial balance mismatch at {}", checkpoint);
        }

        // Hierarchical dimension rollup invariants + backend parity
        for acct in ACCOUNTS {
            let mem_us = query_money(&mem_exec, &mut mem_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas/US')"));
            let mem_east = query_money(&mem_exec, &mut mem_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas/US/East')"));
            let mem_west = query_money(&mem_exec, &mut mem_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas/US/West')"));
            let mem_ca = query_money(&mem_exec, &mut mem_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas/CA')"));
            let mem_amer = query_money(&mem_exec, &mut mem_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas')"));

            prop_assert_eq!(mem_us, mem_east + mem_west, "US rollup mismatch on @{}", acct);
            prop_assert_eq!(mem_amer, mem_us + mem_ca, "Americas rollup mismatch on @{}", acct);

            let sql_amer = query_money(&sql_exec, &mut sql_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas')"));
            let sql_us = query_money(&sql_exec, &mut sql_ctx, &format!("balance(@{acct}, 2024-12-31, Region='Americas/US')"));
            prop_assert_eq!(mem_amer, sql_amer, "memory vs sqlite Americas rollup mismatch on @{}", acct);
            prop_assert_eq!(mem_us, sql_us, "memory vs sqlite US rollup mismatch on @{}", acct);

            // Statement final running balance matches account balance
            let mem_bal = query_money(&mem_exec, &mut mem_ctx, &format!("balance(@{acct}, 2024-12-31)"));
            let stmt_res = run_script(&mem_exec, &mut mem_ctx, &format!("GET statement(@{acct}, 2024-01-01, 2024-12-31) AS s;")).unwrap();
            if let DataValue::Statement(rows) = &stmt_res[0].variables["s"] {
                let closing = rows.last().map(|r| r.balance).unwrap_or(Decimal::ZERO);
                prop_assert_eq!(closing, mem_bal, "statement closing balance mismatch on @{}", acct);
            }
            let sql_stmt_res = run_script(&sql_exec, &mut sql_ctx, &format!("GET statement(@{acct}, 2024-01-01, 2024-12-31) AS s;")).unwrap();
            if let DataValue::Statement(rows) = &sql_stmt_res[0].variables["s"] {
                let closing = rows.last().map(|r| r.balance).unwrap_or(Decimal::ZERO);
                prop_assert_eq!(closing, mem_bal, "sqlite statement closing balance mismatch on @{}", acct);
            }
        }
    }

    /// Stateful + differential lot/unit property test:
    /// Exercises Buy, Sell (FIFO / LIFO / AVERAGE, including oversell errors),
    /// Split, and price updates across Memory and SQLite.
    #[test]
    fn prop_unit_lots_sell_split_differential(
        ops in prop::collection::vec(lot_op_strategy(), 5..20)
    ) {
        let (mem_exec, mut mem_ctx) = setup_memory();
        let (sql_exec, mut sql_ctx) = setup_sqlite();

        run_script(&mem_exec, &mut mem_ctx, LOT_BOOTSTRAP).unwrap();
        run_script(&sql_exec, &mut sql_ctx, LOT_BOOTSTRAP).unwrap();

        for (step, op) in ops.iter().enumerate() {
            let date = day_offset_to_date((step as u16) * 3 + 2);
            let fql = match op {
                LotOp::Buy { units, price_cents, portfolio } => {
                    let price = cents_to_fql(*price_cents);
                    let total = cents_to_fql(units * price_cents);
                    let for_clause = match portfolio {
                        Some(p) => format!("FOR Portfolio='{}' ", PORTFOLIOS[*p]),
                        None => String::new(),
                    };
                    format!(
                        "CREATE JOURNAL {date}, {total}, 'Buy' {for_clause}DEBIT @aapl {units} UNITS AT {price}, CREDIT @bank;"
                    )
                }
                LotOp::Sell { units, price_cents, method, portfolio } => {
                    let price = cents_to_fql(*price_cents);
                    let method_str = match method {
                        0 => "FIFO",
                        1 => "LIFO",
                        _ => "AVERAGE",
                    };
                    let for_clause = match portfolio {
                        Some(p) => format!("FOR Portfolio='{}' ", PORTFOLIOS[*p]),
                        None => String::new(),
                    };
                    format!(
                        "SELL {units} UNITS OF @aapl AT {price} ON {date} {for_clause}METHOD {method_str} PROCEEDS @bank GAIN_LOSS @realized DESCRIPTION 'Sell';"
                    )
                }
                LotOp::Split { new_n, old_n } => {
                    format!("SPLIT @aapl {new_n} FOR {old_n} {date};")
                }
                LotOp::SetPrice { price_cents } => {
                    let price = cents_to_fql(*price_cents);
                    format!("SET RATE AAPL {price} {date};")
                }
            };

            let mem_res = run_script(&mem_exec, &mut mem_ctx, &fql);
            let sql_res = run_script(&sql_exec, &mut sql_ctx, &fql);

            prop_assert_eq!(
                mem_res.is_ok(),
                sql_res.is_ok(),
                "step {} backend outcome divergence on `{}`: mem={:?}, sql={:?}",
                step,
                fql,
                mem_res,
                sql_res
            );
        }

        // Trial balance invariant and cross-backend parity
        let mem_tb = assert_trial_balance_zero_sum(&mem_exec, &mut mem_ctx, "2024-12-31", "memory-lots");
        let sql_tb = assert_trial_balance_zero_sum(&sql_exec, &mut sql_ctx, "2024-12-31", "sqlite-lots");
        prop_assert_eq!(mem_tb, sql_tb, "trial balance diverged on unit accounts");

        // Total units, non-negativity, and lot reconciliation
        let mem_units = query_money(&mem_exec, &mut mem_ctx, "units(@aapl, 2024-12-31)");
        let sql_units = query_money(&sql_exec, &mut sql_ctx, "units(@aapl, 2024-12-31)");
        prop_assert!(mem_units >= Decimal::ZERO, "negative units: {}", mem_units);
        prop_assert_eq!(mem_units, sql_units, "units() diverged: mem={}, sql={}", mem_units, sql_units);

        for (name, exec, ctx) in [("memory", &mem_exec, &mut mem_ctx), ("sqlite", &sql_exec, &mut sql_ctx)] {
            let res = run_script(exec, ctx, "GET lots(@aapl, 2024-12-31) AS l;").unwrap();
            if let DataValue::Lots(lots) = &res[0].variables["l"] {
                let sum_units: Decimal = lots.iter().map(|l| l.units).sum();
                prop_assert!(lots.iter().all(|l| l.units > Decimal::ZERO), "{}: non-positive open lot", name);
                prop_assert_eq!(sum_units, mem_units, "{}: sum(lots.units) != units()", name);
            } else {
                prop_assert!(false, "expected Lots");
            }
        }

        let mem_mv = query_money(&mem_exec, &mut mem_ctx, "market_value(@aapl, 2024-12-31)");
        let sql_mv = query_money(&sql_exec, &mut sql_ctx, "market_value(@aapl, 2024-12-31)");
        prop_assert_eq!(mem_mv, sql_mv, "market_value() diverged");

        let mem_ug = query_money(&mem_exec, &mut mem_ctx, "unrealized_gain(@aapl, 2024-12-31)");
        let sql_ug = query_money(&sql_exec, &mut sql_ctx, "unrealized_gain(@aapl, 2024-12-31)");
        prop_assert_eq!(mem_ug, sql_ug, "unrealized_gain() diverged");
    }

    /// Rollback atomicity property test:
    /// After arbitrary committed state, a multi-statement script that mutates journals,
    /// rates, and lots before failing must leave every balance and lot unchanged.
    #[test]
    fn prop_rollback_atomicity_differential(
        seed_ops in prop::collection::vec(lot_op_strategy(), 1..8),
        fail_buy_units in 1u32..20,
        fail_buy_price in 100u32..5000,
        fail_amt in 100u32..5000,
    ) {
        let (mem_exec, mut mem_ctx) = setup_memory();
        let (sql_exec, mut sql_ctx) = setup_sqlite();

        run_script(&mem_exec, &mut mem_ctx, LOT_BOOTSTRAP).unwrap();
        run_script(&sql_exec, &mut sql_ctx, LOT_BOOTSTRAP).unwrap();

        for (step, op) in seed_ops.iter().enumerate() {
            let date = day_offset_to_date((step as u16) * 2 + 2);
            let fql = match op {
                LotOp::Buy { units, price_cents, .. } => {
                    let price = cents_to_fql(*price_cents);
                    let total = cents_to_fql(units * price_cents);
                    format!("CREATE JOURNAL {date}, {total}, 'SeedBuy' DEBIT @aapl {units} UNITS AT {price}, CREDIT @bank;")
                }
                LotOp::Sell { units, price_cents, .. } => {
                    let price = cents_to_fql(*price_cents);
                    format!("SELL {units} UNITS OF @aapl AT {price} ON {date} METHOD FIFO PROCEEDS @bank GAIN_LOSS @realized DESCRIPTION 'SeedSell';")
                }
                LotOp::Split { new_n, old_n } => format!("SPLIT @aapl {new_n} FOR {old_n} {date};"),
                LotOp::SetPrice { price_cents } => format!("SET RATE AAPL {} {date};", cents_to_fql(*price_cents)),
            };
            let _ = run_script(&mem_exec, &mut mem_ctx, &fql);
            let _ = run_script(&sql_exec, &mut sql_ctx, &fql);
        }

        let before_mem_tb = assert_trial_balance_zero_sum(&mem_exec, &mut mem_ctx, "2024-12-31", "before-mem");
        let before_sql_tb = assert_trial_balance_zero_sum(&sql_exec, &mut sql_ctx, "2024-12-31", "before-sql");
        let before_mem_units = query_money(&mem_exec, &mut mem_ctx, "units(@aapl, 2024-12-31)");
        let before_sql_units = query_money(&sql_exec, &mut sql_ctx, "units(@aapl, 2024-12-31)");

        let buy_total = cents_to_fql(fail_buy_units * fail_buy_price);
        let buy_price = cents_to_fql(fail_buy_price);
        let cash_amt = cents_to_fql(fail_amt);
        let failing_script = format!(
            "CREATE JOURNAL 2024-10-01, {cash_amt}, 'TempCash' DEBIT @bank, CREDIT @equity; \
             CREATE JOURNAL 2024-10-02, {buy_total}, 'TempBuy' DEBIT @aapl {fail_buy_units} UNITS AT {buy_price}, CREDIT @bank; \
             SET RATE AAPL 999.99 2024-10-03; \
             CREATE JOURNAL 2024-10-04, 100, 'Boom' DEBIT @missing_acct, CREDIT @bank;"
        );

        prop_assert!(run_script(&mem_exec, &mut mem_ctx, &failing_script).is_err());
        prop_assert!(run_script(&sql_exec, &mut sql_ctx, &failing_script).is_err());

        let after_mem_tb = assert_trial_balance_zero_sum(&mem_exec, &mut mem_ctx, "2024-12-31", "after-mem");
        let after_sql_tb = assert_trial_balance_zero_sum(&sql_exec, &mut sql_ctx, "2024-12-31", "after-sql");
        let after_mem_units = query_money(&mem_exec, &mut mem_ctx, "units(@aapl, 2024-12-31)");
        let after_sql_units = query_money(&sql_exec, &mut sql_ctx, "units(@aapl, 2024-12-31)");

        prop_assert_eq!(before_mem_tb, after_mem_tb, "memory trial balance changed after rollback");
        prop_assert_eq!(before_sql_tb, after_sql_tb, "sqlite trial balance changed after rollback");
        prop_assert_eq!(before_mem_units, after_mem_units, "memory units changed after rollback");
        prop_assert_eq!(before_sql_units, after_sql_units, "sqlite units changed after rollback");
    }

    /// Multi-entity isolation property test:
    /// Interleaved postings across two entities must remain strictly isolated
    /// and balanced on both Memory and SQLite.
    #[test]
    fn prop_entity_isolation_differential(
        ops_a in prop::collection::vec((0u16..100, 100u32..10_000), 1..10),
        ops_b in prop::collection::vec((0u16..100, 100u32..10_000), 1..10),
    ) {
        let (mem_exec, mut mem_ctx) = setup_memory();
        let (sql_exec, mut sql_ctx) = setup_sqlite();

        let init = "
            CREATE ENTITY 'ent_a';
            CREATE ENTITY 'ent_b';
            USE ENTITY 'ent_a';
            CREATE ACCOUNT @bank ASSET;
            CREATE ACCOUNT @equity EQUITY;
            USE ENTITY 'ent_b';
            CREATE ACCOUNT @bank ASSET;
            CREATE ACCOUNT @equity EQUITY;
        ";
        run_script(&mem_exec, &mut mem_ctx, init).unwrap();
        run_script(&sql_exec, &mut sql_ctx, init).unwrap();

        let mut expected_a = Decimal::ZERO;
        let mut expected_b = Decimal::ZERO;

        let max_len = ops_a.len().max(ops_b.len());
        for i in 0..max_len {
            if let Some((day, cents)) = ops_a.get(i) {
                let date = day_offset_to_date(*day);
                let amt = cents_to_fql(*cents);
                let fql = format!("USE ENTITY 'ent_a'; CREATE JOURNAL {date}, {amt}, 'A' DEBIT @bank, CREDIT @equity;");
                run_script(&mem_exec, &mut mem_ctx, &fql).unwrap();
                run_script(&sql_exec, &mut sql_ctx, &fql).unwrap();
                expected_a += Decimal::new(*cents as i64, 2);
            }
            if let Some((day, cents)) = ops_b.get(i) {
                let date = day_offset_to_date(*day);
                let amt = cents_to_fql(*cents);
                let fql = format!("USE ENTITY 'ent_b'; CREATE JOURNAL {date}, {amt}, 'B' DEBIT @bank, CREDIT @equity;");
                run_script(&mem_exec, &mut mem_ctx, &fql).unwrap();
                run_script(&sql_exec, &mut sql_ctx, &fql).unwrap();
                expected_b += Decimal::new(*cents as i64, 2);
            }
        }

        for (ent, expected) in [("ent_a", expected_a), ("ent_b", expected_b)] {
            run_script(&mem_exec, &mut mem_ctx, &format!("USE ENTITY '{ent}';")).unwrap();
            run_script(&sql_exec, &mut sql_ctx, &format!("USE ENTITY '{ent}';")).unwrap();

            let mem_bal = query_money(&mem_exec, &mut mem_ctx, "balance(@bank, 2024-12-31)");
            let sql_bal = query_money(&sql_exec, &mut sql_ctx, "balance(@bank, 2024-12-31)");
            prop_assert_eq!(mem_bal, expected, "memory entity {} balance mismatch", ent);
            prop_assert_eq!(sql_bal, expected, "sqlite entity {} balance mismatch", ent);

            assert_trial_balance_zero_sum(&mem_exec, &mut mem_ctx, "2024-12-31", ent);
            assert_trial_balance_zero_sum(&sql_exec, &mut sql_ctx, "2024-12-31", ent);
        }
    }
}

/// Optional differential property test including PostgreSQL (runs with `cargo test -- --include-ignored`).
#[test]
#[ignore]
fn prop_differential_postgres_vs_memory_and_sqlite() {
    use dblentry_postgres::PostgresStorage;
    use proptest::test_runner::{Config, TestRunner};

    let conn_str = std::env::var("DBLENTRY_TEST_POSTGRES_URL").unwrap_or_else(|_| {
        "host=localhost user=dblentry password=dblentry dbname=dblentry".to_string()
    });
    if postgres::Client::connect(&conn_str, postgres::NoTls).is_err() {
        eprintln!("Skipping PostgreSQL property test: no connection available");
        return;
    }

    let mut runner = TestRunner::new(Config::with_cases(10));
    runner
        .run(&prop::collection::vec(ledger_op_strategy(), 5..15), |ops| {
            let mut client = postgres::Client::connect(&conn_str, postgres::NoTls).unwrap();
            client
                .batch_execute(
                    "DROP TABLE IF EXISTS lot_dimensions, lots, ledger_entry_dimensions, ledger_entries, journal_dimensions, journals, rates, accounts, entities, sequence_counter CASCADE;",
                )
                .unwrap();
            drop(client);

            let (mem_exec, mut mem_ctx) = setup_memory();
            let (sql_exec, mut sql_ctx) = setup_sqlite();
            let (pg_exec, mut pg_ctx) = build_engine(Arc::new(PostgresStorage::new(&conn_str).unwrap()));

            run_script(&mem_exec, &mut mem_ctx, LEDGER_BOOTSTRAP).unwrap();
            run_script(&sql_exec, &mut sql_ctx, LEDGER_BOOTSTRAP).unwrap();
            run_script(&pg_exec, &mut pg_ctx, LEDGER_BOOTSTRAP).unwrap();

            for op in &ops {
                let (fql, expected_ok) = ledger_op_to_fql(op);
                let mem_res = run_script(&mem_exec, &mut mem_ctx, &fql);
                let sql_res = run_script(&sql_exec, &mut sql_ctx, &fql);
                let pg_res = run_script(&pg_exec, &mut pg_ctx, &fql);
                prop_assert_eq!(mem_res.is_ok(), expected_ok);
                prop_assert_eq!(sql_res.is_ok(), expected_ok);
                prop_assert_eq!(pg_res.is_ok(), expected_ok);
            }

            let mem_tb = assert_trial_balance_zero_sum(&mem_exec, &mut mem_ctx, "2024-12-31", "mem");
            let sql_tb = assert_trial_balance_zero_sum(&sql_exec, &mut sql_ctx, "2024-12-31", "sql");
            let pg_tb = assert_trial_balance_zero_sum(&pg_exec, &mut pg_ctx, "2024-12-31", "pg");
            prop_assert_eq!(mem_tb.clone(), sql_tb);
            prop_assert_eq!(mem_tb, pg_tb);
            Ok(())
        })
        .unwrap();
}
