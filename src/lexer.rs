#![allow(clippy::redundant_closure_call)]

use super::ast::*;
use peg::{error::ParseError, str::LineCol};
use std::collections::BTreeMap;
use time::{Date, Month};

type Delimiters = &'static [&'static str];
type Comparison = fn(Expression, Expression) -> Expression;

peg::parser! {
    grammar fql() for str {
        use std::sync::Arc;
        //use ast::

        rule kw_select()    = ("SELECT" / "select")
        rule kw_get()       = ("GET" / "get")
        rule kw_set()       = ("SET" / "set")
        rule kw_create()    = ("CREATE" / "create")
        rule kw_journal()   = ("JOURNAL" / "journal")
        rule kw_account()   = ("ACCOUNT" / "account")
        rule kw_balance()   = ("BALANCE" / "balance")
        rule kw_rate()      = ("RATE" / "rate")
        rule kw_accrue()    = ("ACCRUE" / "accrue")

        rule kw_compound()  = ("COMPOUND" / "compound")
        rule kw_daily()     = ("DAILY" / "daily")
        rule kw_continuous() = ("CONTINUOUS" / "continuous")

        rule kw_debit()     = ("DEBIT" / "debit")
        rule kw_credit()    = ("CREDIT" / "credit")

        rule kw_asset()     = ("ASSET" / "asset")
        rule kw_liability() = ("LIABILITY" / "liability")
        rule kw_income()    = ("INCOME" / "income")
        rule kw_expense()   = ("EXPENSE" / "expense")
        rule kw_equity()    = ("EQUITY" / "equity")

        rule kw_for()       = ("FOR" / "for")
        rule kw_from()      = ("FROM" / "from")
        rule kw_to()        = ("TO" / "to")
        rule kw_by()        = ("BY" / "by")
        rule kw_into()      = ("INTO" / "into")

        rule kw_delete()    = ("DELETE" / "delete")
        rule kw_where()     = ("WHERE" / "where")
        rule kw_return()    = ("RETURN" / "return")
        rule kw_true()      = ("TRUE" / "true")
        rule kw_false()     = ("FALSE" / "false")
        rule kw_null()      = ("NULL" / "null")
        rule kw_and()       = ("AND" / "and")
        rule kw_or()        = ("OR" / "or")
        rule kw_not()       = ("NOT" / "not")
        rule kw_is()        = ("IS" / "is")
        rule kw_id()        = ("ID" / "id")
        rule kw_label()     = ("LABEL" / "label")
        rule kw_as()        = ("AS" / "as")
        rule kw_case()      = ("CASE" / "case")
        rule kw_when()      = ("WHEN" / "when")
        rule kw_then()      = ("THEN" / "then")
        rule kw_else()      = ("ELSE" / "else")
        rule kw_end()       = ("END" / "end")
        rule kw_with()      = ("WITH" / "with")
        rule kw_in()        = ("IN" / "in")
        rule kw_exists()    = ("EXISTS" / "exists")
        rule kw_begin()     = ("BEGIN" / "begin")
        rule kw_commit()    = ("COMMIT" / "commit")
        rule kw_rollback()  = ("ROLLBACK" / "rollback")
        rule kw_entity()    = ("ENTITY" / "entity")
        rule kw_use()       = ("USE" / "use")
        rule kw_distribute() = ("DISTRIBUTE" / "distribute")
        rule kw_period()    = ("PERIOD" / "period")
        rule kw_monthly()   = ("MONTHLY" / "monthly")
        rule kw_quarterly() = ("QUARTERLY" / "quarterly")
        rule kw_yearly()    = ("YEARLY" / "yearly")
        rule kw_prorate()   = ("PRORATE" / "prorate")
        rule kw_description() = ("DESCRIPTION" / "description")
        rule kw_units()     = ("UNITS" / "units")
        rule kw_sell()      = ("SELL" / "sell")
        rule kw_of()        = ("OF" / "of")
        rule kw_at()        = ("AT" / "at")
        rule kw_on()        = ("ON" / "on")
        rule kw_method()    = ("METHOD" / "method")
        rule kw_fifo()      = ("FIFO" / "fifo")
        rule kw_lifo()      = ("LIFO" / "lifo")
        rule kw_average()   = ("AVERAGE" / "average")
        rule kw_proceeds()  = ("PROCEEDS" / "proceeds")
        rule kw_gain_loss() = ("GAIN_LOSS" / "gain_loss")
        rule kw_split()     = ("SPLIT" / "split")

        rule _()
            = [' ']

        rule __()
            = [' ' | '\n' | '\t']

        rule alpha()
            = ['a'..='z' | 'A'..='Z']

        rule num()
            = ['0'..='9']

        rule alpha_num()
            = ['a'..='z' | 'A'..='Z' | '0'..='9' | '_']


        // e.g. '42', '-1'
        rule integer() -> i64
            = integer:$("-"?num()+) {? integer.parse().or(Err("invalid integer")) }

        // e.g. '-0.53', '34346.245', '236.0'
        rule real() -> Arc<str>
            = real:$("-"? num()+ "." num()+) { Arc::from(real) }

        // e.g. 'TRUE', 'FALSE'
        rule boolean() -> bool
            = kw_true() { true } / kw_false() { false }

        // e.g. 'hello world', 'O''Brien''s store'
        rule text() -> Arc<str>
            = "'" parts:text_char()* "'" { Arc::from(parts.into_iter().collect::<String>()) }

        rule text_char() -> char
            = "''" { '\'' }
            / c:$([^ '\'' | '\n' | '\r']) { c.chars().next().unwrap() }

        // Reserve compact calendar tokens even when calendar validation fails.
        // Otherwise PEG backtracking interprets an invalid date as subtraction.
        rule calendar_token() -> (&'input str, &'input str, &'input str)
            = y:$(num()*<4,4>) "-" m:$(num()*<2,2>) "-" d:$(num()*<2,2>) { (y, m, d) }

        rule date() -> Date
            = parts:calendar_token() {?
                let (year, month, day) = parts;
                let year = year.parse::<i32>().or(Err("invalid year"))?;
                let month = month.parse::<u8>().or(Err("invalid month"))?;
                let day = day.parse::<u8>().or(Err("invalid day"))?;

                if month > 12 || day > 31 {
                    return Err("invalid date");
                }
                let month = Month::try_from(month).or(Err("invalid month"))?;
                let result = Date::from_calendar_date(year, month, day).or(Err("invalid date"))?;

                Ok(result)
            }

        rule percentage() -> Literal
            = p:$("-"? num()+ ("." num()+)?) "%" { Literal::Percentage(Arc::from(p)) }

        rule comparison() -> Comparison
            = "=" { BinaryExpression::eq }
            / ("<>" / "!=") { BinaryExpression::ne }
            / "<=" { BinaryExpression::le }
            / ">=" { BinaryExpression::ge }
            / "<" { BinaryExpression::lt }
            / ">" { BinaryExpression::gt }

        rule operand_suffix()
            = comparison() / kw_in() __* "[" / kw_is() __+ (kw_not() __+)? kw_null() !alpha_num()
            / "+" / "-" / "*" / "/" / "^" / "%"

        // A keyword-named remainder operand can also end the right side of
        // a comparison (0 < 17% or AS ok). Require another operand after
        // the connective. A bare negative number is subtraction, while a
        // negative comparison can start the next Boolean condition.
        rule logical_operand()
            = !(kw_as() __+ ident() __* ("," / ";" / ![_]))
              !(kw_in() __* "[" / kw_is() __+ (kw_not() __+)? kw_null() !alpha_num())
              (alpha() / num() / "'" / "@" / "$" / "(" / "["
               / "-" num()+ ("." num()+)? "%"? __* operand_suffix())

        // Adjacent identifiers are operands (17%end). Whitespace alone
        // does not end an expression: recognize the following clause too.
        rule percentage_boundary()
            = __* ("," / ";" / ")" / "]" / "=" / "<" / ">" / "!=" / ![_])
            / __+ (kw_as() __+ ident()
                 / kw_in() __* "["
                 / (kw_debit() / kw_credit() / kw_proceeds()) __+ "@"
                 / kw_method() __+ cost_method()
                 / kw_description() __+
                 / (kw_then() / kw_else() / kw_when()) __+
                 / date())

        rule literal() -> Literal
            = p:percentage() &percentage_boundary() { p }
            / r:real() { Literal::Real(r) }
            / d:date() { Literal::Date(d) }
            / !calendar_token() i:integer() { Literal::Integer(i) }
            / b:boolean() { Literal::Boolean(b) }
            / t:text() { Literal::Text(t) }
            / a:account_id() { Literal::Account(a) }
            / kw_null() { Literal::Null }


        rule unit_spec() -> UnitSpec
            = units:expression() __+ kw_units() __+ kw_at() __+ price:expression() { UnitSpec { units, price } }

        rule ledger_operation() -> LedgerOperation
            = kw_debit() __+ account:account_id() __+ us:unit_spec() { LedgerOperation::Debit(LedgerOperationData { account, amount: None, unit_spec: Some(us) }) }
            / kw_debit() __+ account:account_id() __* amount:expression()? { LedgerOperation::Debit(LedgerOperationData { account, amount, unit_spec: None }) }
            / kw_credit() __+ account:account_id() __+ us:unit_spec() { LedgerOperation::Credit(LedgerOperationData { account, amount: None, unit_spec: Some(us) }) }
            / kw_credit() __+ account:account_id() __* amount:expression()? { LedgerOperation::Credit(LedgerOperationData { account, amount, unit_spec: None }) }

        rule ledger_operations() -> Vec<LedgerOperation>
            = ledger_operations:(ledger_operation() ** (__* "," __*)) { ledger_operations }

        rule projection_expression() -> Expression
            = z:expression() _* kw_as() _* a:ident() { UnaryExpression::alias(z, a) }
            / expression()

        rule delimiter(stops: Delimiters)
            = word:$(kw_then() / kw_when() / kw_else() / kw_end()) !alpha_num() {?
                if stops.iter().any(|s| word.eq_ignore_ascii_case(s)) { Ok(()) } else { Err("CASE delimiter") }
            }

        // Try the normal expression first, since CASE keywords can be
        // variables. If it consumed the required delimiter as an operand
        // after "% or" or "% and", retry this field with that boundary.
        rule case_field(stops: Delimiters) -> Expression
            = e:expression() &(__* delimiter(stops)) { e }
            / e:expression_before(stops) &(__* delimiter(stops)) { e }

        // The same identifier can occur earlier in the field. Treat it as
        // a stop only where a complete clause can actually be parsed.
        rule case_boundary(stops: Delimiters)
            = &delimiter(stops) (then_clause() / when_expression() / else_expression() kw_end() / kw_end())

        // END terminates a CASE branch, but is also a legal variable name.
        rule case_result() -> Expression
            = p:percentage() &(__+ kw_end() !alpha_num()) { UnaryExpression::literal(p) }
            / case_field(&["END"])

        rule then_result() -> Expression
            // Prefer a complete ELSE branch over an apparent call to
            // "else" or subtraction from it (ELSE (1) or ELSE -1).
            = e:expression_before(&["ELSE"]) &(__+ else_expression() kw_end()) { e }
            / e:case_result() { e }
            / case_field(&["WHEN", "ELSE"])

        #[cache]
        rule then_clause() -> Expression
            = kw_then() __+ value:then_result() __+ &((kw_when() / kw_else() / kw_end()) !alpha_num()) { value }

        #[cache]
        rule when_expression() -> (Expression, Expression)
            = kw_when() __+ when:case_field(&["THEN"]) __+ then:then_clause() { (when, then) }

        #[cache]
        rule else_expression() -> Expression
            = kw_else() __+ else_:case_result() __+ { else_ }

        #[cache_left_rec]
        pub rule expression() -> Expression
            = expression_before(&[])

        rule expression_before(stops: Delimiters) -> Expression
            = precedence!{
                a:(@) __* kw_and() __* b:@ { BinaryExpression::and(a, b) }
                a:(@) __* kw_or() __* b:@ { BinaryExpression::or(a, b) }
                --
                kw_not() _* c:(@) { UnaryExpression::not(c) }
                --
                // A percentage ending a comparison can precede AND or OR.
                // Outside a comparison those names remain modulo operands,
                // including before subtraction or a CASE terminator.
                a:(@) __* op:comparison() __* p:percentage() &(__+ (kw_and() / kw_or()) !alpha_num() __* !case_boundary(stops) logical_operand()) {
                    op(a, UnaryExpression::literal(p))
                }
                a:(@) __* op:comparison() __* b:@ { op(a, b) }
                a:(@) __* kw_in() __* b:@ { BinaryExpression::in_(a, b) }
                --
                a:(@) __* "+" __* b:@ { BinaryExpression::add(a, b) }
                a:(@) __* "-" __* b:@ { BinaryExpression::subtract(a, b) }
                --
                a:(@) __* "*" __* b:@ { BinaryExpression::multiply(a, b) }
                a:(@) __* "/" __* b:@ { BinaryExpression::divide(a, b) }
                --
                a:(@) __* "%" __* b:@ { BinaryExpression::modulo(a, b) }
                a:(@) __* "^" __* b:@ { BinaryExpression::exponent(a, b) }
                --
                e:(@) __+ kw_is() _+ kw_null() { UnaryExpression::is_null(e) }
                e:(@) __+ kw_is() _+ kw_not() _+ kw_null() { UnaryExpression::is_not_null(e) }
                kw_with() __+ kw_rate() __+ r:ident() { UnaryExpression::rate(r) }
                kw_case() __* mtch:case_field(&["WHEN"])? __* when:when_expression()+ __* else_:else_expression()? __* kw_end() { CaseExpression::case(mtch, when, else_) }
                kw_case() __* when:when_expression()+ __* else_:else_expression()? __* kw_end() { CaseExpression::case(None, when, else_) }
                "$" name:ident() { UnaryExpression::parameter(name) }
                l:literal() { UnaryExpression::literal(l) }
                p:property() { UnaryExpression::property(p.0, p.1) }
                pos: position!() func:ident() _* "(" __* params:expression() ** (_* "," _*) __* ")" { FunctionExpression::function(func, params, pos ) }
                dim:dimension() { UnaryExpression::dimension(dim.0, dim.1) }
                i:ident() { UnaryExpression::ident(i) }
                --

                "(" __* c:expression() __* ")" { c }
                "[" __* c:expression() ** (_* "," _*) __* "]" { ListExpression::list(c) }
            }

        rule ident() -> Arc<str>
            = ident:$(alpha()alpha_num()*) { Arc::from(ident) }

        rule account_id() -> Arc<str>
            = "@" ident:$(alpha()alpha_num()*) { Arc::from(ident) }

        rule property() -> (Arc<str>, Arc<str>)
            = name:ident() "." key:ident() { (name, key) }

        rule dimensions() -> BTreeMap<Arc<str>, Expression>
            = pairs:dimension() ** (__* "," __*) {?
                let mut dimensions = BTreeMap::new();
                for (key, value) in pairs {
                    if dimensions.insert(key, value).is_some() {
                        return Err("unique dimension key");
                    }
                }
                Ok(dimensions)
            }

        rule dimension() -> (Arc<str>, Expression)
            = x:(name:ident() __* "=" __* value:expression() __* { (name, value) })

        rule journal() -> JournalExpression
            = kw_journal() __* date:expression() __* "," __* amount:expression() __* "," __* description:expression() __* dims:(kw_for() __+ dims:dimensions() {dims})? __* ops:ledger_operations() { JournalExpression {
                    date,
                    amount,
                    description,
                    operations: ops,
                    dimensions: dims.unwrap_or_default(),
                }
            }

        rule into_journal() -> IntoJournalExpression
            = kw_into() __+ kw_journal() __+ date:expression() __* "," __* description:expression() __* ops:ledger_operations() { IntoJournalExpression {
                    date,
                    description,
                    operations: ops,
                }
            }

        rule account_type() -> AccountType
            = kw_asset() { AccountType::Asset }
            / kw_liability() { AccountType::Liability }
            / kw_income() { AccountType::Income }
            / kw_expense() { AccountType::Expense }
            / kw_equity() { AccountType::Equity }

        rule account() -> AccountExpression
            = kw_account() __* id:account_id() __+ account_type:account_type() rate_id:(__+ u:units_clause() { u })? {
                AccountExpression {
                    id,
                    account_type,
                    unit_rate_id: rate_id,
                }
            }

        rule units_clause() -> Arc<str>
            = kw_units() __+ rate_id:text() { rate_id }

        rule rate() -> CreateRateExpression
            = kw_rate() __* id:ident() {
                CreateRateExpression {
                    id,
                }
            }

        rule compound() -> Compounding
            = kw_compound() __+ kw_daily() { Compounding::Daily }
            / kw_compound() __+ kw_continuous() { Compounding::Continuous }


        rule accrue_command() -> AccrueCommand
            = kw_accrue() __+ account_id:account_id() __+ kw_from() __+ start_date:expression() __+ kw_to() __+ end_date:expression() __+ kw_with() __+ kw_rate() __+ rate_id:ident() __* compounding:compound()? __* kw_by() __+ by_dimension:ident() __+ into_journal:into_journal() {
                AccrueCommand {
                    account_id,
                    rate_id,
                    compounding,
                    start_date,
                    end_date,
                    by_dimension,
                    into_journal,
                }
            }

        rule period() -> Period
            = kw_monthly() { Period::Monthly }
            / kw_quarterly() { Period::Quarterly }
            / kw_yearly() { Period::Yearly }

        rule distribute_command() -> DistributeCommand
            = kw_distribute() __+ amount:expression() __+ kw_from() __+ start_date:expression() __+ kw_to() __+ end_date:expression() __+ kw_period() __+ period:period() __* prorate:(kw_prorate() { true })? __* dims:(kw_for() __+ dims:dimensions() {dims})? __* kw_description() __+ description:expression() __* ops:ledger_operations() {
                DistributeCommand {
                    amount,
                    start_date,
                    end_date,
                    period,
                    prorate: prorate.unwrap_or(false),
                    dimensions: dims.unwrap_or_default(),
                    operations: ops,
                    description,
                }
            }


        rule set_command() -> SetCommand
            = kw_set() __+ kw_rate() __+ id:ident() __+ rate:expression() __+ date:expression() { SetCommand::Rate(SetRateExpression {
                id,
                date,
                rate
            })}

        rule cost_method() -> CostMethod
            = kw_fifo() { CostMethod::Fifo }
            / kw_lifo() { CostMethod::Lifo }
            / kw_average() { CostMethod::Average }

        rule sell_command() -> SellCommand
            = kw_sell() __+ units:expression() __+ kw_units() __+ kw_of() __+ account:account_id() __+ kw_at() __+ price:expression() __+ kw_on() __+ date:expression() __* dims:(kw_for() __+ dims:dimensions() {dims})? __* method:(kw_method() __+ m:cost_method() { m })? __* kw_proceeds() __+ proceeds_account:account_id() __+ kw_gain_loss() __+ gain_loss_account:account_id() __+ kw_description() __+ description:expression() {
                SellCommand {
                    units,
                    account,
                    price,
                    date,
                    method: method.unwrap_or(CostMethod::Fifo),
                    proceeds_account,
                    gain_loss_account,
                    description,
                    dimensions: dims.unwrap_or_default().into_iter().collect(),
                }
            }

        rule split_command() -> SplitCommand
            = kw_split() __+ account:account_id() __+ new_units:expression() __+ kw_for() __+ old_units:expression() __+ date:expression() {
                SplitCommand {
                    account,
                    new_units,
                    old_units,
                    date,
                }
            }

        rule create_command() -> CreateCommand
            = kw_create() __+ kw_entity() __+ name:text()  { CreateCommand::Entity(name) }
            / kw_create() __* journal:journal()  { CreateCommand::Journal(journal) }
            / kw_create() __* account:account()  { CreateCommand::Account(account) }
            / kw_create() __* rate:rate()  { CreateCommand::Rate(rate) }

        pub rule statement() -> Statement
            = c:create_command() { Statement::Create(c) }
            / kw_use() __+ kw_entity() __+ name:text() { Statement::UseEntity(name) }
            / kw_get() __+ e:projection_expression() ** (__* "," __*) { Statement::Get(GetExpression::get(e)) }
            / s:set_command() { Statement::Set(s) }
            / a:accrue_command() { Statement::Accrue(a) }
            / d:distribute_command() { Statement::Distribute(d) }
            / sl:sell_command() { Statement::Sell(sl) }
            / sp:split_command() { Statement::Split(sp) }
            / kw_begin() { Statement::Begin }
            / kw_commit() { Statement::Commit }
            / kw_rollback() { Statement::Rollback }

        pub rule statements() -> Vec<Statement>
            = __* s:statement() ** (__* ";" __*) __* ";"? __* { s }

    }
}

pub fn parse(input: &str) -> Result<Vec<Statement>, ParseError<LineCol>> {
    fql::statements(input)
}
