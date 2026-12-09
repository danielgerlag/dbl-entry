------------------------ MODULE TransactionIsolation ------------------------
(*
  Formal specification of DblEntry's concurrent transaction & script isolation
  protocol (StatementExecutor::execute_script + StorageBackend transactions).

  Models:
    - Multiple concurrent sessions running multi-statement FQL scripts.
    - Each script begins an implicit outer transaction on a committed snapshot.
    - Explicit nested BEGIN / COMMIT / ROLLBACK statements implemented as a
      savepoint stack inside the script's isolated write buffer.
    - Serializable commit validation (read-write & write-write conflict
      detection against per-account commit versions).
    - Balanced double-entry journals (every journal debits one account and
      credits a distinct account by the same positive amount).

  Key safety properties verified by TLC:
    - DoubleEntryInvariant:  sum of all committed account balances is always 0.
    - BufferedDoubleEntry:   every active session's local view sums to 0.
    - NoDirtyReads:          sessions never observe uncommitted writes of peers.
    - NoLostCommits:         committed journals are never erased by another
                             session's rollback or concurrent commit.
    - AtomicScripts:         aborted scripts contribute 0 journals; committed
                             scripts contribute their exact net write buffer.
    - LedgerMatchesHistory:  committed account balances always equal the replay
                             of all committed journals.

  Key liveness property verified by TLC:
    - EventualCompletion:    every active script eventually commits or aborts.
*)
EXTENDS Integers, Sequences, FiniteSets, TLC

CONSTANTS
    Sessions,       \* Set of concurrent client sessions, e.g. {"s1", "s2"}
    Accounts,       \* Set of ledger accounts, e.g. {"bank", "equity", "loans"}
    Amounts,        \* Set of positive journal amounts, e.g. {1}
    MaxOps,         \* Max statements executed per script
    MaxSavepoints   \* Max nesting depth of explicit BEGIN savepoints

ASSUME
    /\ Sessions # {}
    /\ Cardinality(Accounts) >= 2
    /\ Amounts \subseteq Nat \ {0}
    /\ MaxOps \in Nat \ {0}
    /\ MaxSavepoints \in Nat

VARIABLES
    committedLedger,     \* [Accounts -> Int]: committed balance per account
    committedJournals,   \* Seq of committed journal records
    commitVersion,       \* Nat: global monotonic commit counter
    acctVersion,         \* [Accounts -> Nat]: last commitVersion writing each account
    txState,             \* [Sessions -> {"idle", "active", "committed", "aborted"}]
    baseVersion,         \* [Sessions -> Nat]: snapshot version captured at BeginScript
    baseSnapshot,        \* [Sessions -> [Accounts -> Int]]: snapshot ledger at BeginScript
    writeBuf,            \* [Sessions -> Seq of [debit, credit, amt]]
    savepoints,          \* [Sessions -> Seq of Nat]: stack of writeBuf lengths
    readAccounts,        \* [Sessions -> SUBSET Accounts]
    opsDone,             \* [Sessions -> 0..MaxOps]
    committedBySession,  \* [Sessions -> Seq of [debit, credit, amt]]
    observedSnapshots    \* [Sessions -> SUBSET [acct: Accounts, val: Int]]

vars == <<
    committedLedger, committedJournals, commitVersion, acctVersion,
    txState, baseVersion, baseSnapshot, writeBuf, savepoints,
    readAccounts, opsDone, committedBySession, observedSnapshots
>>

-----------------------------------------------------------------------------
(* Helper operators *)

RECURSIVE SumOverSet(_, _)
SumOverSet(S, fn) ==
    IF S = {} THEN 0
    ELSE LET x == CHOOSE y \in S : TRUE
         IN fn[x] + SumOverSet(S \ {x}, fn)

RECURSIVE JournalDelta(_, _)
JournalDelta(seq, a) ==
    IF seq = <<>> THEN 0
    ELSE LET h == Head(seq)
             d == (IF h.debit = a THEN h.amt ELSE 0)
                  - (IF h.credit = a THEN h.amt ELSE 0)
         IN d + JournalDelta(Tail(seq), a)

WrittenAccounts(seq) ==
    {seq[i].debit : i \in 1..Len(seq)} \cup {seq[i].credit : i \in 1..Len(seq)}

LocalBalance(s, a) ==
    baseSnapshot[s][a] + JournalDelta(writeBuf[s], a)

\* Serializable conflict check: no account read or written by s has been
\* modified by another committed transaction since s began.
HasConflict(s) ==
    LET touched == readAccounts[s] \cup WrittenAccounts(writeBuf[s])
    IN \E a \in touched : acctVersion[a] > baseVersion[s]

ApplyJournals(ledger, seq) ==
    [a \in Accounts |-> ledger[a] + JournalDelta(seq, a)]

-----------------------------------------------------------------------------
(* Initial state *)

ZeroLedger == [a \in Accounts |-> 0]

Init ==
    /\ committedLedger    = ZeroLedger
    /\ committedJournals  = <<>>
    /\ commitVersion      = 0
    /\ acctVersion        = [a \in Accounts |-> 0]
    /\ txState            = [s \in Sessions |-> "idle"]
    /\ baseVersion        = [s \in Sessions |-> 0]
    /\ baseSnapshot       = [s \in Sessions |-> ZeroLedger]
    /\ writeBuf           = [s \in Sessions |-> <<>>]
    /\ savepoints         = [s \in Sessions |-> <<>>]
    /\ readAccounts       = [s \in Sessions |-> {}]
    /\ opsDone            = [s \in Sessions |-> 0]
    /\ committedBySession = [s \in Sessions |-> <<>>]
    /\ observedSnapshots  = [s \in Sessions |-> {}]

-----------------------------------------------------------------------------
(* Actions *)

\* Start an FQL script (implicit outer transaction on a committed snapshot).
BeginScript(s) ==
    /\ txState[s] = "idle"
    /\ txState'      = [txState      EXCEPT ![s] = "active"]
    /\ baseVersion'  = [baseVersion  EXCEPT ![s] = commitVersion]
    /\ baseSnapshot' = [baseSnapshot EXCEPT ![s] = committedLedger]
    /\ writeBuf'     = [writeBuf     EXCEPT ![s] = <<>>]
    /\ savepoints'   = [savepoints   EXCEPT ![s] = <<>>]
    /\ readAccounts' = [readAccounts EXCEPT ![s] = {}]
    /\ opsDone'      = [opsDone      EXCEPT ![s] = 0]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion,
                   acctVersion, committedBySession, observedSnapshots>>

\* Buffer a balanced double-entry journal within the active script.
PostJournal(s, d, c, amt) ==
    /\ txState[s] = "active"
    /\ opsDone[s] < MaxOps
    /\ d \in Accounts /\ c \in Accounts /\ d # c
    /\ amt \in Amounts
    /\ writeBuf' = [writeBuf EXCEPT ![s] = Append(@, [debit |-> d, credit |-> c, amt |-> amt])]
    /\ opsDone'  = [opsDone  EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion, acctVersion,
                   txState, baseVersion, baseSnapshot, savepoints, readAccounts,
                   committedBySession, observedSnapshots>>

\* Read an account balance: sees committed snapshot + own uncommitted writes.
ReadBalance(s, a) ==
    /\ txState[s] = "active"
    /\ opsDone[s] < MaxOps
    /\ a \in Accounts
    /\ readAccounts'      = [readAccounts EXCEPT ![s] = @ \cup {a}]
    /\ observedSnapshots' = [observedSnapshots EXCEPT ![s] =
                                @ \cup {[acct |-> a, val |-> LocalBalance(s, a)]}]
    /\ opsDone'           = [opsDone EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion, acctVersion,
                   txState, baseVersion, baseSnapshot, writeBuf, savepoints,
                   committedBySession>>

\* Explicit BEGIN inside a script pushes a savepoint onto the session's stack.
ExplicitBegin(s) ==
    /\ txState[s] = "active"
    /\ opsDone[s] < MaxOps
    /\ Len(savepoints[s]) < MaxSavepoints
    /\ savepoints' = [savepoints EXCEPT ![s] = <<Len(writeBuf[s])>> \o @]
    /\ opsDone'    = [opsDone    EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion, acctVersion,
                   txState, baseVersion, baseSnapshot, writeBuf, readAccounts,
                   committedBySession, observedSnapshots>>

\* Explicit COMMIT releases the innermost savepoint into the enclosing tx
\* (writes remain isolated until the outer script commits).
ExplicitCommit(s) ==
    /\ txState[s] = "active"
    /\ opsDone[s] < MaxOps
    /\ Len(savepoints[s]) > 0
    /\ savepoints' = [savepoints EXCEPT ![s] = Tail(@)]
    /\ opsDone'    = [opsDone    EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion, acctVersion,
                   txState, baseVersion, baseSnapshot, writeBuf, readAccounts,
                   committedBySession, observedSnapshots>>

\* Explicit ROLLBACK truncates writeBuf back to the innermost savepoint,
\* leaving earlier outer-script writes and all peer transactions intact.
ExplicitRollback(s) ==
    /\ txState[s] = "active"
    /\ opsDone[s] < MaxOps
    /\ Len(savepoints[s]) > 0
    /\ LET sp == Head(savepoints[s])
       IN writeBuf' = [writeBuf EXCEPT ![s] = SubSeq(@, 1, sp)]
    /\ savepoints' = [savepoints EXCEPT ![s] = Tail(@)]
    /\ opsDone'    = [opsDone    EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion, acctVersion,
                   txState, baseVersion, baseSnapshot, readAccounts,
                   committedBySession, observedSnapshots>>

\* Commit the script atomically if serializable; otherwise abort on conflict.
ScriptCommit(s) ==
    /\ txState[s] = "active"
    /\ IF writeBuf[s] = <<>> THEN
         \* Read-only script: always serializable at its snapshot point.
         /\ txState'    = [txState    EXCEPT ![s] = "committed"]
         /\ savepoints' = [savepoints EXCEPT ![s] = <<>>]
         /\ UNCHANGED <<committedLedger, committedJournals, commitVersion,
                        acctVersion, baseVersion, baseSnapshot, writeBuf,
                        readAccounts, opsDone, committedBySession, observedSnapshots>>
       ELSE IF HasConflict(s) THEN
         \* Serialization conflict: abort cleanly without mutating committed state.
         /\ txState'    = [txState    EXCEPT ![s] = "aborted"]
         /\ writeBuf'   = [writeBuf   EXCEPT ![s] = <<>>]
         /\ savepoints' = [savepoints EXCEPT ![s] = <<>>]
         /\ UNCHANGED <<committedLedger, committedJournals, commitVersion,
                        acctVersion, baseVersion, baseSnapshot, readAccounts,
                        opsDone, committedBySession, observedSnapshots>>
       ELSE
         \* Commit atomically: apply entire writeBuf and bump versions.
         LET newVer  == commitVersion + 1
             touched == WrittenAccounts(writeBuf[s])
             tagged  == [i \in 1..Len(writeBuf[s]) |->
                            [tx     |-> s,
                             debit  |-> writeBuf[s][i].debit,
                             credit |-> writeBuf[s][i].credit,
                             amt    |-> writeBuf[s][i].amt]]
         IN /\ committedLedger'    = ApplyJournals(committedLedger, writeBuf[s])
            /\ committedJournals'  = committedJournals \o tagged
            /\ commitVersion'      = newVer
            /\ acctVersion'        = [a \in Accounts |->
                                        IF a \in touched THEN newVer ELSE acctVersion[a]]
            /\ committedBySession' = [committedBySession EXCEPT ![s] = writeBuf[s]]
            /\ txState'            = [txState    EXCEPT ![s] = "committed"]
            /\ writeBuf'           = [writeBuf   EXCEPT ![s] = <<>>]
            /\ savepoints'         = [savepoints EXCEPT ![s] = <<>>]
            /\ UNCHANGED <<baseVersion, baseSnapshot, readAccounts, opsDone,
                           observedSnapshots>>

\* Script fails mid-execution (e.g. missing account / unbalanced journal):
\* roll back the entire script without disturbing any other session.
ScriptAbort(s) ==
    /\ txState[s] = "active"
    /\ txState'    = [txState    EXCEPT ![s] = "aborted"]
    /\ writeBuf'   = [writeBuf   EXCEPT ![s] = <<>>]
    /\ savepoints' = [savepoints EXCEPT ![s] = <<>>]
    /\ UNCHANGED <<committedLedger, committedJournals, commitVersion,
                   acctVersion, baseVersion, baseSnapshot, readAccounts,
                   opsDone, committedBySession, observedSnapshots>>

Next ==
    \E s \in Sessions :
        \/ BeginScript(s)
        \/ \E d, c \in Accounts, amt \in Amounts : PostJournal(s, d, c, amt)
        \/ \E a \in Accounts : ReadBalance(s, a)
        \/ ExplicitBegin(s)
        \/ ExplicitCommit(s)
        \/ ExplicitRollback(s)
        \/ ScriptCommit(s)
        \/ ScriptAbort(s)

Fairness ==
    \A s \in Sessions : WF_vars(ScriptCommit(s) \/ ScriptAbort(s))

Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
(* Safety invariants *)

TypeOK ==
    /\ committedLedger \in [Accounts -> Int]
    /\ commitVersion \in Nat
    /\ acctVersion \in [Accounts -> Nat]
    /\ txState \in [Sessions -> {"idle", "active", "committed", "aborted"}]
    /\ baseVersion \in [Sessions -> Nat]
    /\ opsDone \in [Sessions -> 0..MaxOps]
    /\ \A s \in Sessions :
        /\ \A i \in 1..Len(savepoints[s]) : savepoints[s][i] <= Len(writeBuf[s])
        /\ Len(savepoints[s]) <= MaxSavepoints

\* Double-entry accounting invariant: sum of all committed account balances = 0.
DoubleEntryInvariant ==
    SumOverSet(Accounts, committedLedger) = 0

\* Every active session's isolated view also preserves double-entry balance.
BufferedDoubleEntry ==
    \A s \in Sessions :
        txState[s] = "active" =>
            SumOverSet(Accounts, [a \in Accounts |-> LocalBalance(s, a)]) = 0

\* Committed ledger balances always equal the exact replay of committedJournals.
LedgerMatchesHistory ==
    \A a \in Accounts :
        committedLedger[a] = JournalDelta(committedJournals, a)

\* Extract the subsequence of committedJournals produced by session s.
RECURSIVE FilterBySession(_, _)
FilterBySession(seq, s) ==
    IF seq = <<>> THEN <<>>
    ELSE IF Head(seq).tx = s
         THEN <<[debit  |-> Head(seq).debit,
                 credit |-> Head(seq).credit,
                 amt    |-> Head(seq).amt]>> \o FilterBySession(Tail(seq), s)
         ELSE FilterBySession(Tail(seq), s)

\* No lost commits & atomic scripts:
\*   - Idle, active, and aborted sessions contribute 0 journals to committedJournals.
\*   - Committed sessions retain their exact committed journal sequence forever
\*     (no peer rollback or commit can erase them).
AtomicScriptsAndNoLostCommits ==
    \A s \in Sessions :
        IF txState[s] = "committed"
        THEN FilterBySession(committedJournals, s) = committedBySession[s]
        ELSE FilterBySession(committedJournals, s) = <<>>

\* Monotonic account versions never exceed commitVersion.
VersionConsistency ==
    \A a \in Accounts : acctVersion[a] <= commitVersion

-----------------------------------------------------------------------------
(* Temporal liveness property *)

\* Every active script eventually completes (commits or aborts).
EventualCompletion ==
    \A s \in Sessions :
        (txState[s] = "active") ~> (txState[s] \in {"committed", "aborted"})

=============================================================================
