//! A store in one SQLite file, for a personal server. Every connection of the server opens the file; SQLite with WAL
//! lets them read at once and write one at a time.

use std::path::Path;
use std::time::Duration;

use craft_repository_protocol as protocol;
use craft_repository_service::{
    AccountId, Change, Failure, Outcome, Page, Present, Scope, Slot, SpaceInfo, Store, Stored, conflict,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{SCHEMA_VERSION, to_i64, to_u64};

const SCHEMA: &str = "
CREATE TABLE accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    keys_version INTEGER NOT NULL DEFAULT 0,
    keys_data BLOB
);
CREATE TABLE tokens (
    hash TEXT PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE
);
CREATE INDEX tokens_account ON tokens(account);
CREATE TABLE space_ids (id TEXT PRIMARY KEY);
CREATE TABLE spaces (
    id TEXT PRIMARY KEY REFERENCES space_ids(id),
    account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    app TEXT NOT NULL,
    seq INTEGER NOT NULL DEFAULT 0,
    horizon INTEGER NOT NULL DEFAULT 0,
    keys_version INTEGER NOT NULL DEFAULT 0,
    keys_data BLOB
);
CREATE INDEX spaces_account ON spaces(account);
CREATE TABLE records (
    space TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    version INTEGER NOT NULL,
    data BLOB,
    deleted_at INTEGER,
    PRIMARY KEY (space, id)
);
CREATE INDEX records_version ON records(space, version, id);
CREATE INDEX records_tombstones ON records(deleted_at) WHERE data IS NULL;
CREATE TABLE blobs (
    space TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY (space, id)
);
";

/// A record as read: id, version, data.
type Row = (String, i64, Option<Vec<u8>>);

fn fail(e: rusqlite::Error) -> Failure {
    Failure(format!("sqlite: {e}"))
}

pub struct Sqlite {
    conn: Connection,
}

impl Sqlite {
    /// Opens the file, making it and its tables if needed. A file of a newer schema is refused and left as it is.
    pub fn open(path: &Path) -> Result<Self, Failure> {
        let conn = Connection::open(path).map_err(fail)?;
        conn.busy_timeout(Duration::from_secs(10)).map_err(fail)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")
            .map_err(fail)?;
        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<(), Failure> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(fail)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(fail)?;
        if version > SCHEMA_VERSION {
            return Err(Failure(format!(
                "the database has schema {version}, newer than {SCHEMA_VERSION}: update the server"
            )));
        }
        if version == 0 {
            tx.execute_batch(SCHEMA).map_err(fail)?;
            tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).map_err(fail)?;
        }
        tx.commit().map_err(fail)
    }

    fn write(&mut self) -> Result<Transaction<'_>, Failure> {
        self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(fail)
    }

    fn read(&mut self) -> Result<Transaction<'_>, Failure> {
        self.conn.transaction_with_behavior(TransactionBehavior::Deferred).map_err(fail)
    }
}

fn owns(tx: &Transaction<'_>, account: AccountId, space: &str) -> Result<bool, Failure> {
    let found = tx
        .query_row("SELECT 1 FROM spaces WHERE id = ?1 AND account = ?2", params![space, account], |_| Ok(()))
        .optional()
        .map_err(fail)?;
    Ok(found.is_some())
}

fn slot(version: i64, data: Option<Vec<u8>>) -> Result<Option<Slot>, Failure> {
    Ok(match data {
        Some(data) if version > 0 => Some(Slot { version: to_u64(version)?, data }),
        _ => None,
    })
}

impl Store for Sqlite {
    fn add_account(&mut self) -> Result<AccountId, Failure> {
        self.conn.execute("INSERT INTO accounts DEFAULT VALUES", []).map_err(fail)?;
        Ok(self.conn.last_insert_rowid())
    }

    fn add_token(&mut self, account: AccountId, hash: &str) -> Result<(), Failure> {
        self.conn
            .execute("INSERT INTO tokens (hash, account) VALUES (?1, ?2)", params![hash, account])
            .map_err(fail)?;
        Ok(())
    }

    fn account(&mut self, hash: &str) -> Result<Option<AccountId>, Failure> {
        self.conn
            .query_row("SELECT account FROM tokens WHERE hash = ?1", params![hash], |r| r.get(0))
            .optional()
            .map_err(fail)
    }

    fn delete_account(&mut self, account: AccountId) -> Result<(), Failure> {
        self.conn.execute("DELETE FROM accounts WHERE id = ?1", params![account]).map_err(fail)?;
        Ok(())
    }

    fn keys(&mut self, account: AccountId, scope: Scope<'_>) -> Result<Option<Slot>, Failure> {
        let row = match scope {
            Scope::Account => self.conn.query_row(
                "SELECT keys_version, keys_data FROM accounts WHERE id = ?1",
                params![account],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ),
            Scope::Space(id) => self.conn.query_row(
                "SELECT keys_version, keys_data FROM spaces WHERE id = ?1 AND account = ?2",
                params![id, account],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ),
        };
        match row.optional().map_err(fail)? {
            Some((version, data)) => slot(version, data),
            None => Ok(None),
        }
    }

    fn put_keys(
        &mut self,
        account: AccountId,
        scope: Scope<'_>,
        base: u64,
        data: &[u8],
    ) -> Result<Option<Result<u64, u64>>, Failure> {
        let base = to_i64(base)?;
        let tx = self.write()?;
        let present: Option<i64> = match scope {
            Scope::Account => {
                tx.query_row("SELECT keys_version FROM accounts WHERE id = ?1", params![account], |r| r.get(0))
            }
            Scope::Space(id) => tx.query_row(
                "SELECT keys_version FROM spaces WHERE id = ?1 AND account = ?2",
                params![id, account],
                |r| r.get(0),
            ),
        }
        .optional()
        .map_err(fail)?;
        let Some(present) = present else { return Ok(None) };
        if present != base {
            return Ok(Some(Err(to_u64(present)?)));
        }
        let next = present + 1;
        match scope {
            Scope::Account => tx.execute(
                "UPDATE accounts SET keys_version = ?1, keys_data = ?2 WHERE id = ?3",
                params![next, data, account],
            ),
            Scope::Space(id) => tx.execute(
                "UPDATE spaces SET keys_version = ?1, keys_data = ?2 WHERE id = ?3 AND account = ?4",
                params![next, data, id, account],
            ),
        }
        .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(Some(Ok(to_u64(next)?)))
    }

    fn spaces(&mut self, account: AccountId) -> Result<Vec<protocol::Space>, Failure> {
        let mut statement =
            self.conn.prepare("SELECT id, app, seq FROM spaces WHERE account = ?1 ORDER BY id").map_err(fail)?;
        let rows = statement
            .query_map(params![account], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .map_err(fail)?;
        let mut spaces = Vec::new();
        for row in rows {
            let (id, app, seq) = row.map_err(fail)?;
            spaces.push(protocol::Space { id, app, seq: to_u64(seq)? });
        }
        Ok(spaces)
    }

    fn space(&mut self, account: AccountId, id: &str) -> Result<Option<SpaceInfo>, Failure> {
        let row = self
            .conn
            .query_row(
                "SELECT app, seq, horizon FROM spaces WHERE id = ?1 AND account = ?2",
                params![id, account],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
            )
            .optional()
            .map_err(fail)?;
        row.map(|(app, seq, horizon)| Ok(SpaceInfo { app, seq: to_u64(seq)?, horizon: to_u64(horizon)? })).transpose()
    }

    fn create_space(&mut self, account: AccountId, id: &str, app: &str) -> Result<bool, Failure> {
        let tx = self.write()?;
        let made =
            tx.execute("INSERT INTO space_ids (id) VALUES (?1) ON CONFLICT DO NOTHING", params![id]).map_err(fail)?;
        if made == 0 {
            return Ok(false);
        }
        tx.execute("INSERT INTO spaces (id, account, app) VALUES (?1, ?2, ?3)", params![id, account, app])
            .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(true)
    }

    fn delete_space(&mut self, account: AccountId, id: &str) -> Result<bool, Failure> {
        let gone = self
            .conn
            .execute("DELETE FROM spaces WHERE id = ?1 AND account = ?2", params![id, account])
            .map_err(fail)?;
        Ok(gone > 0)
    }

    fn changes(&mut self, account: AccountId, space: &str, since: u64, limit: u64) -> Result<Option<Page>, Failure> {
        let since = to_i64(since)?;
        let tx = self.read()?;
        let state = tx
            .query_row("SELECT seq, horizon FROM spaces WHERE id = ?1 AND account = ?2", params![space, account], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()
            .map_err(fail)?;
        let Some((seq, horizon)) = state else { return Ok(None) };
        let read = |sql: &str, values: &[&dyn rusqlite::ToSql]| -> Result<Vec<Row>, Failure> {
            let mut statement = tx.prepare(sql).map_err(fail)?;
            let rows = statement.query_map(values, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(fail)?;
            rows.map(|r| r.map_err(fail)).collect()
        };
        let take = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
        let mut rows = read(
            "SELECT id, version, data FROM records WHERE space = ?1 AND version > ?2 ORDER BY version, id LIMIT ?3",
            &[&space, &since, &take],
        )?;
        let mut more = false;
        if rows.len() as u64 > limit {
            rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            if let Some((last_id, last, _)) = rows.last().cloned() {
                // The rest of the last commit given, which a page never splits.
                rows.extend(read(
                    "SELECT id, version, data FROM records WHERE space = ?1 AND version = ?2 AND id > ?3 ORDER BY id",
                    &[&space, &last, &last_id],
                )?);
                more = tx
                    .query_row(
                        "SELECT 1 FROM records WHERE space = ?1 AND version > ?2 LIMIT 1",
                        params![space, last],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(fail)?
                    .is_some();
            }
        }
        let records = rows
            .into_iter()
            .map(|(id, version, data)| Ok(Stored { id, version: to_u64(version)?, data }))
            .collect::<Result<_, Failure>>()?;
        Ok(Some(Page { records, more, seq: to_u64(seq)?, horizon: to_u64(horizon)? }))
    }

    fn commit(
        &mut self,
        account: AccountId,
        space: &str,
        changes: &[Change],
        now: i64,
    ) -> Result<Option<Outcome>, Failure> {
        let tx = self.write()?;
        let seq: Option<i64> = tx
            .query_row("SELECT seq FROM spaces WHERE id = ?1 AND account = ?2", params![space, account], |r| r.get(0))
            .optional()
            .map_err(fail)?;
        let Some(seq) = seq else { return Ok(None) };
        let mut conflicts = Vec::new();
        {
            let mut present = tx
                .prepare("SELECT version, data IS NOT NULL FROM records WHERE space = ?1 AND id = ?2")
                .map_err(fail)?;
            for change in changes {
                let row: Option<(i64, bool)> = present
                    .query_row(params![space, change.id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(fail)?;
                let row: Present = row.map(|(v, live)| Ok::<_, Failure>((to_u64(v)?, live))).transpose()?;
                conflicts.extend(conflict(change, row));
            }
        }
        if !conflicts.is_empty() {
            return Ok(Some(Outcome::Conflicts(conflicts)));
        }
        let next = seq + 1;
        tx.execute("UPDATE spaces SET seq = ?1 WHERE id = ?2", params![next, space]).map_err(fail)?;
        {
            let mut write = tx
                .prepare(
                    "INSERT INTO records (space, id, version, data, deleted_at) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (space, id) DO UPDATE SET
                         version = excluded.version, data = excluded.data, deleted_at = excluded.deleted_at",
                )
                .map_err(fail)?;
            for change in changes {
                let deleted_at = change.data.is_none().then_some(now);
                write.execute(params![space, change.id, next, change.data, deleted_at]).map_err(fail)?;
            }
        }
        tx.commit().map_err(fail)?;
        Ok(Some(Outcome::Written(to_u64(next)?)))
    }

    fn blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<Option<Vec<u8>>, Failure> {
        self.conn
            .query_row(
                "SELECT b.data FROM blobs b JOIN spaces s ON s.id = b.space
                 WHERE b.space = ?1 AND b.id = ?2 AND s.account = ?3",
                params![space, id, account],
                |r| r.get(0),
            )
            .optional()
            .map_err(fail)
    }

    fn put_blob(&mut self, account: AccountId, space: &str, id: &str, data: &[u8]) -> Result<Option<bool>, Failure> {
        let tx = self.write()?;
        if !owns(&tx, account, space)? {
            return Ok(None);
        }
        let made = tx
            .execute(
                "INSERT INTO blobs (space, id, data) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
                params![space, id, data],
            )
            .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(Some(made == 0))
    }

    fn delete_blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<bool, Failure> {
        let gone = self
            .conn
            .execute(
                "DELETE FROM blobs WHERE space = ?1 AND id = ?2
                 AND EXISTS (SELECT 1 FROM spaces WHERE id = ?1 AND account = ?3)",
                params![space, id, account],
            )
            .map_err(fail)?;
        Ok(gone > 0)
    }

    fn blobs(&mut self, account: AccountId, space: &str) -> Result<Vec<String>, Failure> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT b.id FROM blobs b JOIN spaces s ON s.id = b.space
                 WHERE b.space = ?1 AND s.account = ?2 ORDER BY b.id",
            )
            .map_err(fail)?;
        let rows = statement.query_map(params![space, account], |r| r.get(0)).map_err(fail)?;
        rows.map(|r| r.map_err(fail)).collect()
    }

    fn purge(&mut self, before: i64) -> Result<u64, Failure> {
        let tx = self.write()?;
        tx.execute(
            "UPDATE spaces SET horizon = MAX(horizon, (
                 SELECT MAX(version) FROM records r WHERE r.space = spaces.id AND r.data IS NULL AND r.deleted_at < ?1))
             WHERE id IN (SELECT space FROM records WHERE data IS NULL AND deleted_at < ?1)",
            params![before],
        )
        .map_err(fail)?;
        let gone =
            tx.execute("DELETE FROM records WHERE data IS NULL AND deleted_at < ?1", params![before]).map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(gone as u64)
    }
}
