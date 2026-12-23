use bindings::{
    db::{
        DatabaseConnection, DatabaseImpl, EntityHandle, EntityList, FieldInput, InsertError,
        InsertErrorKind, ModelMeta, ModelsCheck, QueryBuilder,
    },
    validator_json,
};
use chrono::{TimeZone, Utc};
use json::JsonValue;
use mysql::{prelude::Queryable, OptsBuilder, Pool, Row, Value};
use photonyx_diag::{err, Context, Error};
use std::any::Any;

use crate::{
    dialect::MySqlDialect,
    insert::build_insert,
    introspect::MySqlSession,
    model::fill_model_entity,
    query::{SqlPart, SqlQuery},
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

fn query_error(error: mysql::Error, sql: &str) -> Error {
    return mysql_error(error).detail(format!("SQL: {sql}"));
}

fn insert_error_kind(error: &mysql::Error) -> InsertErrorKind {
    return match error {
        mysql::Error::MySqlError(error) => match error.code {
            // ER_DUP_ENTRY, ER_DUP_UNIQUE, ER_DUP_ENTRY_WITH_KEY_NAME
            1062 | 1169 | 1586 => InsertErrorKind::Duplicate,
            // ER_NO_REFERENCED_ROW, ER_NO_REFERENCED_ROW_2
            1216 | 1452 => InsertErrorKind::ForeignKey,
            _ => InsertErrorKind::Other,
        },
        _ => InsertErrorKind::Other,
    };
}

pub struct MySqlConnection {
    pool: Pool,
}

impl MySqlConnection {
    pub fn new(opts: OptsBuilder) -> Result<Self, Error> {
        return Ok(MySqlConnection {
            pool: Pool::new(opts).map_err(mysql_error)?,
        });
    }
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
        .user(Some(config.username));

    if !config.password.is_empty() {
        opts = opts.pass(Some(config.password));
    }

    return Ok(opts);
}

impl MySqlConnection {
    pub fn get_conn(&self) -> Result<mysql::PooledConn, Error> {
        return self
            .pool
            .get_conn()
            .map_err(mysql_error)
            .context("get connection");
    }
}

impl DatabaseConnection for MySqlConnection {
    fn as_any(&self) -> &dyn Any {
        return self;
    }

    fn new_query(&self, table: &str) -> Box<dyn QueryBuilder> {
        return Box::new(SqlQuery::new(table));
    }

    fn exec_value(&mut self, query_any: Box<dyn Any>) -> Result<Option<Box<dyn Any>>, Error> {
        let mut conn = self.get_conn()?;

        let query_box = match query_any.downcast::<SqlPart>() {
            Ok(value) => value,
            Err(_) => return Err(err!("invalid query type")),
        };

        let result: Option<Row> = match conn.exec_first(&query_box.raw, query_box.params) {
            Ok(value) => value,
            Err(error) => return Err(query_error(error, &query_box.raw)),
        };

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
    ) -> Result<Option<EntityHandle>, Error> {
        let mut conn = self.get_conn()?;

        let query_box = match query_any.downcast::<SqlPart>() {
            Ok(value) => value,
            Err(_) => return Err(err!("invalid query type")),
        };

        let result: Option<Row> = match conn.exec_first(&query_box.raw, query_box.params) {
            Ok(value) => value,
            Err(error) => return Err(query_error(error, &query_box.raw)),
        };

        if let Some(value) = result {
            let entity = model.init_entity()?;
            if let Err(error) = fill_model_entity(model, value, entity) {
                model.deinit_entity(entity);
                return Err(error);
            }

            return Ok(Some(entity));
        }

        return Ok(None);
    }

    fn exec_all(
        &mut self,
        model: &ModelMeta,
        query_any: Box<dyn Any>,
    ) -> Result<EntityList, Error> {
        let mut conn = self.get_conn()?;

        let query_box = match query_any.downcast::<SqlPart>() {
            Ok(value) => value,
            Err(_) => return Err(err!("invalid query type")),
        };

        let iter = match conn.exec_iter(&query_box.raw, query_box.params) {
            Ok(value) => value,
            Err(error) => return Err(query_error(error, &query_box.raw)),
        };

        let mut result = model.init_entity_list();
        for item in iter {
            match item {
                Ok(value) => {
                    let entity = model.init_entity()?;
                    if let Err(error) = fill_model_entity(model, value, entity) {
                        model.deinit_entity(entity);
                        return Err(error);
                    }

                    result.push(entity);
                }
                Err(error) => return Err(query_error(error, &query_box.raw)),
            }
        }

        return Ok(result);
    }

    fn insert(&mut self, model: &ModelMeta, fields: &[FieldInput]) -> Result<u64, InsertError> {
        let query = build_insert(model, fields)?;
        let mut conn = self.get_conn()?;

        if let Err(error) = conn.exec_drop(&query.raw, query.params) {
            return Err(InsertError {
                kind: insert_error_kind(&error),
                error: query_error(error, &query.raw),
            });
        }

        return Ok(conn.last_insert_id());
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
        return Ok(Box::new(MySqlConnection::new(connection_opts(
            raw_config,
        )?)?));
    }
}
