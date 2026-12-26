use bindings::{
    db::{
        DatabaseConnection, DatabaseImpl, EntityHandle, EntityList, FieldInput, FieldValue,
        ModelMeta, ModelsCheck, QueryBuilder, QueryError, QueryErrorKind, SqlCell, SqlRows,
    },
    validator_json,
};
use chrono::{TimeZone, Utc};
use json::JsonValue;
use mysql::{
    consts::CapabilityFlags, prelude::Queryable, DriverError, OptsBuilder, Pool, PooledConn, Row,
    Value,
};
use photonyx_diag::{err, Context, Error};
use std::any::Any;

use crate::{
    dialect::MySqlDialect,
    introspect::MySqlSession,
    model::{fill_model_entity, parse_datetime, value_to_bytes},
    query::{SqlPart, SqlQuery},
    write::{build_delete, build_insert, build_update, build_update_by_key, param_value},
};

validator_json! {
    ConnectionConfig,
    host: String,
    port: u16,
    name: String,
    username: String,
    password: String
}

/// `ERROR 1146 (42S02): message`, as the `mysql` client prints it
pub fn mysql_error(error: mysql::Error) -> Error {
    return match error {
        mysql::Error::MySqlError(error) => {
            err!("ERROR {} ({}): {}", error.code, error.state, error.message)
        }
        // `Display` of the outer enum wraps these in `DriverError { ... }`
        mysql::Error::DriverError(error) => Error::new(error.to_string()),
        mysql::Error::IoError(error) => Error::new(error.to_string()),
        mysql::Error::CodecError(error) => Error::new(error.to_string()),
        mysql::Error::UrlError(error) => Error::new(error.to_string()),
        other => Error::new(other.to_string()),
    };
}

fn error_kind(error: &mysql::Error) -> QueryErrorKind {
    return match error {
        mysql::Error::MySqlError(error) => match error.code {
            // ER_DUP_ENTRY, ER_DUP_UNIQUE, ER_DUP_ENTRY_WITH_KEY_NAME
            1062 | 1169 | 1586 => QueryErrorKind::Duplicate,
            // ER_NO_REFERENCED_ROW, ER_ROW_IS_REFERENCED and their `_2` versions
            1216 | 1217 | 1451 | 1452 => QueryErrorKind::ForeignKey,
            // ER_SERVER_SHUTDOWN, ER_CONNECTION_KILLED, ER_CLIENT_INTERACTION_TIMEOUT
            1053 | 1927 | 4031 => QueryErrorKind::ConnectionLost,
            _ => QueryErrorKind::Other,
        },
        mysql::Error::DriverError(
            DriverError::MismatchedStmtParams(..) | DriverError::Params(_),
        ) => QueryErrorKind::Other,
        error if error.is_connectivity_error() => QueryErrorKind::ConnectionLost,
        _ => QueryErrorKind::Other,
    };
}

fn ends_transaction(error: &mysql::Error) -> bool {
    return match error {
        // ER_CHECKREAD (MariaDB), ER_LOCK_WAIT_TIMEOUT, ER_LOCK_DEADLOCK
        mysql::Error::MySqlError(error) if matches!(error.code, 1020 | 1205 | 1213) => true,
        error => error_kind(error) == QueryErrorKind::ConnectionLost,
    };
}

fn query_error(error: mysql::Error, sql: &str) -> QueryError {
    return QueryError {
        kind: error_kind(&error),
        error: mysql_error(error).detail(format!("SQL: {sql}")),
    };
}

enum Source {
    Pool(Pool),
    /// `None` when the transaction is finished
    Transaction(Option<PooledConn>),
}

pub struct MySqlConnection {
    source: Source,
}

impl MySqlConnection {
    pub fn new(opts: OptsBuilder) -> Result<Self, Error> {
        return Ok(MySqlConnection {
            source: Source::Pool(Pool::new(opts).map_err(mysql_error)?),
        });
    }

    pub fn get_conn(&self) -> Result<PooledConn, Error> {
        return match &self.source {
            Source::Pool(pool) => pool
                .get_conn()
                .map_err(mysql_error)
                .context("get connection"),
            Source::Transaction(_) => Err(err!("already in a transaction")),
        };
    }

    /// `call` runs the statement on the connection of the transaction or on one from the pool
    fn run<T>(
        &mut self,
        query: &SqlPart,
        call: impl FnOnce(&mut PooledConn) -> Result<T, mysql::Error>,
    ) -> Result<T, QueryError> {
        let conn = match &mut self.source {
            Source::Pool(_) => {
                if query.is_locking {
                    return Err(err!("a row lock works only in a transaction")
                        .detail(format!("SQL: {}", query.raw))
                        .into());
                }

                let mut conn = self.pooled()?;
                return call(&mut conn).map_err(|error| query_error(error, &query.raw));
            }
            Source::Transaction(conn) => conn,
        };

        let active = conn.as_mut().ok_or_else(finished)?;
        let result = call(active);
        if result.as_ref().is_err_and(ends_transaction) {
            *conn = None;
        }

        return result.map_err(|error| query_error(error, &query.raw));
    }

    fn pooled(&self) -> Result<PooledConn, QueryError> {
        return self.get_conn().map_err(|error| QueryError {
            kind: QueryErrorKind::ConnectionLost,
            error,
        });
    }

    fn affected(&mut self, query: SqlPart) -> Result<u64, QueryError> {
        return self.run(&query, |conn| {
            conn.exec_drop(&query.raw, &query.params)?;
            return Ok(conn.affected_rows());
        });
    }

    fn finish(&mut self, sql: &str) -> Result<(), QueryError> {
        let conn = match &mut self.source {
            Source::Pool(_) => return Err(err!("not a transaction").into()),
            Source::Transaction(conn) => conn.take(),
        };

        return conn
            .ok_or_else(finished)?
            .query_drop(sql)
            .map_err(|error| query_error(error, sql));
    }
}

impl Drop for MySqlConnection {
    fn drop(&mut self) {
        if let Source::Transaction(Some(conn)) = &mut self.source {
            // A connection that fails here is closed by the pool, which rolls back too
            let _ = conn.query_drop("ROLLBACK");
        }
    }
}

fn finished() -> QueryError {
    return err!("the transaction is already finished").into();
}

fn downcast_query(query: Box<dyn Any>) -> Result<Box<SqlPart>, Error> {
    return query
        .downcast::<SqlPart>()
        .map_err(|_| err!("invalid query type"));
}

fn fill_entity(model: &ModelMeta, row: Row) -> Result<EntityHandle, Error> {
    let entity = model.init_entity()?;
    if let Err(error) = fill_model_entity(model, row, entity) {
        model.deinit_entity(entity);
        return Err(error);
    }

    return Ok(entity);
}

fn sql_cell(value: Value) -> SqlCell {
    return match value {
        Value::NULL => SqlCell::Null,
        Value::Int(number) => SqlCell::Int(number),
        Value::UInt(number) => SqlCell::UInt(number),
        Value::Float(number) => SqlCell::Float(number as f64),
        Value::Double(number) => SqlCell::Float(number),
        Value::Bytes(raw) => SqlCell::Bytes(raw),
        // `0000-00-00` is not a date
        Value::Date(..) => parse_datetime(&value).map_or(SqlCell::Null, |datetime| {
            SqlCell::DateTime(datetime.timestamp_micros())
        }),
        Value::Time(..) => SqlCell::Bytes(value_to_bytes(&value)),
    };
}

pub fn connection_opts(raw_config: &JsonValue) -> Result<OptsBuilder, Error> {
    let mut config = ConnectionConfig {
        host: "127.0.0.1".to_owned(),
        port: 3306,
        name: String::new(),
        username: String::new(),
        password: String::new(),
    };

    if let Err(error) = config.assign_json(raw_config) {
        return Err(err!("`{}`: {}", error.path.join("."), error.message));
    }

    if config.name.is_empty() {
        return Err(err!("`name` is required"));
    }

    if config.username.is_empty() {
        return Err(err!("`username` is required"));
    }

    let mut opts = OptsBuilder::new()
        .ip_or_hostname(Some(config.host))
        .tcp_port(config.port)
        .db_name(Some(config.name))
        .user(Some(config.username))
        // Photonyx reads and writes all dates in UTC
        .init(vec!["SET SESSION time_zone = '+00:00'"]);

    if !config.password.is_empty() {
        opts = opts.pass(Some(config.password));
    }

    return Ok(opts);
}

/// Options for queries of the core. Migrations keep `sql_mode` of the server.
fn runtime_opts(raw_config: &JsonValue) -> Result<OptsBuilder, Error> {
    return Ok(connection_opts(raw_config)?
        .init(vec![
            "SET SESSION time_zone = '+00:00', sql_mode = \
            'STRICT_ALL_TABLES,NO_ZERO_DATE,NO_ZERO_IN_DATE,NO_ENGINE_SUBSTITUTION'",
        ])
        // `affected_rows` of an update counts matched rows
        .additional_capabilities(CapabilityFlags::CLIENT_FOUND_ROWS));
}

impl DatabaseConnection for MySqlConnection {
    fn as_any(&self) -> &dyn Any {
        return self;
    }

    fn new_query(&self, table: &str) -> Box<dyn QueryBuilder> {
        return Box::new(SqlQuery::new(table));
    }

    fn exec_value(&mut self, query_any: Box<dyn Any>) -> Result<Option<Box<dyn Any>>, QueryError> {
        let query = downcast_query(query_any)?;
        let result: Option<Row> =
            self.run(&query, |conn| conn.exec_first(&query.raw, &query.params))?;

        if let Some(mut row) = result {
            if let Some(value) = row.take::<Value, usize>(0) {
                return Ok(match value {
                    Value::NULL => None,
                    Value::Bytes(items) => Some(Box::new(items)),
                    Value::Int(number) => Some(Box::new(number)),
                    Value::UInt(number) => {
                        let b = Box::new(number);
                        Some(b)
                    }
                    Value::Float(number) => Some(Box::new(number)),
                    Value::Double(number) => Some(Box::new(number)),
                    Value::Date(year, month, day, hour, min, sec, _) => {
                        let datetime = Utc.with_ymd_and_hms(
                            year as i32,
                            month as u32,
                            day as u32,
                            hour as u32,
                            min as u32,
                            sec as u32,
                        );
                        if let chrono::offset::LocalResult::Single(parsed) = datetime {
                            Some(Box::new(parsed))
                        } else {
                            None
                        }
                    }
                    Value::Time(_, _, _, _, _, _) => None,
                });
            }
        }

        return Ok(None);
    }

    fn exec_first(
        &mut self,
        model: &ModelMeta,
        query_any: Box<dyn Any>,
    ) -> Result<Option<EntityHandle>, QueryError> {
        let query = downcast_query(query_any)?;
        let result: Option<Row> =
            self.run(&query, |conn| conn.exec_first(&query.raw, &query.params))?;

        return match result {
            Some(row) => Ok(Some(fill_entity(model, row)?)),
            None => Ok(None),
        };
    }

    fn exec_all(
        &mut self,
        model: &ModelMeta,
        query_any: Box<dyn Any>,
    ) -> Result<EntityList, QueryError> {
        let query = downcast_query(query_any)?;
        return self
            .run(&query, |conn| {
                let mut result = model.init_entity_list();
                for row in conn.exec_iter(&query.raw, &query.params)? {
                    match fill_entity(model, row?) {
                        Ok(entity) => result.push(entity),
                        Err(error) => return Ok(Err(error)),
                    }
                }

                return Ok(Ok(result));
            })?
            .map_err(QueryError::from);
    }

    fn insert(&mut self, model: &ModelMeta, fields: &[FieldInput]) -> Result<u64, QueryError> {
        let query = build_insert(model, fields)?;
        return self.run(&query, |conn| {
            conn.exec_drop(&query.raw, &query.params)?;
            return Ok(conn.last_insert_id());
        });
    }

    fn update(
        &mut self,
        model: &ModelMeta,
        fields: &[FieldInput],
        conditions: &JsonValue,
    ) -> Result<u64, QueryError> {
        return self.affected(build_update(model, fields, conditions)?);
    }

    // `ON DUPLICATE KEY UPDATE` would change a row that matches by another unique key
    fn upsert(
        &mut self,
        model: &ModelMeta,
        key: &[FieldInput],
        changes: &[FieldInput],
    ) -> Result<(), QueryError> {
        if self.affected(build_update_by_key(model, key, changes)?)? != 0 {
            return Ok(());
        }

        let duplicate = match self.affected(build_insert(model, key.iter().chain(changes))?) {
            Err(error) if error.kind == QueryErrorKind::Duplicate => error,
            result => return result.map(|_| ()),
        };

        // Another connection could have inserted this key after the first `UPDATE`
        if self.affected(build_update_by_key(model, key, changes)?)? != 0 {
            return Ok(());
        }

        return Err(duplicate);
    }

    fn delete(&mut self, model: &ModelMeta, conditions: &JsonValue) -> Result<u64, QueryError> {
        return self.affected(build_delete(model, conditions)?);
    }

    fn sql(&mut self, sql: &str, params: &[FieldValue]) -> Result<SqlRows, QueryError> {
        let mut query = SqlPart::new();
        query.append(sql);

        for param in params {
            let value = param_value(param)?.ok_or_else(|| {
                err!("the current time of the database can not be an SQL parameter")
            })?;
            query.params.push(value);
        }

        return self.run(&query, |conn| {
            let rows = conn.exec_iter(&query.raw, &query.params)?;
            let mut result = SqlRows {
                columns: rows
                    .columns()
                    .as_ref()
                    .iter()
                    .map(|column| column.name_str().into_owned())
                    .collect(),
                cells: Vec::new(),
            };

            for row in rows {
                result.cells.extend(row?.unwrap().into_iter().map(sql_cell));
            }

            return Ok(result);
        });
    }

    fn begin(&mut self) -> Result<Box<dyn DatabaseConnection>, QueryError> {
        if let Source::Transaction(_) = &self.source {
            return Err(err!("already in a transaction").into());
        }

        let sql = "START TRANSACTION";
        let mut conn = self.pooled()?;
        conn.query_drop(sql)
            .map_err(|error| query_error(error, sql))?;

        return Ok(Box::new(MySqlConnection {
            source: Source::Transaction(Some(conn)),
        }));
    }

    fn commit(&mut self) -> Result<(), QueryError> {
        return self.finish("COMMIT");
    }

    fn rollback(&mut self) -> Result<(), QueryError> {
        return self.finish("ROLLBACK");
    }

    fn check_models(&self, models: &[(String, String)]) -> Result<Option<ModelsCheck>, Error> {
        let mut session = MySqlSession::new(self.get_conn()?);
        return photonyx_sql_shared::migrate::check_models(&mut session, &MySqlDialect, models)
            .map(Some);
    }
}

pub struct MySqlImpl;

impl DatabaseImpl for MySqlImpl {
    fn get_id(&self) -> String {
        return "mysql".to_owned();
    }

    fn connect(&self, raw_config: &JsonValue) -> Result<Box<dyn DatabaseConnection>, Error> {
        return Ok(Box::new(MySqlConnection::new(runtime_opts(raw_config)?)?));
    }
}
