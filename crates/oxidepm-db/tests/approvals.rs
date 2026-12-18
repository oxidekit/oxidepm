//! Approval transitions on the SQLite repository.

use oxidepm_core::approval::{Approval, ApprovalState};
use oxidepm_core::Error;
use oxidepm_db::Database;
use oxidepm_time::{SignedDuration, Timestamp};

use ApprovalState::{Approved, Cancelled, Consumed, Denied, Expired, Pending};

fn pending(index: u32) -> Approval {
    let now = Timestamp::from_unix(1_800_000_000, 0).unwrap();
    Approval {
        id: format!("apr_{index:032x}"),
        requester: "ai:publisher".into(),
        requester_via: "agent".into(),
        kind: "repo.publish".into(),
        subject: "release-notes".into(),
        subject_sha256: Some("a".repeat(64)),
        purpose: "Publish the release notes".into(),
        state: Pending,
        created_at: now,
        expires_at: now + SignedDuration::from_mins(10),
        decider: None,
        decided_at: None,
        decision_note: None,
        consumed_at: None,
        handler: None,
        payload: None,
    }
}

fn next_state(row: &Approval, state: ApprovalState) -> Approval {
    let mut next = row.clone();
    next.state = state;
    if matches!(state, Approved | Denied) {
        next.decider = Some("human:operator".into());
        next.decided_at = Some(row.created_at + SignedDuration::from_secs(1));
        next.decision_note = Some("Checked the release notes".into());
    }
    if state == Consumed {
        next.consumed_at = Some(row.created_at + SignedDuration::from_secs(2));
    }
    next
}

#[tokio::test]
async fn approval_repository_refuses_invalid_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::new(&dir.path().join("state.db")).await.unwrap();
    let repo = db.approvals();
    let row = pending(1);
    repo.create(&row, "publisher").await.unwrap();

    let mut missing_decider = next_state(&row, Approved);
    missing_decider.decider = None;
    for invalid in [row.clone(), next_state(&row, Consumed), missing_decider] {
        assert!(
            matches!(
                repo.transition(&invalid, Pending, || true).await,
                Err(Error::ApprovalConflict(_))
            ),
            "pending to {:?}",
            invalid.state
        );
        assert_eq!(repo.get(&row.id).await.unwrap(), Some(row.clone()));
    }

    let approved = next_state(&row, Approved);
    repo.transition(&approved, Pending, || true).await.unwrap();
    let mut missing_claim_time = next_state(&approved, Consumed);
    missing_claim_time.consumed_at = None;
    for invalid in [
        approved.clone(),
        next_state(&approved, Cancelled),
        missing_claim_time,
    ] {
        assert!(
            matches!(
                repo.transition(&invalid, Approved, || true).await,
                Err(Error::ApprovalConflict(_))
            ),
            "approved to {:?}",
            invalid.state
        );
        assert_eq!(repo.get(&row.id).await.unwrap(), Some(approved.clone()));
    }

    let mut consumed = next_state(&approved, Consumed);
    consumed.decider = None;
    consumed.decided_at = None;
    consumed.decision_note = None;
    repo.transition(&consumed, Approved, || true).await.unwrap();
    let persisted = next_state(&approved, Consumed);
    assert_eq!(repo.get(&row.id).await.unwrap(), Some(persisted.clone()));
    for state in [Pending, Approved, Denied, Expired, Cancelled, Consumed] {
        let invalid = next_state(&persisted, state);
        assert!(
            matches!(
                repo.transition(&invalid, Consumed, || true).await,
                Err(Error::ApprovalConflict(_))
            ),
            "consumed to {state:?}"
        );
        assert_eq!(repo.get(&row.id).await.unwrap(), Some(persisted.clone()));
    }
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_approval_transitions_commit_at_most_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::new(&dir.path().join("state.db")).await.unwrap();
    let repo = db.approvals();
    let mut seed = 0x804b_3c71_u32;
    for round in 0..64 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let row = pending(round);
        repo.create(&row, "publisher").await.unwrap();
        let approved = next_state(&row, Approved);
        let (initial, mut attempts) = if round % 2 == 0 {
            (
                &row,
                [
                    (&row, Approved),
                    (&row, Denied),
                    (&row, Cancelled),
                    (&row, Expired),
                ],
            )
        } else {
            repo.transition(&approved, Pending, || true).await.unwrap();
            (
                &approved,
                [
                    (&approved, Consumed),
                    (&approved, Consumed),
                    (&row, Cancelled),
                    (&approved, Expired),
                ],
            )
        };
        let start = (seed >> 24) as usize % attempts.len();
        attempts.rotate_left(start);

        // A rejected deadline guard must roll back the write before any retry can commit.
        let expiry = next_state(initial, Expired);
        assert!(matches!(
            repo.transition(&expiry, initial.state, || false).await,
            Err(Error::ApprovalExpired)
        ));
        assert_eq!(repo.get(&row.id).await.unwrap().as_ref(), Some(initial));

        let run = |index: usize| {
            let (initial, target) = attempts[index];
            let next = next_state(initial, target);
            let repo = &repo;
            async move {
                let result = repo.transition(&next, initial.state, || true).await;
                (next, result)
            }
        };
        let (first, second, third, fourth) = tokio::join!(run(0), run(1), run(2), run(3));
        let mut winner = None;
        for (next, result) in [first, second, third, fourth] {
            match result {
                Ok(()) => assert!(winner.replace(next).is_none(), "round {round}"),
                Err(Error::ApprovalConflict(_)) => {}
                Err(error) => panic!("round {round}: {error}"),
            }
        }
        let winner = winner.expect("a transition committed");
        assert_eq!(repo.get(&row.id).await.unwrap().as_ref(), Some(&winner));
        assert!(matches!(
            repo.transition(&winner, initial.state, || true).await,
            Err(Error::ApprovalConflict(_))
        ));
    }
    db.close().await;
}

fn handled(index: u32, handler: &str) -> Approval {
    let mut row = pending(index);
    row.handler = Some(handler.into());
    row.payload = Some(format!("{{\"n\":{index}}}"));
    row
}

#[tokio::test]
async fn handler_and_payload_are_stored_and_listed_for_the_handler_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::new(&dir.path().join("state.db")).await.unwrap();
    let repo = db.approvals();
    let plain = pending(1);
    let mine = handled(2, "mover");
    let other = handled(3, "other");
    for row in [&plain, &mine, &other] {
        repo.create(row, "publisher").await.unwrap();
    }
    assert_eq!(repo.get(&mine.id).await.unwrap(), Some(mine.clone()));
    assert_eq!(repo.get(&plain.id).await.unwrap(), Some(plain.clone()));
    let listed = repo.list_handled("mover", None, 0).await.unwrap();
    assert_eq!(listed, vec![mine.clone()]);
    assert!(repo
        .list_handled("mover", Some(Approved), 0)
        .await
        .unwrap()
        .is_empty());
    assert!(repo
        .list_handled("nobody", None, 0)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(repo.list(None, None, 0).await.unwrap().len(), 3);
    db.close().await;
}

#[tokio::test]
async fn handler_pending_cap_is_enforced_in_the_repository() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::new(&dir.path().join("state.db")).await.unwrap();
    let repo = db.approvals();
    for index in 0..16 {
        repo.create(&handled(index, "mover"), &format!("actor{index}"))
            .await
            .unwrap();
    }
    match repo.create(&handled(99, "mover"), "someone").await {
        Err(Error::RateLimited(text)) => {
            assert_eq!(text, "the handler has too many pending approvals")
        }
        other => panic!("{other:?}"),
    }
    repo.create(&handled(100, "other"), "someone")
        .await
        .unwrap();
    repo.create(&pending(101), "someone").await.unwrap();
    // A row that is no longer pending frees a place.
    let first = handled(0, "mover");
    let mut cancelled = first.clone();
    cancelled.state = Cancelled;
    repo.transition(&cancelled, Pending, || true).await.unwrap();
    repo.create(&handled(102, "mover"), "someone")
        .await
        .unwrap();
    db.close().await;
}
