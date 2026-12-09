// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

pub(crate) fn expire(tx: &Transaction<'_>, now: u64) -> Result<Option<u64>> {
    let oldest_task = {
        let mut update = tx.prepare_cached(
            "UPDATE tasks SET state = ?1, reason = 'all success conditions were not established before the deadline'
             WHERE state = ?2 AND deadline BETWEEN 1 AND ?3 RETURNING deadline",
        )?;
        let mut rows = update.query(params![
            TaskState::TimedOut as i32,
            TaskState::Active as i32,
            integer(now)?,
        ])?;
        let mut oldest: Option<u64> = None;
        while let Some(row) = rows.next()? {
            let deadline = unsigned(row.get(0)?)?;
            oldest = Some(oldest.map_or(deadline, |earliest| earliest.min(deadline)));
        }
        oldest
    };
    {
        let mut expired = tx.prepare_cached(
            "UPDATE executions SET state = ?1, reason = 'no report was established before the deadline',
             synchronized_observation = NULL
             WHERE state IN (?2, ?3) AND deadline <= ?4
             RETURNING task_id, id",
        )?;
        let mut rows = expired.query(params![
            ExecutionState::TimedOut as i32,
            ExecutionState::Admitted as i32,
            ExecutionState::AwaitingEvidence as i32,
            integer(now)?,
        ])?;
        while let Some(row) = rows.next()? {
            tx.prepare_cached(
                "UPDATE tasks SET state = ?1, reason = 'the manual Walk operation expired before dispatch'
                 WHERE id = ?2 AND current_execution = ?3 AND deadline = 0 AND state = ?4",
            )?.execute(params![
                TaskState::Interrupted as i32,
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                TaskState::Active as i32,
            ])?;
        }
    }
    tx.prepare_cached(
        "UPDATE executions SET state = ?1, reason = 'execution deadline reached while a callback was in flight'
         WHERE state = ?2 AND deadline <= ?3",
    )?
    .execute(
        params![ExecutionState::TimingOut as i32, ExecutionState::Running as i32, integer(now)?],
    )?;
    tx.prepare_cached(
        "UPDATE executions SET state = ?1, reason = 'the choice event deadline reached'
         WHERE state = ?2 AND id IN (SELECT execution_id FROM choice_events WHERE closed = 0 AND deadline <= ?3)",
    )?
    .execute(
        params![ExecutionState::TimedOut as i32, ExecutionState::AwaitingChoice as i32, integer(now)?],
    )?;
    tx.prepare_cached("UPDATE choice_events SET closed = 1 WHERE closed = 0 AND deadline <= ?1")?
        .execute([integer(now)?])?;
    Ok(oldest_task)
}

pub(crate) fn next_deadline(connection: &Connection) -> Result<Option<u64>> {
    Ok(connection
        .prepare_cached(
            "SELECT MIN(deadline) FROM (
             SELECT MIN(deadline) AS deadline FROM tasks WHERE state = ?1 AND deadline > 0
             UNION ALL
             SELECT MIN(deadline) FROM executions WHERE state IN (?2, ?3, ?4)
             UNION ALL
             SELECT MIN(deadline) FROM choice_events WHERE closed = 0
         )",
        )?
        .query_row(
            params![
                TaskState::Active as i32,
                ExecutionState::Admitted as i32,
                ExecutionState::AwaitingEvidence as i32,
                ExecutionState::Running as i32,
            ],
            |row| row.get::<_, Option<i64>>(0)?.map(unsigned).transpose(),
        )?)
}

/// The ordered position of the timer's last inspected current-boot request.
/// A retained device obligation will be revisited when its device settles.
#[derive(Default)]
pub(crate) struct RequestExpiry {
    query_until: i64,
    id: Vec<u8>,
}

impl RequestExpiry {
    pub(crate) fn rewind_to(&mut self, query_until: u64) -> Result<()> {
        let query_until = integer(query_until)?;
        if query_until <= self.query_until {
            self.query_until = query_until;
            self.id.clear();
        }
        Ok(())
    }
}

pub(crate) fn next_request_expiration(
    connection: &Connection,
    clock_epoch: &str,
    after: &RequestExpiry,
) -> Result<Option<u64>> {
    Ok(connection
        .prepare_cached(
            "SELECT query_until FROM requests
         WHERE clock_epoch = ?1 AND (query_until, id) > (?2, ?3)
         ORDER BY query_until, id LIMIT 1",
        )?
        .query_row(params![clock_epoch, after.query_until, after.id], |row| {
            unsigned(row.get(0)?)
        })
        .optional()?)
}

pub(crate) fn prune_next_request(
    tx: &Transaction<'_>,
    clock_epoch: &str,
    after: &mut RequestExpiry,
    now: u64,
) -> Result<()> {
    let row = tx
        .prepare_cached(
            "SELECT id, outcome, query_until FROM requests
         WHERE clock_epoch = ?1 AND (query_until, id) > (?2, ?3) AND query_until <= ?4
         ORDER BY query_until, id LIMIT 1",
        )?
        .query_row(
            params![clock_epoch, after.query_until, after.id, integer(now)?],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, outcome, query_until)) = row {
        if !request_has_device_obligation(
            tx,
            &recorded_outcome(&outcome)?,
            true,
            &mut BTreeMap::new(),
        )? {
            tx.prepare_cached("DELETE FROM requests WHERE id = ?1")?
                .execute([id.as_slice()])?;
        }
        *after = RequestExpiry { id, query_until };
    }
    Ok(())
}

pub(crate) fn prior(connection: &Connection, id: &RequestId) -> Result<Option<Prior>> {
    let stored = connection
        .prepare_cached("SELECT digest, outcome FROM requests WHERE id = ?1")?
        .query_row([id.encode_to_vec()], |row| {
            Ok((row.get::<_, Option<Vec<u8>>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .optional()?;
    stored
        .map(|(digest, outcome)| {
            let outcome = recorded_outcome(&outcome)?;
            Ok(Prior { digest, outcome })
        })
        .transpose()
}

fn recorded_outcome(bytes: &[u8]) -> Result<Outcome> {
    Reply::decode(bytes)?.outcome.ok_or(Error::CorruptStore)
}

pub(crate) fn prune_previous_boot_requests(
    tx: &Transaction<'_>,
    clock_epoch: &str,
    capacity: u64,
) -> Result<()> {
    let count = tx.query_row(
        "SELECT COUNT(*) FROM requests WHERE clock_epoch <> ?1",
        [clock_epoch],
        |row| unsigned(row.get(0)?),
    )?;
    if count <= capacity {
        return Ok(());
    }

    let mut remaining = capacity;
    let mut device_revisions = BTreeMap::new();
    let mut remove = Vec::new();
    {
        // Generations order admissions durably. Timestamps break ties only
        // within one generation and therefore within one boot clock.
        let mut statement = tx.prepare(
            "SELECT id, outcome FROM requests WHERE clock_epoch <> ?1
             ORDER BY generation DESC, query_until DESC, id DESC",
        )?;
        let mut rows = statement.query([clock_epoch])?;
        while let Some(row) = rows.next()? {
            let encoded: Vec<u8> = row.get(1)?;
            if request_has_device_obligation(
                tx,
                &recorded_outcome(&encoded)?,
                false,
                &mut device_revisions,
            )? {
                continue;
            }
            if remaining == 0 {
                remove.push(row.get::<_, Vec<u8>>(0)?);
            } else {
                remaining -= 1;
            }
        }
    }
    delete_requests(tx, remove)
}

fn delete_requests(tx: &Transaction<'_>, remove: Vec<Vec<u8>>) -> Result<()> {
    let mut delete = tx.prepare_cached("DELETE FROM requests WHERE id = ?1")?;
    for id in remove {
        delete.execute([id])?;
    }
    Ok(())
}

pub(crate) fn request_has_device_obligation(
    connection: &Connection,
    outcome: &Outcome,
    current_boot: bool,
    examined: &mut BTreeMap<u64, Option<u64>>,
) -> Result<bool> {
    Ok(match outcome {
        Outcome::TaskReceipt(receipt) => {
            task_has_device_obligation(connection, examined, receipt.task_id, current_boot)?
        }
        Outcome::ExecutionReceipt(receipt) => {
            pending_device_revision(connection, examined, receipt.execution_id, current_boot)?
                .is_some()
        }
        Outcome::RevisionReceipt(receipt) => {
            pending_device_revision(connection, examined, receipt.execution_id, current_boot)?
                == Some(receipt.revision)
        }
        _ => false,
    })
}

fn task_has_device_obligation(
    connection: &Connection,
    examined: &mut BTreeMap<u64, Option<u64>>,
    task_id: u64,
    current_boot: bool,
) -> Result<bool> {
    let mut statement = connection.prepare_cached(
        "SELECT id, device FROM executions WHERE task_id = ?1 AND device IS NOT NULL",
    )?;
    let mut rows = statement.query([integer(task_id)?])?;
    while let Some(row) = rows.next()? {
        let execution_id = unsigned(row.get(0)?)?;
        let pending = match examined.entry(execution_id) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let device: Vec<u8> = row.get(1)?;
                *entry.insert(unresolved_device_revision(&device, current_boot)?)
            }
        };
        if pending.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pending_device_revision(
    connection: &Connection,
    examined: &mut BTreeMap<u64, Option<u64>>,
    execution_id: u64,
    current_boot: bool,
) -> Result<Option<u64>> {
    if let Some(revision) = examined.get(&execution_id) {
        return Ok(*revision);
    }
    let device: Option<Vec<u8>> = connection
        .prepare_cached("SELECT device FROM executions WHERE id = ?1 AND device IS NOT NULL")?
        .query_row([integer(execution_id)?], |row| row.get(0))
        .optional()?;
    let revision = device
        .as_deref()
        .map(|device| unresolved_device_revision(device, current_boot))
        .transpose()?
        .flatten();
    examined.insert(execution_id, revision);
    Ok(revision)
}

fn unresolved_device_revision(bytes: &[u8], current_boot: bool) -> Result<Option<u64>> {
    let readback = crate::device::DeviceReadback::new(DeviceAction::decode(bytes)?);
    Ok(readback
        .has_request_obligation(current_boot)
        .then_some(readback.action.revision))
}

pub(crate) fn remember(
    tx: &Transaction<'_>,
    id: &RequestId,
    digest: Option<&[u8]>,
    outcome: &Outcome,
) -> Result<()> {
    let window = id.window.as_ref().ok_or(Error::CorruptStore)?;
    let reply = Reply {
        outcome: Some(outcome.clone()),
    };
    tx.execute(
        "INSERT INTO requests VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            id.encode_to_vec(),
            integer(window.generation)?,
            window.clock_epoch,
            integer(window.query_until_ms)?,
            digest,
            reply.encode_to_vec()
        ],
    )?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub(crate) enum AdmissionState {
    Closed = 0,
    Open = 1,
    Prepared = 2,
}

pub(crate) fn admission_status(connection: &Connection) -> Result<(u64, AdmissionState)> {
    use AdmissionState::{Closed, Open, Prepared};
    let (generation, value): (u64, i64) = connection.query_row(
        "SELECT generation, open FROM host WHERE singleton = 1",
        [],
        |row| Ok((unsigned(row.get(0)?)?, row.get(1)?)),
    )?;
    let state = match value {
        value if value == Closed as i64 => Closed,
        value if value == Open as i64 => Open,
        value if value == Prepared as i64 => Prepared,
        _ => return Err(Error::CorruptStore),
    };
    Ok((generation, state))
}

pub(crate) fn admission_state(connection: &Connection) -> Result<AdmissionState> {
    admission_status(connection).map(|(_, state)| state)
}

pub(crate) fn admissions_open(connection: &Connection) -> Result<bool> {
    Ok(admission_state(connection)? == AdmissionState::Open)
}

pub(crate) fn activate_admissions(tx: &Transaction<'_>) -> Result<bool> {
    Ok(tx.execute(
        "UPDATE host SET open = ?1 WHERE singleton = 1 AND open = ?2",
        [AdmissionState::Open as i64, AdmissionState::Prepared as i64],
    )? != 0)
}

pub(crate) fn close_admissions(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "UPDATE host SET open = ?1 WHERE singleton = 1",
        [AdmissionState::Closed as i64],
    )?;
    interrupt_waiting_choices(tx)
}

pub(crate) fn begin_managed_drain(
    tx: &Transaction<'_>,
    device_entries: Option<&str>,
) -> Result<Option<u64>> {
    close_admissions(tx)?;
    let Some(entries) = device_entries else {
        return Ok(None);
    };
    let executions = tx
        .prepare_cached(
            "SELECT id, state FROM executions
             WHERE state IN (?1, ?2, ?3, ?4, ?5, ?6)
             AND entry_id IN (SELECT value FROM json_each(?7))",
        )?
        .query_map(
            params_from_iter(
                UNSETTLED_EXECUTIONS
                    .iter()
                    .map(|state| state as &dyn ToSql)
                    .chain(std::iter::once(&entries as &dyn ToSql)),
            ),
            |row| Ok((unsigned(row.get(0)?)?, row.get::<_, i32>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // The device worker runs and settles one execution at a time.
    let mut active = None;
    for (id, state) in executions {
        let state = ExecutionState::try_from(state).map_err(|_| Error::CorruptStore)?;
        cancel_execution(
            tx,
            id,
            state,
            "managed shutdown cancelled the device execution",
        )?;
        tx.execute(
            "UPDATE tasks SET state = ?1, reason = 'managed shutdown cancelled the device execution'
             WHERE current_execution = ?2 AND state = ?3",
            params![TaskState::Interrupted as i32, integer(id)?, TaskState::Active as i32],
        )?;
        if matches!(
            state,
            ExecutionState::Running | ExecutionState::Cancelling | ExecutionState::TimingOut
        ) && active.replace(id).is_some()
        {
            return Err(Error::CorruptStore);
        }
    }
    Ok(active)
}

pub(super) fn device_handback_pending(connection: &Connection, id: u64) -> Result<bool> {
    let bytes: Option<Vec<u8>> = connection.query_row(
        "SELECT device FROM executions WHERE id = ?1",
        [integer(id)?],
        |row| row.get(0),
    )?;
    bytes.map_or(Ok(false), |bytes| {
        Ok(crate::device::needs_device_handback(&DeviceAction::decode(
            bytes.as_slice(),
        )?))
    })
}

pub(super) fn interrupt_waiting_choices(tx: &Transaction<'_>) -> Result<()> {
    tx.prepare_cached(
        "UPDATE executions SET state = ?1, reason = 'admission closed before a choice was answered'
         WHERE state = ?2",
    )?
    .execute(params![
        ExecutionState::Interrupted as i32,
        ExecutionState::AwaitingChoice as i32,
    ])?;
    close_open_choices(tx)
}

pub(super) fn close_open_choices(tx: &Transaction<'_>) -> Result<()> {
    tx.prepare_cached("UPDATE choice_events SET closed = 1 WHERE closed = 0")?
        .execute([])?;
    Ok(())
}

pub(super) fn finish_drain(tx: &Transaction<'_>) -> Result<bool> {
    let pending = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM executions WHERE state IN (?1, ?2, ?3, ?4, ?5, ?6))",
        )?
        .query_row(params_from_iter(UNSETTLED_EXECUTIONS), |row| {
            row.get::<_, bool>(0)
        })?;
    if !pending {
        tx.execute(
            "UPDATE tasks SET state = ?1, reason = 'task host stopped admission before completion'
             WHERE state = ?2",
            params![TaskState::Interrupted as i32, TaskState::Active as i32],
        )?;
    }
    Ok(!pending)
}

pub(crate) fn open_cancellations(
    connection: &Connection,
    generation: u64,
    now: u64,
) -> Result<u64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM requests WHERE generation = ?1 AND digest IS NULL AND query_until > ?2",
        params![integer(generation)?, integer(now)?],
        |row| unsigned(row.get(0)?),
    )?)
}

pub(crate) fn attach_cancelled_content(
    tx: &Transaction<'_>,
    id: &RequestId,
    digest: &[u8],
) -> Result<()> {
    tx.execute(
        "UPDATE requests SET digest = ?1 WHERE id = ?2 AND digest IS NULL",
        params![digest, id.encode_to_vec()],
    )?;
    Ok(())
}
