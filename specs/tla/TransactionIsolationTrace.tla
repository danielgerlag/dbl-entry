--------------------- MODULE TransactionIsolationTrace ---------------------
(*
  Trace-validation harness for TransactionIsolation.tla.

  Replays a concrete execution trace (`TxTraceData!Trace`) captured from real
  concurrent Rust executions of StatementExecutor + StorageBackend and uses TLC
  to verify that:
    1. Every recorded event is a legal transition of TransactionIsolation.tla.
    2. All safety invariants hold at every step of the real Rust execution.
    3. The trace runs to completion (`TraceCompleted`).
    4. The TLA+ model's final committed ledger balances exactly match the real
       balances queried from Rust (`FinalLedgerMatchesRust`).
*)
EXTENDS TransactionIsolation, TxTraceData

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN CASE ev.action = "BeginScript"      -> BeginScript(ev.s)
            [] ev.action = "PostJournal"      -> PostJournal(ev.s, ev.d, ev.c, ev.amt)
            [] ev.action = "ReadBalance"      -> /\ LocalBalance(ev.s, ev.a) = ev.observed
                                                 /\ ReadBalance(ev.s, ev.a)
            [] ev.action = "ExplicitBegin"    -> ExplicitBegin(ev.s)
            [] ev.action = "ExplicitCommit"   -> ExplicitCommit(ev.s)
            [] ev.action = "ExplicitRollback" -> ExplicitRollback(ev.s)
            [] ev.action = "ScriptCommit"     -> ScriptCommit(ev.s)
            [] ev.action = "ScriptAbort"      -> ScriptAbort(ev.s)
    /\ traceIdx' = traceIdx + 1

TraceSpec ==
    /\ TraceInit
    /\ [][TraceStep]_traceVars
    /\ WF_traceVars(TraceStep)

\* At the end of the trace, every account balance in the TLA+ model must match
\* the actual balance observed in the Rust storage backend.
FinalLedgerMatchesRust ==
    (traceIdx = Len(Trace) + 1) =>
        \A a \in Accounts : committedLedger[a] = ExpectedFinalLedger[a]

\* TLC fails this temporal property if ANY step in the Rust trace violates
\* the TLA+ spec (causing TraceStep to get stuck before Len(Trace) + 1).
TraceCompleted == <>(traceIdx = Len(Trace) + 1)

=============================================================================
