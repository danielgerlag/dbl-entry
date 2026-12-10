//! Lightweight TLA+ execution trace recorder for model-checking real Rust
//! protocol executions against `specs/tla/TransactionIsolation.tla` and
//! `specs/tla/CrashSafeIdempotency.tla` via TLC.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub enum TxTraceEvent {
    BeginScript {
        session: String,
    },
    PostJournal {
        session: String,
        debit: String,
        credit: String,
        amount: i64,
    },
    ReadBalance {
        session: String,
        account: String,
        observed: i64,
    },
    ExplicitBegin {
        session: String,
    },
    ExplicitCommit {
        session: String,
    },
    ExplicitRollback {
        session: String,
    },
    ScriptCommit {
        session: String,
    },
    ScriptAbort {
        session: String,
    },
}

#[derive(Default)]
pub struct TxTraceRecorder {
    events: Mutex<Vec<TxTraceEvent>>,
}

impl TxTraceRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, event: TxTraceEvent) {
        self.events.lock().unwrap().push(event);
    }

    pub fn events(&self) -> Vec<TxTraceEvent> {
        self.events.lock().unwrap().clone()
    }

    /// Render recorded events and the observed final committed ledger balances
    /// into a standalone TLA+ data module (`TxTraceData.tla`) consumed by
    /// `specs/tla/TransactionIsolationTrace.tla`.
    pub fn to_tla_module(
        &self,
        module_name: &str,
        accounts: &[&str],
        expected_final_ledger: &BTreeMap<String, i64>,
    ) -> String {
        let events = self.events();
        let mut sessions = BTreeSet::new();
        let mut amounts = BTreeSet::new();
        let mut ops_per_session: BTreeMap<String, usize> = BTreeMap::new();
        let mut cur_sp: BTreeMap<String, usize> = BTreeMap::new();
        let mut max_sp: usize = 0;

        for ev in &events {
            match ev {
                TxTraceEvent::BeginScript { session } => {
                    sessions.insert(session.clone());
                    ops_per_session.insert(session.clone(), 0);
                    cur_sp.insert(session.clone(), 0);
                }
                TxTraceEvent::PostJournal {
                    session, amount, ..
                } => {
                    sessions.insert(session.clone());
                    amounts.insert(*amount);
                    *ops_per_session.entry(session.clone()).or_insert(0) += 1;
                }
                TxTraceEvent::ReadBalance { session, .. } => {
                    sessions.insert(session.clone());
                    *ops_per_session.entry(session.clone()).or_insert(0) += 1;
                }
                TxTraceEvent::ExplicitBegin { session } => {
                    sessions.insert(session.clone());
                    *ops_per_session.entry(session.clone()).or_insert(0) += 1;
                    let d = cur_sp.entry(session.clone()).or_insert(0);
                    *d += 1;
                    if *d > max_sp {
                        max_sp = *d;
                    }
                }
                TxTraceEvent::ExplicitCommit { session }
                | TxTraceEvent::ExplicitRollback { session } => {
                    sessions.insert(session.clone());
                    *ops_per_session.entry(session.clone()).or_insert(0) += 1;
                    let d = cur_sp.entry(session.clone()).or_insert(0);
                    *d = d.saturating_sub(1);
                }
                TxTraceEvent::ScriptCommit { session } | TxTraceEvent::ScriptAbort { session } => {
                    sessions.insert(session.clone());
                }
            }
        }

        if amounts.is_empty() {
            amounts.insert(1);
        }
        let max_ops = ops_per_session.values().copied().max().unwrap_or(1).max(1);

        let sessions_lit = sessions
            .iter()
            .map(|s| format!("\"{}\"", s))
            .collect::<Vec<_>>()
            .join(", ");
        let accounts_lit = accounts
            .iter()
            .map(|a| format!("\"{}\"", a))
            .collect::<Vec<_>>()
            .join(", ");
        let amounts_lit = amounts
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(", ");

        let ledger_entries = accounts
            .iter()
            .map(|a| {
                let v = expected_final_ledger.get(*a).copied().unwrap_or(0);
                format!("\"{}\" :> {}", a, v)
            })
            .collect::<Vec<_>>()
            .join(" @@ ");

        let trace_lines = events
            .iter()
            .map(|ev| match ev {
                TxTraceEvent::BeginScript { session } => {
                    format!("    [action |-> \"BeginScript\", s |-> \"{}\"]", session)
                }
                TxTraceEvent::PostJournal {
                    session,
                    debit,
                    credit,
                    amount,
                } => format!(
                    "    [action |-> \"PostJournal\", s |-> \"{}\", d |-> \"{}\", c |-> \"{}\", amt |-> {}]",
                    session, debit, credit, amount
                ),
                TxTraceEvent::ReadBalance {
                    session,
                    account,
                    observed,
                } => format!(
                    "    [action |-> \"ReadBalance\", s |-> \"{}\", a |-> \"{}\", observed |-> {}]",
                    session, account, observed
                ),
                TxTraceEvent::ExplicitBegin { session } => {
                    format!("    [action |-> \"ExplicitBegin\", s |-> \"{}\"]", session)
                }
                TxTraceEvent::ExplicitCommit { session } => {
                    format!("    [action |-> \"ExplicitCommit\", s |-> \"{}\"]", session)
                }
                TxTraceEvent::ExplicitRollback { session } => format!(
                    "    [action |-> \"ExplicitRollback\", s |-> \"{}\"]",
                    session
                ),
                TxTraceEvent::ScriptCommit { session } => {
                    format!("    [action |-> \"ScriptCommit\", s |-> \"{}\"]", session)
                }
                TxTraceEvent::ScriptAbort { session } => {
                    format!("    [action |-> \"ScriptAbort\", s |-> \"{}\"]", session)
                }
            })
            .collect::<Vec<_>>()
            .join(",\n");

        format!(
            "---------------------------- MODULE {module_name} ----------------------------\n\
             EXTENDS Integers, Sequences, TLC\n\
             \n\
             TraceSessions == {{{sessions_lit}}}\n\
             TraceAccounts == {{{accounts_lit}}}\n\
             TraceAmounts == {{{amounts_lit}}}\n\
             TraceMaxOps == {max_ops}\n\
             TraceMaxSavepoints == {max_sp}\n\
             \n\
             ExpectedFinalLedger == {ledger_entries}\n\
             \n\
             Trace == <<\n\
             {trace_lines}\n\
             >>\n\
             =============================================================================\n"
        )
    }
}

#[derive(Debug, Clone)]
pub enum IdemTraceEvent {
    ReceiveRequest { worker: String, key: String },
    CommitSuccess { worker: String },
    CommitError { worker: String },
    SendResponse { worker: String },
    CrashWorker { worker: String },
    ExpireCrashedLease { key: String },
    ExpireSlowLease { key: String },
}

#[derive(Default)]
pub struct IdemTraceRecorder {
    events: Mutex<Vec<IdemTraceEvent>>,
}

impl IdemTraceRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, event: IdemTraceEvent) {
        self.events.lock().unwrap().push(event);
    }

    pub fn events(&self) -> Vec<IdemTraceEvent> {
        self.events.lock().unwrap().clone()
    }

    /// Render recorded idempotency protocol events and observed journal count
    /// into a standalone TLA+ data module (`IdemTraceData.tla`) consumed by
    /// `specs/tla/CrashSafeIdempotencyTrace.tla`.
    pub fn to_tla_module(&self, module_name: &str, expected_ledger_count: usize) -> String {
        let events = self.events();
        let mut workers = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut crashes: usize = 0;
        let mut stalls: usize = 0;

        for ev in &events {
            match ev {
                IdemTraceEvent::ReceiveRequest { worker, key } => {
                    workers.insert(worker.clone());
                    keys.insert(key.clone());
                }
                IdemTraceEvent::CommitSuccess { worker }
                | IdemTraceEvent::CommitError { worker }
                | IdemTraceEvent::SendResponse { worker } => {
                    workers.insert(worker.clone());
                }
                IdemTraceEvent::CrashWorker { worker } => {
                    workers.insert(worker.clone());
                    crashes += 1;
                }
                IdemTraceEvent::ExpireCrashedLease { key } => {
                    keys.insert(key.clone());
                }
                IdemTraceEvent::ExpireSlowLease { key } => {
                    keys.insert(key.clone());
                    stalls += 1;
                }
            }
        }

        let workers_lit = workers
            .iter()
            .map(|w| format!("\"{}\"", w))
            .collect::<Vec<_>>()
            .join(", ");
        let keys_lit = keys
            .iter()
            .map(|k| format!("\"{}\"", k))
            .collect::<Vec<_>>()
            .join(", ");

        let trace_lines = events
            .iter()
            .map(|ev| match ev {
                IdemTraceEvent::ReceiveRequest { worker, key } => format!(
                    "    [action |-> \"ReceiveRequest\", w |-> \"{}\", k |-> \"{}\"]",
                    worker, key
                ),
                IdemTraceEvent::CommitSuccess { worker } => {
                    format!("    [action |-> \"CommitSuccess\", w |-> \"{}\"]", worker)
                }
                IdemTraceEvent::CommitError { worker } => {
                    format!("    [action |-> \"CommitError\", w |-> \"{}\"]", worker)
                }
                IdemTraceEvent::SendResponse { worker } => {
                    format!("    [action |-> \"SendResponse\", w |-> \"{}\"]", worker)
                }
                IdemTraceEvent::CrashWorker { worker } => {
                    format!("    [action |-> \"CrashWorker\", w |-> \"{}\"]", worker)
                }
                IdemTraceEvent::ExpireCrashedLease { key } => {
                    format!("    [action |-> \"ExpireCrashedLease\", k |-> \"{}\"]", key)
                }
                IdemTraceEvent::ExpireSlowLease { key } => {
                    format!("    [action |-> \"ExpireSlowLease\", k |-> \"{}\"]", key)
                }
            })
            .collect::<Vec<_>>()
            .join(",\n");

        format!(
            "---------------------------- MODULE {module_name} ----------------------------\n\
             EXTENDS Integers, Sequences\n\
             \n\
             TraceWorkers == {{{workers_lit}}}\n\
             TraceKeys == {{{keys_lit}}}\n\
             TraceMaxCrashes == {crashes}\n\
             TraceMaxStalls == {stalls}\n\
             \n\
             ExpectedLedgerCount == {expected_ledger_count}\n\
             \n\
             Trace == <<\n\
             {trace_lines}\n\
             >>\n\
             =============================================================================\n"
        )
    }
}
