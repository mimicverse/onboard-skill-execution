// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::choice::active_choice;
use super::*;

pub(crate) fn in_use(tx: &Transaction<'_>, entry: &str, binding: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM executions WHERE entry_id = ?1 AND binding = ?2 AND state IN (?3, ?4, ?5, ?6, ?7, ?8))",
        params_from_iter([&entry as &dyn ToSql, &binding].into_iter().chain(
            UNSETTLED_EXECUTIONS.iter().map(|state| state as &dyn ToSql),
        )),
        |row| row.get(0),
    )?)
}

pub(crate) fn insert_execution(
    tx: &Transaction<'_>,
    mut receipt: ExecutionReceipt,
    target: &Value,
) -> Result<ExecutionReceipt> {
    let binding = receipt.binding.as_ref().ok_or(Error::CorruptStore)?;
    receipt.execution_id = tx.query_row(
        "INSERT INTO executions (task_id, task_revision, step, entry_id, binding, deadline, receipt, target, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, X'', ?7, ?8) RETURNING id",
        params![
            integer(receipt.task_id)?,
            integer(receipt.task_revision)?,
            receipt.step,
            receipt.entry_id,
            binding.id,
            integer(receipt.deadline_ms)?,
            target.encode_to_vec(),
            ExecutionState::Admitted as i32
        ],
        |row| unsigned(row.get(0)?),
    )?;
    tx.execute(
        "UPDATE executions SET receipt = ?1 WHERE id = ?2",
        params![receipt.encode_to_vec(), integer(receipt.execution_id)?],
    )?;
    let attached = tx.execute(
        "UPDATE tasks SET current_execution = ?1 WHERE id = ?2 AND current_execution IS NULL",
        params![integer(receipt.execution_id)?, integer(receipt.task_id)?],
    )?;
    if attached != 1 {
        return Err(Error::CorruptStore);
    }
    Ok(receipt)
}

pub(crate) fn execution(
    connection: &Connection,
    id: u64,
    principal: &str,
) -> Result<Option<ExecutionRecord>> {
    let record = connection
        .prepare_cached(
            "SELECT e.receipt, e.state, r.report, e.reason, e.revision, e.effective_revision, e.deadline, e.device
             FROM executions e JOIN tasks t ON t.id = e.task_id
             LEFT JOIN execution_reports r ON r.execution_id = e.id AND r.revision = e.revision
             WHERE e.id = ?1 AND t.principal = ?2",
        )?
        .query_row(
            params![integer(id)?, principal],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, Option<Vec<u8>>>(2)?,
                    row.get::<_, String>(3)?,
                    unsigned(row.get(4)?)?,
                    row.get::<_, Option<i64>>(5)?.map(unsigned).transpose()?,
                    unsigned(row.get(6)?)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                ))
            },
        )
        .optional()?;
    record
        .map(
            |(
                receipt,
                state,
                report,
                reason,
                revision,
                effective_revision,
                deadline_ms,
                device,
            )| {
                let receipt = ExecutionReceipt::decode(receipt.as_slice())?;
                let report = report
                    .map(|value| ExecutionReport::decode(value.as_slice()))
                    .transpose()?;
                Ok(ExecutionRecord {
                    receipt: Some(receipt),
                    state,
                    report,
                    reason,
                    revision,
                    effective_revision,
                    deadline_ms,
                    choice: if state == ExecutionState::AwaitingChoice as i32 {
                        Some(active_choice(connection, id, revision)?.ok_or(Error::CorruptStore)?)
                    } else {
                        None
                    },
                    window: None,
                    device: device.as_deref().map(DeviceAction::decode).transpose()?,
                })
            },
        )
        .transpose()
}

pub(crate) fn revision_report(
    connection: &Connection,
    id: u64,
    revision: u64,
    principal: &str,
) -> Result<Option<ExecutionReport>> {
    let report = connection.query_row(
        "SELECT r.report FROM execution_reports r JOIN executions e ON e.id = r.execution_id
         JOIN tasks t ON t.id = e.task_id WHERE r.execution_id = ?1 AND r.revision = ?2 AND t.principal = ?3",
        params![integer(id)?, integer(revision)?, principal],
        |row| row.get::<_, Vec<u8>>(0),
    ).optional()?;
    report
        .map(|bytes| Ok(ExecutionReport::decode(bytes.as_slice())?))
        .transpose()
}

pub(crate) fn preceding_report(
    connection: &Connection,
    task: u64,
    step: u32,
) -> Result<Option<(ReportQuery, ExecutionReport)>> {
    let recorded = connection
        .prepare_cached(
            "SELECT e.id, r.revision, r.report FROM executions e
         JOIN execution_reports r ON r.execution_id = e.id AND r.revision = e.effective_revision
         WHERE e.id = (
             SELECT id FROM executions WHERE task_id = ?1 AND step = ?2 ORDER BY id DESC LIMIT 1
         ) AND e.state = ?3",
        )?
        .query_row(
            params![integer(task)?, step, ExecutionState::Finished as i32],
            |row| {
                Ok((
                    unsigned(row.get(0)?)?,
                    unsigned(row.get(1)?)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?;
    recorded
        .map(|(execution_id, revision, bytes)| {
            Ok((
                ReportQuery {
                    execution_id,
                    revision,
                },
                ExecutionReport::decode(bytes.as_slice())?,
            ))
        })
        .transpose()
}

pub(crate) fn apply_revision(
    tx: &Transaction<'_>,
    execution: u64,
    revision: u64,
    deadline_ms: u64,
    target: &Value,
    event: Option<u64>,
) -> Result<()> {
    let execution = integer(execution)?;
    let answered = event.map(integer).transpose()?;
    if let Some(event) = answered {
        let changed = tx.execute(
            "UPDATE choice_events SET closed = 1 WHERE id = ?1 AND execution_id = ?2 AND closed = 0",
            params![event, execution],
        )?;
        if changed != 1 {
            return Err(Error::CorruptStore);
        }
    }
    tx.execute(
        "UPDATE executions SET revision = ?1, deadline = ?2, target = ?3, answered_event = ?4,
         state = ?5, reason = '', synchronized_observation = NULL WHERE id = ?6",
        params![
            integer(revision)?,
            integer(deadline_ms)?,
            target.encode_to_vec(),
            answered,
            ExecutionState::Admitted as i32,
            execution
        ],
    )?;
    Ok(())
}

pub(crate) fn execution_status(
    connection: &Connection,
    id: u64,
    principal: &str,
) -> Result<Option<(ExecutionState, String)>> {
    let stored = connection.query_row(
        "SELECT executions.state, executions.binding FROM executions JOIN tasks ON tasks.id = executions.task_id
         WHERE executions.id = ?1 AND tasks.principal = ?2",
        params![integer(id)?, principal],
        |row| Ok((row.get::<_, i32>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    stored
        .map(|(state, binding)| {
            Ok((
                ExecutionState::try_from(state).map_err(|_| Error::CorruptStore)?,
                binding,
            ))
        })
        .transpose()
}

pub(crate) fn callback_active(connection: &Connection, id: u64) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT state = ?1 FROM executions WHERE id = ?2",
        params![ExecutionState::Running as i32, integer(id)?],
        |row| row.get(0),
    )?)
}

pub(crate) fn cancel_execution(
    tx: &Transaction<'_>,
    id: u64,
    state: ExecutionState,
    reason: &str,
) -> Result<Cancellation> {
    let (new_state, disposition) = match state {
        ExecutionState::Admitted
        | ExecutionState::AwaitingEvidence
        | ExecutionState::AwaitingChoice => (ExecutionState::Cancelled, Cancellation::Settled),
        ExecutionState::Running => (ExecutionState::Cancelling, Cancellation::Requested),
        ExecutionState::Cancelling => return Ok(Cancellation::Requested),
        ExecutionState::Cancelled => return Ok(Cancellation::Settled),
        _ => return Ok(Cancellation::AlreadyTerminal),
    };
    tx.execute(
        "UPDATE executions SET state = ?1, reason = ?2,
         synchronized_observation = NULL WHERE id = ?3",
        params![new_state as i32, reason, integer(id)?],
    )?;
    if state == ExecutionState::AwaitingChoice {
        tx.execute(
            "UPDATE choice_events SET closed = 1 WHERE execution_id = ?1 AND closed = 0",
            [integer(id)?],
        )?;
    }
    Ok(disposition)
}

pub(crate) fn deliver_observation(
    connection: &Connection,
    execution: u64,
    revision: u64,
    now: u64,
    sample: &Observation,
) -> Result<bool> {
    Ok(connection
        .prepare_cached(
            "UPDATE executions SET synchronized_observation = ?1
         WHERE id = ?2 AND revision = ?3 AND state = ?4 AND deadline > ?5
         AND synchronized_observation IS NULL",
        )?
        .execute(params![
            sample.encode_to_vec(),
            integer(execution)?,
            integer(revision)?,
            ExecutionState::AwaitingEvidence as i32,
            integer(now)?,
        ])?
        == 1)
}

/// The pending continuation already lives in the admitted execution receipt.
pub(crate) fn first_execution(connection: &Connection, task: u64) -> Result<Option<u64>> {
    Ok(connection
        .query_row(
            "SELECT id FROM executions WHERE task_id = ?1 AND step = 0 ORDER BY id LIMIT 1",
            [integer(task)?],
            |row| unsigned(row.get(0)?),
        )
        .optional()?)
}

pub(crate) fn handoff_successor(
    connection: &Connection,
    original: u64,
    supported: Option<bool>,
) -> Result<Option<u64>> {
    let mut statement = connection.prepare_cached(
        "SELECT receipt FROM executions
         WHERE id > ?1 AND state IN (?2, ?3, ?4, ?5) ORDER BY id",
    )?;
    let mut rows = statement.query(params![
        integer(original)?,
        ExecutionState::Admitted as i32,
        ExecutionState::Running as i32,
        ExecutionState::Cancelling as i32,
        ExecutionState::TimingOut as i32
    ])?;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        let receipt = ExecutionReceipt::decode(bytes.as_slice())?;
        if receipt.handoff_from_execution_id == Some(original)
            && supported.is_none_or(|supported| receipt.supported_handoff == supported)
        {
            return Ok(Some(receipt.execution_id));
        }
    }
    Ok(None)
}

pub(crate) fn claim_work(
    tx: &Transaction<'_>,
    now: u64,
    device_entries: Option<&str>,
    device: bool,
    only_task: Option<u64>,
    only_execution: Option<u64>,
) -> Result<Option<(Work, Option<Observation>)>> {
    let work = tx
        .prepare_cached(
            "UPDATE executions SET state = ?1
         WHERE id = (
             SELECT id FROM executions WHERE deadline > ?4
             AND (state = ?2 OR (state = ?3 AND synchronized_observation IS NOT NULL))
             AND (?5 IS NULL OR (entry_id IN (SELECT value FROM json_each(?5))) = ?6)
             AND (?7 IS NULL OR task_id = ?7)
             AND (?8 IS NULL OR id = ?8)
             ORDER BY id LIMIT 1
         )
         RETURNING receipt, target, revision, deadline, answered_event,
                   (SELECT principal FROM tasks WHERE tasks.id = executions.task_id),
                   (SELECT driver FROM tasks WHERE tasks.id = executions.task_id),
                   synchronized_observation",
        )?
        .query_row(
            params![
                ExecutionState::Running as i32,
                ExecutionState::Admitted as i32,
                ExecutionState::AwaitingEvidence as i32,
                integer(now)?,
                device_entries,
                device,
                only_task.map(integer).transpose()?,
                only_execution.map(integer).transpose()?,
            ],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    unsigned(row.get(2)?)?,
                    unsigned(row.get(3)?)?,
                    row.get::<_, Option<i64>>(4)?.map(unsigned).transpose()?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                ))
            },
        )
        .optional()?;
    work.map(
        |(receipt, target, revision, deadline_ms, answered_event_id, owner, driver, sample)| {
            let work = Work {
                receipt: ExecutionReceipt::decode(receipt.as_slice())?,
                target: Value::decode(target.as_slice())?,
                revision,
                deadline_ms,
                answered_event_id,
                owner,
                driver,
            };
            Ok((
                work,
                sample.as_deref().map(Observation::decode).transpose()?,
            ))
        },
    )
    .transpose()
}

pub(crate) fn finish(
    tx: &Transaction<'_>,
    work: &Work,
    state: ExecutionState,
    report: Option<&ExecutionReport>,
    reason: &str,
    invoked: bool,
    resumed: bool,
) -> Result<bool> {
    let id = integer(work.receipt.execution_id)?;
    let current: i32 = tx.query_row("SELECT state FROM executions WHERE id = ?1", [id], |row| {
        row.get(0)
    })?;
    let current = ExecutionState::try_from(current).map_err(|_| Error::CorruptStore)?;
    if matches!(
        current,
        ExecutionState::Cancelling | ExecutionState::TimingOut
    ) {
        let settled = if current == ExecutionState::Cancelling {
            ExecutionState::Cancelled
        } else {
            ExecutionState::TimedOut
        };
        tx.execute(
            "UPDATE executions SET state = ?1, synchronized_observation = NULL WHERE id = ?2",
            params![settled as i32, id],
        )?;
        return Ok(false);
    }
    if current != ExecutionState::Running {
        return Err(Error::CorruptStore);
    }
    tx.execute(
        "UPDATE executions SET state = ?1, reason = ?2, synchronized_observation = NULL,
         effective_revision = CASE WHEN ?3 THEN revision ELSE effective_revision END WHERE id = ?4",
        params![state as i32, reason, invoked, id],
    )?;
    if let Some(report) = report
        && tx.execute(
            "INSERT INTO execution_reports VALUES (?1, ?2, ?3)
             ON CONFLICT(execution_id, revision) DO UPDATE SET report = excluded.report WHERE ?4",
            params![id, integer(work.revision)?, report.encode_to_vec(), resumed],
        )? != 1
    {
        return Err(Error::CorruptStore);
    }
    Ok(true)
}
