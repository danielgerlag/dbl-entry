--------------------- MODULE CrashSafeIdempotencyTrace ---------------------
(*
  Trace-validation harness for CrashSafeIdempotency.tla.

  Replays a concrete execution trace (`IdemTraceData!Trace`) captured from real
  Rust executions of the durable fenced idempotency protocol (including
  concurrent duplicates, worker crashes, lease expiration, and stale-worker
  fencing races) and uses TLC to verify that:
    1. Every recorded event is a legal transition of CrashSafeIdempotency.tla.
    2. All safety invariants (`AtMostOncePosting`, `AtomicIdempotencyLedger`,
       `ResponseMatchesLedger`, `UniqueAndBalancedJournals`) hold at every step.
    3. The trace runs to completion (`TraceCompleted`).
    4. The TLA+ model's final committed journal count matches the exact journal
       count observed in the Rust storage backend (`FinalJournalCountMatchesRust`).
*)
EXTENDS CrashSafeIdempotency, IdemTraceData

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN CASE ev.action = "ReceiveRequest"     -> ReceiveRequest(ev.w, ev.k)
            [] ev.action = "CommitSuccess"      -> CommitSuccess(ev.w)
            [] ev.action = "CommitError"        -> CommitError(ev.w)
            [] ev.action = "SendResponse"       -> SendResponse(ev.w)
            [] ev.action = "CrashWorker"        -> CrashWorker(ev.w)
            [] ev.action = "ExpireCrashedLease" -> ExpireCrashedLease(ev.k)
            [] ev.action = "ExpireSlowLease"    -> ExpireSlowLease(ev.k)
    /\ traceIdx' = traceIdx + 1

TraceSpec ==
    /\ TraceInit
    /\ [][TraceStep]_traceVars
    /\ WF_traceVars(TraceStep)

FinalJournalCountMatchesRust ==
    (traceIdx = Len(Trace) + 1) => (Len(ledger) = ExpectedLedgerCount)

TraceCompleted == <>(traceIdx = Len(Trace) + 1)

=============================================================================
