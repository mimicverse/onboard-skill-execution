-- SPDX-FileCopyrightText: 2026 mimicverse.ai
-- SPDX-License-Identifier: GPL-3.0-only

CREATE TABLE host (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 generation INTEGER NOT NULL,
                 open INTEGER NOT NULL
             );
CREATE TABLE tasks (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 principal TEXT NOT NULL,
                 deadline INTEGER NOT NULL,
                 task BLOB NOT NULL,
                 state INTEGER NOT NULL,
                 reason TEXT NOT NULL DEFAULT ''
             , revision INTEGER NOT NULL DEFAULT 1, next_step INTEGER NOT NULL DEFAULT 0, driver TEXT NOT NULL DEFAULT '', current_execution INTEGER REFERENCES executions(id));
CREATE INDEX active_tasks ON tasks (state, deadline);
CREATE TABLE executions (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 task_id INTEGER NOT NULL REFERENCES tasks(id),
                 entry_id TEXT NOT NULL,
                 binding TEXT NOT NULL,
                 deadline INTEGER NOT NULL,
                 receipt BLOB NOT NULL,
                 target BLOB NOT NULL,
                 state INTEGER NOT NULL,
                 reason TEXT NOT NULL DEFAULT ''
             , task_revision INTEGER NOT NULL DEFAULT 1, step INTEGER NOT NULL DEFAULT 0, revision INTEGER NOT NULL DEFAULT 1, effective_revision INTEGER, answered_event INTEGER, synchronized_observation BLOB, device BLOB);
CREATE INDEX task_executions ON executions (task_id, id);
CREATE INDEX active_executions ON executions (state, deadline);
CREATE TABLE requests (
                 id BLOB PRIMARY KEY,
                 generation INTEGER NOT NULL,
                 clock_epoch TEXT NOT NULL,
                 query_until INTEGER NOT NULL,
                 digest BLOB,
                 outcome BLOB NOT NULL
             ) WITHOUT ROWID;
CREATE INDEX request_expiration ON requests (clock_epoch, query_until);
CREATE INDEX early_cancellations ON requests (generation) WHERE digest IS NULL;
CREATE UNIQUE INDEX task_steps ON executions (task_id, task_revision, step);
CREATE INDEX executor_tasks ON tasks (driver, state, id);
CREATE TABLE execution_reports (
                 execution_id INTEGER NOT NULL REFERENCES executions(id),
                 revision INTEGER NOT NULL,
                 report BLOB NOT NULL,
                 PRIMARY KEY (execution_id, revision)
             ) WITHOUT ROWID;
CREATE TABLE choice_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 execution_id INTEGER NOT NULL REFERENCES executions(id),
                 deadline INTEGER NOT NULL,
                 event BLOB NOT NULL,
                 closed INTEGER NOT NULL DEFAULT 0
             );
CREATE UNIQUE INDEX open_execution_choice ON choice_events (execution_id) WHERE closed = 0;
CREATE INDEX choice_deadlines ON choice_events (deadline) WHERE closed = 0;
