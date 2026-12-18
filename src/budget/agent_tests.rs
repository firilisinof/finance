use super::*;
use crate::{Account, Kind};

fn day(d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2028, 4, d).unwrap()
}

fn row(d: u32, amount: i64, estimated: bool) -> Row {
    Row {
        date: day(d),
        amount,
        estimated,
        currency: "EUR".into(),
        description: format!("Manual {d}"),
    }
}

fn example() -> Snapshot {
    let accounts = ["checking", "savings"].map(|id| Account {
        id: id.into(),
        kind: Kind::Bank,
        name: "Example".into(),
        currency: "EUR".into(),
        balance: 0,
        expected_balance: false,
    });
    let entries = [
        (1, 320, 0),
        (2, 417, 0),
        (4, -980, 0),
        (5, 980, 1),
        (14, -221, 0),
        (16, -333, 0),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (date, amount, a))| Entry {
        account: accounts[a].id.clone(),
        date: day(date),
        amount,
        id: format!("test-{i}"),
        pending: false,
        description: format!("Source {i}"),
        bill_month: None,
    })
    .collect();
    Snapshot {
        accounts: accounts.into(),
        entries,
        bills: vec![],
    }
}
fn choices() -> Vec<Decision> {
    vec![
        Decision::Match {
            entries: vec![0, 1],
            row: 0,
        },
        Decision::Transfer {
            debit: 2,
            credit: 3,
        },
        Decision::Confirm { entry: 4, row: 1 },
        Decision::Match {
            entries: vec![5],
            row: 2,
        },
    ]
}
fn ledger() -> Vec<Row> {
    vec![
        row(3, 737, false),
        row(15, -221, true),
        row(19, -333, false),
    ]
}

fn decide(s: &Snapshot, old: &[Row], decisions: Vec<Decision>) -> Result<Plan> {
    let b = Budget::default();
    let history = History::new();
    prepare(s, old, &b, day(1), day(30), &history)?.decide(
        s,
        &b,
        &history,
        day(1),
        day(30),
        decisions,
    )
}

#[test]
fn groups_manual_deposits_skips_transfers_and_confirms_an_estimate() -> Result<()> {
    let s = example();
    let old = ledger();
    let p = decide(&s, &old, choices())?;
    assert_eq!((p.added, p.updated, p.matched.len()), (0, 1, 6));
    let mut confirmed = old[1].clone();
    confirmed.estimated = false;
    confirmed.date = day(14);
    assert_eq!(p.rows, vec![old[2].clone(), confirmed, old[0].clone()]);
    let mut history = History::new();
    history.links = p.links;
    let replay = super::super::plan(&s, &p.rows, &Budget::default(), day(1), day(30), &history)?;
    assert_eq!(replay.rows, p.rows);
    assert_eq!((replay.added, replay.updated), (0, 0));
    assert!(
        prepare(
            &s,
            &p.rows[..2],
            &Budget::default(),
            day(1),
            day(30),
            &history
        )
        .is_err()
    );
    let mut changed = s;
    changed.entries[0].amount += 1;
    assert!(
        prepare(
            &changed,
            &p.rows,
            &Budget::default(),
            day(1),
            day(30),
            &history
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn rejects_unbalanced_reused_pending_and_cross_currency_evidence() {
    for index in 0..6 {
        let mut s = example();
        s.entries[index].amount += 1;
        assert!(decide(&s, &ledger(), choices()).is_err());
    }
    for broken in 0..6 {
        let mut s = example();
        match broken {
            0 => s.accounts[1].currency = "BRL".into(),
            1 => s.entries[3].pending = true,
            2 => s.entries[3].account = s.entries[2].account.clone(),
            3 => s.entries[3].date = day(25),
            4 => s.entries[0].date = day(26),
            _ => s.entries[2].id = "provisional:11".into(),
        }
        assert!(decide(&s, &ledger(), choices()).is_err());
    }
    for extra in [
        Decision::Post {
            entry: 5,
            description: None,
        },
        Decision::Match {
            entries: vec![0],
            row: 2,
        },
        Decision::Post {
            entry: 999,
            description: None,
        },
    ] {
        let mut actions = choices();
        actions.push(extra);
        assert!(decide(&example(), &ledger(), actions).is_err());
    }
}

#[test]
fn cannot_post_over_an_estimate_or_use_a_confirmed_row_twice() {
    let mut actions = choices();
    actions[2] = Decision::Post {
        entry: 4,
        description: Some("Different name".into()),
    };
    assert!(decide(&example(), &ledger(), actions).is_err());
    let mut actions = choices();
    actions[3] = Decision::Match {
        entries: vec![5],
        row: 0,
    };
    assert!(decide(&example(), &ledger(), actions).is_err());
}
