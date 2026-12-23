use crate::query::{append_name, SqlPart};
use bindings::db::{FieldInput, FieldValue, ModelMeta};
use chrono::{DateTime, Datelike, Timelike};
use mysql::Value;
use photonyx_diag::{err, Error};

pub fn build_insert(model: &ModelMeta, fields: &[FieldInput]) -> Result<SqlPart, Error> {
    let mut result = SqlPart::new();
    let mut values = String::new();

    result.append("INSERT INTO ");
    append_name(&mut result.raw, &model.table);
    result.append(" (");

    for (i, item) in fields.iter().enumerate() {
        let field = model
            .fields
            .get(item.index as usize)
            .ok_or_else(|| err!("the model has no field #{}", item.index))?;

        if i > 0 {
            result.append(", ");
            values.push_str(", ");
        }

        append_name(&mut result.raw, &field.column);

        let value = match &item.value {
            FieldValue::Now => {
                values.push_str("CURRENT_TIMESTAMP");
                continue;
            }
            FieldValue::Null => Value::NULL,
            FieldValue::Int(value) => Value::Int(*value),
            FieldValue::UInt(value) => Value::UInt(*value),
            FieldValue::Float(value) => Value::Double(*value),
            FieldValue::Bool(value) => Value::Int(*value as i64),
            // SAFETY: the module keeps the string alive during the call
            FieldValue::Str(value) => Value::Bytes(unsafe { value.as_slice() }.to_owned()),
            FieldValue::DateTime(micros) => datetime_value(*micros)
                .ok_or_else(|| err!("field `{}`: datetime is out of range", &field.name))?,
        };

        values.push('?');
        result.params.push(value);
    }

    result.append(format!(") VALUES ({values})"));
    return Ok(result);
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
