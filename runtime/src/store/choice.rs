// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

fn decoded_choice(id: u64, bytes: &[u8]) -> Result<ChoiceEvent> {
    let mut event = ChoiceEvent::decode(bytes)?;
    event.id = id;
    Ok(event)
}

pub(super) fn active_choice(
    connection: &Connection,
    execution: u64,
    revision: u64,
) -> Result<Option<ChoiceEvent>> {
    let row = connection
        .query_row(
            "SELECT id, event FROM choice_events WHERE execution_id = ?1 AND closed = 0",
            [integer(execution)?],
            |row| Ok((unsigned(row.get(0)?)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?;
    row.map(|(id, bytes)| {
        let event = decoded_choice(id, &bytes)?;
        if event.revision != revision || event.execution_id != execution {
            return Err(Error::CorruptStore);
        }
        Ok(event)
    })
    .transpose()
}

pub(super) fn task_choices(connection: &Connection, task: u64) -> Result<Vec<ChoiceEvent>> {
    let mut statement = connection.prepare_cached(
        "SELECT choice_id, event FROM current_task_choices WHERE task_id = ?1 ORDER BY choice_id",
    )?;
    statement
        .query_map([integer(task)?], |row| {
            Ok((unsigned(row.get(0)?)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .map(|row| {
            let (id, bytes) = row?;
            decoded_choice(id, &bytes)
        })
        .collect()
}

pub(crate) fn executor_choices(
    connection: &Connection,
    executor: &str,
) -> Result<Vec<(u64, String, u64)>> {
    let mut rows = connection.prepare_cached(
        "SELECT task_id, principal, execution_id FROM current_task_choices
         WHERE driver = ?1 AND task_state = ?2 ORDER BY choice_deadline, choice_id",
    )?;
    Ok(rows
        .query_map(params![executor, TaskState::Active as i32], |row| {
            Ok((unsigned(row.get(0)?)?, row.get(1)?, unsigned(row.get(2)?)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn open_choice(tx: &Transaction<'_>, choice: &ChoiceEvent) -> Result<()> {
    if !admissions_open(tx)? {
        return super::admission::interrupt_waiting_choices(tx);
    }
    tx.execute(
        "INSERT INTO choice_events (execution_id, deadline, event) VALUES (?1, ?2, ?3)",
        params![
            integer(choice.execution_id)?,
            integer(choice.deadline_ms)?,
            choice.encode_to_vec()
        ],
    )?;
    Ok(())
}
