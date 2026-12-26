use crate::query::{append_name, SqlPart};
use bindings::db::{FieldInput, FieldValue, ModelField, ModelMeta};
use chrono::{DateTime, Datelike, Timelike};
use json::JsonValue;
use mysql::Value;
use photonyx_diag::{err, Context, Error};

pub fn build_insert<'a>(
    model: &ModelMeta,
    fields: impl IntoIterator<Item = &'a FieldInput>,
) -> Result<SqlPart, Error> {
    let mut result = SqlPart::new();
    let mut values = SqlPart::new();

    result.append("INSERT INTO ");
    append_name(&mut result.raw, &model.table);
    result.append(" (");

    for (i, item) in fields.into_iter().enumerate() {
        let field = find_field(model, item)?;
        if i > 0 {
            result.append(", ");
            values.append(", ");
        }

        append_name(&mut result.raw, &field.column);
        append_field_value(&mut values, field, item)?;
    }

    result.append(") VALUES (");
    result.append_part(values);
    result.append(")");
    return Ok(result);
}

pub fn build_update(
    model: &ModelMeta,
    fields: &[FieldInput],
    conditions: &JsonValue,
) -> Result<SqlPart, Error> {
    let mut result = SqlPart::new();
    result.append("UPDATE ");
    append_name(&mut result.raw, &model.table);
    result.append(" SET ");
    append_assignments(&mut result, model, fields, ", ")?;
    append_conditions(&mut result, conditions)?;
    return Ok(result);
}

/// `UPDATE` of the row with the given unique key
pub fn build_update_by_key(
    model: &ModelMeta,
    key: &[FieldInput],
    changes: &[FieldInput],
) -> Result<SqlPart, Error> {
    let mut result = SqlPart::new();
    result.append("UPDATE ");
    append_name(&mut result.raw, &model.table);
    result.append(" SET ");

    // The number of matched rows is needed even when there is nothing to change
    let assigned = if changes.is_empty() { key } else { changes };
    append_assignments(&mut result, model, assigned, ", ")?;
    result.append(" WHERE ");
    append_assignments(&mut result, model, key, " AND ")?;
    return Ok(result);
}

pub fn build_delete(model: &ModelMeta, conditions: &JsonValue) -> Result<SqlPart, Error> {
    let mut result = SqlPart::new();
    result.append("DELETE FROM ");
    append_name(&mut result.raw, &model.table);
    append_conditions(&mut result, conditions)?;
    return Ok(result);
}

/// `None` is `CURRENT_TIMESTAMP`
pub fn param_value(value: &FieldValue) -> Result<Option<Value>, Error> {
    return Ok(Some(match value {
        FieldValue::Now => return Ok(None),
        FieldValue::Null => Value::NULL,
        FieldValue::Int(value) => Value::Int(*value),
        FieldValue::UInt(value) => Value::UInt(*value),
        FieldValue::Float(value) => Value::Double(*value),
        FieldValue::Bool(value) => Value::Int(*value as i64),
        // SAFETY: the module keeps the string alive during the call
        FieldValue::Str(value) => Value::Bytes(unsafe { value.as_slice() }.to_owned()),
        FieldValue::DateTime(micros) => {
            datetime_value(*micros).ok_or_else(|| err!("datetime is out of range"))?
        }
    }));
}

fn find_field<'a>(model: &'a ModelMeta, item: &FieldInput) -> Result<&'a ModelField, Error> {
    return model
        .fields
        .get(item.index as usize)
        .ok_or_else(|| err!("the model has no field #{}", item.index));
}

/// `a = ?, b = ?`, also conditions with `separator` = `AND`
fn append_assignments(
    result: &mut SqlPart,
    model: &ModelMeta,
    fields: &[FieldInput],
    separator: &str,
) -> Result<(), Error> {
    for (i, item) in fields.iter().enumerate() {
        let field = find_field(model, item)?;
        if i > 0 {
            result.append(separator);
        }

        append_name(&mut result.raw, &field.column);
        result.append(" = ");
        append_field_value(result, field, item)?;
    }

    return Ok(());
}

fn append_field_value(
    result: &mut SqlPart,
    field: &ModelField,
    item: &FieldInput,
) -> Result<(), Error> {
    match param_value(&item.value).with_context(|| format!("field `{}`", &field.name))? {
        Some(value) => {
            result.append("?");
            result.params.push(value);
        }
        None => result.append("CURRENT_TIMESTAMP"),
    }

    return Ok(());
}

fn append_conditions(result: &mut SqlPart, conditions: &JsonValue) -> Result<(), Error> {
    let mut part = SqlPart::new();
    part.query(conditions);
    if part.raw.is_empty() {
        return Err(err!("no conditions: this would affect the whole table"));
    }

    result.append(" WHERE ");
    result.append_part(part);
    return Ok(());
}

fn datetime_value(micros: i64) -> Option<Value> {
    let datetime = DateTime::from_timestamp_micros(micros)?;
    let year = u16::try_from(datetime.year())
        .ok()
        .filter(|year| *year <= 9999)?;

    return Some(Value::Date(
        year,
        datetime.month() as u8,
        datetime.day() as u8,
        datetime.hour() as u8,
        datetime.minute() as u8,
        datetime.second() as u8,
        datetime.timestamp_subsec_micros(),
    ));
}
