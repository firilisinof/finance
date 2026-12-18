//! Each provider's account list is a full snapshot. Preserve older movements.
use crate::{
    Entry, Snapshot,
    budget::{Plan, agent::Link},
};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDate};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::ErrorKind,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// Schema migrations in order. `PRAGMA user_version` records how many have run.
/// Append new files, never edit applied ones. The first is idempotent so that
/// databases created before versioning adopt it.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001.sql"),
    include_str!("../migrations/002.sql"),
    include_str!("../migrations/003.sql"),
    include_str!("../migrations/004.sql"),
    include_str!("../migrations/005.sql"),
];

pub struct Store(Connection);
#[derive(Clone, Default)]
pub struct History {
    pub(crate) applied: BTreeMap<(String, String), Entry>,
    pub(crate) links: Vec<Link>,
    pub(crate) pending: BTreeMap<NaiveDate, Vec<Entry>>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    matched: Vec<Entry>,
    links: Vec<Link>,
}

impl From<&Plan> for Record {
    fn from(plan: &Plan) -> Self {
        Self {
            matched: plan.matched.clone(),
            links: plan
                .links
                .iter()
                .filter(|link| link.stable())
                .cloned()
                .collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    pub month: NaiveDate,
    pub before: String,
    pub after: String,
    pub opening: Option<crate::sheets::Opening>,
    pub record: Record,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }
}

fn many<T: DeserializeOwned>(conn: &Connection, sql: &str) -> Result<Vec<T>> {
    let mut stmt = conn.prepare(sql)?;
    let records = stmt.query_map([], |r| r.get::<_, String>(0))?;
    records.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
}

/// The import and budget processes share the database through a group, but
/// SQLite creates files as 0644. Create it ourselves, still subject to the umask.
fn create_shared(path: &Path) -> Result<()> {
    match File::options()
        .write(true)
        .create_new(true)
        .mode(0o660)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).context("cannot create the Finance database"),
    }
}

fn schema_version(conn: &Connection) -> Result<usize> {
    let version: usize = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        version <= MIGRATIONS.len(),
        "database schema {version} is newer than this Finance build supports ({}), upgrade Finance",
        MIGRATIONS.len()
    );
    Ok(version)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let mut version = schema_version(conn)?;
    while version < MIGRATIONS.len() {
        // another process may have migrated while we waited for the write lock
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let index = schema_version(&tx)?;
        let Some(sql) = MIGRATIONS.get(index) else {
            break;
        };
        if index == 4 {
            ensure!(
                !tx.query_row("SELECT EXISTS(SELECT 1 FROM pending_batch)", [], |r| r
                    .get::<_, bool>(0))?,
                "finish the pending sheet batch with schema version 4 before upgrading"
            );
        }
        tx.execute_batch(sql)
            .with_context(|| format!("database migration {} failed", index + 1))?;
        tx.pragma_update(None, "user_version", index + 1)?;
        tx.commit()?;
        version = index + 1;
    }
    Ok(())
}

impl Store {
    /// Open or create the database and bring its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = if path == Path::new(":memory:") {
            Connection::open_in_memory()?
        } else {
            create_shared(path)?;
            // only create_shared may create files, so SQLite cannot bypass its mode
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        };
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        migrate(&mut conn)?;
        Ok(Self(conn))
    }
    pub fn begin_sync(&self) -> Result<()> {
        self.0
            .execute("INSERT OR REPLACE INTO sync_state VALUES (1,0)", [])?;
        Ok(())
    }
    pub fn ready(&self) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_state WHERE ready=1)",
            [],
            |r| r.get(0),
        )?)
    }
    pub fn dates(&self) -> Result<BTreeMap<String, String>> {
        let mut stmt = self.0.prepare("SELECT source,refreshed FROM refresh")?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
    #[cfg(test)]
    fn save(
        &mut self,
        source: &str,
        date: NaiveDate,
        since: NaiveDate,
        s: &Snapshot,
    ) -> Result<()> {
        self.save_all(date, since, &[(source, s.clone())])
    }
    pub fn save_all(
        &mut self,
        date: NaiveDate,
        since: NaiveDate,
        sources: &[(&str, Snapshot)],
    ) -> Result<()> {
        ensure!(
            !sources.is_empty() && since <= date,
            "invalid sync period or empty sources"
        );
        let tx = self.0.transaction()?;
        for (source, s) in sources {
            ensure!(!s.accounts.is_empty(), "provider returned no accounts");
            let mut ids = HashSet::new();
            for a in &s.accounts {
                ensure!(
                    !a.id.is_empty()
                        && ids.insert(&a.id)
                        && matches!(a.currency.as_str(), "BRL" | "EUR"),
                    "invalid or duplicate account, or unsupported currency"
                );
                ensure!(tx.execute("INSERT INTO account VALUES (?1,?2,?3) ON CONFLICT(id) DO UPDATE SET body=excluded.body WHERE source=excluded.source",
                    params![a.id,source,serde_json::to_string(a)?])?==1,"account source changed");
                tx.execute(
                    "DELETE FROM movement WHERE account=?1 AND pending AND (posted>=?2 OR ?3)",
                    params![a.id, since.to_string(), a.kind == crate::Kind::Card],
                )?;
                // rebuild provisional entries from this refresh if a bank assigns references later
                tx.execute(
                    "DELETE FROM movement WHERE account=?1 AND posted>=?2 AND substr(id,1,length(?3))=?3",
                    params![a.id, since.to_string(), Entry::PROVISIONAL],
                )?;
                // a reported movement replaces this marker in the same transaction
                if a.kind == crate::Kind::Bank {
                    tx.execute(
                        "UPDATE movement SET omitted=1 WHERE account=?1 AND posted BETWEEN ?2 AND ?3",
                        params![a.id, since.to_string(), date.to_string()],
                    )?;
                }
                tx.execute(
                    "DELETE FROM bill WHERE account=?1 AND due>=?2",
                    params![a.id, since.to_string()],
                )?;
            }
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM account WHERE source=?1",
                [source],
                |r| r.get(0),
            )?;
            ensure!(
                count as usize == ids.len(),
                "account set changed, review before continuing"
            );
            let mut seen = HashSet::new();
            for e in &s.entries {
                ensure!(
                    ids.contains(&e.account)
                        && !e.id.is_empty()
                        && seen.insert((&e.account, &e.id)),
                    "duplicate transaction or unknown account"
                );
                tx.execute(
                    "INSERT OR REPLACE INTO movement(account,id,posted,pending,body) VALUES (?1,?2,?3,?4,?5)",
                    params![
                        e.account,
                        e.id,
                        e.date.to_string(),
                        e.pending,
                        serde_json::to_string(e)?
                    ],
                )?;
            }
            for b in &s.bills {
                ensure!(
                    ids.contains(&b.account) && b.amount >= 0,
                    "invalid card bill"
                );
                tx.execute(
                    "INSERT OR REPLACE INTO bill VALUES (?1,?2,?3)",
                    params![b.account, b.due.to_string(), serde_json::to_string(b)?],
                )?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO refresh VALUES (?1,?2,?3)",
                params![source, date.to_string(), since.to_string()],
            )?;
        }
        let count: i64 = tx.query_row("SELECT count(*) FROM refresh", [], |r| r.get(0))?;
        ensure!(
            count as usize == sources.len(),
            "provider list changed, review before continuing"
        );
        tx.execute("INSERT OR REPLACE INTO sync_state VALUES (1,1)", [])?;
        tx.commit()?;
        Ok(())
    }
    pub fn read(&self) -> Result<Snapshot> {
        self.snapshot("SELECT body FROM movement ORDER BY posted DESC,account,id")
    }

    /// Omission is neither evidence of cancellation nor proof of a payment.
    pub(crate) fn review_snapshot(&self) -> Result<Snapshot> {
        self.snapshot("SELECT body FROM movement WHERE omitted=0 ORDER BY posted DESC,account,id")
    }

    fn snapshot(&self, entries: &str) -> Result<Snapshot> {
        let tx = self.0.unchecked_transaction()?;
        let result = Snapshot {
            accounts: many(&tx, "SELECT body FROM account ORDER BY id")?,
            entries: many(&tx, entries)?,
            bills: many(&tx, "SELECT body FROM bill ORDER BY due,account")?,
        };
        tx.commit()?;
        Ok(result)
    }
    pub(crate) fn pending_batches(&self) -> Result<Vec<Pending>> {
        many(&self.0, "SELECT body FROM pending_batch ORDER BY month")
            .context("invalid pending batch")
    }

    pub fn require_settled(&self, date: NaiveDate) -> Result<()> {
        let month = date.with_day(1).context("invalid month")?;
        ensure!(
            !self.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_batch WHERE month=?1)",
                [month.to_string()],
                |r| r.get::<_, bool>(0)
            )?,
            "unfinished sheet batch, inspect finance recover --month {month} --json"
        );
        Ok(())
    }

    pub fn history(&self) -> Result<History> {
        let tx = self.0.unchecked_transaction()?;
        let history = History {
            pending: self
                .pending_batches()?
                .into_iter()
                .map(|p| (p.month, p.record.matched))
                .collect(),
            applied: many::<Entry>(&tx, "SELECT body FROM applied")?
                .into_iter()
                .map(|e| ((e.account.clone(), e.id.clone()), e))
                .collect(),
            links: many(
                &tx,
                "SELECT body FROM agent_link WHERE reopened_on IS NULL ORDER BY id",
            )?,
        };
        tx.commit()?;
        Ok(history)
    }

    /// Archive one conflicting link in the same order used by history().
    pub(crate) fn reopen(
        &mut self,
        index: usize,
        link: &Link,
        snapshot: &Snapshot,
        today: NaiveDate,
    ) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (id, body): (i64, String) = tx.query_row(
            "SELECT id,body FROM agent_link WHERE reopened_on IS NULL ORDER BY id LIMIT 1 OFFSET ?1",
            [index], |r| Ok((r.get(0)?, r.get(1)?)))?;
        ensure!(
            serde_json::from_str::<Link>(&body)? == *link,
            "saved match changed, request a new proposal"
        );
        tx.execute(
            "UPDATE agent_link SET reopened_on=?1 WHERE id=?2",
            params![today.to_string(), id],
        )?;
        for old in &link.entries {
            if link.row.is_none() {
                // internal transfers never created ledger rows
                tx.execute(
                    "DELETE FROM applied WHERE account=?1 AND id=?2",
                    params![old.account, old.id],
                )?;
            } else if let Some(current) = snapshot
                .entries
                .iter()
                .find(|e| e.account == old.account && e.id == old.id)
            {
                // retain the duplicate guard while allowing a corrected amount or date to be matched
                tx.execute(
                    "INSERT OR REPLACE INTO applied VALUES (?1,?2,?3)",
                    params![old.account, old.id, serde_json::to_string(current)?],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn stage(&self, pending: &Pending) -> Result<()> {
        self.0.execute(
            "INSERT INTO pending_batch VALUES (?1,?2)",
            params![pending.month.to_string(), serde_json::to_string(pending)?],
        )?;
        Ok(())
    }

    /// Retire the durable intent and record the original decision atomically.
    /// No evidence is recorded when the sheet still matches the pre-write state.
    pub(crate) fn complete(
        &mut self,
        pending: Option<&Pending>,
        record: Option<&Record>,
    ) -> Result<()> {
        let tx = self.0.transaction()?;
        if let Some(pending) = pending {
            ensure!(
                tx.execute(
                    "DELETE FROM pending_batch WHERE month=?1 AND body=?2",
                    params![pending.month.to_string(), serde_json::to_string(pending)?]
                )? == 1,
                "pending batch changed, inspect recovery"
            );
        }
        if let Some(record) = record {
            for e in &record.matched {
                tx.execute(
                    "INSERT OR IGNORE INTO applied VALUES (?1,?2,?3)",
                    params![e.account, e.id, serde_json::to_string(e)?],
                )?;
            }
            for link in &record.links {
                tx.execute(
                    "INSERT INTO agent_link(body) VALUES (?1)",
                    [serde_json::to_string(link)?],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Account, Entry, Kind};
    fn sample() -> Snapshot {
        Snapshot {
            accounts: vec![Account {
                id: "x".into(),
                name: "Bank".into(),
                currency: "EUR".into(),
                kind: Kind::Bank,
                balance: 12345,
                expected_balance: false,
            }],
            entries: vec![Entry {
                id: "one".into(),
                account: "x".into(),
                date: "2026-03-20".parse().unwrap(),
                amount: -119,
                description: "Bakery".into(),
                pending: true,
                bill_month: None,
            }],
            bills: vec![],
        }
    }
    #[test]
    fn provisional_reference_is_replaced_within_the_overlap_only() -> Result<()> {
        // the purge depends on the ID prefix, not on which provider produced it
        for source in ["enable", "fixture"] {
            let mut db = Store::open(":memory:".as_ref())?;
            let mut s = sample();
            let d = s.entries[0].date;
            s.entries[0].pending = false;
            s.entries[0].id = format!("{}sample", Entry::PROVISIONAL);
            db.save(source, d, d, &s)?;
            let mut fresh = s.clone();
            fresh.entries.clear();
            let next = d.succ_opt().unwrap();
            db.save(source, next, next, &fresh)?;
            assert_eq!(db.read()?, s);
            s.entries[0].id = "final".into();
            db.save(source, d, d, &s)?;
            assert_eq!(db.read()?, s);
        }
        Ok(())
    }
    fn version(path: &Path) -> Result<usize> {
        Ok(Connection::open(path)?.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    #[test]
    fn adopts_an_unversioned_database_and_keeps_its_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.sqlite");
        let legacy = Connection::open(&path)?;
        legacy.execute_batch(MIGRATIONS[0])?;
        legacy.execute("INSERT INTO sync_state VALUES (1,1)", [])?;
        drop(legacy);
        assert_eq!(version(&path)?, 0);
        let store = Store::open(&path)?;
        assert!(store.ready()?);
        drop(store);
        assert_eq!(version(&path)?, MIGRATIONS.len());
        Store::open(&path)?;
        assert_eq!(version(&path)?, MIGRATIONS.len());
        Ok(())
    }

    #[test]
    fn a_version_four_request_must_finish_before_switching_verifiers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.sqlite");
        let db = Connection::open(&path)?;
        for sql in &MIGRATIONS[..4] {
            db.execute_batch(sql)?;
        }
        db.pragma_update(None, "user_version", 4)?;
        db.execute(
            "INSERT INTO pending_batch VALUES (1,'private-pending-body')",
            [],
        )?;
        let error = Store::open(&path).err().context("expected pending batch")?;
        assert!(error.to_string().contains("version 4"));
        assert!(!error.to_string().contains("private"));
        assert_eq!(version(&path)?, 4);
        assert_eq!(
            db.execute("DELETE FROM pending_batch WHERE singleton=1", [])?,
            1
        );
        Store::open(&path)?;
        assert_eq!(version(&path)?, MIGRATIONS.len());
        Ok(())
    }

    #[test]
    fn pending_batches_are_unique_per_month_and_retire_independently() -> Result<()> {
        let mut db = Store::open(":memory:".as_ref())?;
        let january = Pending {
            month: "2026-01-01".parse()?,
            before: "old".into(),
            after: "new".into(),
            opening: None,
            record: Record::from(&Plan::default()),
        };
        let february = Pending {
            month: "2026-02-01".parse()?,
            before: "old".into(),
            after: "new".into(),
            opening: None,
            record: Record::from(&Plan::default()),
        };
        db.stage(&january)?;
        db.stage(&february)?;
        assert!(db.stage(&january).is_err());
        assert!(db.require_settled("2026-01-30".parse()?).is_err());
        assert_eq!(db.pending_batches()?.len(), 2);
        db.complete(Some(&january), None)?;
        assert_eq!(db.pending_batches()?.len(), 1);
        db.require_settled(january.month)?;
        assert!(db.require_settled(february.month).is_err());
        db.complete(Some(&february), None)?;
        db.require_settled(february.month)?;
        Ok(())
    }

    #[test]
    fn refuses_a_schema_from_a_newer_build() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.sqlite");
        drop(Store::open(&path)?);
        Connection::open(&path)?.pragma_update(None, "user_version", MIGRATIONS.len() + 1)?;
        let error = Store::open(&path).err().context("expected an error")?;
        assert!(error.to_string().contains("upgrade Finance"), "{error}");
        Ok(())
    }

    #[test]
    fn sqlite_cannot_create_a_database_through_a_dangling_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("link.sqlite");
        let target = dir.path().join("missing.sqlite");
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(Store::open(&path).is_err());
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn a_failed_migration_rolls_back_tables_and_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.sqlite");
        let legacy = Connection::open(&path)?;
        legacy.execute_batch("CREATE TABLE legacy(v TEXT); CREATE INDEX movement ON legacy(v);")?;
        assert!(Store::open(&path).is_err());
        assert_eq!(version(&path)?, 0);
        assert!(!legacy.table_exists(None, "account")?);
        legacy.execute_batch("DROP INDEX movement;")?;
        Store::open(&path)?;
        assert_eq!(version(&path)?, MIGRATIONS.len());
        Ok(())
    }

    #[test]
    fn creates_the_database_without_world_access() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.sqlite");
        drop(Store::open(&path)?);
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o600, 0o600);
        // the umask may remove group bits, but nothing grants others access
        assert_eq!(mode & 0o007, 0, "{mode:o}");
        Ok(())
    }

    #[test]
    fn replay_updates_pending_and_keeps_history() -> Result<()> {
        let mut db = Store::open(":memory:".as_ref())?;
        let mut s = sample();
        let d = s.entries[0].date;
        db.save("bank", d, d, &s)?;
        s.entries[0].pending = false;
        for _ in 0..2 {
            db.save("bank", d, d, &s)?;
        }
        assert_eq!(db.read()?, s);
        let mut next = s.clone();
        next.entries.clear();
        let tomorrow = d.succ_opt().unwrap();
        db.save("bank", tomorrow, tomorrow, &next)?;
        assert_eq!(db.read()?, s);
        assert_eq!(db.review_snapshot()?, s);
        db.save("bank", tomorrow, d, &next)?;
        assert_eq!(db.read()?, s);
        assert_eq!(db.review_snapshot()?, next);
        db.save("bank", tomorrow, tomorrow, &next)?;
        assert_eq!(db.review_snapshot()?, next);
        db.save("bank", tomorrow, d, &s)?;
        assert_eq!(db.review_snapshot()?, s);
        Ok(())
    }
    #[test]
    fn rejects_incomplete_and_duplicate_refresh_without_losing_last_data() -> Result<()> {
        let mut db = Store::open(":memory:".as_ref())?;
        let s = sample();
        let d = s.entries[0].date;
        db.save("bank", d, d, &s)?;
        assert!(db.save("bank", d, d, &Snapshot::default()).is_err());
        let mut broken = s.clone();
        broken.entries.push(s.entries[0].clone());
        assert!(db.save("bank", d, d, &broken).is_err());
        assert_eq!(db.read()?, s);
        Ok(())
    }
}

#[test]
fn old_card_installments_do_not_survive_cancellation() -> Result<()> {
    let mut store = Store::open(":memory:".as_ref())?;
    let mut s = Snapshot::default();
    s.accounts.push(crate::Account {
        id: "card".into(),
        kind: crate::Kind::Card,
        name: "card".into(),
        currency: "BRL".into(),
        balance: 5500,
        expected_balance: false,
    });
    let then: NaiveDate = "2026-01-03".parse()?;
    let now = then.succ_opt().unwrap();
    s.entries.push(Entry {
        id: "id".into(),
        account: "card".into(),
        amount: -5200,
        date: then,
        pending: true,
        description: "test".into(),
        bill_month: Some("2026-08".into()),
    });
    store.save("pluggy", then, then, &s)?;
    s.entries.clear();
    store.save("pluggy", now, now, &s)?;
    assert!(store.read()?.entries.is_empty());
    Ok(())
}
