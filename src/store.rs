//! Each provider's account list is a full snapshot. Preserve older movements.
use crate::{Entry, Snapshot};
use anyhow::{Result, ensure};
use chrono::NaiveDate;
use rusqlite::{Connection, params};
use serde::de::DeserializeOwned;
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

pub struct Store(Connection);
pub type History = BTreeMap<(String, String), Entry>;

fn many<T: DeserializeOwned>(conn: &Connection, sql: &str) -> Result<Vec<T>> {
    let mut stmt = conn.prepare(sql)?;
    let records = stmt.query_map([], |r| r.get::<_, String>(0))?;
    records.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(include_str!("../migrations/001.sql"))?;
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
                    "INSERT OR REPLACE INTO movement VALUES (?1,?2,?3,?4,?5)",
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
        let tx = self.0.unchecked_transaction()?;
        let result = Snapshot {
            accounts: many(&tx, "SELECT body FROM account ORDER BY id")?,
            entries: many(
                &tx,
                "SELECT body FROM movement ORDER BY posted DESC,account,id",
            )?,
            bills: many(&tx, "SELECT body FROM bill ORDER BY due,account")?,
        };
        tx.commit()?;
        Ok(result)
    }
    pub fn history(&self) -> Result<History> {
        Ok(many::<Entry>(&self.0, "SELECT body FROM applied")?
            .into_iter()
            .map(|e| ((e.account.clone(), e.id.clone()), e))
            .collect())
    }
    pub fn record(&mut self, matched: &[Entry]) -> Result<()> {
        let tx = self.0.transaction()?;
        for e in matched {
            tx.execute(
                "INSERT OR IGNORE INTO applied VALUES (?1,?2,?3)",
                params![e.account, e.id, serde_json::to_string(e)?],
            )?;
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
