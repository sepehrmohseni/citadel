//! Tests against real servers. They run only when the server is named in the environment:
//!
//!   CITADEL_TEST_PG=user:password@host:port/database
//!   CITADEL_TEST_MYSQL=user:password@host:port/database
//!   CITADEL_TEST_PG_TLS=…   a PostgreSQL server with TLS and a self-signed certificate
//!
//! Each test returns early, passing, when its variable is unset, so `cargo test` works anywhere.

// Test helpers outside #[test] functions; a failed unwrap is a failed test.
#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use citadel_db::{
    DbError, Engine, Limits, Outcome, Params, Session, Statement, TlsMode, split, tcp_dialer,
};

struct Target {
    user: String,
    password: String,
    host: String,
    port: u16,
    database: String,
}

fn target(var: &str) -> Option<Target> {
    let raw = std::env::var(var).ok().filter(|v| !v.is_empty())?;
    let (cred, rest) = raw.rsplit_once('@')?;
    let (user, password) = cred.split_once(':')?;
    let (addr, database) = rest.split_once('/')?;
    let (host, port) = addr.rsplit_once(':')?;
    Some(Target {
        user: user.into(),
        password: password.into(),
        host: host.into(),
        port: port.parse().ok()?,
        database: database.into(),
    })
}

fn params(engine: Engine, t: &Target, read_only: bool) -> Params {
    Params {
        engine,
        host: t.host.clone(),
        port: t.port,
        user: t.user.clone(),
        password: Some(t.password.clone()),
        database: Some(t.database.clone()),
        tls: TlsMode::Off,
        read_only,
    }
}

async fn open(engine: Engine, t: &Target, read_only: bool) -> Session {
    Session::connect(
        params(engine, t, read_only),
        tcp_dialer(t.host.clone(), t.port),
    )
    .await
    .unwrap()
}

fn one(engine: Engine, sql: &str) -> Statement {
    let mut all = split(engine, sql);
    assert_eq!(all.len(), 1, "{sql}");
    all.remove(0)
}

async fn run(s: &mut Session, sql: &str) -> Outcome {
    run_limit(s, sql, 1000).await
}

async fn run_limit(s: &mut Session, sql: &str, rows: usize) -> Outcome {
    let stmt = one(s.engine(), sql);
    s.run(&stmt, Limits { rows }).await.unwrap()
}

async fn ok(s: &mut Session, sql: &str) -> Outcome {
    let out = run(s, sql).await;
    assert!(out.error.is_none(), "{sql}: {:?}", out.error);
    out
}

fn cells(out: &Outcome) -> Vec<Vec<Option<String>>> {
    out.sets.last().map(|s| s.rows.clone()).unwrap_or_default()
}

fn s(v: &str) -> Option<String> {
    Some(v.to_owned())
}

// PostgreSQL

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_runs_statements_and_reports_results() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let pg = Engine::Postgres;
    let mut db = open(pg, &t, false).await;
    let info = db.info().await.unwrap();
    assert!(info.version.starts_with("PostgreSQL "), "{}", info.version);
    assert_eq!(info.database, t.database);

    ok(
        &mut db,
        "CREATE TEMP TABLE people (id int PRIMARY KEY, name text, amount numeric(10,2), \
         zip text, raw bytea)",
    )
    .await;
    let out = ok(
        &mut db,
        "INSERT INTO people VALUES (1, 'Ada', 10.50, '01234', '\\x00ff'), \
         (2, NULL, -3, '98765', NULL), (3, 'Zoë', 0, '10001', NULL)",
    )
    .await;
    assert_eq!(out.sets[0].count, Some(3));

    let out = ok(&mut db, "SELECT * FROM people ORDER BY id").await;
    let set = &out.sets[0];
    let names: Vec<&str> = set.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "name", "amount", "zip", "raw"]);
    let numeric: Vec<bool> = set.columns.iter().map(|c| c.numeric).collect();
    assert_eq!(numeric, [true, false, true, false, false]);
    assert_eq!(set.count, Some(3));
    assert!(!set.more);
    assert_eq!(
        set.rows[0],
        [s("1"), s("Ada"), s("10.50"), s("01234"), s("\\x00ff")]
    );
    assert_eq!(set.rows[1][1], None);
    assert_eq!(set.rows[2][1], s("Zoë"));
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_cuts_off_long_results_and_stops_the_server() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let mut db = open(Engine::Postgres, &t, false).await;
    // Row 300 would sleep for 30 s; stopping the query after row 101 must spare that.
    let started = Instant::now();
    let out = run_limit(
        &mut db,
        "SELECT g, repeat('x', 1000), CASE WHEN g = 300 THEN pg_sleep(30) END \
         FROM generate_series(1, 1000) g",
        100,
    )
    .await;
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(started.elapsed() < Duration::from_secs(15));
    let set = &out.sets[0];
    assert_eq!(set.rows.len(), 100);
    assert!(set.more);
    assert_eq!(set.count, None);
    // The session is still usable, and the cancel did not hit this statement.
    let out = ok(&mut db, "SELECT 7").await;
    assert_eq!(cells(&out), [[s("7")]]);

    // A small overflow completes normally and keeps the full count.
    let out = run_limit(&mut db, "SELECT g FROM generate_series(1, 5) g", 2).await;
    assert!(out.error.is_none());
    assert_eq!(out.sets[0].rows.len(), 2);
    assert!(out.sets[0].more);
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_reports_errors_notices_and_transactions() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let mut db = open(Engine::Postgres, &t, false).await;
    let out = run(&mut db, "SELECT * FROM missing_table").await;
    let err = out.error.unwrap();
    assert_eq!(err.code.as_deref(), Some("42P01"));
    assert_eq!(err.position, Some(15));

    let out = ok(&mut db, "DO $$ BEGIN RAISE NOTICE 'hello %', 42; END $$").await;
    assert!(
        out.notices.iter().any(|n| n.contains("hello 42")),
        "{:?}",
        out.notices
    );

    assert!(ok(&mut db, "BEGIN").await.in_transaction);
    ok(&mut db, "CREATE TEMP TABLE tx (a int)").await;
    let out = run(&mut db, "SELECT 1/0").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("22012"));
    // The transaction stays open (aborted) until it is rolled back.
    assert!(out.in_transaction);
    assert!(db.in_transaction());
    let out = ok(&mut db, "ROLLBACK").await;
    assert!(!out.in_transaction);
    let out = run(&mut db, "SELECT * FROM tx").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("42P01"));

    // Switching database is refused inside a transaction, allowed outside.
    ok(&mut db, "BEGIN").await;
    assert!(matches!(
        db.use_database("postgres").await,
        Err(DbError::Invalid(_))
    ));
    ok(&mut db, "COMMIT").await;
    db.use_database("postgres").await.unwrap();
    assert_eq!(db.info().await.unwrap().database, "postgres");
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_read_only_sessions_refuse_writes() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let mut db = open(Engine::Postgres, &t, true).await;
    assert!(db.info().await.unwrap().read_only);
    let out = run(&mut db, "CREATE TABLE ro_should_fail (a int)").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("25006"));
    // Even an explicit transaction starts read-only.
    ok(&mut db, "BEGIN").await;
    let out = run(&mut db, "CREATE TABLE ro_should_fail (a int)").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("25006"));
    ok(&mut db, "ROLLBACK").await;
    ok(&mut db, "SELECT 1").await;
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_catalog_lists_schemas_tables_and_columns() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let mut db = open(Engine::Postgres, &t, false).await;
    ok(&mut db, "DROP SCHEMA IF EXISTS \"Cat'alog\" CASCADE").await;
    ok(&mut db, "CREATE SCHEMA \"Cat'alog\"").await;
    ok(
        &mut db,
        "CREATE TABLE \"Cat'alog\".orders (id bigint PRIMARY KEY, total numeric(12,2) \
         NOT NULL DEFAULT 0, note varchar(40))",
    )
    .await;
    ok(
        &mut db,
        "COMMENT ON TABLE \"Cat'alog\".orders IS 'all orders'",
    )
    .await;
    ok(
        &mut db,
        "CREATE VIEW \"Cat'alog\".big AS SELECT * FROM \"Cat'alog\".orders WHERE total > 100",
    )
    .await;

    assert!(db.databases().await.unwrap().contains(&t.database));
    let schemas = db.schemas().await.unwrap();
    assert!(schemas.contains(&"Cat'alog".to_owned()));
    // User schemas come before the system ones.
    let user = schemas.iter().position(|s| s == "Cat'alog").unwrap();
    let system = schemas.iter().position(|s| s == "pg_catalog").unwrap();
    assert!(user < system);

    let tables = db.tables("Cat'alog").await.unwrap();
    let names: Vec<(&str, &str)> = tables
        .iter()
        .map(|t| (t.name.as_str(), t.kind.as_str()))
        .collect();
    assert_eq!(names, [("big", "view"), ("orders", "table")]);
    assert_eq!(tables[1].comment.as_deref(), Some("all orders"));
    assert!(tables[1].bytes.is_some());

    let cols = db.columns("Cat'alog", Some("orders")).await.unwrap();
    let shape: Vec<(&str, &str, bool, bool)> = cols
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.data_type.as_str(),
                c.nullable,
                c.primary_key,
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("id", "bigint", false, true),
            ("total", "numeric(12,2)", false, false),
            ("note", "character varying(40)", true, false),
        ]
    );
    assert_eq!(cols[1].default.as_deref(), Some("0"));
    let all = db.columns("Cat'alog", None).await.unwrap();
    assert_eq!(all.len(), 6);
    ok(&mut db, "DROP SCHEMA \"Cat'alog\" CASCADE").await;
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_statements_can_be_cancelled_and_sessions_reconnect() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let mut db = open(Engine::Postgres, &t, false).await;
    let canceller = db.canceller();
    let started = Instant::now();
    let task = tokio::spawn(async move {
        let out = run(&mut db, "SELECT pg_sleep(30)").await;
        (db, out)
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    canceller.cancel().await.unwrap();
    let (mut db, out) = task.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(out.error.unwrap().code.as_deref(), Some("57014"));

    // The server ends the session; the next statement opens a new one.
    let out = run(&mut db, "SELECT pg_terminate_backend(pg_backend_pid())").await;
    assert!(out.error.is_some());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let out = ok(&mut db, "SELECT 1").await;
    assert!(out.reconnected);
    // The canceller follows the new connection.
    let canceller = db.canceller();
    let task = tokio::spawn(async move {
        let out = run(&mut db, "SELECT pg_sleep(30)").await;
        (db, out)
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    canceller.cancel().await.unwrap();
    let (db, out) = task.await.unwrap();
    assert_eq!(out.error.unwrap().code.as_deref(), Some("57014"));
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_login_problems_are_told_apart() {
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let dial = || tcp_dialer(t.host.clone(), t.port);
    let mut p = params(Engine::Postgres, &t, false);
    p.password = None;
    let err = Session::connect(p, dial()).await.err().unwrap();
    assert!(matches!(err, DbError::NeedsPassword), "{err:?}");
    let mut p = params(Engine::Postgres, &t, false);
    p.password = Some("wrong".into());
    let err = Session::connect(p, dial()).await.err().unwrap();
    assert!(matches!(err, DbError::Auth(_)), "{err:?}");
    let err = Session::connect(
        params(Engine::Postgres, &t, false),
        tcp_dialer(t.host.clone(), 1),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, DbError::Connect(_)), "{err:?}");
}

// MySQL and MariaDB

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_runs_statements_and_reports_results() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let my = Engine::Mysql;
    let mut db = open(my, &t, false).await;
    let info = db.info().await.unwrap();
    assert!(
        info.version.starts_with("MySQL ") || info.version.starts_with("MariaDB "),
        "{}",
        info.version
    );
    assert_eq!(info.database, t.database);

    ok(&mut db, "DROP TABLE IF EXISTS people").await;
    ok(
        &mut db,
        "CREATE TABLE people (id int unsigned PRIMARY KEY, name varchar(20), \
         amount decimal(10,2), raw varbinary(8), flag bit(1), body text) \
         DEFAULT CHARSET utf8mb4",
    )
    .await;
    let out = ok(
        &mut db,
        "INSERT INTO people VALUES (1, 'Ada', 10.50, x'00ff', b'1', 'a;b'), \
         (2, NULL, -3, NULL, b'0', NULL), (3, 'Zoë', 0, NULL, NULL, '')",
    )
    .await;
    assert_eq!(out.sets[0].count, Some(3));
    assert!(
        out.sets[0]
            .info
            .as_deref()
            .unwrap_or("")
            .contains("Records: 3")
    );

    let out = ok(&mut db, "SELECT * FROM people ORDER BY id").await;
    let set = &out.sets[0];
    let types: Vec<&str> = set.columns.iter().map(|c| c.type_name.as_str()).collect();
    assert_eq!(
        types,
        [
            "int unsigned",
            "varchar",
            "decimal",
            "varbinary",
            "bit",
            "text"
        ]
    );
    let numeric: Vec<bool> = set.columns.iter().map(|c| c.numeric).collect();
    assert_eq!(numeric, [true, false, true, false, true, false]);
    assert_eq!(set.count, Some(3));
    assert_eq!(
        set.rows[0],
        [s("1"), s("Ada"), s("10.50"), s("0x00FF"), s("1"), s("a;b")]
    );
    assert_eq!(set.rows[1][1], None);
    assert_eq!(set.rows[2][1], s("Zoë"));
    assert_eq!(set.rows[2][5], s(""));
    ok(&mut db, "DROP TABLE people").await;
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_cuts_off_long_results_and_stops_the_server() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let mut db = open(Engine::Mysql, &t, false).await;
    let started = Instant::now();
    let out = run_limit(
        &mut db,
        "WITH RECURSIVE s (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 900) \
         SELECT n, REPEAT('x', 1000), SLEEP(IF(n = 300, 30, 0)) FROM s",
        100,
    )
    .await;
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(started.elapsed() < Duration::from_secs(15));
    let set = &out.sets[0];
    assert_eq!(set.rows.len(), 100);
    assert!(set.more);
    let out = ok(&mut db, "SELECT 7").await;
    assert_eq!(cells(&out), [[s("7")]]);

    let out = run_limit(
        &mut db,
        "WITH RECURSIVE s (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 5) \
         SELECT n FROM s",
        2,
    )
    .await;
    assert!(out.error.is_none());
    assert_eq!(out.sets[0].rows.len(), 2);
    assert!(out.sets[0].more);
    assert_eq!(out.sets[0].count, Some(5));
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_reports_errors_warnings_and_transactions() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let mut db = open(Engine::Mysql, &t, false).await;
    let out = run(&mut db, "SELECT * FROM missing_table").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("1146"));

    let out = ok(&mut db, "SELECT CAST('12abc' AS SIGNED)").await;
    assert_eq!(cells(&out), [[s("12")]]);
    assert!(
        out.notices.iter().any(|n| n.contains("1292")),
        "{:?}",
        out.notices
    );

    ok(&mut db, "DROP TABLE IF EXISTS tx").await;
    ok(&mut db, "CREATE TABLE tx (a int) ENGINE=InnoDB").await;
    assert!(ok(&mut db, "START TRANSACTION").await.in_transaction);
    ok(&mut db, "INSERT INTO tx VALUES (1)").await;
    let out = run(&mut db, "SELECT * FROM missing_table").await;
    assert!(out.error.is_some());
    // MySQL keeps the transaction going after a failed statement.
    assert!(out.in_transaction);
    assert!(!ok(&mut db, "ROLLBACK").await.in_transaction);
    let out = ok(&mut db, "SELECT COUNT(*) FROM tx").await;
    assert_eq!(cells(&out), [[s("0")]]);
    // A schema change commits implicitly.
    ok(&mut db, "BEGIN").await;
    let out = ok(&mut db, "CREATE TABLE tx2 (a int)").await;
    assert!(!out.in_transaction);
    ok(&mut db, "DROP TABLE tx, tx2").await;

    db.use_database("mysql").await.unwrap();
    assert_eq!(db.info().await.unwrap().database, "mysql");
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_read_only_sessions_refuse_writes() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let mut rw = open(Engine::Mysql, &t, false).await;
    ok(&mut rw, "DROP TABLE IF EXISTS ro").await;
    ok(&mut rw, "CREATE TABLE ro (a int) ENGINE=InnoDB").await;
    let mut db = open(Engine::Mysql, &t, true).await;
    let out = run(&mut db, "INSERT INTO ro VALUES (1)").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("1792"));
    ok(&mut db, "BEGIN").await;
    let out = run(&mut db, "UPDATE ro SET a = 2").await;
    assert_eq!(out.error.unwrap().code.as_deref(), Some("1792"));
    ok(&mut db, "ROLLBACK").await;
    ok(&mut db, "SELECT * FROM ro").await;
    ok(&mut rw, "DROP TABLE ro").await;
    db.close().await;
    rw.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_catalog_lists_databases_tables_and_columns() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let mut db = open(Engine::Mysql, &t, false).await;
    ok(&mut db, "DROP TABLE IF EXISTS orders").await;
    ok(&mut db, "DROP VIEW IF EXISTS big").await;
    ok(
        &mut db,
        "CREATE TABLE orders (id bigint PRIMARY KEY, total decimal(12,2) NOT NULL DEFAULT 0, \
         note varchar(40)) COMMENT 'all orders'",
    )
    .await;
    ok(
        &mut db,
        "CREATE VIEW big AS SELECT * FROM orders WHERE total > 100",
    )
    .await;
    let dbs = db.databases().await.unwrap();
    assert!(dbs.contains(&t.database));
    let user = dbs.iter().position(|d| *d == t.database).unwrap();
    let system = dbs.iter().position(|d| d == "mysql").unwrap();
    assert!(user < system);

    let tables = db.tables(&t.database).await.unwrap();
    let names: Vec<(&str, &str)> = tables
        .iter()
        .map(|t| (t.name.as_str(), t.kind.as_str()))
        .collect();
    assert!(names.contains(&("orders", "table")), "{names:?}");
    assert!(names.contains(&("big", "view")), "{names:?}");
    let orders = tables.iter().find(|t| t.name == "orders").unwrap();
    assert_eq!(orders.comment.as_deref(), Some("all orders"));

    let cols = db.columns(&t.database, Some("orders")).await.unwrap();
    let shape: Vec<(&str, &str, bool, bool)> = cols
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.data_type.as_str(),
                c.nullable,
                c.primary_key,
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            // MariaDB still shows the display width: bigint(20).
            ("id", cols[0].data_type.as_str(), false, true),
            ("total", "decimal(12,2)", false, false),
            ("note", "varchar(40)", true, false),
        ]
    );
    assert!(cols[0].data_type.starts_with("bigint"));
    ok(&mut db, "DROP VIEW big").await;
    ok(&mut db, "DROP TABLE orders").await;
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_statements_can_be_cancelled_and_sessions_reconnect() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let mut db = open(Engine::Mysql, &t, false).await;
    let canceller = db.canceller();
    let started = Instant::now();
    let task = tokio::spawn(async move {
        let out = run(&mut db, "SELECT SLEEP(30)").await;
        (db, out)
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    canceller.cancel().await.unwrap();
    let (mut db, _) = task.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));

    let out = ok(&mut db, "SELECT CONNECTION_ID()").await;
    let id = cells(&out)[0][0].clone().unwrap();
    let out = run(&mut db, &format!("KILL {id}")).await;
    assert!(out.error.is_some());
    let out = ok(&mut db, "SELECT 1").await;
    assert!(out.reconnected);
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_login_problems_are_told_apart() {
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let dial = || tcp_dialer(t.host.clone(), t.port);
    let mut p = params(Engine::Mysql, &t, false);
    p.password = None;
    let err = Session::connect(p, dial()).await.err().unwrap();
    assert!(matches!(err, DbError::NeedsPassword), "{err:?}");
    let mut p = params(Engine::Mysql, &t, false);
    p.password = Some("wrong".into());
    let err = Session::connect(p, dial()).await.err().unwrap();
    assert!(matches!(err, DbError::Auth(_)), "{err:?}");
}

// TLS

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_tls_encrypts_and_checks_certificates_when_asked() {
    // A server with a self-signed certificate.
    let Some(t) = target("CITADEL_TEST_PG_TLS") else {
        return;
    };
    let dial = || tcp_dialer(t.host.clone(), t.port);
    let mut p = params(Engine::Postgres, &t, false);
    p.tls = TlsMode::Encrypt;
    let mut db = Session::connect(p, dial()).await.unwrap();
    let out = ok(
        &mut db,
        "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
    )
    .await;
    assert_eq!(cells(&out), [[s("t")]]);
    // Cancelling works over TLS too.
    let canceller = db.canceller();
    let task = tokio::spawn(async move {
        let out = run(&mut db, "SELECT pg_sleep(30)").await;
        (db, out)
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    canceller.cancel().await.unwrap();
    let (db, out) = task.await.unwrap();
    assert_eq!(out.error.unwrap().code.as_deref(), Some("57014"));
    db.close().await;

    let mut p = params(Engine::Postgres, &t, false);
    p.tls = TlsMode::Verify;
    let err = Session::connect(p, dial()).await.err().unwrap();
    assert!(matches!(err, DbError::Tls(_)), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_tls_is_required_once_asked_for() {
    // A server without TLS.
    let Some(t) = target("CITADEL_TEST_PG") else {
        return;
    };
    let mut p = params(Engine::Postgres, &t, false);
    p.tls = TlsMode::Encrypt;
    let err = Session::connect(p, tcp_dialer(t.host.clone(), t.port))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, DbError::Tls(_)), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_tls_encrypts_and_checks_certificates_when_asked() {
    // MySQL 8 and MariaDB 11.4+ make up a self-signed certificate at startup.
    let Some(t) = target("CITADEL_TEST_MYSQL") else {
        return;
    };
    let dial = || tcp_dialer(t.host.clone(), t.port);
    let mut p = params(Engine::Mysql, &t, false);
    p.tls = TlsMode::Encrypt;
    let mut db = Session::connect(p, dial()).await.unwrap();
    let out = ok(&mut db, "SHOW SESSION STATUS LIKE 'Ssl_cipher'").await;
    let cipher = cells(&out)[0][1].clone().unwrap_or_default();
    assert!(!cipher.is_empty(), "not encrypted");
    db.close().await;

    let mut p = params(Engine::Mysql, &t, false);
    p.tls = TlsMode::Verify;
    let err = Session::connect(p, dial()).await.err().unwrap();
    assert!(matches!(err, DbError::Tls(_)), "{err:?}");
}
