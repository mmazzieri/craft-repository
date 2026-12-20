//! A store in PostgreSQL, for a server with many accounts. Each connection of the server is one client; commits to a
//! space lock its row, so they apply one at a time while other spaces go on.

use std::collections::HashMap;

use craft_repository_protocol as protocol;
use craft_repository_service::{
    AccountId, Change, Failure, Outcome, Page, Present, Scope, Slot, SpaceInfo, Store, Stored, conflict,
};
use postgres::{Client, IsolationLevel, NoTls, Row, Transaction};

use crate::{SCHEMA_VERSION, to_i64, to_u64};

const SCHEMA: &str = "
CREATE TABLE craft_repository_schema (version INTEGER NOT NULL);
CREATE TABLE accounts (
    id BIGSERIAL PRIMARY KEY,
    keys_version BIGINT NOT NULL DEFAULT 0,
    keys_data BYTEA
);
CREATE TABLE tokens (
    hash TEXT PRIMARY KEY,
    account BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE
);
CREATE INDEX tokens_account ON tokens(account);
CREATE TABLE space_ids (id TEXT PRIMARY KEY);
CREATE TABLE spaces (
    id TEXT PRIMARY KEY REFERENCES space_ids(id),
    account BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    app TEXT NOT NULL,
    seq BIGINT NOT NULL DEFAULT 0,
    horizon BIGINT NOT NULL DEFAULT 0,
    keys_version BIGINT NOT NULL DEFAULT 0,
    keys_data BYTEA
);
CREATE INDEX spaces_account ON spaces(account);
CREATE TABLE records (
    space TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    version BIGINT NOT NULL,
    data BYTEA,
    deleted_at BIGINT,
    PRIMARY KEY (space, id)
);
CREATE INDEX records_version ON records(space, version, id);
CREATE INDEX records_tombstones ON records(deleted_at) WHERE data IS NULL;
CREATE TABLE blobs (
    space TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    data BYTEA NOT NULL,
    PRIMARY KEY (space, id)
);
";

/// Taken by the migration, so that connections opened together do not make the tables twice.
const MIGRATION_LOCK: i64 = 0x6372_6166_7472_6570;

fn fail(e: postgres::Error) -> Failure {
    // The text of a connection error never holds the password.
    Failure(format!("postgres: {e}"))
}

fn get<'a, T: postgres::types::FromSql<'a>>(row: &'a Row, index: usize) -> Result<T, Failure> {
    row.try_get(index).map_err(fail)
}

pub struct Postgres {
    url: String,
    client: Client,
}

impl Postgres {
    /// Connects, making the tables if needed. A database of a newer schema is refused and left as it is.
    pub fn open(url: &str) -> Result<Self, Failure> {
        let client = Client::connect(url, NoTls).map_err(fail)?;
        let mut store = Self { url: url.to_owned(), client };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<(), Failure> {
        let mut tx = self.client.transaction().map_err(fail)?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK]).map_err(fail)?;
        let exists = tx.query_one("SELECT to_regclass('craft_repository_schema') IS NOT NULL", &[]).map_err(fail)?;
        let version: i32 = if get::<bool>(&exists, 0)? {
            let row = tx.query_opt("SELECT version FROM craft_repository_schema", &[]).map_err(fail)?;
            row.as_ref().map(|r| get(r, 0)).transpose()?.unwrap_or(0)
        } else {
            0
        };
        if i64::from(version) > SCHEMA_VERSION {
            return Err(Failure(format!(
                "the database has schema {version}, newer than {SCHEMA_VERSION}: update the server"
            )));
        }
        if version == 0 {
            tx.batch_execute(SCHEMA).map_err(fail)?;
            let current = i32::try_from(SCHEMA_VERSION).map_err(|e| Failure(e.to_string()))?;
            tx.execute("INSERT INTO craft_repository_schema (version) VALUES ($1)", &[&current]).map_err(fail)?;
        }
        tx.commit().map_err(fail)
    }

    /// The client, connected again if the connection was lost.
    fn client(&mut self) -> Result<&mut Client, Failure> {
        if self.client.is_closed() {
            self.client = Client::connect(&self.url, NoTls).map_err(fail)?;
        }
        Ok(&mut self.client)
    }

    fn write(&mut self) -> Result<Transaction<'_>, Failure> {
        self.client()?.transaction().map_err(fail)
    }
}

fn slot(version: i64, data: Option<Vec<u8>>) -> Result<Option<Slot>, Failure> {
    Ok(match data {
        Some(data) if version > 0 => Some(Slot { version: to_u64(version)?, data }),
        _ => None,
    })
}

fn owns(tx: &mut Transaction<'_>, account: AccountId, space: &str) -> Result<bool, Failure> {
    let row = tx
        .query_opt("SELECT 1 FROM spaces WHERE id = $1 AND account = $2 FOR SHARE", &[&space, &account])
        .map_err(fail)?;
    Ok(row.is_some())
}

impl Store for Postgres {
    fn add_account(&mut self) -> Result<AccountId, Failure> {
        let row = self.client()?.query_one("INSERT INTO accounts DEFAULT VALUES RETURNING id", &[]).map_err(fail)?;
        get(&row, 0)
    }

    fn add_token(&mut self, account: AccountId, hash: &str) -> Result<(), Failure> {
        self.client()?
            .execute("INSERT INTO tokens (hash, account) VALUES ($1, $2)", &[&hash, &account])
            .map_err(fail)?;
        Ok(())
    }

    fn account(&mut self, hash: &str) -> Result<Option<AccountId>, Failure> {
        let row = self.client()?.query_opt("SELECT account FROM tokens WHERE hash = $1", &[&hash]).map_err(fail)?;
        row.as_ref().map(|r| get(r, 0)).transpose()
    }

    fn delete_account(&mut self, account: AccountId) -> Result<(), Failure> {
        self.client()?.execute("DELETE FROM accounts WHERE id = $1", &[&account]).map_err(fail)?;
        Ok(())
    }

    fn keys(&mut self, account: AccountId, scope: Scope<'_>) -> Result<Option<Slot>, Failure> {
        let client = self.client()?;
        let row = match scope {
            Scope::Account => {
                client.query_opt("SELECT keys_version, keys_data FROM accounts WHERE id = $1", &[&account])
            }
            Scope::Space(id) => client.query_opt(
                "SELECT keys_version, keys_data FROM spaces WHERE id = $1 AND account = $2",
                &[&id, &account],
            ),
        }
        .map_err(fail)?;
        match row {
            Some(row) => slot(get(&row, 0)?, get(&row, 1)?),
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
        let mut tx = self.write()?;
        let row = match scope {
            Scope::Account => tx.query_opt("SELECT keys_version FROM accounts WHERE id = $1 FOR UPDATE", &[&account]),
            Scope::Space(id) => tx.query_opt(
                "SELECT keys_version FROM spaces WHERE id = $1 AND account = $2 FOR UPDATE",
                &[&id, &account],
            ),
        }
        .map_err(fail)?;
        let Some(row) = row else { return Ok(None) };
        let present: i64 = get(&row, 0)?;
        if present != base {
            return Ok(Some(Err(to_u64(present)?)));
        }
        let next = present + 1;
        match scope {
            Scope::Account => tx.execute(
                "UPDATE accounts SET keys_version = $1, keys_data = $2 WHERE id = $3",
                &[&next, &data, &account],
            ),
            Scope::Space(id) => tx.execute(
                "UPDATE spaces SET keys_version = $1, keys_data = $2 WHERE id = $3 AND account = $4",
                &[&next, &data, &id, &account],
            ),
        }
        .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(Some(Ok(to_u64(next)?)))
    }

    fn spaces(&mut self, account: AccountId) -> Result<Vec<protocol::Space>, Failure> {
        let rows = self
            .client()?
            .query("SELECT id, app, seq FROM spaces WHERE account = $1 ORDER BY id", &[&account])
            .map_err(fail)?;
        rows.iter().map(|r| Ok(protocol::Space { id: get(r, 0)?, app: get(r, 1)?, seq: to_u64(get(r, 2)?)? })).collect()
    }

    fn space(&mut self, account: AccountId, id: &str) -> Result<Option<SpaceInfo>, Failure> {
        let row = self
            .client()?
            .query_opt("SELECT app, seq, horizon FROM spaces WHERE id = $1 AND account = $2", &[&id, &account])
            .map_err(fail)?;
        row.map(|r| Ok(SpaceInfo { app: get(&r, 0)?, seq: to_u64(get(&r, 1)?)?, horizon: to_u64(get(&r, 2)?)? }))
            .transpose()
    }

    fn create_space(&mut self, account: AccountId, id: &str, app: &str) -> Result<bool, Failure> {
        let mut tx = self.write()?;
        let made = tx.execute("INSERT INTO space_ids (id) VALUES ($1) ON CONFLICT DO NOTHING", &[&id]).map_err(fail)?;
        if made == 0 {
            return Ok(false);
        }
        tx.execute("INSERT INTO spaces (id, account, app) VALUES ($1, $2, $3)", &[&id, &account, &app])
            .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(true)
    }

    fn delete_space(&mut self, account: AccountId, id: &str) -> Result<bool, Failure> {
        let gone = self
            .client()?
            .execute("DELETE FROM spaces WHERE id = $1 AND account = $2", &[&id, &account])
            .map_err(fail)?;
        Ok(gone > 0)
    }

    fn changes(&mut self, account: AccountId, space: &str, since: u64, limit: u64) -> Result<Option<Page>, Failure> {
        let since = to_i64(since)?;
        let mut tx = self
            .client()?
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .map_err(fail)?;
        let state = tx
            .query_opt("SELECT seq, horizon FROM spaces WHERE id = $1 AND account = $2", &[&space, &account])
            .map_err(fail)?;
        let Some(state) = state else { return Ok(None) };
        let (seq, horizon): (i64, i64) = (get(&state, 0)?, get(&state, 1)?);
        let take = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
        let mut rows = tx
            .query(
                "SELECT id, version, data FROM records WHERE space = $1 AND version > $2 ORDER BY version, id LIMIT $3",
                &[&space, &since, &take],
            )
            .map_err(fail)?;
        let mut more = false;
        if rows.len() as u64 > limit {
            rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            if let Some(last_row) = rows.last() {
                let last_id: String = get(last_row, 0)?;
                let last: i64 = get(last_row, 1)?;
                // The rest of the last commit given, which a page never splits.
                let rest = tx
                    .query(
                        "SELECT id, version, data FROM records WHERE space = $1 AND version = $2 AND id > $3
                         ORDER BY id",
                        &[&space, &last, &last_id],
                    )
                    .map_err(fail)?;
                rows.extend(rest);
                more = tx
                    .query_opt("SELECT 1 FROM records WHERE space = $1 AND version > $2 LIMIT 1", &[&space, &last])
                    .map_err(fail)?
                    .is_some();
            }
        }
        let records = rows
            .iter()
            .map(|r| Ok(Stored { id: get(r, 0)?, version: to_u64(get(r, 1)?)?, data: get(r, 2)? }))
            .collect::<Result<_, Failure>>()?;
        tx.commit().map_err(fail)?;
        Ok(Some(Page { records, more, seq: to_u64(seq)?, horizon: to_u64(horizon)? }))
    }

    fn commit(
        &mut self,
        account: AccountId,
        space: &str,
        changes: &[Change],
        now: i64,
    ) -> Result<Option<Outcome>, Failure> {
        let mut tx = self.write()?;
        // The lock on the row of the space makes commits to it wait for each other.
        let row = tx
            .query_opt("SELECT seq FROM spaces WHERE id = $1 AND account = $2 FOR UPDATE", &[&space, &account])
            .map_err(fail)?;
        let Some(row) = row else { return Ok(None) };
        let seq: i64 = get(&row, 0)?;
        let ids: Vec<&str> = changes.iter().map(|c| c.id.as_str()).collect();
        let rows = tx
            .query(
                "SELECT id, version, data IS NOT NULL FROM records WHERE space = $1 AND id = ANY($2)",
                &[&space, &ids],
            )
            .map_err(fail)?;
        let mut present: HashMap<String, (u64, bool)> = HashMap::with_capacity(rows.len());
        for r in &rows {
            present.insert(get(r, 0)?, (to_u64(get(r, 1)?)?, get(r, 2)?));
        }
        let conflicts: Vec<_> = changes
            .iter()
            .filter_map(|c| {
                let state: Present = present.get(&c.id).copied();
                conflict(c, state)
            })
            .collect();
        if !conflicts.is_empty() {
            return Ok(Some(Outcome::Conflicts(conflicts)));
        }
        let next = seq + 1;
        tx.execute("UPDATE spaces SET seq = $1 WHERE id = $2", &[&next, &space]).map_err(fail)?;
        let data: Vec<Option<&[u8]>> = changes.iter().map(|c| c.data.as_deref()).collect();
        tx.execute(
            "INSERT INTO records (space, id, version, data, deleted_at)
             SELECT $1, t.id, $3, t.data, CASE WHEN t.data IS NULL THEN $5::BIGINT END
             FROM unnest($2::TEXT[], $4::BYTEA[]) AS t(id, data)
             ON CONFLICT (space, id) DO UPDATE SET
                 version = EXCLUDED.version, data = EXCLUDED.data, deleted_at = EXCLUDED.deleted_at",
            &[&space, &ids, &next, &data, &now],
        )
        .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(Some(Outcome::Written(to_u64(next)?)))
    }

    fn blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<Option<Vec<u8>>, Failure> {
        let row = self
            .client()?
            .query_opt(
                "SELECT b.data FROM blobs b JOIN spaces s ON s.id = b.space
                 WHERE b.space = $1 AND b.id = $2 AND s.account = $3",
                &[&space, &id, &account],
            )
            .map_err(fail)?;
        row.as_ref().map(|r| get(r, 0)).transpose()
    }

    fn put_blob(&mut self, account: AccountId, space: &str, id: &str, data: &[u8]) -> Result<Option<bool>, Failure> {
        let mut tx = self.write()?;
        if !owns(&mut tx, account, space)? {
            return Ok(None);
        }
        let made = tx
            .execute(
                "INSERT INTO blobs (space, id, data) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                &[&space, &id, &data],
            )
            .map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(Some(made == 0))
    }

    fn delete_blob(&mut self, account: AccountId, space: &str, id: &str) -> Result<bool, Failure> {
        let gone = self
            .client()?
            .execute(
                "DELETE FROM blobs WHERE space = $1 AND id = $2
                 AND EXISTS (SELECT 1 FROM spaces WHERE id = $1 AND account = $3)",
                &[&space, &id, &account],
            )
            .map_err(fail)?;
        Ok(gone > 0)
    }

    fn blobs(&mut self, account: AccountId, space: &str) -> Result<Vec<String>, Failure> {
        let rows = self
            .client()?
            .query(
                "SELECT b.id FROM blobs b JOIN spaces s ON s.id = b.space
                 WHERE b.space = $1 AND s.account = $2 ORDER BY b.id",
                &[&space, &account],
            )
            .map_err(fail)?;
        rows.iter().map(|r| get(r, 0)).collect()
    }

    fn purge(&mut self, before: i64) -> Result<u64, Failure> {
        let mut tx = self.write()?;
        tx.execute(
            "UPDATE spaces SET horizon = GREATEST(spaces.horizon, t.top)
             FROM (SELECT space, MAX(version) AS top FROM records
                   WHERE data IS NULL AND deleted_at < $1 GROUP BY space) AS t
             WHERE spaces.id = t.space",
            &[&before],
        )
        .map_err(fail)?;
        let gone =
            tx.execute("DELETE FROM records WHERE data IS NULL AND deleted_at < $1", &[&before]).map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(gone)
    }
}
