# Statements

## CREATE ACCOUNT

Creates a named ledger account.

**Syntax:**

```sql
CREATE ACCOUNT @name TYPE [UNITS 'rate_id'];
```

**Parameters:**

| Parameter | Description |
|-----------|-------------|
| `@name` | Account identifier (letters, numbers, underscores) |
| `TYPE` | One of: `ASSET`, `LIABILITY`, `INCOME`, `EXPENSE`, `EQUITY` |
| `UNITS 'rate_id'` | Optional. Links the account to a rate for unit-based lot tracking |

**Example:**

```sql
CREATE ACCOUNT @bank ASSET;
CREATE ACCOUNT @accounts_payable LIABILITY;
CREATE ACCOUNT @equity EQUITY;
CREATE ACCOUNT @sales_revenue INCOME;
CREATE ACCOUNT @rent_expense EXPENSE;

-- Unit-tracked account linked to a price rate
CREATE ACCOUNT @stock_aapl ASSET UNITS 'aapl_price';
CREATE ACCOUNT @gold_holdings ASSET UNITS 'gold_price';
```

**Errors:**
- `"Account already exists: name"` — if the account already exists in the active entity

---

## CREATE JOURNAL

Creates a double-entry transaction.

**Syntax:**

```sql
CREATE JOURNAL date, amount, 'description'
  [FOR dimension=value, ...]
  DEBIT @account [amount | percentage] [units UNITS AT price],
  CREDIT @account [amount | percentage] [units UNITS AT price];
```

**Parameters:**

| Parameter | Description |
|-----------|-------------|
| `date` | Transaction date (`YYYY-MM-DD`) |
| `amount` | Total transaction amount (decimal) |
| `'description'` | Single-quoted description text |
| `FOR ...` | Optional dimension tags (key-value pairs) |
| `DEBIT/CREDIT` | Ledger operations — must balance |
| `N UNITS AT price` | Optional. On a unit-tracked account, creates a lot with `N` units at the given cost per unit |

Each ledger operation can optionally specify an amount (fixed or percentage). If omitted, the full journal amount is used. Use `N UNITS AT price` only on accounts declared with `UNITS`. A quantity on an ordinary debit or credit rejects the whole journal.

**Examples:**

```sql
-- Simple entry
CREATE JOURNAL 2024-01-15, 1000, 'Investment'
  DEBIT @bank,
  CREDIT @equity;

-- With dimensions
CREATE JOURNAL 2024-02-01, 500, 'Loan disbursement'
  FOR customer='Acme', product='Term Loan'
  DEBIT @loans,
  CREDIT @bank;

-- Percentage split
CREATE JOURNAL 2024-03-01, 1000, 'Revenue'
  DEBIT @bank,
  CREDIT @product_revenue 70%,
  CREDIT @service_revenue 30%;

-- Fixed amount split
CREATE JOURNAL 2024-03-01, 1000, 'Revenue'
  DEBIT @bank,
  CREDIT @product_revenue 700,
  CREDIT @service_revenue 300;

-- Unit-tracked purchase: buy 50 shares at $150 each
CREATE JOURNAL 2024-04-01, 7500, 'Buy AAPL'
  DEBIT @stock_aapl 50 UNITS AT 150,
  CREDIT @bank;

-- Unit-tracked purchase with dimensions
CREATE JOURNAL 2024-04-15, 6200, 'Buy AAPL (East)'
  FOR Region='Americas/US/East'
  DEBIT @stock_aapl 40 UNITS AT 155,
  CREDIT @bank;
```

**Errors:**
- `"Journal entries do not balance"` — debits ≠ credits
- `"Account not found: name"` — account doesn't exist

---

## CREATE RATE

Declares a named rate in the current entity. The rate appears in the list immediately, even before its first value. Repeating the declaration preserves all dated values. SQLite and PostgreSQL recover declarations from dated values on upgrade. Declare any previously unused names again because older SQL versions only stored values.

**Syntax:**

```sql
CREATE RATE name;
```

**Example:**

```sql
CREATE RATE prime;
CREATE RATE usd_eur;
```

---

## SET RATE

Sets a rate value effective from a given date. Declare the name first with `CREATE RATE`. An undeclared name returns `RATE_NOT_FOUND`. A lookup before the first value of a declared rate returns `NO_RATE_FOUND`.

**Syntax:**

```sql
SET RATE name value date;
```

**Example:**

```sql
SET RATE prime 0.05 2024-01-01;
SET RATE prime 0.055 2024-07-01;
SET RATE usd_eur 0.92 2024-01-01;
```

Multiple values at different dates create a time series. Queries return the most recent value on or before the requested date.

---

## CREATE ENTITY

Creates an isolated set of books.

**Syntax:**

```sql
CREATE ENTITY 'name';
```

**Example:**

```sql
CREATE ENTITY 'Acme Corp';
```

**Errors:**
- `"Entity already exists: name"` — if the entity already exists

---

## USE ENTITY

Switches the active entity for subsequent statements.

**Syntax:**

```sql
USE ENTITY 'name';
```

**Example:**

```sql
USE ENTITY 'Acme Corp';
```

**Errors:**
- `"Entity not found: name"` — if the entity doesn't exist

---

## GET

Within a single `GET`, aliases and other named fields must be unique. Unnamed expressions receive `expression`, `expression_2`, `expression_3` and so on, skipping names reserved by any named field in the same statement. Names may be reused in separate statements.

Evaluates expressions and returns results.

**Syntax:**

```sql
GET expression AS alias [, expression AS alias ...];
```

**Examples:**

```sql
GET balance(@bank, 2024-12-31) AS cash;
GET trial_balance(2024-12-31) AS tb;
GET account_count() AS n;
GET balance(@bank, 2024-12-31) AS b, account_count() AS c;
```

---

## ACCRUE

Calculates interest accrual on per-dimension balances and creates journal entries.

**Syntax:**

```sql
ACCRUE @account FROM start_date TO end_date
  WITH RATE rate_name
  [COMPOUND DAILY | COMPOUND CONTINUOUS]
  BY dimension_name
  INTO JOURNAL date, 'description'
  DEBIT @account,
  CREDIT @account;
```

**Example:**

```sql
ACCRUE @loans FROM 2024-01-01 TO 2024-01-31
  WITH RATE prime
  COMPOUND DAILY
  BY customer
  INTO JOURNAL 2024-02-01, 'January interest'
  DEBIT @interest_receivable,
  CREDIT @interest_income;
```

---

## DISTRIBUTE

Spreads a fixed amount evenly across time periods, generating one journal entry per period. Useful for revenue recognition, straight-line depreciation, and prepaid expense amortization.

**Syntax:**

```sql
DISTRIBUTE amount
  FROM start_date TO end_date
  PERIOD MONTHLY | QUARTERLY | YEARLY
  [PRORATE]
  [FOR dim1=val1, dim2=val2]
  DESCRIPTION 'text'
  DEBIT @account,
  CREDIT @account;
```

**Parameters:**

| Parameter | Description |
|-----------|-------------|
| `amount` | Total amount to distribute across all periods |
| `FROM ... TO` | Date range for the distribution |
| `PERIOD` | Frequency: `MONTHLY`, `QUARTERLY`, or `YEARLY` |
| `PRORATE` | Optional. Allocate by day count instead of even split (for partial periods) |
| `FOR` | Optional. Attach dimensions to all generated journals |
| `DESCRIPTION` | Description text for all generated journals |

**Behavior:**

The default schedule weights periods equally. `PRORATE` weights them by the number of days covered, including both endpoints. Each posting brings the cumulative amount to its share of the total, rounded to cents with ties to even and capped at the budget. The last posting brings the sum to the exact requested amount. Small amounts can produce zero-value periods.

- **Journal dates**: Last day of each period, clamped to the end date
- **Amount must not be zero**; end date must be on or after start date

**Examples:**

```sql
-- Revenue recognition: spread $12,000 over 12 months
DISTRIBUTE 12000
  FROM 2024-01-01 TO 2024-12-31
  PERIOD MONTHLY
  FOR Customer='Acme'
  DESCRIPTION 'Revenue recognition - Acme'
  DEBIT @deferred_revenue,
  CREDIT @subscription_revenue;

-- Straight-line depreciation over 5 years
DISTRIBUTE 60000
  FROM 2024-01-01 TO 2028-12-31
  PERIOD YEARLY
  DESCRIPTION 'Annual depreciation - truck'
  DEBIT @depreciation_expense,
  CREDIT @accumulated_depreciation;

-- Prorated insurance across partial months
DISTRIBUTE 2400
  FROM 2024-03-15 TO 2024-06-14
  PERIOD MONTHLY
  PRORATE
  DESCRIPTION 'Insurance amortization'
  DEBIT @insurance_expense,
  CREDIT @prepaid_insurance;
```

---

## SELL

Sells units from a unit-tracked account, depleting lots using a cost method and recording realized gain/loss.

Sales and journal credits can only draw on units already purchased by the posting date. Post sales, credits and splits in chronological order for matching lots. The engine rejects an earlier change that would cross a later recorded change to those lots. Operations on the same day follow posting order. Inventory reports show end-of-day holdings.

**Syntax:**

```sql
SELL units UNITS OF @account AT price ON date
  [FOR dimension=value, ...]
  [METHOD FIFO | LIFO | AVERAGE]
  PROCEEDS @proceeds_account
  GAIN_LOSS @gain_loss_account
  DESCRIPTION 'text';
```

**Parameters:**

| Parameter | Description |
|-----------|-------------|
| `units` | Number of units to sell |
| `@account` | The unit-tracked account to sell from |
| `price` | Sale price per unit |
| `date` | Transaction date (`YYYY-MM-DD`) |
| `FOR ...` | Optional. Scopes lot depletion to lots matching the given dimensions |
| `METHOD` | Cost method: `FIFO` (default), `LIFO`, or `AVERAGE` |
| `PROCEEDS` | Account to receive the sale proceeds (units × price) |
| `GAIN_LOSS` | Account to record realized gain or loss |
| `DESCRIPTION` | Description text for the generated journal entries |

**Cost Methods:**

| Method | Behavior |
|--------|----------|
| `FIFO` (default) | Depletes oldest lots first |
| `LIFO` | Depletes newest lots first |
| `AVERAGE` | Uses weighted average cost basis across all lots |

**Dimensional Scoping with FOR:**

The `FOR` clause restricts which lots are eligible for depletion. With hierarchical dimension values (using `/` separators), matching uses prefix semantics — `FOR Region='Americas'` depletes lots tagged with `Americas/US/West`, `Americas/Canada`, etc., ordered by date within the chosen cost method.

**Examples:**

```sql
-- Basic FIFO sale
SELL 30 UNITS OF @stock_aapl AT 175 ON 2024-06-15
  PROCEEDS @bank
  GAIN_LOSS @realized_gains
  DESCRIPTION 'Sell AAPL shares';

-- LIFO sale scoped to a dimension
SELL 10 UNITS OF @stock_aapl AT 180 ON 2024-07-01
  FOR Region='Americas/US'
  METHOD LIFO
  PROCEEDS @bank
  GAIN_LOSS @realized_gains
  DESCRIPTION 'LIFO sale - US positions';

-- Average cost sale
SELL 25 UNITS OF @stock_aapl AT 170 ON 2024-08-15
  METHOD AVERAGE
  PROCEEDS @bank
  GAIN_LOSS @realized_gains
  DESCRIPTION 'Average cost sale';
```

---

## SPLIT

A split adjusts only lots acquired by its effective date and still open on that date. It preserves their carrying amount.

**Syntax:**

```sql
SPLIT @account new FOR old date;
```

**Parameters:**

| Parameter | Description |
|-----------|-------------|
| `@account` | The unit-tracked account |
| `new` | New share count in the ratio |
| `old` | Old share count in the ratio |
| `date` | Effective date of the split (`YYYY-MM-DD`) |

The ratio `new FOR old` describes the split. For a 2-for-1 split, each lot's units are doubled and cost per unit is halved.

**Examples:**

```sql
-- 2-for-1 split: 50 shares at $150 → 100 shares at $75
SPLIT @stock_aapl 2 FOR 1 2024-08-01;

-- 3-for-2 split
SPLIT @stock_aapl 3 FOR 2 2024-09-15;

-- Reverse split: 1-for-4
SPLIT @stock_aapl 1 FOR 4 2024-10-01;
```

---

## BEGIN / COMMIT / ROLLBACK

Explicit ACID transaction control.

**Syntax:**

```sql
BEGIN;
-- statements...
COMMIT;
-- or
ROLLBACK;
```

See [Transactions](/guide/transactions) for details.
