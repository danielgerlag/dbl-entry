------------------------ MODULE CrashSafeIdempotency ------------------------
(*
  Formal specification of DblEntry's crash-safe transactional idempotency
  protocol (protecting POST /api/v1/fql and mutating endpoints with
  Idempotency-Key).

  Protocol overview:
    1. Claim phase (DB tx 1):
       - Look up key k in the persistent idempotency_keys table.
       - If status = "completed": return cached response (HTTP 208) immediately.
       - If status = "pending" and lease not expired (clock < leaseUntil):
         return HTTP 409 Conflict (request in flight).
       - If missing OR lease expired (previous handler crashed/stalled):
         atomically claim k with a new monotonic fencingToken and leaseUntil.
    2. Execute & Commit phase (DB tx 2 — single atomic DB transaction):
       - Post the balanced ledger journal AND update idempotency_keys[k] to
         status = "completed" inside the SAME database transaction, guarded by
         `WHERE fencing_token = myToken AND status = 'pending'`.
       - If the fencing token no longer matches (e.g. this worker stalled past
         its lease and another worker reclaimed the key), DB tx 2 aborts
         cleanly without posting a duplicate journal.
       - Deterministic execution/parse errors are also recorded atomically on
         both JSON and non-JSON paths so keys are never stranded in "pending".
    3. Respond phase:
       - Deliver response to client. A crash after DB tx 2 commits and before
         the HTTP response arrives is safe: client retry hits the completed
         row and receives the exact cached response.

  Key safety properties verified by TLC:
    - AtMostOncePosting:       at most one journal is ever posted per key,
                               even across concurrent duplicates, stalled
                               workers, lease expirations, and crashes.
    - AtomicIdempotencyLedger: a journal exists for key k iff idemTable[k] is
                               committed with outcome = "ok" and matching ID.
    - ResponseMatchesLedger:   every "ok" response observed by a client
                               corresponds to the exact committed journal.
    - UniqueJournalIds:        no two committed journals share an ID.

  Key liveness property verified by TLC:
    - EventualResolution:      once a key is claimed, it eventually reaches
                               "completed" (never permanently wedged in
                               "pending" after a crash).
*)
EXTENDS Integers, Sequences, FiniteSets, TLC

CONSTANTS
    Workers,        \* Concurrent request handlers, e.g. {"w1", "w2"}
    Keys,           \* Client idempotency keys, e.g. {"k1", "k2"}
    MaxCrashes,     \* Maximum worker crashes modeled, e.g. 1
    MaxStalls       \* Maximum premature lease expirations while a worker is still alive

ASSUME
    /\ Workers # {}
    /\ Keys # {}
    /\ MaxCrashes \in Nat
    /\ MaxStalls \in Nat

VARIABLES
    nextToken,      \* Nat: monotonic fencing token generator
    nextJournalId,  \* Nat: monotonic journal ID generator
    crashesLeft,    \* 0..MaxCrashes: remaining crash budget
    stallsLeft,     \* 0..MaxStalls: remaining premature-lease-expiry budget
    ledger,         \* Seq of [id: Nat, key: Keys, debit: Str, credit: Str, amt: Nat]
    idemTable,      \* [Keys -> record]: persistent DB idempotency_keys table
    worker,         \* [Workers -> record]: ephemeral in-memory handler state
    clientResponses \* [Keys -> SUBSET [outcome: {"ok", "err"}, journalId: Nat]]

vars == <<
    nextToken, nextJournalId, crashesLeft, stallsLeft,
    ledger, idemTable, worker, clientResponses
>>

-----------------------------------------------------------------------------
(* Constants & initial state *)

EmptyIdemRow ==
    [status |-> "none", token |-> 0, leaseExpired |-> FALSE, outcome |-> "none", journalId |-> 0]

IdleWorker ==
    [pc |-> "idle", key |-> "none", token |-> 0, outcome |-> "none", journalId |-> 0]

OwnerAlive(k) ==
    \E w \in Workers :
        /\ worker[w].pc = "claimed"
        /\ worker[w].key = k
        /\ worker[w].token = idemTable[k].token

Init ==
    /\ nextToken       = 1
    /\ nextJournalId   = 1
    /\ crashesLeft     = MaxCrashes
    /\ stallsLeft      = MaxStalls
    /\ ledger          = <<>>
    /\ idemTable       = [k \in Keys |-> EmptyIdemRow]
    /\ worker          = [w \in Workers |-> IdleWorker]
    /\ clientResponses = [k \in Keys |-> {}]

-----------------------------------------------------------------------------
(* Actions *)

\* Client request arrives at idle worker w for key k (DB tx 1: check or claim).
ReceiveRequest(w, k) ==
    /\ worker[w].pc = "idle"
    /\ LET row == idemTable[k]
       IN IF row.status = "completed" THEN
            \* Cached hit (HTTP 208): immediately return persisted outcome.
            /\ clientResponses' = [clientResponses EXCEPT ![k] =
                    @ \cup {[outcome |-> row.outcome, journalId |-> row.journalId]}]
            /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft, stallsLeft,
                           ledger, idemTable, worker>>
          ELSE IF row.status = "pending" /\ ~row.leaseExpired THEN
            \* Live in-flight lease: reject with 409 Conflict; client will retry.
            /\ UNCHANGED vars
          ELSE
            \* Unclaimed OR previous lease expired: atomically claim with fresh fencing token.
            /\ idemTable' = [idemTable EXCEPT ![k] =
                    [status       |-> "pending",
                     token        |-> nextToken,
                     leaseExpired |-> FALSE,
                     outcome      |-> "none",
                     journalId    |-> 0]]
            /\ worker' = [worker EXCEPT ![w] =
                    [pc        |-> "claimed",
                     key       |-> k,
                     token     |-> nextToken,
                     outcome   |-> "none",
                     journalId |-> 0]]
            /\ nextToken' = nextToken + 1
            /\ UNCHANGED <<nextJournalId, crashesLeft, stallsLeft, ledger, clientResponses>>

\* Worker w executes the ledger mutation and commits BOTH the journal and the
\* completed idempotency record in a SINGLE atomic DB transaction, fenced by token.
CommitSuccess(w) ==
    /\ worker[w].pc = "claimed"
    /\ LET k   == worker[w].key
           tok == worker[w].token
           row == idemTable[k]
       IN IF row.status = "pending" /\ row.token = tok THEN
            \* Fencing check passed: atomically post journal + mark completed.
            LET jid == nextJournalId
                j   == [id |-> jid, key |-> k, debit |-> "bank", credit |-> "equity", amt |-> 1]
            IN /\ ledger'        = Append(ledger, j)
               /\ nextJournalId' = jid + 1
               /\ idemTable'     = [idemTable EXCEPT ![k] =
                        [status       |-> "completed",
                         token        |-> tok,
                         leaseExpired |-> FALSE,
                         outcome      |-> "ok",
                         journalId    |-> jid]]
               /\ worker'        = [worker EXCEPT ![w] =
                        [pc        |-> "committed",
                         key       |-> k,
                         token     |-> tok,
                         outcome   |-> "ok",
                         journalId |-> jid]]
               /\ UNCHANGED <<nextToken, crashesLeft, stallsLeft, clientResponses>>
          ELSE
            \* Stale worker (lease expired & reclaimed by peer): fencing check
            \* rejects DB tx 2 and rolls back without touching ledger.
            /\ worker' = [worker EXCEPT ![w] = IdleWorker]
            /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft, stallsLeft,
                           ledger, idemTable, clientResponses>>

\* Worker w encounters a deterministic validation/parse error and atomically
\* records the error outcome (for both JSON and non-JSON callers), fenced by token.
CommitError(w) ==
    /\ worker[w].pc = "claimed"
    /\ LET k   == worker[w].key
           tok == worker[w].token
           row == idemTable[k]
       IN IF row.status = "pending" /\ row.token = tok THEN
            /\ idemTable' = [idemTable EXCEPT ![k] =
                    [status       |-> "completed",
                     token        |-> tok,
                     leaseExpired |-> FALSE,
                     outcome      |-> "err",
                     journalId    |-> 0]]
            /\ worker'    = [worker EXCEPT ![w] =
                    [pc        |-> "committed",
                     key       |-> k,
                     token     |-> tok,
                     outcome   |-> "err",
                     journalId |-> 0]]
            /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft, stallsLeft,
                           ledger, clientResponses>>
          ELSE
            \* Stale fencing token: abort cleanly.
            /\ worker' = [worker EXCEPT ![w] = IdleWorker]
            /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft, stallsLeft,
                           ledger, idemTable, clientResponses>>

\* Worker delivers HTTP response to the client and becomes idle.
SendResponse(w) ==
    /\ worker[w].pc = "committed"
    /\ LET k == worker[w].key
       IN /\ clientResponses' = [clientResponses EXCEPT ![k] =
                @ \cup {[outcome |-> worker[w].outcome, journalId |-> worker[w].journalId]}]
          /\ worker' = [worker EXCEPT ![w] = IdleWorker]
          /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft, stallsLeft,
                         ledger, idemTable>>

\* Worker crashes mid-flight (either while holding a pending lease OR after DB
\* commit before sending the HTTP response).
CrashWorker(w) ==
    /\ crashesLeft > 0
    /\ worker[w].pc \in {"claimed", "committed"}
    /\ crashesLeft' = crashesLeft - 1
    /\ worker'      = [worker EXCEPT ![w] = IdleWorker]
    /\ UNCHANGED <<nextToken, nextJournalId, stallsLeft, ledger, idemTable, clientResponses>>

\* Lease expires after the owning worker crashed (unbounded; always enabled when orphaned).
ExpireCrashedLease(k) ==
    /\ idemTable[k].status = "pending"
    /\ ~idemTable[k].leaseExpired
    /\ ~OwnerAlive(k)
    /\ idemTable' = [idemTable EXCEPT ![k].leaseExpired = TRUE]
    /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft, stallsLeft,
                   ledger, worker, clientResponses>>

\* Lease expires prematurely while the owning worker is still alive (GC pause / slow DB).
\* Directly exercises the fencing-token race between two concurrent live workers.
ExpireSlowLease(k) ==
    /\ stallsLeft > 0
    /\ idemTable[k].status = "pending"
    /\ ~idemTable[k].leaseExpired
    /\ OwnerAlive(k)
    /\ stallsLeft' = stallsLeft - 1
    /\ idemTable'  = [idemTable EXCEPT ![k].leaseExpired = TRUE]
    /\ UNCHANGED <<nextToken, nextJournalId, crashesLeft,
                   ledger, worker, clientResponses>>

Next ==
    \/ \E w \in Workers, k \in Keys : ReceiveRequest(w, k)
    \/ \E w \in Workers : CommitSuccess(w)
    \/ \E w \in Workers : CommitError(w)
    \/ \E w \in Workers : SendResponse(w)
    \/ \E w \in Workers : CrashWorker(w)
    \/ \E k \in Keys : ExpireCrashedLease(k)
    \/ \E k \in Keys : ExpireSlowLease(k)

\* Fairness: non-fault progress happens whenever enabled so pending keys resolve.
Fairness ==
    /\ \A k \in Keys : WF_vars(ExpireCrashedLease(k))
    /\ \A w \in Workers :
        /\ WF_vars(CommitSuccess(w) \/ CommitError(w))
        /\ WF_vars(SendResponse(w))
        /\ \A k \in Keys : WF_vars(
                idemTable[k].status = "pending" /\ idemTable[k].leaseExpired
                /\ ReceiveRequest(w, k))

Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
(* Safety invariants *)

TypeOK ==
    /\ nextToken \in Nat \ {0}
    /\ nextJournalId \in Nat \ {0}
    /\ crashesLeft \in 0..MaxCrashes
    /\ stallsLeft \in 0..MaxStalls
    /\ \A k \in Keys :
        /\ idemTable[k].status \in {"none", "pending", "completed"}
        /\ idemTable[k].leaseExpired \in BOOLEAN
        /\ idemTable[k].outcome \in {"none", "ok", "err"}
    /\ \A w \in Workers :
        /\ worker[w].pc \in {"idle", "claimed", "committed"}
        /\ worker[w].key \in Keys \cup {"none"}

\* Core guarantee: every idempotency key posts AT MOST ONE journal to the ledger,
\* even under concurrent retries, stalled workers, lease expiry, and crashes.
AtMostOncePosting ==
    \A k \in Keys :
        Cardinality({i \in 1..Len(ledger) : ledger[i].key = k}) <= 1

\* Atomic coupling between ledger and persistent idempotency table:
\* a journal exists for k iff idemTable[k] is completed with outcome = "ok"
\* and the exact matching journalId.
AtomicIdempotencyLedger ==
    \A k \in Keys :
        LET matching == {i \in 1..Len(ledger) : ledger[i].key = k}
        IN IF idemTable[k].status = "completed" /\ idemTable[k].outcome = "ok"
           THEN /\ Cardinality(matching) = 1
                /\ \E i \in matching : ledger[i].id = idemTable[k].journalId
           ELSE matching = {}

\* Every client response received for key k matches the persisted outcome and,
\* if "ok", matches the unique journal in the ledger.
ResponseMatchesLedger ==
    \A k \in Keys :
        \A r \in clientResponses[k] :
            /\ idemTable[k].status = "completed"
            /\ r.outcome = idemTable[k].outcome
            /\ r.journalId = idemTable[k].journalId
            /\ (r.outcome = "ok" =>
                    \E i \in 1..Len(ledger) : ledger[i].key = k /\ ledger[i].id = r.journalId)

\* All committed journals have distinct IDs and balanced debit/credit legs.
UniqueAndBalancedJournals ==
    /\ \A i, j \in 1..Len(ledger) : i # j => ledger[i].id # ledger[j].id
    /\ \A i \in 1..Len(ledger) : ledger[i].debit # ledger[i].credit /\ ledger[i].amt > 0

-----------------------------------------------------------------------------
(* Temporal liveness property *)

\* No key is ever permanently wedged in "pending" after a crash or stall.
EventualResolution ==
    \A k \in Keys :
        (idemTable[k].status = "pending") ~> (idemTable[k].status = "completed")

=============================================================================
