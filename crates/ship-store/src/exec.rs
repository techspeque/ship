//! `ship exec` records (feat-0002, migration 0006): which service an `exec`
//! operation ran its command in, and the command's exit code. Never the
//! command itself.

use ship_core::{OperationId, ServiceId};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::Store;
use crate::error::{StoreError, db, not_found, write_err};
use crate::repo::text;

/// One `exec` operation's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRecord {
    pub operation_id: OperationId,
    pub service_id: ServiceId,
    /// `None` until the command exited, and for good when it never did.
    pub exit_code: Option<i32>,
}

fn exec_from(row: &SqliteRow) -> Result<ExecRecord, StoreError> {
    const E: &str = "exec";
    Ok(ExecRecord {
        operation_id: text(row, "operation_id", E)?,
        service_id: text(row, "service_id", E)?,
        exit_code: row.try_get("exit_code").map_err(db)?,
    })
}

impl Store {
    /// Records that `operation` runs its command in `service`, with no exit
    /// code yet. A second record for the operation, or an unknown
    /// operation or service, is [`StoreError::Conflict`]; a service of
    /// another environment than the operation's is
    /// [`StoreError::Invalid`].
    pub async fn record_exec(
        &self,
        operation: OperationId,
        service: ServiceId,
    ) -> Result<ExecRecord, StoreError> {
        let row = sqlx::query(
            "INSERT INTO exec (operation_id, service_id) VALUES (?, ?) \
             RETURNING operation_id, service_id, exit_code",
        )
        .bind(operation.to_string())
        .bind(service.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(write_err("exec"))?;
        exec_from(&row)
    }

    /// Sets the exit code of `operation`'s command, once: a second set is
    /// [`StoreError::IllegalTransition`], a code outside 0–255
    /// [`StoreError::Invalid`], an operation with no record
    /// [`StoreError::NotFound`].
    pub async fn set_exec_exit_code(
        &self,
        operation: OperationId,
        exit_code: i32,
    ) -> Result<ExecRecord, StoreError> {
        let row = sqlx::query(
            "UPDATE exec SET exit_code = ? WHERE operation_id = ? \
             RETURNING operation_id, service_id, exit_code",
        )
        .bind(exit_code)
        .bind(operation.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(write_err("exec"))?;
        match row {
            Some(row) => exec_from(&row),
            None => Err(not_found("exec")),
        }
    }

    /// `operation`'s record, or `None` when it ran no command.
    pub async fn get_exec(&self, operation: OperationId) -> Result<Option<ExecRecord>, StoreError> {
        let row = sqlx::query(
            "SELECT operation_id, service_id, exit_code FROM exec WHERE operation_id = ?",
        )
        .bind(operation.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(exec_from).transpose()
    }
}
