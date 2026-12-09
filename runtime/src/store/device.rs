// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

pub(crate) fn record_device(
    connection: &Connection,
    action: &DeviceAction,
    authorize_at: Option<u64>,
) -> Result<bool> {
    let mut action = Cow::Borrowed(action);
    if action.step == 0 && action.locomotion_origin.is_some() && action.cancel_release.is_none() {
        // A worker may be saving an Acquire or Submit reply produced after
        // the cancelling principal committed the original Cancel intent.
        let prior: Option<Vec<u8>> = connection
            .prepare_cached("SELECT device FROM executions WHERE id = ?1 AND revision = ?2")?
            .query_row(
                params![integer(action.execution_id)?, integer(action.revision)?],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(prior) = prior {
            let stored = DeviceAction::decode(prior.as_slice())?;
            if stored.locomotion_origin == action.locomotion_origin
                && let Some(cancel) = stored.cancel_release
            {
                action.to_mut().cancel_release = Some(cancel);
            }
        }
    }
    Ok(connection
        .prepare_cached(
            "UPDATE executions SET device = ?1 WHERE id = ?2 AND revision = ?3
         AND (?4 IS NULL OR (state = ?5 AND deadline > ?4))",
        )?
        .execute(params![
            action.encode_to_vec(),
            integer(action.execution_id)?,
            integer(action.revision)?,
            authorize_at.map(integer).transpose()?,
            ExecutionState::Running as i32,
        ])?
        == 1)
}

pub(crate) fn device_readback(connection: &Connection, id: u64) -> Result<(DeviceAction, bool)> {
    let (device, state, revision): (Vec<u8>, i32, u64) = connection
        .prepare_cached("SELECT device, state, revision FROM executions WHERE id = ?1")?
        .query_row(params![integer(id)?], |row| {
            Ok((row.get(0)?, row.get(1)?, unsigned(row.get(2)?)?))
        })?;
    let action = DeviceAction::decode(device.as_slice())?;
    let writable = revision == action.revision && !UNSETTLED_EXECUTIONS.contains(&state);
    Ok((action, writable))
}

pub(crate) fn execution_binding_revision(
    connection: &Connection,
    id: u64,
) -> Result<(String, u64)> {
    Ok(connection
        .prepare_cached("SELECT binding, revision FROM executions WHERE id = ?1")?
        .query_row([integer(id)?], |row| {
            Ok((row.get(0)?, unsigned(row.get(1)?)?))
        })?)
}

pub(crate) fn execution_device(
    connection: &Connection,
    id: u64,
    principal: &str,
) -> Result<Option<(String, Option<Vec<u8>>)>> {
    Ok(connection
        .prepare_cached(
            "SELECT e.binding, e.device FROM executions e JOIN tasks t ON t.id = e.task_id
             WHERE e.id = ?1 AND t.principal = ?2",
        )?
        .query_row(params![integer(id)?, principal], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?)
}

pub(crate) fn execution_window(
    connection: &Connection,
    execution_id: u64,
) -> Result<AdmissionWindow> {
    let (submission, operation) = execution_request_windows(connection, execution_id)?;
    Ok(operation.unwrap_or(submission))
}

pub(crate) fn request_revisit_boundary(
    connection: &Connection,
    execution_id: u64,
) -> Result<(String, u64)> {
    let (submission, operation) = execution_request_windows(connection, execution_id)?;
    let query_until = operation.map_or(submission.query_until_ms, |window| {
        window.query_until_ms.min(submission.query_until_ms)
    });
    Ok((submission.clock_epoch, query_until))
}

fn execution_request_windows(
    connection: &Connection,
    execution_id: u64,
) -> Result<(AdmissionWindow, Option<AdmissionWindow>)> {
    let (receipt, task): (Vec<u8>, Vec<u8>) = connection
        .prepare_cached(
            "SELECT executions.receipt, tasks.task FROM executions JOIN tasks ON tasks.id = executions.task_id
             WHERE executions.id = ?1",
        )?
        .query_row([integer(execution_id)?], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let operation = ExecutionReceipt::decode(receipt.as_slice())?.operation_window;
    let submission = SubmitTask::decode(task.as_slice())?
        .request_id
        .and_then(|request| request.window)
        .ok_or(Error::CorruptStore)?;
    if operation
        .as_ref()
        .is_some_and(|window| window.clock_epoch != submission.clock_epoch)
    {
        return Err(Error::CorruptStore);
    }
    Ok((submission, operation))
}
