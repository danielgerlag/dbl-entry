# Financial calculation conventions

These rules apply to FQL on memory, SQLite and PostgreSQL. Dates are calendar dates. A rate of `0.1` means ten percent of the applicable principal.

## Amounts and rounding

- Amounts are base-ten decimals with a 96-bit coefficient and a scale from 0 through 28. Ledger entries retain their scale within this range. Journal debits and credits must match exactly. There is no tolerance for a small difference.
- Assets and expenses increase with debits. Liabilities, equity and income increase with credits. A negative account balance represents a balance on the opposite side.
- Report sums use wider decimal accumulators before conversion to a ledger amount. An unrepresentable total fails the report. Do not add rounded display values to reconstruct a subtotal.
- `round(value, places)` uses nearest rounding with ties to even. At two places, 1.005 becomes 1.00 and 1.015 becomes 1.02. Explicit rounding applies only to the expression where it appears.

## Effective dates and reports

`balance`, `trial_balance`, `units`, `lots`, `cost_basis`, `market_value` and `unrealized_gain` include all applicable activity through the requested day. Rates use the last setting on or before that day. Redeclaring a rate preserves its history.

Statements and income statements include both endpoints. The trial balance shows every account, including unused accounts. Income statements sum only income and expense postings in the period, omit zero movements and append `NET_INCOME` equal to income minus expenses. Identify the summary by `is_net_income: true` in structured results. Real accounts, including an account named `NET_INCOME`, have `is_net_income: false`. A single-day period includes that whole day.

## Accruals

For each exact dimension value, carry in the opening principal. On each day from the first through the last, apply that day's postings before calculating interest. Let B be this posted balance, A the unposted accrual from previous days in this command and r the effective rate. A starts at zero. Add the following amount to A each day.

| FQL mode | Increment | Rate convention |
| --- | --- | --- |
| No compound clause | B × r | Per day, simple |
| `COMPOUND DAILY` | (B + A) × r / 365 | Annual, fixed 365 even in leap years |
| `COMPOUND CONTINUOUS` | (B + A) × r | Per day, reinvested daily |

The historical keyword `CONTINUOUS` uses a discrete daily recurrence. It does not calculate an exponential return. For B = 100 over two days, simple interest at 0.1 earns 20. Daily compounding at an annual rate of 36.5 and the continuous mode at a daily rate of 0.1 each earn 21.

Round A once per dimension to two places, ties to even. Skip zero accruals and post the rest on the specified journal date. For example, a one-day simple accrual on 0.05 at 0.1000000000000000000000000001 is just above half a cent and posts 0.01.

The engine keeps lower and upper bounds at 64 fractional places. A recurring division or compound product can widen the bounds. Both must round to the same cent. If they disagree, the scaled intermediate exceeds 512 bits, or the posting exceeds ledger precision, the script fails with `AMOUNT_PRECISION`.

All journal expressions in one `ACCRUE` see the balances before that statement posts any group. This includes changes from earlier statements in the same script. Each group is evaluated and validated first. Journals then post in ascending order by dimension type tag and canonical value text, so the input order cannot change same-day statements. A failure in any group rolls back the entire accrual.

## Distributions

Clip calendar months, quarters or years to the inclusive range. Post at each clipped period end. Weight periods equally unless `PRORATE` selects covered calendar days. For total T and elapsed weight W of total weight D, the cumulative target is T × W / D rounded to cents, ties to even, and clamped between zero and T (in either order). Use exactly T for the last target. Each installment equals the new target minus the previous target, starting from zero.

For 0.06 over ten equal periods, the installments in cents are 1, 0, 1, 0, 1, 1, 0, 1, 0, 1. Zero installments are possible. The final installment retains any residual fractional cent.

## Inventory

Each dimension key may occur only once in a `FOR` clause. Repeated keys reject the script, including repetitions with identical values.

Ordinary journal entries on a unit account require a quantity and price. Post fees to a separate expense account. Both `PROCEEDS` and `GAIN_LOSS` must name existing accounts without unit tracking. Only the generated carrying-cost credit from `SELL` uses the lots already removed by the sale.

Rust storage adapters should implement `StorageBackend::post_journal`, call `posting.details(self)` and use `posting.lot_action(leg)` for each unit account. Ordinary callers continue to use `create_journal`. Use `SaleCommand::execute` for atomic depletion and carrying-cost postings.

A split requires an existing unit account. If no lots qualify on the date and dimension requested, the split succeeds without changing any holdings.

Unrealized gain uses the units and total remaining cost of the same open lots at the requested date and dimensions. This calculation also applies to credit-normal accounts and historical books with monetary adjustments.

Acquisitions and removals use positive quantities. Match the entity, account and requested dimensions first. A parent path includes its descendants. Exclude future acquisitions. FIFO uses acquisition date then insertion order for ties. LIFO reverses both. A sale cannot exceed matching holdings.

An ordinary unit credit uses FIFO. Its amount must equal the carrying cost removed, and its dimensions must match each consumed lot exactly. Use `SELL` to record a gain or loss or to sell across multiple dimension sets. A sale posts one journal per distinct set of consumed dimensions, even when the filter selects a parent or omits some dimensions. Each journal records that group's proceeds, cost and gain or loss. The whole sale commits or rolls back together.

Average cost uses the total remaining carrying amount divided by total remaining units. A partial sale allocates quantities and cost proportionally across eligible lots using cumulative targets. The final sale takes all remaining basis. Gain equals proceeds less the carrying amount removed. Splits scale units by the exact ratio and preserve total carrying amount. A displayed per-unit quotient may recur, so multiplying it back need not recover the original cost.

Same-day changes apply in posting order. Historical reads include all posted changes for that date. A backdated change that would rewrite a later matching lot mutation is rejected. A purchase cannot precede a recorded sale, unit credit or split that changed lots in the same entity and account. This check covers the whole account because past lot changes do not record the scope of their original filters. Later purchases alone do not prevent a backfill. SQLite and PostgreSQL initialize the latest change date for each account from recorded lot history during upgrade. Stop older writers before upgrading so every subsequent sale, unit credit and split updates that date. Databases upgraded after lot history was introduced cannot recover earlier states already discarded.

The shared examples in `tests/periods`, `tests/lot_costs` and `tests/inventory` run against each storage backend.

## Generated journal totals

For each `ACCRUE` and `DISTRIBUTE` posting, both debit and credit totals must equal the calculated interest or installment. Explicit splits are valid when they add up to that amount. A mismatch rejects the whole script. Ordinary compound journals continue to require equal debits and credits.

## Percentages and period endpoints

A percentage literal at the end of a journal leg uses the journal amount as its base. For example, on a 1,000 journal, `70%` and `30%` post 700 and 300. A rate of `12.5%` is stored as 0.125. Normalization must fit the decimal precision exactly. Between two operands, `%` remains the remainder operator, so `17%5` returns 2.

Statement dates are inclusive. The end must be on or after the start. Monthly, quarterly and yearly distributions support the last representable day, 9999-12-31.
