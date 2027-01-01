//! A version holds the opening state before a lot's first change on
//! a given day. The earliest later version is the closing state as of
//! the requested day. No later version means the current lot still applies.
use super::*;

fn db_error(error: rusqlite::Error) -> StorageError {
    StorageError::DatabaseError(error.to_string())
}

const AS_OF: &str = "WITH visible AS (
    SELECT l.id, l.date, COALESCE(h.units_remaining,l.units_remaining) AS units,
           COALESCE(h.cost_per_unit,l.cost_per_unit) AS price,
           CASE WHEN h.lot_id IS NULL THEN l.remaining_cost ELSE h.remaining_cost END AS cost
    FROM lots l
    LEFT JOIN lot_history h ON h.lot_id=l.id AND h.changed_on=(
        SELECT MIN(v.changed_on) FROM lot_history v WHERE v.lot_id=l.id AND v.changed_on > ?3
    )
    WHERE l.entity_id=?1 AND l.account_id=?2 AND l.date <= ?3
      AND decimal_positive(COALESCE(h.units_remaining,l.units_remaining))
      AND (?4 IS NULL OR EXISTS (
          SELECT 1 FROM lot_dimensions d WHERE d.lot_id=l.id AND d.dimension_key=?4 AND d.dimension_type=?6
            AND (d.dimension_value=?5 OR d.dimension_type='string' AND instr(d.dimension_value, ?5 || '/') = 1)
      ))
)";

pub(super) fn read_units(
    conn: &Connection,
    entity_id: &str,
    account_id: &str,
    date: Date,
    dimension: Option<&(Arc<str>, Arc<DataValue>)>,
) -> Result<Decimal, StorageError> {
    let (key, kind, value) = if let Some((k, v)) = dimension {
        let (kind, value) = encode(v)?;
        (Some(k.as_ref()), kind, value)
    } else {
        (None, "", String::new())
    };
    let query = format!("{AS_OF} SELECT decimal_sum(units) FROM visible");
    let total: String = conn
        .query_row(
            &query,
            params![entity_id, account_id, date_to_str(date), key, value, kind],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    decimal_value(&total)
}

pub(super) fn read_lots(
    conn: &Connection,
    entity_id: &str,
    account_id: &str,
    date: Date,
    dimension: Option<&(Arc<str>, Arc<DataValue>)>,
) -> Result<Vec<LotItem>, StorageError> {
    let (key, kind, value) = if let Some((k, v)) = dimension {
        let (kind, value) = encode(v)?;
        (Some(k.as_ref()), kind, value)
    } else {
        (None, "", String::new())
    };
    let query = format!(
        "{AS_OF} SELECT v.id,v.date,v.units,v.price,v.cost,d.dimension_key,d.dimension_value,d.dimension_type
        FROM visible v LEFT JOIN lot_dimensions d ON d.lot_id=v.id ORDER BY v.date,v.id"
    );
    let mut result: Vec<LotItem> = Vec::new();
    let mut previous = None;
    let mut stmt = conn.prepare(&query).map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            entity_id,
            account_id,
            date_to_str(date),
            key,
            value,
            kind
        ])
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id: i64 = row.get(0).map_err(db_error)?;
        if previous != Some(id) {
            let day: String = row.get(1).map_err(db_error)?;
            let qty: String = row.get(2).map_err(db_error)?;
            let price: String = row.get(3).map_err(db_error)?;
            let cost: Option<String> = row.get(4).map_err(db_error)?;
            let holding = Holding {
                units: decimal_value(&qty)?,
                cost: cost.as_deref().map(decimal_value).transpose()?,
            };
            let cost_per_unit = decimal_value(&price)?;
            result.push(LotItem {
                date: str_to_date(&day),
                units: holding.units,
                cost_per_unit,
                total_cost: holding.total(cost_per_unit)?,
                dimensions: BTreeMap::new(),
            });
            previous = Some(id);
        }
        let key: Option<String> = row.get(5).map_err(db_error)?;
        if let Some(key) = key {
            let value: String = row.get(6).map_err(db_error)?;
            result.last_mut().expect("current lot").dimensions.insert(
                Arc::from(key),
                decode(&row.get::<_, String>(7).map_err(db_error)?, &value)?,
            );
        }
    }
    Ok(result)
}

pub(super) fn selected_lots(
    conn: &Connection,
    entity_id: &str,
    account_id: &str,
    date: Option<Date>,
    dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
) -> Result<Vec<(i64, Holding, Decimal)>, StorageError> {
    // Include lots closed later so backdating cannot silently rewrite history.
    let mut values = vec![
        entity_id.to_owned(),
        account_id.to_owned(),
        date_to_str(date.unwrap_or(Date::MAX)),
    ];
    let mut query = String::from(
        "SELECT id,units_remaining,cost_per_unit,remaining_cost,
        EXISTS(SELECT 1 FROM lot_history h WHERE h.lot_id=lots.id AND h.changed_on > ?3)
        FROM lots WHERE entity_id=?1 AND account_id=?2 AND date <= ?3
        AND (decimal_positive(units_remaining) OR EXISTS(SELECT 1 FROM lot_history h WHERE h.lot_id=lots.id AND h.changed_on > ?3))",
    );
    for (key, value) in dimensions {
        let k = values.len() + 1;
        let v = k + 1;
        let ty = v + 1;
        query.push_str(&format!(" AND EXISTS(SELECT 1 FROM lot_dimensions d WHERE d.lot_id=lots.id
            AND d.dimension_key=?{k} AND d.dimension_type=?{ty} AND (d.dimension_value=?{v} OR d.dimension_type='string' AND instr(d.dimension_value, ?{v} || '/') = 1))"));
        values.push(key.to_string());
        let (kind, text) = encode(value)?;
        values.push(text);
        values.push(kind.to_owned());
    }
    query.push_str(" ORDER BY date,id");
    let mut lots = Vec::new();
    let mut stmt = conn.prepare(&query).map_err(db_error)?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(values))
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let later: bool = row.get(4).map_err(db_error)?;
        if later {
            return Err(StorageError::Other(
                "Cannot backdate inventory across a later lot change".into(),
            ));
        }
        let id: i64 = row.get(0).map_err(db_error)?;
        let qty: String = row.get(1).map_err(db_error)?;
        let price: String = row.get(2).map_err(db_error)?;
        let cost: Option<String> = row.get(3).map_err(db_error)?;
        lots.push((
            id,
            Holding {
                units: decimal_value(&qty)?,
                cost: cost.as_deref().map(decimal_value).transpose()?,
            },
            decimal_value(&price)?,
        ));
    }
    Ok(lots)
}

pub(super) fn mark_change(
    conn: &Connection,
    entity: &str,
    account: &str,
    date: Option<Date>,
) -> Result<(), StorageError> {
    if let Some(day) = date {
        conn.execute(
            "UPDATE accounts SET last_lot_change=?3 WHERE entity_id=?1 AND id=?2
             AND (last_lot_change IS NULL OR last_lot_change < ?3)",
            params![entity, account, date_to_str(day)],
        )
        .map_err(db_error)?;
    }
    Ok(())
}

pub(super) fn remember(conn: &Connection, id: i64, date: Option<Date>) -> Result<(), StorageError> {
    if let Some(day) = date {
        conn.execute(
            "INSERT INTO lot_history (lot_id,changed_on,units_remaining,cost_per_unit,remaining_cost)
            SELECT id,?1,units_remaining,cost_per_unit,remaining_cost FROM lots WHERE id=?2
            ON CONFLICT (lot_id,changed_on) DO NOTHING",
            params![date_to_str(day),id],
        ).map_err(db_error)?;
    }
    Ok(())
}

pub(super) fn deplete_selected(
    conn: &Connection,
    entity_id: &str,
    account_id: &str,
    date: Option<Date>,
    units: Decimal,
    method: &CostMethod,
    dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
) -> Result<dblentry_core::depletion::Sale, StorageError> {
    let lots = selected_lots(conn, entity_id, account_id, date, dimensions)?;
    let sale = dblentry_core::depletion::plan(lots, units, method)?;
    let mut query = conn
        .prepare_cached(
            "SELECT dimension_key,dimension_type,dimension_value
         FROM lot_dimensions WHERE lot_id=?1",
        )
        .map_err(db_error)?;
    let result = sale.allocations(|id| {
        let mut tags = BTreeMap::new();
        let mut rows = query.query([id]).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let key: String = row.get(0).map_err(db_error)?;
            let kind: String = row.get(1).map_err(db_error)?;
            let value: String = row.get(2).map_err(db_error)?;
            tags.insert(key.into(), decode(&kind, &value)?);
        }
        Ok(tags)
    })?;
    if !sale.changes.is_empty() {
        mark_change(conn, entity_id, account_id, date)?;
    }
    for change in sale.changes {
        let (id, holding) = (change.id, change.remaining);
        remember(conn, id, date)?;
        let cost = holding.cost.map(|value| value.to_string());
        let changed = conn
            .execute(
                "UPDATE lots SET units_remaining=?1,remaining_cost=?2 WHERE id=?3",
                params![holding.units.to_string(), cost, id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if changed != 1 {
            return Err(StorageError::DatabaseError("Lot update failed".into()));
        }
    }
    Ok(result)
}
