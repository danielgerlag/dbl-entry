# Functions

Functions reject missing or extra arguments. Functions that support filtering accept one optional dimension expression such as `Desk='A'`. Passing a bare value or a second filter returns an error. Inventory reports require an existing unit-tracked account. For empty holdings, `units` and `cost_basis` return zero and `lots` returns an empty list. Even with zero units, `market_value` and `unrealized_gain` require a rate on or before the requested date and return `NoRateFound` if none exists.


All built-in functions available in FQL `GET` expressions.

## Account Functions

### `balance()`

Returns the balance of an account at a given date, optionally filtered by dimension.

```sql
GET balance(@bank, 2024-12-31) AS cash;
GET balance(@loans, 2024-12-31, customer='Acme') AS acme_loans;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | The account to query |
| `date` | `YYYY-MM-DD` | Yes | Effective date |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Decimal balance.

> **Hierarchical dimensions:** When a dimension value contains `/` path separators (e.g., `Region='Americas/US'`), the filter uses prefix matching. Querying `Region='Americas'` aggregates all values under `Americas/`, including `Americas/US/West`, `Americas/Canada`, etc.

---

### `statement()`

Returns a table of ledger entries for an account over a date range.

```sql
GET statement(@bank, 2024-01-01, 2024-12-31) AS activity;
GET statement(@loans, 2024-01-01, 2024-12-31, customer='Acme') AS acme;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | The account to query |
| `from` | `YYYY-MM-DD` | Yes | Start date (inclusive) |
| `to` | `YYYY-MM-DD` | Yes | End date (inclusive) |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Table with columns: `Date`, `Description`, `Amount`, `Balance`.

---

### `trial_balance()`

Returns all accounts with their debit and credit balances at a given date.

```sql
GET trial_balance(2024-12-31) AS tb;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `date` | `YYYY-MM-DD` | Yes | Effective date |

**Returns:** Table with columns: `Account`, `Debit`, `Credit`.

---

### `income_statement()`

Returns income and expense account changes including both the start and end dates.

```sql
GET income_statement(2024-01-01, 2024-12-31) AS pnl;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `from` | `YYYY-MM-DD` | Yes | Start date |
| `to` | `YYYY-MM-DD` | Yes | End date |

**Returns:** Table with columns: `Account`, `Debit`, `Credit`.

---

### `account_count()`

Returns the number of accounts in the active entity.

```sql
GET account_count() AS n;
```

**Returns:** Integer.

---

## Rate Functions

### `fx_rate()`

Returns the value of a rate at a given date. Uses the most recent value set on or before that date.

```sql
GET fx_rate('prime', 2024-06-15) AS rate;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `'text'` | Yes | Rate identifier (single-quoted) |
| `date` | `YYYY-MM-DD` | Yes | Effective date |

**Returns:** Decimal rate value.

---

### `convert()`

Multiplies an amount by a rate value at a given date. Equivalent to `amount × fx_rate(name, date)`.

```sql
GET convert(1000, 'usd_eur', 2024-01-15) AS eur_amount;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `amount` | Decimal | Yes | Amount to convert |
| `name` | `'text'` | Yes | Rate identifier |
| `date` | `YYYY-MM-DD` | Yes | Effective date |

**Returns:** Decimal converted amount.

---

## Math Functions

### `round()`

Rounds a value to the specified number of decimal places (default: 2).

```sql
GET round(100.556) AS r;     -- 100.56
GET round(100.556, 1) AS r;  -- 100.6
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `value` | Decimal | Yes | Value to round |
| `places` | Integer | No | Decimal places (default: 2) |

---

### `abs()`

Returns the absolute value.

```sql
GET abs(-42.5) AS a;  -- 42.5
```

---

### `min()`

Returns the smaller of two values.

```sql
GET min(100, 200) AS m;  -- 100
```

---

### `max()`

Returns the larger of two values.

```sql
GET max(100, 200) AS m;  -- 200
```

---

## Unit-Tracking Functions

These functions operate on unit-tracked accounts (created with the `UNITS` clause). All accept an optional dimension filter; hierarchical dimension values use prefix matching.

Inventory reports show the closing position on the requested date. They include all postings that day in posting order. Later sales, unit credits and splits leave those historical quantities, prices and carrying amounts intact.

SQLite and PostgreSQL start recording lot history automatically on upgrade. For existing lots the first available state is the stored quantity, price and carrying amount. Earlier releases did not retain enough information to reconstruct prior splits and depletions. Rebuild from original dated transactions if you need those earlier positions.

### `units()`

Returns the total number of units held in a unit-tracked account at a given date.

```sql
GET units(@stock_aapl, 2024-06-30) AS shares;
GET units(@stock_aapl, 2024-06-30, Region='Americas/US') AS us_shares;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | A unit-tracked account |
| `date` | `YYYY-MM-DD` | Yes | Effective date |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Decimal unit count.

---

### `market_value()`

Returns the mark-to-market value of a unit-tracked account (units × current rate) at a given date.

```sql
GET market_value(@stock_aapl, 2024-06-30) AS portfolio_value;
GET market_value(@stock_aapl, 2024-06-30, Sector='Technology') AS tech_value;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | A unit-tracked account |
| `date` | `YYYY-MM-DD` | Yes | Effective date (rate looked up at this date) |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Decimal value (units × rate at date).

---

### `unrealized_gain()`

Returns the unrealized gain or loss on a unit-tracked account (market value minus total cost basis).

```sql
GET unrealized_gain(@stock_aapl, 2024-06-30) AS gain;
GET unrealized_gain(@stock_aapl, 2024-06-30, Region='Americas') AS americas_gain;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | A unit-tracked account |
| `date` | `YYYY-MM-DD` | Yes | Effective date |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Decimal gain/loss (positive = gain, negative = loss).

---

### `cost_basis()`

Returns the weighted average cost per unit across all open lots in a unit-tracked account.

```sql
GET cost_basis(@stock_aapl, 2024-06-30) AS avg_cost;
GET cost_basis(@stock_aapl, 2024-06-30, Region='Americas/US/West') AS west_cost;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | A unit-tracked account |
| `date` | `YYYY-MM-DD` | Yes | Effective date |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Decimal cost per unit.

---

### `lots()`

Returns a table of all open lots in a unit-tracked account at a given date.

```sql
GET lots(@stock_aapl, 2024-06-30) AS open_lots;
GET lots(@stock_aapl, 2024-06-30, Region='Americas') AS americas_lots;
```

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `account` | `@account_id` | Yes | A unit-tracked account |
| `date` | `YYYY-MM-DD` | Yes | Effective date |
| `dimension` | `key=value` | No | Filter by dimension |

**Returns:** Table with columns: `Date`, `Units`, `Cost Per Unit`, `Total Cost`.

## Dimension types and upgrades

Dimension values are scalar. Integers, decimals, strings, booleans, dates, account IDs, percentages and null each have a distinct type. For example, `Client=1`, `Client=1.0` and `Client='1'` select different groups, while `Client=1.0` and `Client=1.00` select the same group. Only strings support slash-separated hierarchies.

SQLite and PostgreSQL add a type column to each dimension table at startup. Existing SQL values remain literal text because earlier versions discarded type information. Query those rows with quoted values. Previously merged groups cannot be automatically separated. Upgrade all writers before using non-text dimensions. The V1 lots response keeps the display strings in `dimensions` and returns typed entries in `dimension_values`.
