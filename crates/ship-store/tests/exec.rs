//! `ship exec` records (feat-0002, migration 0006) against real SQLite
//! files: one per operation, in a service of the operation's environment,
//! the exit code set once.

use ship_core::{OperationId, ServiceKind, Slug};
use ship_store::{
    DATABASE_FILE, Environment, ExecRecord, NewOperation, NewService, Service, Store, StoreError,
};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions};

async fn open() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    (dir, store)
}

async fn environment(store: &Store, slug: &str) -> Environment {
    store
        .get_or_create_project(&Slug::parse(slug).unwrap())
        .await
        .unwrap()
        .environment
}

async fn service(store: &Store, env: &Environment, name: &str) -> Service {
    store
        .create_service(
            env.id,
            &NewService {
                name: name.to_owned(),
                kind: ServiceKind::Web,
                port: None,
            },
        )
        .await
        .unwrap()
}

async fn operation(store: &Store, env: &Environment, key: &str) -> OperationId {
    store
        .create_operation(&NewOperation {
            idempotency_key: key,
            kind: "exec",
            environment_id: Some(env.id),
        })
        .await
        .unwrap()
        .operation
        .id
}

#[tokio::test]
async fn an_exec_is_recorded_and_its_exit_code_set_once() {
    let (_dir, store) = open().await;
    let env = environment(&store, "app").await;
    let web = service(&store, &env, "web").await;
    let op = operation(&store, &env, "k1").await;

    assert_eq!(store.get_exec(op).await.unwrap(), None);
    let recorded = store.record_exec(op, web.id).await.unwrap();
    let want = ExecRecord {
        operation_id: op,
        service_id: web.id,
        exit_code: None,
    };
    assert_eq!(recorded, want);
    assert_eq!(store.get_exec(op).await.unwrap(), Some(want.clone()));

    let set = store.set_exec_exit_code(op, 3).await.unwrap();
    assert_eq!(set.exit_code, Some(3));
    assert_eq!(
        store.get_exec(op).await.unwrap().unwrap().exit_code,
        Some(3)
    );
    assert!(matches!(
        store.set_exec_exit_code(op, 0).await,
        Err(StoreError::IllegalTransition { .. })
    ));
    assert_eq!(
        store.get_exec(op).await.unwrap().unwrap().exit_code,
        Some(3)
    );
    // One record per operation.
    assert!(matches!(
        store.record_exec(op, web.id).await,
        Err(StoreError::Conflict { .. })
    ));
}

#[tokio::test]
async fn bad_records_are_refused() {
    let (_dir, store) = open().await;
    let env = environment(&store, "app").await;
    let web = service(&store, &env, "web").await;
    let other_env = environment(&store, "other").await;
    let other = service(&store, &other_env, "web").await;
    let op = operation(&store, &env, "k1").await;

    // A service of another environment.
    assert!(matches!(
        store.record_exec(op, other.id).await,
        Err(StoreError::Invalid { .. })
    ));
    // An unknown operation.
    let unknown = OperationId::from_parts(1, 1).unwrap();
    assert!(matches!(
        store.record_exec(unknown, web.id).await,
        Err(StoreError::Conflict { .. })
    ));
    // No record to set.
    assert!(matches!(
        store.set_exec_exit_code(op, 0).await,
        Err(StoreError::NotFound { .. })
    ));
    store.record_exec(op, web.id).await.unwrap();
    for bad in [-1, 256] {
        assert!(
            matches!(
                store.set_exec_exit_code(op, bad).await,
                Err(StoreError::Invalid { .. })
            ),
            "{bad}"
        );
    }
    assert_eq!(store.get_exec(op).await.unwrap().unwrap().exit_code, None);
}

#[tokio::test]
async fn the_schema_refuses_changes_and_deletes() {
    let (dir, store) = open().await;
    let env = environment(&store, "app").await;
    let web = service(&store, &env, "web").await;
    let worker = service(&store, &env, "worker").await;
    let op = operation(&store, &env, "k1").await;
    store.record_exec(op, web.id).await.unwrap();
    store.close().await;

    let mut conn = SqliteConnectOptions::new()
        .filename(dir.path().join(DATABASE_FILE))
        .foreign_keys(true)
        .connect()
        .await
        .unwrap();
    for sql in [
        format!(
            "UPDATE exec SET service_id = '{}' WHERE operation_id = '{op}'",
            worker.id
        ),
        format!("DELETE FROM exec WHERE operation_id = '{op}'"),
    ] {
        let err = sqlx::query(AssertSqlSafe(sql.clone()))
            .execute(&mut conn)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("illegal exec change"),
            "{sql}: {err}"
        );
    }
    let op2 = format!("{}", OperationId::from_parts(2, 2).unwrap());
    let err = sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO exec (operation_id, service_id, exit_code) VALUES ('{op2}', '{}', 0)",
        web.id
    )))
    .execute(&mut conn)
    .await
    .unwrap_err();
    assert!(err.to_string().contains("invalid exec"), "{err}");
}
