// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::choice::task_choices;
use super::*;

pub(crate) fn insert_task(
    tx: &Transaction<'_>,
    submitted: &SubmitTask,
    deadline: Option<NonZeroU64>,
    principal: &str,
    driver: &str,
) -> Result<u64> {
    Ok(tx.query_row(
        "INSERT INTO tasks (principal, deadline, task, driver, state) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
        params![
            principal,
            // Zero encodes a task that has no scheduled lifetime expiry.
            integer(deadline.map_or(0, NonZeroU64::get))?,
            submitted.encode_to_vec(),
            driver,
            TaskState::Active as i32
        ],
        |row| unsigned(row.get(0)?),
    )?)
}

pub(crate) fn task(connection: &Connection, id: u64, principal: &str) -> Result<Option<Task>> {
    let task = connection
        .prepare_cached(
            "SELECT task, state, reason, revision, next_step, driver, current_execution, deadline
             FROM tasks WHERE id = ?1 AND principal = ?2",
        )?
        .query_row(params![integer(id)?, principal], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, String>(2)?,
                unsigned(row.get(3)?)?,
                row.get::<_, u32>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<i64>>(6)?.map(unsigned).transpose()?,
                NonZeroU64::new(unsigned(row.get(7)?)?),
            ))
        })
        .optional()?;
    task.map(
        |(bytes, state, reason, revision, next_step, driver, current_execution, deadline)| {
            let submitted = SubmitTask::decode(bytes.as_slice())?;
            let receipt = task_receipt(id, revision, &submitted, &driver);
            let state = TaskState::try_from(state).map_err(|_| Error::CorruptStore)?;
            Ok(Task {
                submitted,
                receipt,
                deadline,
                state,
                reason,
                next_step,
                current_execution,
            })
        },
    )
    .transpose()
}

pub(crate) fn current_task_for_execution(
    tx: &Transaction<'_>,
    execution_id: u64,
    principal: &str,
) -> Result<Option<Task>> {
    let id = tx
        .prepare_cached(
            "SELECT t.id FROM executions e JOIN tasks t ON t.id = e.task_id
             WHERE e.id = ?1 AND t.current_execution = e.id AND t.principal = ?2",
        )?
        .query_row(params![integer(execution_id)?, principal], |row| {
            unsigned(row.get(0)?)
        })
        .optional()?;
    id.map(|id| task(tx, id, principal))
        .transpose()
        .map(Option::flatten)
}

pub(crate) fn task_receipt(
    id: u64,
    revision: u64,
    submit: &SubmitTask,
    driver: &str,
) -> TaskReceipt {
    TaskReceipt {
        task_id: id,
        revision,
        release: submit.release.clone(),
        contract_id: submit.contract_id.clone(),
        driver: driver.to_owned(),
        orchestration_mode: submit.orchestration_mode,
        guarantee: submit.guarantee,
        window: submit.request_id.as_ref().and_then(|id| id.window.clone()),
        method_version: submit.method_version.clone(),
        goal: submit.goal.clone(),
    }
}

pub(crate) fn bound_window(receipt: &TaskReceipt) -> Result<AdmissionWindow> {
    let mut window = receipt.window.clone().ok_or(Error::CorruptStore)?;
    window.task_id = receipt.task_id;
    Ok(window)
}

pub(crate) fn task_record(connection: &Connection, task: Task) -> Result<TaskRecord> {
    let mut statement =
        connection.prepare_cached("SELECT id FROM executions WHERE task_id = ?1 ORDER BY id")?;
    let executions = statement
        .query_map([integer(task.receipt.task_id)?], |row| {
            unsigned(row.get(0)?)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let choices = if task.state == TaskState::Active {
        task_choices(connection, task.receipt.task_id)?
    } else {
        Vec::new()
    };
    Ok(TaskRecord {
        receipt: Some(task.receipt),
        state: task.state as i32,
        executions,
        reason: task.reason,
        next_step: (task.state == TaskState::Active).then_some(task.next_step),
        choices,
    })
}

pub(crate) fn active_task_count(tx: &Transaction<'_>) -> Result<u64> {
    Ok(tx.query_row(
        "SELECT COUNT(*) FROM tasks WHERE state = ?1",
        [TaskState::Active as i32],
        |row| unsigned(row.get(0)?),
    )?)
}

pub(crate) fn task_decision_note(tx: &Transaction<'_>, task: u64, note: &str) -> Result<()> {
    tx.execute(
        "UPDATE tasks SET reason = ?1 WHERE id = ?2 AND state = ?3",
        params![note, integer(task)?, TaskState::Active as i32],
    )?;
    Ok(())
}

pub(crate) fn executor_candidates(
    tx: &Transaction<'_>,
    executor: &str,
) -> Result<Vec<(u64, String)>> {
    let mut rows = tx.prepare_cached(
        "SELECT tasks.id, tasks.principal FROM tasks
         WHERE driver = ?1 AND state = ?2 AND current_execution IS NULL ORDER BY id",
    )?;
    Ok(rows
        .query_map(params![executor, TaskState::Active as i32], |row| {
            Ok((unsigned(row.get(0)?)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn amend_task(tx: &Transaction<'_>, task: &Task, retired: Option<u64>) -> Result<()> {
    let id = integer(task.receipt.task_id)?;
    let reason = if task.state == TaskState::Interrupted {
        "withdrawn by the delegating principal"
    } else {
        ""
    };
    tx.execute(
        "UPDATE tasks SET task = ?1, revision = ?2, next_step = ?3, current_execution = ?4,
         state = ?5, reason = ?6 WHERE id = ?7",
        params![
            task.submitted.encode_to_vec(),
            integer(task.receipt.revision)?,
            task.next_step,
            task.current_execution.map(integer).transpose()?,
            task.state as i32,
            reason,
            id
        ],
    )?;
    if let Some(retired) = retired {
        let state: i32 = tx.query_row(
            "SELECT state FROM executions WHERE id = ?1 AND task_id = ?2",
            params![integer(retired)?, id],
            |row| row.get(0),
        )?;
        let state = ExecutionState::try_from(state).map_err(|_| Error::CorruptStore)?;
        cancel_execution(tx, retired, state, "task delegation changed")?;
    }
    Ok(())
}

pub(crate) fn task_active(connection: &Connection, id: u64) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND state = ?2)",
        params![integer(id)?, TaskState::Active as i32],
        |row| row.get(0),
    )?)
}

pub(crate) fn interrupt_task(tx: &Transaction<'_>, task: u64, reason: &str) -> Result<()> {
    let execution = tx
        .query_row(
            "UPDATE tasks SET state = ?1, reason = ?2
         WHERE id = ?3 AND state = ?4 RETURNING current_execution",
            params![
                TaskState::Interrupted as i32,
                reason,
                integer(task)?,
                TaskState::Active as i32
            ],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten();
    if let Some(execution) = execution {
        let state = tx.query_row(
            "SELECT state FROM executions WHERE id = ?1",
            [execution],
            |row| row.get::<_, i32>(0),
        )?;
        let state = ExecutionState::try_from(state).map_err(|_| Error::CorruptStore)?;
        cancel_execution(
            tx,
            execution.try_into().map_err(|_| Error::CorruptStore)?,
            state,
            reason,
        )?;
    }
    Ok(())
}

pub(crate) fn complete_step(tx: &Transaction<'_>, receipt: &ExecutionReceipt) -> Result<()> {
    let id = integer(receipt.task_id)?;
    let (submitted, deadline) = tx.query_row(
        "SELECT task, deadline FROM tasks WHERE id = ?1",
        [id],
        |row| Ok((row.get::<_, Vec<u8>>(0)?, unsigned(row.get(1)?)?)),
    )?;
    let next_step = receipt.step.checked_add(1).ok_or(Error::CorruptStore)?;
    let state = if deadline > 0
        && next_step as usize >= SubmitTask::decode(submitted.as_slice())?.targets.len()
    {
        TaskState::Succeeded
    } else {
        TaskState::Active
    };
    tx.execute(
        "UPDATE tasks SET state = ?1, next_step = ?2, current_execution = NULL, reason = ''
         WHERE id = ?3 AND current_execution = ?4 AND next_step = ?5 AND state = ?6",
        params![
            state as i32,
            next_step,
            id,
            integer(receipt.execution_id)?,
            receipt.step,
            TaskState::Active as i32
        ],
    )?;
    Ok(())
}
