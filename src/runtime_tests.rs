use crate::{db_tests::servers, MySqlImpl};
use bindings::db::{
    DatabaseConnection, DatabaseImpl, FieldInput, FieldValue, ModelField, ModelFieldType,
    ModelMeta, QueryError, QueryErrorKind, SqlCell, SqlRows,
};
use json::{object, JsonValue};
use photonyx_models::runtime::FieldType;
use std::{ffi::c_void, ptr::null_mut};

extern "C" fn no_init() -> *mut c_void {
    return null_mut();
}

extern "C" fn no_deinit(_: *mut c_void) {}
extern "C" fn no_setter(_: *mut c_void, _: *const c_void) {}

type Conn = Box<dyn DatabaseConnection>;

fn field(name: &str, type_id: ModelFieldType, storage: FieldType) -> ModelField {
    return ModelField {
        name: name.to_owned(),
        column: name.to_owned(),
        type_id,
        storage,
        nullable: true,
        enum_values: Vec::new(),
        setter: no_setter,
    };
}

/// Fields: 0 - `id`, 1 - `parent`, 2 - `name`, 3 - `at`
fn model(table: &str) -> ModelMeta {
    return ModelMeta {
        db: "main".to_owned(),
        name: "Item".to_owned(),
        table: table.to_owned(),
        primary_key_cols: vec!["id".to_owned()],
        fields: vec![
            field("id", ModelFieldType::U32, FieldType::U32),
            field("parent", ModelFieldType::U32, FieldType::U32),
            field("name", ModelFieldType::String, FieldType::Text),
            field("at", ModelFieldType::DateTime, FieldType::DateTime),
        ],
        init: no_init,
        deinit: no_deinit,
    };
}

fn set(index: u32, value: FieldValue) -> FieldInput {
    return FieldInput { index, value };
}

fn text(value: &'static str) -> FieldValue {
    return FieldValue::Str(value.into());
}

fn sql(conn: &mut Conn, raw: &str) -> SqlRows {
    return conn.sql(raw, &[]).expect(raw);
}

fn count(conn: &mut Conn, table: &str) -> SqlCell {
    return sql(conn, &format!("SELECT COUNT(*) FROM {table}")).cells.remove(0);
}

fn kind<T>(result: Result<T, QueryError>) -> QueryErrorKind {
    return match result {
        Ok(_) => panic!("an error is expected"),
        Err(error) => error.kind,
    };
}

/// Every test has its own table, so they can run in parallel
fn for_servers(table: &str, test: impl Fn(&JsonValue, Conn, ModelMeta)) {
    for (label, config) in servers() {
        println!("{label}: {table}");
        let mut conn = MySqlImpl.connect(&config).unwrap();
        sql(&mut conn, &format!("DROP TABLE IF EXISTS {table}"));
        sql(
            &mut conn,
            &format!(
                "CREATE TABLE {table} (id int unsigned PRIMARY KEY, parent int unsigned, \
                name varchar(16), at datetime(6), FOREIGN KEY (parent) REFERENCES {table} (id)) ENGINE=InnoDB"
            ),
        );
        test(&config, conn, model(table));

        let mut conn = MySqlImpl.connect(&config).unwrap();
        sql(&mut conn, &format!("DROP TABLE {table}"));
    }
}

#[test]
fn transaction_commits_and_rolls_back() {
    for_servers("rt_tx", |_, mut conn, model| {
        let mut tx = conn.begin().unwrap();
        tx.insert(&model, &[set(0, FieldValue::UInt(1))]).unwrap();
        assert_eq!(count(&mut conn, "rt_tx"), SqlCell::Int(0));
        assert_eq!(count(&mut tx, "rt_tx"), SqlCell::Int(1));
        drop(tx);
        assert_eq!(count(&mut conn, "rt_tx"), SqlCell::Int(0));

        let mut tx = conn.begin().unwrap();
        tx.insert(&model, &[set(0, FieldValue::UInt(1))]).unwrap();
        assert_eq!(kind(tx.begin()), QueryErrorKind::Other);
        tx.commit().unwrap();
        assert_eq!(count(&mut conn, "rt_tx"), SqlCell::Int(1));
        assert_eq!(
            kind(tx.insert(&model, &[set(0, FieldValue::UInt(2))])),
            QueryErrorKind::Other
        );
        assert_eq!(kind(tx.commit()), QueryErrorKind::Other);
        assert_eq!(kind(conn.commit()), QueryErrorKind::Other);
    });
}

#[test]
fn row_lock_blocks_another_transaction() {
    for_servers("rt_lock", |_, mut conn, model| {
        conn.insert(&model, &[set(0, FieldValue::UInt(1))]).unwrap();

        let lock = |conn: &mut Conn| {
            let mut query = conn.new_query("rt_lock");
            query.query(&object! { id: 1 });
            query.for_update().unwrap();
            conn.exec_value(query.build()).map(|_| ())
        };
        assert_eq!(kind(lock(&mut conn)), QueryErrorKind::Other);

        let mut holder = conn.begin().unwrap();
        lock(&mut holder).unwrap();

        let mut waiter = conn.begin().unwrap();
        sql(&mut waiter, "SET SESSION innodb_lock_wait_timeout = 1");
        assert_eq!(kind(lock(&mut waiter)), QueryErrorKind::Other);
        // Otherwise this insert would be committed on its own
        assert!(waiter
            .insert(&model, &[set(0, FieldValue::UInt(2))])
            .is_err());

        holder.commit().unwrap();
        lock(&mut conn.begin().unwrap()).unwrap();
        assert_eq!(count(&mut conn, "rt_lock"), SqlCell::Int(1));
    });
}

#[test]
fn changes_rows() {
    for_servers("rt_write", |_, mut conn, model| {
        conn.insert(&model, &[set(0, FieldValue::UInt(1)), set(2, text("a"))])
            .unwrap();
        conn.insert(
            &model,
            &[set(0, FieldValue::UInt(2)), set(1, FieldValue::UInt(1))],
        )
        .unwrap();

        // The second call changes nothing, but the row still matches
        for _ in 0..2 {
            let fields = [set(2, text("it's"))];
            assert_eq!(conn.update(&model, &fields, &object! { id: 1 }).unwrap(), 1);
        }
        let none = conn.update(&model, &[set(2, FieldValue::Null)], &object! { id: 9 });
        assert_eq!(none.unwrap(), 0);

        let duplicate = conn.insert(&model, &[set(0, FieldValue::UInt(1))]);
        assert_eq!(kind(duplicate), QueryErrorKind::Duplicate);
        let id = [set(0, FieldValue::UInt(1))];
        let duplicate = conn.update(&model, &id, &object! { id: 2 });
        assert_eq!(kind(duplicate), QueryErrorKind::Duplicate);
        let parent = [set(1, FieldValue::UInt(7))];
        let missing = conn.update(&model, &parent, &object! { id: 1 });
        assert_eq!(kind(missing), QueryErrorKind::ForeignKey);
        let used = conn.delete(&model, &object! { id: 1 });
        assert_eq!(kind(used), QueryErrorKind::ForeignKey);

        // Strict mode of the session, the server itself would cut the value
        let long = conn.update(&model, &[set(2, text("12345678901234567"))], &object! { id: 1 });
        assert_eq!(kind(long), QueryErrorKind::Other);

        assert!(conn.update(&model, &parent, &object! {}).is_err());
        assert!(conn.delete(&model, &object! {}).is_err());
        assert_eq!(conn.delete(&model, &object! { id: 2 }).unwrap(), 1);
        assert_eq!(count(&mut conn, "rt_write"), SqlCell::Int(1));
    });
}

#[test]
fn upserts_rows() {
    for_servers("rt_upsert", |config, mut conn, model| {
        sql(
            &mut conn,
            "ALTER TABLE rt_upsert MODIFY name varchar(16) NOT NULL, ADD UNIQUE (name), ADD UNIQUE (at)",
        );
        let id = |value| [set(0, FieldValue::UInt(value))];
        let row = |conn: &mut Conn, id: u32| {
            sql(conn, &format!("SELECT name, parent FROM rt_upsert WHERE id = {id}")).cells
        };
        let name = |value: &str| SqlCell::Bytes(value.as_bytes().to_vec());

        // `name` is NOT NULL without a default
        assert_eq!(kind(conn.upsert(&model, &id(1), &[])), QueryErrorKind::Other);
        conn.upsert(&model, &id(1), &[set(2, text("a"))]).unwrap();
        assert_eq!(row(&mut conn, 1), [name("a"), SqlCell::Null]);

        // The second call changes nothing
        for _ in 0..2 {
            let changes = [set(2, text("b")), set(1, FieldValue::UInt(1))];
            conn.upsert(&model, &id(1), &changes).unwrap();
        }
        assert_eq!(row(&mut conn, 1), [name("b"), SqlCell::Int(1)]);
        conn.upsert(&model, &id(1), &[]).unwrap();
        assert_eq!(row(&mut conn, 1), [name("b"), SqlCell::Int(1)]);

        // By a unique index
        conn.upsert(&model, &[set(2, text("b"))], &[set(1, FieldValue::Null)])
            .unwrap();
        assert_eq!(row(&mut conn, 1), [name("b"), SqlCell::Null]);

        // Another unique index has this value, both for a new and for an existing row
        let taken = [set(2, text("b")), set(1, FieldValue::UInt(1))];
        let result = conn.upsert(&model, &id(2), &taken);
        assert_eq!(kind(result), QueryErrorKind::Duplicate);
        conn.upsert(&model, &id(2), &[set(2, text("c"))]).unwrap();
        let result = conn.upsert(&model, &id(2), &taken);
        assert_eq!(kind(result), QueryErrorKind::Duplicate);
        assert_eq!(row(&mut conn, 1), [name("b"), SqlCell::Null]);
        assert_eq!(row(&mut conn, 2), [name("c"), SqlCell::Null]);

        let missing = [set(2, text("d")), set(1, FieldValue::UInt(77))];
        let result = conn.upsert(&model, &id(3), &missing);
        assert_eq!(kind(result), QueryErrorKind::ForeignKey);

        let mut tx = conn.begin().unwrap();
        tx.upsert(&model, &id(1), &[set(2, text("x"))]).unwrap();
        tx.upsert(&model, &id(4), &[set(2, text("y"))]).unwrap();
        drop(tx);
        assert_eq!(row(&mut conn, 1), [name("b"), SqlCell::Null]);
        assert_eq!(count(&mut conn, "rt_upsert"), SqlCell::Int(2));

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let mut conn = MySqlImpl.connect(config).unwrap();
                    let model = self::model("rt_upsert");
                    for id in 100..130 {
                        let key = [set(0, FieldValue::UInt(id))];
                        let at = FieldValue::DateTime(id as i64 * 1_000_000);
                        conn.upsert(&model, &[set(3, at)], &[set(0, FieldValue::UInt(id)), set(2, FieldValue::UInt(id))])
                            .unwrap();
                        conn.upsert(&model, &key, &[set(1, FieldValue::UInt(1))]).unwrap();
                    }
                });
            }
        });
        assert_eq!(count(&mut conn, "rt_upsert"), SqlCell::Int(32));
    });
}

#[test]
fn time_is_utc() {
    for_servers("rt_time", |config, mut conn, model| {
        const MICROS: i64 = 1_600_000_000_123_456;
        conn.insert(
            &model,
            &[
                set(0, FieldValue::UInt(1)),
                set(3, FieldValue::DateTime(MICROS)),
            ],
        )
        .unwrap();
        conn.insert(
            &model,
            &[set(0, FieldValue::UInt(2)), set(3, FieldValue::Now)],
        )
        .unwrap();

        let rows = sql(
            &mut conn,
            "SELECT at, CAST(at AS CHAR) AS raw, ABS(TIMESTAMPDIFF(SECOND, at, UTC_TIMESTAMP())) < 60 AS fresh \
            FROM rt_time ORDER BY id",
        );
        assert_eq!(rows.columns, ["at", "raw", "fresh"]);
        assert_eq!(rows.cells[0], SqlCell::DateTime(MICROS));
        assert_eq!(
            rows.cells[1],
            SqlCell::Bytes(b"2020-09-13 12:26:40.123456".to_vec())
        );
        assert_eq!(rows.cells[5], SqlCell::Int(1));

        // The settings survive the return of a connection to the pool
        for _ in 0..3 {
            let zone = sql(&mut conn, "SELECT @@session.time_zone");
            assert_eq!(zone.cells[0], SqlCell::Bytes(b"+00:00".to_vec()));
        }

        use photonyx_sql_shared::SqlDialect;
        let mut session = crate::dialect::MySqlDialect.connect(config).unwrap();
        let offset = session
            .query("SELECT TIMESTAMPDIFF(HOUR, UTC_TIMESTAMP(), NOW()) AS hours", &[])
            .unwrap();
        assert_eq!(offset[0][0].text().as_deref(), Some("0"));
    });
}

#[test]
fn sql_parameters() {
    for_servers("rt_sql", |_, mut conn, _| {
        let params = [
            FieldValue::UInt(u64::MAX),
            FieldValue::Int(-5),
            text("a ' ? \\"),
            FieldValue::Null,
            FieldValue::Bool(true),
        ];
        let rows = conn
            .sql("SELECT ? AS a, ? AS b, ? AS c, ? AS d, ? AS e", &params)
            .unwrap();
        assert_eq!(
            rows.cells,
            [
                SqlCell::UInt(u64::MAX),
                SqlCell::Int(-5),
                SqlCell::Bytes(b"a ' ? \\".to_vec()),
                SqlCell::Null,
                SqlCell::Int(1),
            ]
        );

        let empty = sql(&mut conn, "SELECT id FROM rt_sql");
        assert_eq!((empty.columns.len(), empty.cells.len()), (1, 0));
        assert_eq!(kind(conn.sql("SELECT ?", &[])), QueryErrorKind::Other);
        assert_eq!(kind(conn.sql("SELEC 1", &[])), QueryErrorKind::Other);
    });
}

#[test]
fn lost_connection() {
    for_servers("rt_lost", |_, mut conn, model| {
        let mut tx = conn.begin().unwrap();
        tx.insert(&model, &[set(0, FieldValue::UInt(1))]).unwrap();
        let id = match sql(&mut tx, "SELECT CONNECTION_ID()").cells.remove(0) {
            SqlCell::Int(id) => id.to_string(),
            SqlCell::UInt(id) => id.to_string(),
            other => panic!("{other:?}"),
        };
        sql(&mut conn, &format!("KILL {id}"));

        assert_eq!(kind(tx.commit()), QueryErrorKind::ConnectionLost);
        drop(tx);
        assert_eq!(count(&mut conn, "rt_lost"), SqlCell::Int(0));
    });
}
