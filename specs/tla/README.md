# DblEntry TLA+ Specifications

Formal models verified with the [TLC model checker](https://lamport.azurewebsites.net/tla/tla.html) covering DblEntry's two concurrency- and fault-sensitive protocols.

## Specifications

### 1. `TransactionIsolation.tla` (`TransactionIsolation.cfg`)
Models concurrent FQL script execution (`StatementExecutor::execute_script`) with implicit outer transactions, nested explicit `BEGIN` / `COMMIT` / `ROLLBACK` savepoints, isolated read-your-writes snapshots, and serializable commit validation.

**Verified properties:**
- **Safety:** `TypeOK`, `DoubleEntryInvariant` (zero-sum ledger), `BufferedDoubleEntry`, `LedgerMatchesHistory`, `AtomicScriptsAndNoLostCommits`, `VersionConsistency`.
- **Liveness:** `EventualCompletion` (every active script eventually commits or aborts).

### 2. `CrashSafeIdempotency.tla` (`CrashSafeIdempotency.cfg`)
Models durable, lease-based idempotency for mutating endpoints (`Idempotency-Key`) using monotonic fencing tokens and a single atomic DB transaction committing both the ledger journal and the idempotency completion row.

**Verified properties:**
- **Safety:** `TypeOK`, `AtMostOncePosting` (at most one journal per key despite concurrent retries, stalled handlers, lease expirations, and crashes), `AtomicIdempotencyLedger`, `ResponseMatchesLedger`, `UniqueAndBalancedJournals`.
- **Liveness:** `EventualResolution` (no key can remain permanently wedged in `pending`).

### 3. Trace Validation Harnesses (`*Trace.tla`)
Close the gap between the formal specifications and the Rust implementation:
- `TransactionIsolationTrace.tla` replays real traces captured from `StatementExecutor` + `InMemoryStorage`/`SqliteStorage`, proving every transition is legal, all invariants hold, and `FinalLedgerMatchesRust` (the TLA+ model's final committed balances equal the exact balances queried from Rust).
- `CrashSafeIdempotencyTrace.tla` replays real traces captured from `claim_idempotency_key` + `execute_script_fenced` (including concurrent duplicates, worker crashes, lease expiry, and stale-worker fencing races), proving `AtMostOncePosting` and `FinalJournalCountMatchesRust`.

## Running TLC locally

Via Make / PowerShell (uses local `java` if installed, or falls back to `docker`/`podman` with `eclipse-temurin:21-jre-alpine`):

```bash
make tla        # Exhaustive model checking of both protocol specs
make tla-trace  # Capture real Rust traces (memory + sqlite) and validate via TLC
```

On Windows:

```powershell
.\make.ps1 tla
.\make.ps1 tla-trace
```

Or run TLC directly if you have Java and `tla2tools.jar`:

```bash
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -deadlock -config specs/tla/TransactionIsolation.cfg specs/tla/TransactionIsolation.tla
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -deadlock -config specs/tla/CrashSafeIdempotency.cfg specs/tla/CrashSafeIdempotency.tla
```

*(Note: `-deadlock` is passed because both specs model bounded finite workloads that terminate cleanly once all sessions/keys finish.)*
