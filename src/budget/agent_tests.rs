use super::super::fixture;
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
    prepare(&fixture(s), old, &b, day(1), day(30), &history)?.decide(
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
    let replay = super::super::plan(
        &fixture(&s),
        &p.rows,
        &Budget::default(),
        day(1),
        day(30),
        &history,
    )?;
    assert_eq!(replay.rows, p.rows);
    assert_eq!((replay.added, replay.updated), (0, 0));
    let b = Budget::default();
    let missing = prepare(&fixture(&s), &p.rows[..2], &b, day(1), day(30), &history)?;
    assert_eq!(missing.plan.review[0].reason, Reason::SavedRowConflict);
    assert!(missing.conflicts[0].candidates.is_empty());
    assert!(missing.entries.is_empty());
    let mut changed = s;
    changed.entries[0].amount += 1;
    let conflict = prepare(&fixture(&changed), &p.rows, &b, day(1), day(30), &history)?;
    assert_eq!(conflict.plan.review[0].reason, Reason::SavedSourceConflict);
    assert!(conflict.entries.is_empty());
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

fn card_example() -> (Snapshot, Budget) {
    let mut s = example();
    s.entries.truncate(1);
    s.entries[0].amount = -500;
    s.accounts.push(Account {
        id: "card".into(),
        kind: Kind::Card,
        ..s.accounts[0].clone()
    });
    s.bills.push(crate::Bill {
        account: "card".into(),
        due: day(5),
        amount: 12000,
        closed: false,
        needs_review: false,
    });
    let mut b = Budget::default();
    b.card_labels.insert("card".into(), "Card payment".into());
    (s, b)
}

#[test]
fn a_label_cannot_settle_an_open_bill() -> Result<()> {
    let (mut s, mut b) = card_example();
    let history = History::new();
    for variant in 0..3 {
        let mut description = None;
        match variant {
            0 => description = Some("Card payment".into()),
            1 => {
                b.aliases
                    .insert(s.entries[0].description.clone(), "Card payment".into());
            }
            _ => s.entries[0].description = "Card payment".into(),
        }
        let work = prepare(&fixture(&s), &[], &b, day(1), day(30), &history)?;
        assert!(
            work.decide(
                &s,
                &b,
                &history,
                day(1),
                day(30),
                vec![Decision::Post {
                    entry: 0,
                    description
                }]
            )
            .is_err()
        );
    }
    let mut manual = row(1, -500, false);
    manual.description = "Card payment".into();
    let p = super::super::plan(&fixture(&s), &[manual], &b, day(1), day(30), &history)?;
    assert!(!p.review.is_empty());
    Ok(())
}

#[test]
fn renamed_rows_keep_their_saved_matches() -> Result<()> {
    let mut s = example();
    let mut p = decide(&s, &ledger(), choices())?;
    let mut history = History::new();
    history.links = p.links;
    p.rows[2].description = "Combined income".into();
    s.entries[0].description = "New bank description".into();
    let work = prepare(
        &fixture(&s),
        &p.rows,
        &Budget::default(),
        day(1),
        day(30),
        &history,
    )?;
    assert!(work.entries.is_empty() && work.plan.review.is_empty());
    assert_eq!(work.plan.rows, p.rows);
    assert_eq!(work.used.len(), 3);
    Ok(())
}

#[test]
fn only_a_verified_full_payment_can_remove_a_statement_from_the_forecast() -> Result<()> {
    let (mut s, b) = card_example();
    s.accounts[0].balance = 50000;
    let history = History::new();
    let preview = |s: &Snapshot, rows: &[Row], choice| {
        prepare(&fixture(s), rows, &b, day(1), day(30), &history)?.decide(
            s,
            &b,
            &history,
            day(1),
            day(30),
            vec![choice],
        )
    };
    let pay = |row| Decision::PayBill {
        entry: 0,
        bill: 0,
        row,
    };
    let post = Decision::Post {
        entry: 0,
        description: Some("Lunch".into()),
    };
    let open = preview(&s, &[], post)?;
    assert!(open.review.is_empty());
    assert_eq!(
        super::super::forecast(&s, &open.rows, &b, day(2), day(30))?[0].closing,
        38000
    );
    s.entries[0].amount = -12000;
    assert!(preview(&s, &[], pay(None)).is_err());
    let mut existing = row(5, -12000, true);
    existing.description = "Card payment".into();
    let estimate = [existing.clone()];
    assert!(preview(&s, &estimate, Decision::Confirm { entry: 0, row: 0 }).is_err());
    existing.estimated = false;
    let manual = [existing];
    assert!(
        preview(
            &s,
            &manual,
            Decision::Match {
                entries: vec![0],
                row: 0
            }
        )
        .is_err()
    );
    s.bills[0].closed = true;
    assert!(preview(&s, &manual, pay(None)).is_err());
    assert!(preview(&s, &[], pay(Some(0))).is_err());
    let unverified = super::super::plan(&fixture(&s), &manual, &b, day(1), day(30), &history)?;
    assert!(
        unverified
            .review
            .iter()
            .any(|r| r.reason == Reason::UnverifiedPayment)
    );
    for (rows, edits) in [
        (&[][..], (1, 0)),
        (&estimate[..], (0, 1)),
        (&manual[..], (0, 0)),
    ] {
        let payment = preview(&s, rows, pay((!rows.is_empty()).then_some(0)))?;
        assert!(payment.review.is_empty());
        assert_eq!((payment.added, payment.updated), edits);
        assert_eq!(payment.rows.len(), 1);
        assert!(!payment.rows[0].estimated);
        assert_eq!(
            super::super::forecast(&s, &payment.rows, &b, day(2), day(30))?[0].closing,
            50000
        );
        let mut saved = History::new();
        saved.links = payment.links;
        let replay = super::super::plan(&fixture(&s), &payment.rows, &b, day(1), day(30), &saved)?;
        assert!(replay.review.is_empty());
        assert_eq!((replay.added, replay.updated), (0, 0));
        assert_eq!(replay.rows, payment.rows);
        let mut changed = s.clone();
        changed.bills[0].due = day(6);
        let stale = prepare(
            &fixture(&changed),
            &payment.rows,
            &b,
            day(1),
            day(30),
            &saved,
        )?;
        assert_eq!(stale.plan.review[0].reason, Reason::SavedPaymentConflict);
    }
    for variant in 0..6 {
        let mut changed = s.clone();
        match variant {
            0 => changed.bills[0].needs_review = true,
            1 => changed.bills[0].amount += 1,
            2 => changed.accounts[2].currency = "BRL".into(),
            3 => changed.entries[0].id = "provisional:sample".into(),
            4 => changed.entries[0].date = day(29),
            _ => changed.entries[0].amount = 12000,
        }
        assert!(preview(&changed, &[], pay(None)).is_err());
    }
    Ok(())
}

#[test]
fn changed_or_ambiguous_evidence_is_never_reposted() -> Result<()> {
    let s = example();
    let p = decide(&s, &ledger(), choices())?;
    let mut saved = History::new();
    saved.links = p.links;
    let mut b = Budget::default();
    b.card_labels.insert("cc".into(), "Card".into());
    for variant in 0..9 {
        let mut changed = s.clone();
        let mut rows = p.rows.clone();
        match variant {
            0 => rows[2].description = "Card".into(),
            1 => rows[2].amount += 1,
            2 => rows[2].currency = "BRL".into(),
            3 => rows[2].estimated = true,
            4 => rows[2].date = day(4),
            5 => rows.push(rows[2].clone()),
            6 => changed.entries[1].pending = true,
            7 => changed.accounts[1].currency = "BRL".into(),
            _ => {
                changed.entries.remove(0);
            }
        }
        let work = prepare(&fixture(&changed), &rows, &b, day(1), day(30), &saved)?;
        assert!(work.entries.is_empty());
        assert!(!work.conflicts.is_empty());
        let plan = work.decide(&changed, &b, &saved, day(1), day(30), vec![])?;
        assert!(!plan.review.is_empty());
        assert_eq!(plan.rows, rows);
        assert!(plan.links.is_empty());
    }
    Ok(())
}

#[test]
fn payment_uses_the_statement_index_independently_of_the_row_position() -> Result<()> {
    let (mut s, b) = card_example();
    s.bills[0].closed = true;
    s.entries[0].amount = -12000;
    let history = History::new();
    let rows = [
        row(3, 500, false),
        Row {
            description: "Card payment".into(),
            ..row(1, -12000, false)
        },
    ];
    let choice = Decision::PayBill {
        entry: 0,
        bill: 0,
        row: Some(1),
    };
    let paid = prepare(&fixture(&s), &rows, &b, day(1), day(30), &history)?.decide(
        &s,
        &b,
        &history,
        day(1),
        day(30),
        vec![choice],
    )?;
    assert!(paid.review.is_empty());
    assert_eq!(paid.rows, rows);
    Ok(())
}

#[test]
fn same_label_with_different_amount_does_not_hide_a_unique_rename() -> Result<()> {
    let s = example();
    let mut p = decide(&s, &ledger(), choices())?;
    let mut history = History::new();
    history.links = p.links;
    p.rows.push(Row {
        amount: 911,
        ..p.rows[2].clone()
    });
    p.rows[2].description = "Cafe".into();
    let replay = prepare(
        &fixture(&s),
        &p.rows,
        &Budget::default(),
        day(1),
        day(30),
        &history,
    )?;
    assert!(replay.conflicts.is_empty());
    assert!(replay.used.contains(&2));
    Ok(())
}

#[test]
fn nearby_debit_in_another_month_blocks_a_possible_double_charge() -> Result<()> {
    let (mut s, b) = card_example();
    s.bills[0].closed = true;
    s.bills[0].due = day(30);
    s.entries[0].amount = -12000;
    s.entries[0].date = day(30).succ_opt().unwrap();
    let p = super::super::plan(&fixture(&s), &[], &b, day(1), day(30), &History::new())?;
    assert_eq!(p.review[0].reason, Reason::CrossMonthPayment);
    let config = r#"
        [card_labels]
        card="Card payment"
        [[reviewed]]
        date="2028-05-01"
        currency="EUR"
        amount=12000
        action.adjacent_debit.debit={account="checking",id="test-0"}
        action.adjacent_debit.card="card"
        action.adjacent_debit.due="2028-04-30"
    "#;
    let unrelated: Budget = toml::from_str(&format!(
        "{config}action.adjacent_debit.resolution='unrelated'"
    ))?;
    let p = super::super::plan(
        &fixture(&s),
        &[],
        &unrelated,
        day(1),
        day(30),
        &History::new(),
    )?;
    assert!(p.review.is_empty());
    assert_eq!(p.rows[0].amount, -12000);
    assert!(p.rows[0].estimated);
    let paid: Budget = toml::from_str(&format!(
        "{config}action.adjacent_debit.resolution.payment='April card debit'"
    ))?;
    let due = |s: &Snapshot, rows: &[Row]| {
        super::super::plan(&fixture(s), rows, &paid, day(1), day(30), &History::new())
    };
    let early = super::super::plan(
        &Evidence::new(&s, day(30)),
        &[],
        &paid,
        day(1),
        day(30),
        &History::new(),
    )?;
    assert!(!early.review.is_empty() && early.paid.is_empty());
    let resolved = due(&s, &[])?;
    assert!(resolved.review.is_empty() && resolved.rows.is_empty());
    assert!(!due(&s, &p.rows)?.review.is_empty());
    let may = s.entries[0].date;
    let booked =
        |rows: &[Row]| super::super::plan(&fixture(&s), rows, &paid, may, may, &History::new());
    assert!(!booked(&[])?.review.is_empty());
    let manual = Row {
        description: "April card debit".into(),
        date: may,
        ..row(1, -12000, false)
    };
    let posted = booked(&[manual])?;
    assert!(posted.review.is_empty());
    assert_eq!(posted.matched, s.entries);
    s.entries[0].amount -= 1;
    assert!(!due(&s, &[])?.review.is_empty());
    Ok(())
}

#[test]
fn an_existing_confirmed_payment_cannot_be_linked_ahead_of_today() {
    let rows = [row(10, -12000, false)];
    for choice in [
        Decision::Match {
            entries: vec![0],
            row: 0,
        },
        Decision::PayBill {
            entry: 0,
            bill: 0,
            row: Some(0),
        },
    ] {
        assert!(choice.check_date(&rows, day(5)).is_err());
        assert!(choice.check_date(&rows, day(10)).is_ok());
    }
}

#[test]
fn a_saved_booking_moved_into_the_window_is_still_claimed() -> Result<()> {
    let mut s = example();
    s.entries.truncate(1);
    let mut history = History::new();
    history.links = decide(
        &s,
        &[],
        vec![Decision::Post {
            entry: 0,
            description: None,
        }],
    )?
    .links;
    let start = day(30).succ_opt().unwrap();
    s.entries[0].date = start;
    let work = prepare(
        &fixture(&s),
        &[],
        &Budget::default(),
        start,
        start,
        &history,
    )?;
    assert!(work.entries.is_empty());
    assert_eq!(work.conflicts[0].reason, Reason::SavedSourceConflict);
    Ok(())
}

#[test]
fn transfers_across_months_require_an_unclaimed_booked_counterpart() -> Result<()> {
    let mut s = example();
    s.entries = s.entries[2..4].to_vec();
    let may = day(30).succ_opt().unwrap();
    s.entries[0].date = day(30);
    s.entries[1].date = may;
    let mut b = Budget {
        transfers: s.entries.iter().map(|e| e.description.clone()).collect(),
        ..Budget::default()
    };
    let mut history = History::new();
    let plan = |b: &Budget, history: &History, start, end, today| {
        super::super::plan(&Evidence::new(&s, today), &[], b, start, end, history)
    };
    assert!(plan(&b, &history, day(1), day(30), may)?.review.is_empty());
    assert!(plan(&b, &history, may, may, may)?.review.is_empty());
    assert_eq!(
        plan(&b, &history, day(1), day(30), day(30))?.review[0].reason,
        Reason::UnpairedTransfer
    );
    history.links.push(Link {
        entries: vec![s.entries[1].clone()],
        row: Some(Row {
            date: may,
            ..row(1, 980, false)
        }),
        currency: Some("EUR".into()),
        statement: None,
    });
    assert_eq!(
        plan(&b, &history, day(1), day(30), may)?.review[0].reason,
        Reason::UnpairedTransfer
    );
    history.links.clear();
    b.reviewed.push(toml::from_str(
        r#"
        date="2028-05-01"
        currency="EUR"
        amount=980
        action.transfer.debit={account="checking",id="independent"}
        action.transfer.credit={account="savings",id="test-3"}
    "#,
    )?);
    assert_eq!(
        plan(&b, &history, day(1), day(30), may)?.review[0].reason,
        Reason::UnpairedTransfer
    );
    Ok(())
}

#[test]
fn both_sides_of_an_adjacent_transfer_must_agree_and_save_once() -> Result<()> {
    let mut s = example();
    s.entries = s.entries[2..4].to_vec();
    let may = day(30).succ_opt().unwrap();
    let b = Budget::default();
    let history = History::new();
    for (out, incoming) in [(day(30), may), (may, day(30))] {
        s.entries[0].date = out;
        s.entries[1].date = incoming;
        let approve = |start, end| {
            prepare(&fixture(&s), &[], &b, start, end, &history)?.decide(
                &s,
                &b,
                &history,
                start,
                end,
                vec![Decision::AdjacentTransfer { entry: 0 }],
            )
        };
        let prior = approve(day(1), day(30))?;
        let mut current = approve(may, may)?;
        assert!(Plan::default().check_boundary(&prior, may).is_err());
        assert!(current.check_boundary(&Plan::default(), may).is_err());
        current.check_boundary(&prior, may)?;
        assert!(current.links.is_empty() && current.matched.is_empty());
        assert_eq!(prior.matched.len(), 2);
        assert_eq!(prior.links.len(), 1);
        let saved = History {
            links: prior.links,
            ..History::new()
        };
        for (start, end) in [(day(1), day(30)), (may, may)] {
            let work = prepare(&fixture(&s), &[], &b, start, end, &saved)?;
            assert!(work.entries.is_empty() && work.conflicts.is_empty());
        }
    }
    Ok(())
}

#[test]
fn an_adjacent_transfer_requires_mutually_unique_stable_evidence() -> Result<()> {
    let mut base = example();
    base.entries = base.entries[2..4].to_vec();
    let may = day(30).succ_opt().unwrap();
    base.entries[0].date = day(30);
    base.entries[1].date = may;
    for case in 0..10 {
        let mut s = base.clone();
        let mut b = Budget::default();
        let mut history = History::new();
        match case {
            0 | 1 => s.entries.push(Entry {
                id: "second".into(),
                ..s.entries[case].clone()
            }),
            2 => s.entries[1].pending = true,
            3 => s.entries[1].id = "provisional:sample".into(),
            4 => s.entries[0].id = "provisional:sample".into(),
            5 => s.accounts[1].currency = "BRL".into(),
            6 => s.entries[1].date = day(29),
            7 => b.exclude_accounts.push(s.entries[1].account.clone()),
            8 => {
                history.pending.insert(may, vec![]);
            }
            _ => {
                let e = &s.entries[1];
                history
                    .applied
                    .insert((e.account.clone(), e.id.clone()), e.clone());
            }
        }
        let work = prepare(&fixture(&s), &[], &b, day(1), day(30), &history)?;
        assert!(
            work.decide(
                &s,
                &b,
                &history,
                day(1),
                day(30),
                vec![Decision::AdjacentTransfer { entry: 0 }]
            )
            .is_err(),
            "case {case}"
        );
    }
    Ok(())
}

#[test]
fn transfer_counterparts_must_still_be_available() -> Result<()> {
    let mut s = example();
    s.entries = s.entries[2..4].to_vec();
    let b = Budget {
        transfers: s.entries.iter().map(|e| e.description.clone()).collect(),
        ..Budget::default()
    };
    let mut history = History::new();
    history.links = decide(
        &s,
        &[],
        vec![Decision::Transfer {
            debit: 0,
            credit: 1,
        }],
    )?
    .links;
    s.entries.push(Entry {
        id: "unclaimed".into(),
        ..s.entries[0].clone()
    });
    let p = super::super::plan(&fixture(&s), &[], &b, day(1), day(30), &history)?;
    assert_eq!(p.review.len(), 1);
    assert_eq!(p.review[0].reason, Reason::UnpairedTransfer);
    s.entries.push(Entry {
        id: "available".into(),
        ..s.entries[1].clone()
    });
    let p = super::super::plan(&fixture(&s), &[], &b, day(1), day(30), &history)?;
    assert!(p.review.is_empty() && p.rows.is_empty());
    Ok(())
}

#[test]
fn one_statement_cannot_be_both_financed_and_fully_paid() -> Result<()> {
    let (mut s, _) = card_example();
    s.bills[0].closed = true;
    s.bills[0].due = day(1);
    s.entries[0].amount = -12000;
    s.entries[0].date = day(1).pred_opt().unwrap();
    s.entries.push(Entry {
        id: "partial".into(),
        date: day(1),
        amount: -500,
        ..s.entries[0].clone()
    });
    let adjacent = r#"
        [[reviewed]]
        date="2028-03-31"
        currency="EUR"
        amount=12000
        action.adjacent_debit.debit={account="checking",id="test-0"}
        action.adjacent_debit.card="card"
        action.adjacent_debit.due="2028-04-01"
        action.adjacent_debit.resolution.payment="Full"
    "#;
    let financed = r#"
        [[reviewed]]
        date="2028-04-01"
        currency="EUR"
        amount=500
        action.financed_bill.debit={account="checking",id="partial"}
        action.financed_bill.card="card"
        action.financed_bill.due="2028-04-01"
        action.financed_bill.statement=12000
        action.financed_bill.payment_label="Partial"
    "#;
    for (a, b) in [(adjacent, financed), (financed, adjacent)] {
        let config: Budget = toml::from_str(&format!("[card_labels]\ncard='Card'\n{a}{b}"))?;
        let rows = [Row {
            description: "Partial".into(),
            ..row(1, -500, false)
        }];
        let work = prepare(
            &fixture(&s),
            &rows,
            &config,
            day(1),
            day(30),
            &History::new(),
        )?;
        assert!(!work.plan.review.is_empty());
        assert!(work.plan.paid.is_disjoint(&work.financed));
    }
    Ok(())
}

/// Two booked payments on one day, optionally repeating the amount.
fn repeated(amounts: [i64; 2]) -> Snapshot {
    let mut s = example();
    s.entries.truncate(2);
    for (e, amount) in s.entries.iter_mut().zip(amounts) {
        e.date = day(8);
        e.amount = amount;
        e.description = "Bakery".into();
    }
    s
}

fn post_both() -> Vec<Decision> {
    [0, 1]
        .map(|entry| Decision::Post {
            entry,
            description: None,
        })
        .into()
}

#[test]
fn separate_payments_to_one_merchant_on_one_day_are_all_posted() -> Result<()> {
    for (amounts, names) in [
        ([-250, -410], ["Bakery", "Bakery"]),
        ([-250, -250], ["Bakery", "Bakery (2)"]),
    ] {
        let s = repeated(amounts);
        let p = decide(&s, &[], post_both())?;
        assert_eq!(p.added, 2);
        let mut posted: Vec<_> = p
            .links
            .iter()
            .map(|l| l.row.as_ref().unwrap())
            .map(|r| (r.amount, r.description.as_str()))
            .collect();
        posted.sort_by_key(|(_, name)| name.len());
        assert_eq!(posted, [(amounts[0], names[0]), (amounts[1], names[1])]);
        // each saved link must find its own row on the next run
        let mut history = History::new();
        history.links = p.links;
        let b = Budget::default();
        let replay = prepare(&fixture(&s), &p.rows, &b, day(1), day(30), &history)?;
        assert!(replay.conflicts.is_empty() && replay.entries.is_empty());
    }
    Ok(())
}

#[test]
fn repeated_payments_still_defer_to_sheet_rows_and_provisional_entries() {
    let s = repeated([-250, -250]);
    let mut old = row(8, -250, false);
    assert!(decide(&s, std::slice::from_ref(&old), post_both()).is_err());
    old.estimated = true;
    assert!(decide(&s, &[old], post_both()).is_err());
    let mut provisional = s;
    provisional.entries[1].id = "provisional:sample".into();
    assert!(decide(&provisional, &[], post_both()).is_err());
}
