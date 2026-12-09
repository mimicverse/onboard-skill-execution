// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::fmt::Write as _;
use std::fs::{File, OpenOptions, symlink_metadata};
use std::io::ErrorKind;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, Transaction};
use rustix::fs::{FlockOperation, flock};

use crate::{Error, Result};

const VERSION: i64 = 5;
// These statements are the current on-disk v5 definitions, including the
// layout SQLite previously recorded when adding the last columns.
const DDL: &str = include_str!("store_schema.sql");

pub(crate) fn lock_owner(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    let owner = match options.open(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            for suffix in ["-journal", "-wal", "-shm"] {
                if has_sidecar(path, suffix)? {
                    return Err(invalid_schema());
                }
            }
            options.create_new(true).open(path)?
        }
        result => result?,
    };
    flock(&owner, FlockOperation::NonBlockingLockExclusive).map_err(std::io::Error::from)?;
    Ok(owner)
}

/// Returns whether the owned database needs initialization, without changing
/// its file or companions. Existing owners keep this decision serialized.
pub(crate) fn needs_initialization(path: &Path, owner: &File) -> Result<bool> {
    if has_sidecar(path, "-journal")? {
        return Err(invalid_schema());
    }
    let connection = if has_sidecar(path, "-wal")? {
        open_wal_probe(path, owner)?
    } else {
        open_checkpointed_probe(path)?
    };
    let version = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let application_id: i64 =
        connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if application_id != 0 {
        return Err(invalid_schema());
    }
    match version {
        0 if objects(&connection)?.is_empty() => Ok(true),
        VERSION => {
            let expected = Connection::open_in_memory()?;
            expected.execute_batch(DDL)?;
            if objects(&connection)? != objects(&expected)? {
                return Err(invalid_schema());
            }
            Ok(false)
        }
        _ => Err(invalid_schema()),
    }
}

pub(crate) fn create(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(DDL)?;
    tx.pragma_update(None, "user_version", VERSION)?;
    Ok(())
}

fn has_sidecar(path: &Path, suffix: &str) -> Result<bool> {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    match symlink_metadata(sidecar) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid_schema()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn open_checkpointed_probe(path: &Path) -> Result<Connection> {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.') {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a string cannot fail");
        }
    }
    uri.push_str("?immutable=1");
    Ok(Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?)
}

fn open_wal_probe(path: &Path, owner: &File) -> Result<Connection> {
    let mut header = [0; 20];
    owner.read_exact_at(&mut header, 0)?;
    // Write and read format versions must both be WAL before opening the
    // existing journal. This avoids a rollback recovery on a foreign file.
    if &header[..16] != b"SQLite format 3\0" || header[18..] != [2, 2] {
        return Err(invalid_schema());
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.busy_timeout(std::time::Duration::ZERO)?;
    // An exclusive WAL reader keeps its index in memory and leaves SHM alone.
    // Keep the original WAL visible without checkpointing it when this probe closes.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    connection.execute_batch("PRAGMA locking_mode = EXCLUSIVE; PRAGMA query_only = ON;")?;
    Ok(connection)
}

type SchemaObject = (String, String, String, Option<String>);

fn objects(connection: &Connection) -> Result<Vec<SchemaObject>> {
    let mut query = connection
        .prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")?;
    Ok(query
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn invalid_schema() -> Error {
    Error::config("unsupported runtime database schema")
}
