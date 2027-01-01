# Transactions

DblEntry provides full **ACID transaction** support — atomicity, consistency, isolation, and durability.

## Explicit Transactions

Submit `BEGIN` and its matching `COMMIT` or `ROLLBACK` in the same script. A commit keeps the block’s changes in the batch. A later error still rolls back the entire batch.

```sql
BEGIN;

CREATE JOURNAL 2024-01-15, 1000, 'Transfer'
  DEBIT @checking,
  CREDIT @savings;

CREATE JOURNAL 2024-01-15, 50, 'Transfer fee'
  DEBIT @checking,
  CREDIT @fee_income;

COMMIT;
```

Use `ROLLBACK` to discard a block and continue the batch. A selected entity that already existed stays selected. If rollback removes the selected entity, explicitly issue `USE ENTITY` before the next read or write. Otherwise the batch fails with `ENTITY_NOT_FOUND`. Ending the script immediately after that rollback restores the previous selection.

Successful script and batch responses count only journals that survive rollback. `statements_executed` still includes the discarded statements, and `GET` results inside a discarded block still reflect what the query saw at that point. Replaying an idempotency key returns the original receipt, including any counts stored by an older version.

When upgrading SQLite or PostgreSQL, stop older writers first. Earlier versions could leave accounts or rates under a name with no corresponding entity. Creating a book with such a name returns `ENTITY_ALREADY_EXISTS` to keep historical data isolated. Reconcile those records before reusing the name.

```sql
BEGIN;

CREATE JOURNAL 2024-01-15, 1000, 'Risky operation'
  DEBIT @checking,
  CREDIT @savings;

-- Something went wrong, undo everything
ROLLBACK;
```

## Implicit Transactions

Every batch of statements submitted without explicit `BEGIN`/`COMMIT` is **automatically wrapped** in a transaction:

```sql
-- These two statements are atomic — if the second fails,
-- the first is also rolled back
CREATE ACCOUNT @bank ASSET;
CREATE JOURNAL 2024-01-01, 1000, 'Deposit'
  DEBIT @bank,
  CREDIT @equity;
```

If the journal creation fails (e.g., `@equity` doesn't exist), the account creation is also rolled back.

## Interactive Rust transactions

Use `StatementExecutor::execute_script` for complete FQL scripts. Passing a transaction boundary to `StatementExecutor::execute` on its own returns an error.

If you need to inspect results between statements, use a scoped handle. The following example assumes the accounts already exist.

```rust
let mut tx = executor.begin_transaction(&mut context)?;
let statements = dblentry::lexer::parse(
    "CREATE JOURNAL 2024-01-15, 1000, 'Transfer' DEBIT @checking, CREDIT @savings;
     GET balance(@checking, 2024-01-15) AS current_balance;",
)?;
tx.execute(&statements[0])?;
let result = tx.execute(&statements[1])?;
println!("{result}");
tx.commit()?;
```

Call `tx.rollback()` to cancel. Dropping the handle also rolls back, including when `?` returns early. A recoverable statement error leaves earlier statements pending. If the database rolls back the transaction or loses the connection, discard the handle and start again. The caller’s context updates only on commit.

An interactive handle can write only to the entity selected when it opened. You can use `USE ENTITY` to read another entity. Submit multi-entity writes together with `execute_script` so PostgreSQL can lock all affected entities in order. PostgreSQL interactive transactions use a repeatable-read snapshot. If a concurrent update causes a serialization failure, roll back and retry the entire transaction.

Keep the handle on one thread and use it for all operations in the transaction. Independent calls through the executor on that thread return an error while the session is open. Other threads sharing a memory or SQLite store wait for the session to end. Finish the transaction before waiting for those threads. PostgreSQL uses separate pooled connections.

## Guarantees

| Property | Guarantee |
|----------|-----------|
| **Atomicity** | All statements in a transaction succeed or all are rolled back |
| **Consistency** | Debits always equal credits; account types are enforced |
| **Isolation** | Memory and SQLite serialize sessions. PostgreSQL isolates concurrent sessions in the database. |
| **Durability** | Committed transactions persist (depends on storage backend) |

## Error Handling

- An error anywhere in a script rolls back the entire batch, including completed explicit blocks.
- Nested or unfinished explicit blocks and unmatched `COMMIT` or `ROLLBACK` commands return errors.

## PostgreSQL journal numbering

Each journal receives a unique number from a database sequence shared by all entities. Allocation does not wait for another entity's open transaction. Rollbacks and crashes can leave gaps, and transactions may commit in a different order from allocation. Use journal IDs for references. For a count of committed journals, count the rows.

Stop older writers before upgrading. The first startup initializes the sequence above both the highest stored journal number and the legacy counter. Reopening the database preserves the sequence, including numbers allocated in rolled-back transactions. The legacy counter is no longer updated.
