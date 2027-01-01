# Expressions & Operators

## Literals

| Type | Syntax | Examples |
|------|--------|---------|
| Integer | `-?[0-9]+` | `42`, `-1`, `0` |
| Decimal | `-?[0-9]+\.[0-9]+` | `100.50`, `-0.53` |
| Percentage | `[0-9]+(\.[0-9]+)?%` | `50%`, `3.5%` |
| Text | `'...'` | `'Hello'`, `'O''Brien'` |
| Date | `YYYY-MM-DD` | `2024-01-15` |
| Account ID | `@name` | `@bank`, `@loans` |
| Boolean | `TRUE` / `FALSE` | |
| Null | `NULL` | |
| Parameter | `$name` | `$amount` |

### Text Escaping

Single quotes are escaped by doubling them:

```sql
CREATE JOURNAL 2024-01-01, 100, 'O''Brien''s payment'
  DEBIT @bank,
  CREDIT @revenue;
```

## Operators

Listed from lowest to highest precedence:

| Precedence | Operator | Description | Example |
|-----------|----------|-------------|---------|
| 1 | `AND` | Logical AND | `a > 0 AND b > 0` |
| 1 | `OR` | Logical OR | `a > 0 OR b > 0` |
| 2 | `NOT` | Logical negation | `NOT a > 0` |
| 3 | `=` | Equal | `a = 5` |
| 3 | `<>`, `!=` | Not equal | `a <> 5` |
| 3 | `<`, `<=` | Less than (or equal) | `a < 10` |
| 3 | `>`, `>=` | Greater than (or equal) | `a > 0` |
| 3 | `IN` | List membership | `a IN [1, 2, 3]` |
| 4 | `+`, `-` | Addition, subtraction | `a + b` |
| 5 | `*`, `/` | Multiplication, division | `a * 1.1` |
| 6 | `%` | Modulo | `a % 2` |
| 6 | `^` | Exponentiation | `a ^ 2` |
| 7 | `IS NULL` | Null check | `a IS NULL` |
| 7 | `IS NOT NULL` | Not-null check | `a IS NOT NULL` |

## Special Expressions

### CASE

Conditional logic:

```sql
GET CASE
  WHEN balance(@bank, 2024-12-31) > 10000 THEN 'Healthy'
  WHEN balance(@bank, 2024-12-31) > 0 THEN 'Low'
  ELSE 'Overdrawn'
END AS status;
```

### WITH RATE

References a rate value in an expression:

```sql
-- Used in ACCRUE statement
ACCRUE @loans FROM 2024-01-01 TO 2024-01-31
  WITH RATE prime
  ...
```

### Lists

```sql
-- Used with IN operator
GET CASE WHEN 5 IN [1, 2, 3, 4, 5] THEN 'found' ELSE 'missing' END AS result;
```

### Property Access

```sql
-- Access named properties on objects
identifier.key
```

## Arithmetic Notes

- Division by zero returns an error (does not panic)
- Modulo by zero returns an error
- Integer operations use checked signed 64-bit arithmetic. Integer division truncates toward zero. Overflow rejects the script and rolls back its postings.
- Use a decimal operand for larger amounts or fractional division. For example, `4000000000.0 * 3000000000` yields `12000000000000000000`.
- Comparisons, `IN` and `CASE` compare integers and money by exact decimal value. Unsupported type pairs return a type error.

- Searched `CASE WHEN`, `NOT`, `AND` and `OR` require Boolean conditions. Both logical operands are evaluated, even if the first determines the result. Use a nested `CASE` to guard an expression that must only run conditionally. Missing parameters and unsupported arithmetic operand pairs raise errors. Use `IS NULL` to test an explicit null.
- Fractional exponents are reduced to a fraction. The root and power must fit exactly in ledger decimals. For example, `4 ^ 0.5` returns 2 and `(-32) ^ 0.2` returns −2. Inexact results such as `2 ^ 0.5` and non-real results such as `(-4) ^ 0.5` reject the script.

Compact `YYYY-MM-DD` tokens must be valid calendar dates in every expression. Write `2025 - 02 - 29` with spaces for subtraction. Percentage comparisons can be joined directly with `AND` and `OR`, as in `30% > 10% AND 10% < 20%`. Between numeric operands, `17%5` still means remainder.
