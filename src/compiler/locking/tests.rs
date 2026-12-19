//! Admission, protection and recovery of physical unit locks.

use super::*;

const FIRST: UnitIndex = UnitIndex(0);
const SECOND: UnitIndex = UnitIndex(1);
const OTHER: UnitIndex = UnitIndex(2);

fn aliases(path: PathBuf) -> UnitKeys {
    UnitKeys::from_paths([path.clone(), path.clone(), path.with_extension("other")].into_iter())
}

fn admit(locks: &mut UnitLocks, unit: UnitIndex, id: JobId) -> Option<WriteReservation> {
    let Admission::Ready(reservation) = locks.admit(unit, id, UnitAccess::Write).unwrap() else {
        panic!("expected a ready writer");
    };
    locks.replacing(unit);
    reservation
}

#[test]
fn descriptor_budget_lends_vacant_slots_until_admission() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let count = 2 * DESCRIPTORS_PER_WORKER + 1;
    let keys = UnitKeys::from_paths((0..count).map(|i| dir.path().join(i.to_string())));
    let mut locks = UnitLocks::default();
    let budget = GuardBudget::Reserved {
        slots: DESCRIPTORS_PER_WORKER,
    };
    assert!(locks.inspect(keys, budget).unwrap().is_none());
    assert_eq!(locks.worker_limit(0), 1);
    for key in 0..count {
        locks.release(LockKey(key));
    }
    assert_eq!(locks.worker_limit(0), 3);
    for key in 0..count {
        let unit = UnitIndex(key as u64);
        let id = JobId(key as u32);
        admit(&mut locks, unit, id).unwrap();
        locks
            .settle(unit, id, &mut Ok(None), &mut BTreeSet::new())
            .unwrap();
        let vacant = count - key - 1;
        assert_eq!(locks.vacant_keys, vacant);
        assert_eq!(
            locks.worker_limit(0),
            1 + vacant.saturating_sub(1) / DESCRIPTORS_PER_WORKER
        );
    }
}

#[test]
fn leases_use_the_same_descriptor_budget_as_workers() {
    let mut locks = UnitLocks {
        worker_slots: Some(2 * DESCRIPTORS_PER_WORKER),
        ..Default::default()
    };
    assert_eq!(locks.worker_limit(0), 2);
    assert_eq!(locks.worker_limit(1), 1);
    locks.vacant_keys = 3;
    assert_eq!(locks.worker_limit(2), 2);
    locks.vacant_keys = 0;
    locks.worker_slots = Some(DESCRIPTORS_PER_WORKER);
    // The implicit worker can still execute without a lease.
    assert_eq!(locks.worker_limit(1), 0);
    assert_eq!(locks.worker_limit(0), 1);
}

#[test]
fn descriptor_budget_preserves_running_workers_as_keys_acquire_guards() {
    let mut locks = UnitLocks {
        worker_slots: Some(DESCRIPTORS_PER_WORKER),
        vacant_keys: DESCRIPTORS_PER_WORKER + 1,
        ..Default::default()
    };
    assert_eq!(locks.worker_limit(0), 2);
    locks.vacant_keys -= 1;
    assert_eq!(locks.worker_limit(0), 1);

    // A partial worker reserve can combine with vacant key slots.
    // Reclaim every key at the one-worker threshold and its neighbors.
    for slots in DESCRIPTORS_PER_WORKER..2 * DESCRIPTORS_PER_WORKER {
        let mut running = 0;
        locks.worker_slots = Some(slots);
        locks.vacant_keys = 64;
        while locks.vacant_keys != 0 {
            if running < locks.worker_limit(0) {
                locks.vacant_keys -= 1;
                running += 1;
            } else {
                running -= 1;
            }
            assert!(running * DESCRIPTORS_PER_WORKER <= slots + locks.vacant_keys);
            assert!(running * 8 <= slots + locks.vacant_keys + 16);
        }
        assert_eq!(running, 1);
    }
}

#[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
#[test]
fn busy_siblings_each_require_setup() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let path = dir.path().join("lock");
    let UnitProbe::Acquired { guard } = probe_unit(&path, UnitAccess::Write).unwrap() else {
        panic!("expected a writer");
    };
    let mut locks = UnitLocks::default();
    // Two keys, one busy and one available. Charge both, but lend the
    // busy slot until it is acquired.
    let budget = GuardBudget::ByProbe {
        slots: DESCRIPTORS_PER_WORKER + 2,
    };
    assert!(locks.inspect(aliases(path), budget).unwrap().is_none());
    assert_eq!(locks.worker_slots, Some(DESCRIPTORS_PER_WORKER));
    // A skipped input needs a usable observation even when no
    // command in its group is scheduled to write.
    let stable = [false; 2];
    assert!(!locks.can_keep_skipped_input(FIRST, &stable));
    assert!(!locks.can_keep_skipped_input(SECOND, &stable));
    assert!(locks.can_keep_skipped_input(OTHER, &stable));

    locks.add_input(SECOND, FIRST);
    locks.add_input(OTHER, FIRST);
    assert!(locks.is_deferred(OTHER));
    assert!(!locks.needs_setup(OTHER));

    assert_eq!(locks.vacant_keys, 1);
    assert!(matches!(
        locks.borrow_reader(FIRST).unwrap(),
        SharedProbe::External
    ));
    assert_eq!(locks.vacant_keys, 1);
    drop(guard);
    let SharedProbe::Ready(reader @ Reader::Busy) = locks.borrow_reader(FIRST).unwrap() else {
        panic!("expected a temporary reader on the busy key");
    };
    assert_eq!(locks.vacant_keys, 0);
    locks.return_reader(FIRST, reader);
    assert_eq!(locks.vacant_keys, 1);
    let id = JobId(0);
    admit(&mut locks, FIRST, id).unwrap();
    assert_eq!(locks.vacant_keys, 0);
    assert!(locks.needs_setup(FIRST));
    let mut failure = Err(anyhow::anyhow!("failed to prepare directories"));
    locks
        .settle(FIRST, id, &mut failure, &mut BTreeSet::new())
        .unwrap();

    assert!(!locks.is_busy(SECOND));
    admit(&mut locks, SECOND, JobId(1)).unwrap();
    assert!(locks.needs_setup(SECOND));
}

#[test]
fn descriptor_budget_charges_only_supported_keys() {
    let mut budget = GuardBudget::ByProbe {
        slots: DESCRIPTORS_PER_WORKER + 1,
    };
    for _ in 0..1024 {
        assert!(budget.account(&UnitProbe::Skipped));
    }
    let busy = UnitProbe::Busy {
        blocker: UnitAccess::Write,
    };
    assert!(budget.account(&busy));
    assert_eq!(budget.slots(), Some(DESCRIPTORS_PER_WORKER));
    assert!(!budget.account(&busy));
}

#[test]
fn descriptor_budget_keeps_the_last_worker_slot() {
    let dir = tempfile::tempdir().unwrap();
    let keys = || aliases(dir.path().join("lock"));
    let mut locks = UnitLocks::default();
    let short = GuardBudget::Reserved {
        slots: DESCRIPTORS_PER_WORKER - 1,
    };
    assert!(matches!(
        locks.inspect(keys(), short).unwrap(),
        Some(RetryReason::DescriptorPressure)
    ));
    assert!(!dir.path().join("lock").exists());

    let exact = GuardBudget::Reserved {
        slots: DESCRIPTORS_PER_WORKER,
    };
    assert!(locks.inspect(keys(), exact).unwrap().is_none());
    assert_eq!(locks.worker_limit(0), 1);
}

#[cfg(target_os = "linux")]
#[test]
#[expect(clippy::disallowed_methods, reason = "isolated test process")]
fn descriptor_exhaustion_during_inspection() {
    const CHILD: &str = "__CARGO_TEST_LOCK_LIMIT_DIR";
    let Some(root) = std::env::var_os(CHILD) else {
        // Changing the limit in this process would affect parallel tests.
        let dir = tempfile::tempdir().unwrap();
        if !crate::util::flock::test_support::locking_supported(dir.path()) {
            return;
        }
        let output = std::process::Command::new("sh")
            .args(["-c", r#"ulimit -Sn 64 && exec "$@""#, "sh"])
            .arg(std::env::current_exe().unwrap())
            .arg("descriptor_exhaustion_during_inspection")
            .env(CHILD, dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(dir.path().join("0").is_file());
        return;
    };

    let root = PathBuf::from(root);
    let keys = UnitKeys::from_paths((0..80).map(|i| root.join(i.to_string())));
    let mut locks = UnitLocks::default();
    // Bypass the estimate to hit EMFILE while opening the lock files.
    assert!(matches!(
        locks.inspect(keys, GuardBudget::Unlimited).unwrap(),
        Some(RetryReason::DescriptorPressure)
    ));
    assert!(!locks.groups.is_empty());
    drop(locks);
    assert!(matches!(
        probe_unit(&root.join("0"), UnitAccess::Write).unwrap(),
        UnitProbe::Acquired { .. }
    ));
}

#[test]
fn failed_writer_releases_only_before_exposure() {
    for exposed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        if !crate::util::flock::test_support::locking_supported(dir.path()) {
            return;
        }
        let mut locks = UnitLocks::default();
        let path = dir.path().join("lock");
        assert!(
            locks
                .inspect(aliases(path.clone()), GuardBudget::Unlimited)
                .unwrap()
                .is_none()
        );
        locks.release(LockKey(0));
        let id = JobId(0);
        admit(&mut locks, FIRST, id).unwrap();
        if exposed {
            locks.expose(FIRST);
        }
        let mut failure = Err(anyhow::anyhow!("failed during compilation"));
        locks
            .settle(FIRST, id, &mut failure, &mut BTreeSet::new())
            .unwrap();
        assert_eq!(locks.holds_writer(), exposed);
        assert_eq!(locks.vacant_keys, usize::from(!exposed));
        #[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
        assert_eq!(
            matches!(
                probe_unit(&path, UnitAccess::Write).unwrap(),
                UnitProbe::Busy { .. }
            ),
            exposed
        );
    }
}

#[test]
fn dropping_guards_returns_each_descriptor_once() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let mut locks = UnitLocks::default();
    let keys = aliases(dir.path().join("lock"));
    assert!(
        locks
            .inspect(keys, GuardBudget::Unlimited)
            .unwrap()
            .is_none()
    );
    locks.release(LockKey(0));
    let id = JobId(0);
    admit(&mut locks, FIRST, id).unwrap();
    locks
        .settle(FIRST, id, &mut Ok(None), &mut BTreeSet::new())
        .unwrap();
    assert!(locks.holds_writer());
    assert_eq!(locks.vacant_keys, 0);
    locks.drop_guard(LockKey(0));
    assert!(!locks.holds_writer());
    assert_eq!(locks.vacant_keys, 1);
    locks.drop_guard(LockKey(1));
    assert_eq!(locks.vacant_keys, 2);
    locks.drop_guard(LockKey(0));
    assert_eq!(locks.vacant_keys, 2);
}

#[test]
fn even_unsupported_keys_have_a_last_use() {
    let mut locks = UnitLocks {
        keys: Some(UnitKeys::from_paths(std::iter::once("input".into()))),
        groups: vec![Group {
            protection: Protection::Unsupported,
            owner: None,
            exposed: true,
            remaining: 1,
        }],
        ..UnitLocks::default()
    };
    assert!(locks.is_readable(FIRST));
    locks.release_finished(LockKey(0));
    locks.share_completed(FIRST).unwrap();
    assert_eq!(locks.vacant_keys, 0);
    assert!(locks.is_released(FIRST));
    assert!(!locks.is_readable(FIRST));
    assert!(locks.admit(FIRST, JobId(0), UnitAccess::Write).is_err());
}

#[test]
fn failed_conversion_leaves_no_claim_of_protection() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let path = dir.path().join("lock");
    let keys = UnitKeys::from_paths(std::iter::once(path.clone()));
    let mut locks = UnitLocks::default();
    assert!(
        locks
            .inspect(keys, GuardBudget::Unlimited)
            .unwrap()
            .is_none()
    );
    locks.release(LockKey(0));
    let id = JobId(0);
    admit(&mut locks, FIRST, id).unwrap();
    locks
        .settle(FIRST, id, &mut Ok(None), &mut BTreeSet::new())
        .unwrap();
    let err = locks
        .share_completed_with(FIRST, |_| Err(std::io::ErrorKind::WouldBlock.into()))
        .unwrap_err();
    assert!(
        err.to_string().contains(&path.display().to_string()),
        "{err:#}"
    );
    assert!(!locks.holds_writer());
    assert!(!locks.is_readable(FIRST));
    assert_eq!(locks.vacant_keys, 1);
    assert!(matches!(
        probe_unit(&path, UnitAccess::Write).unwrap(),
        UnitProbe::Acquired { .. }
    ));
}

#[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
#[test]
fn last_successful_member_settles_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let path = dir.path().join("lock");
    for count in [1, 2] {
        let keys = UnitKeys::from_paths(std::iter::repeat_n(path.clone(), count));
        let mut locks = UnitLocks::default();
        assert!(
            locks
                .inspect(keys, GuardBudget::Unlimited)
                .unwrap()
                .is_none()
        );
        locks.release(LockKey(0));
        let mut manifest = BTreeSet::new();
        for index in 0..count {
            let unit = UnitIndex(index as u64);
            let id = JobId(index as u32);
            admit(&mut locks, unit, id).unwrap();
            locks
                .settle(unit, id, &mut Ok(None), &mut manifest)
                .unwrap();
            locks.share_completed(unit).unwrap();
            let SharedProbe::Ready(loan @ Reader::Retained) = locks.borrow_reader(unit).unwrap()
            else {
                panic!("expected to borrow retained access")
            };
            locks.return_reader(unit, loan);
            let reader = probe_unit(&path, UnitAccess::Read).unwrap();
            let held = matches!(
                reader,
                UnitProbe::Busy {
                    blocker: UnitAccess::Write
                }
            );
            if index + 1 < count {
                assert!(held);
            }
            assert_eq!(locks.retained_writers, usize::from(held));
            assert!(matches!(
                probe_unit(&path, UnitAccess::Write).unwrap(),
                UnitProbe::Busy { .. }
            ));
        }
    }
}

#[test]
fn mixed_doc_key_has_one_owner() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let mut locks = UnitLocks::default();
    let path = dir.path().join("doc");
    let keys = aliases(path);
    assert_eq!(keys.len(), 2);
    assert!(
        locks
            .inspect(keys, GuardBudget::Unlimited)
            .unwrap()
            .is_none()
    );
    // A protected skipped input needs another attempt only if its guard
    // would be dropped to admit a writer on that key.
    let provisional = [true, false];
    assert!(!locks.can_keep_skipped_input(SECOND, &provisional));
    assert!(locks.can_keep_skipped_input(OTHER, &provisional));
    assert!(locks.admit(FIRST, JobId(0), UnitAccess::Write).is_err());
    locks.release(LockKey(0));
    assert!(!locks.is_readable(SECOND));
    assert_eq!(locks.vacant_keys, 1);
    let SharedProbe::Ready(reader) = locks.borrow_reader(FIRST).unwrap() else {
        panic!("expected a temporary reader");
    };
    assert_eq!(locks.vacant_keys, 0);
    locks.return_reader(FIRST, reader);
    assert_eq!(locks.vacant_keys, 1);
    let expected = locks.identity(FIRST).unwrap();
    let first = admit(&mut locks, FIRST, JobId(1)).unwrap();
    first.check(expected).unwrap();
    assert!(locks.is_readable(FIRST));
    assert!(!locks.is_readable(SECOND));
    assert_eq!(
        locks.input_access(OTHER, FIRST),
        InputAccess::Local(JobId(1))
    );
    assert!(matches!(
        locks.admit(SECOND, JobId(2), UnitAccess::Write).unwrap(),
        Admission::Local(JobId(1))
    ));
    let mut manifest = BTreeSet::new();
    locks
        .settle(FIRST, JobId(1), &mut Ok(None), &mut manifest)
        .unwrap();
    locks.share_completed(FIRST).unwrap();
    assert!(locks.holds_writer());
    admit(&mut locks, SECOND, JobId(2)).unwrap();
    assert_eq!(locks.retained_writers, 1);
    assert_eq!(locks.vacant_keys, 0);
    assert!(!locks.is_readable(FIRST));
    assert_eq!(locks.input_access(SECOND, FIRST), InputAccess::Ready);
    assert_eq!(
        locks.input_access(OTHER, FIRST),
        InputAccess::Local(JobId(2))
    );
    let mut failure = Err(anyhow::anyhow!("spawn failed"));
    locks
        .settle(SECOND, JobId(2), &mut failure, &mut manifest)
        .unwrap();
    assert!(locks.holds_writer());
}

#[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
#[test]
fn reader_restores_the_previous_protection() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let path = dir.path().join("lock");
    let UnitProbe::Acquired { guard } = probe_unit(&path, UnitAccess::Write).unwrap() else {
        panic!("expected a writer");
    };
    let mut locks = UnitLocks::default();
    assert!(
        locks
            .inspect(aliases(path.clone()), GuardBudget::Unlimited)
            .unwrap()
            .is_none()
    );
    drop(guard);
    locks.release(LockKey(1));

    for unit in [FIRST, OTHER] {
        let SharedProbe::Ready(reader) = locks.borrow_reader(unit).unwrap() else {
            panic!("expected a temporary reader");
        };
        assert!(locks.holds_guard(unit));
        locks.return_reader(unit, reader);
        let keys = locks.keys().unwrap();
        assert!(matches!(
            probe_unit(keys.path(keys.key(unit)), UnitAccess::Write).unwrap(),
            UnitProbe::Acquired { .. }
        ));
    }
    assert!(locks.is_busy(FIRST));
    assert!(!locks.is_busy(OTHER));

    // The unfinished sibling keeps the completed writer exclusive.
    let id = JobId(0);
    admit(&mut locks, FIRST, id).unwrap();
    locks
        .settle(FIRST, id, &mut Ok(None), &mut BTreeSet::new())
        .unwrap();
    let SharedProbe::Ready(reader) = locks.borrow_reader(SECOND).unwrap() else {
        panic!("expected a retained writer");
    };
    locks.return_reader(SECOND, reader);
    assert!(locks.holds_writer());
    assert!(matches!(
        probe_unit(&path, UnitAccess::Read).unwrap(),
        UnitProbe::Busy { .. }
    ));
}

#[test]
fn reservation_matches_attempt_unit_and_key() {
    let dir = tempfile::tempdir().unwrap();
    if !crate::util::flock::test_support::locking_supported(dir.path()) {
        return;
    }
    let mut locks = UnitLocks::default();
    assert!(
        locks
            .inspect(aliases(dir.path().join("doc")), GuardBudget::Unlimited)
            .unwrap()
            .is_none()
    );
    locks.release(LockKey(0));
    for id in 0..3 {
        let mut expected = locks.identity(FIRST).unwrap();
        match id {
            0 => expected.attempt = Arc::default(),
            1 => expected.unit = SECOND,
            _ => expected.key.0 += 1,
        }
        let reservation = admit(&mut locks, FIRST, JobId(id)).unwrap();
        let error = reservation.check(expected).unwrap_err();
        let mut manifest = BTreeSet::new();
        locks
            .settle(FIRST, JobId(id), &mut Err(error), &mut manifest)
            .unwrap();
        assert!(!locks.holds_writer());
        assert!(
            locks
                .settle(FIRST, JobId(id), &mut Ok(None), &mut manifest)
                .is_err()
        );
    }
}

#[test]
fn retry_preserves_unresolved_input() {
    for order in [[FIRST, SECOND], [SECOND, FIRST]] {
        let mut inputs = Inputs::default();
        inputs.consumers.insert(FIRST, vec![SECOND]);
        inputs.provisional.extend([FIRST, SECOND, OTHER]);
        assert_eq!(
            inputs.unresolved().into_iter().collect::<Vec<_>>(),
            [SECOND]
        );
        inputs.committed.insert(order[0]);
        assert!(inputs.unresolved().contains(&SECOND));
        inputs.committed.insert(order[1]);
        assert!(inputs.unresolved().is_empty());
    }
}

#[test]
fn reused_sibling_registers_only_the_final_reference() {
    let mut locks = UnitLocks::default();
    locks.share_outputs(&[FIRST, SECOND], None, None);
    let mut manifest = BTreeSet::new();
    for (unit, id) in [(FIRST, JobId(0)), (SECOND, JobId(1))] {
        let admission = locks.admit(unit, id, UnitAccess::Read).unwrap();
        assert!(matches!(admission, Admission::Ready(None)));
        assert_eq!(locks.needs_reference(unit), unit == SECOND);
        if unit == SECOND {
            locks.reused(unit, "a".repeat(64), &mut manifest);
            assert!(!locks.needs_reference(unit));
        }
        assert!(manifest.is_empty());
        locks
            .settle(unit, id, &mut Ok(None), &mut manifest)
            .unwrap();
    }
    assert_eq!(manifest, BTreeSet::from(["a".repeat(64)]));
}

#[test]
fn shared_output_hash_follows_last_writer() {
    let h1 = "1".repeat(64);
    let h2 = "2".repeat(64);
    for second in [Some(h2.clone()), None] {
        for independent in [true, false] {
            let mut locks = UnitLocks::default();
            locks.share_outputs(&[FIRST, SECOND], None, None);
            let mut manifest = BTreeSet::new();
            assert!(admit(&mut locks, FIRST, JobId(0)).is_none());
            locks
                .settle(FIRST, JobId(0), &mut Ok(Some(h1.clone())), &mut manifest)
                .unwrap();
            assert!(manifest.is_empty());
            if independent {
                locks
                    .settle(OTHER, JobId(1), &mut Ok(Some(h1.clone())), &mut manifest)
                    .unwrap();
            }
            assert!(admit(&mut locks, SECOND, JobId(2)).is_none());
            assert!(
                locks
                    .settle(FIRST, JobId(0), &mut Ok(Some(h1.clone())), &mut manifest)
                    .is_err()
            );
            locks
                .settle(SECOND, JobId(2), &mut Ok(second.clone()), &mut manifest)
                .unwrap();
            assert_eq!(manifest.contains(&h1), independent);
            assert_eq!(manifest.contains(&h2), second.is_some());
        }
    }
}
