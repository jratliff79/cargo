use super::super::tests::candidate;
use super::*;

#[test]
fn truncated_intent_must_not_suppress_new_work() -> CargoResult<()> {
    check_recovered_intent(true)
}
#[test]
fn intact_intent_control() -> CargoResult<()> {
    check_recovered_intent(false)
}
fn check_recovered_intent(truncate: bool) -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let store = Arc::new(Store::open(&tmp.path().join("home"))?);
    let path = tmp.path().join("remote");
    let mut remote = Directory::new(&path);
    let id = remote.repository()?.unwrap();
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
    let item = candidate(&store, b"contents");
    store.update_index(key, item.clone())?;
    let file = Outbox::open(&store, &path, id)?
        .record(&Intent::new(key, &item)?)?
        .unwrap();
    if truncate {
        fs::write(&file, b"")?;
    }
    let b = Persistence::spawn(
        store.clone(),
        path.clone(),
        Box::new(Directory::new(&path)),
        PREFETCH,
    )?;
    let start = Instant::now();
    while b.outbox.get().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    b.schedule(key, &item)?;
    b.finish(Duration::from_secs(10))?;
    assert!(
        remote.read(key)?.is_some(),
        "invalid intent suppressed a fresh upload"
    );
    Ok(())
}

#[test]
fn obsolete_ack_must_not_discard_a_requeued_upload() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let store = Arc::new(Store::open(&tmp.path().join("home"))?);
    let path = tmp.path().join("remote");
    let mut remote = Directory::new(&path);
    let id = remote.repository()?.unwrap();
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
    let item = candidate(&store, b"contents");
    let intent = Intent::new(key, &item)?;
    store.update_index(key, item.clone())?;
    // A previous command was interrupted before delivery.
    Outbox::open(&store, &path, id)?.record(&intent)?;
    // Evict the old candidate using the real bounded index.
    for i in 0..MAX_CANDIDATES {
        let other = candidate(&store, &i.to_le_bytes());
        store.update_index(key, other)?;
    }
    assert!(!store.current_index(key)?.candidates.contains(&item));
    let a = Outbox::open(&store, &path, id)?;
    let b = Persistence::spawn(
        store.clone(),
        path.clone(),
        Box::new(Directory::new(&path)),
        PREFETCH,
    )?;
    let start = Instant::now();
    while b.outbox.get().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    let old = a.next().unwrap();
    assert!(matches!(
        a.replay(&mut remote, &store, &old)?,
        Delivery::Obsolete
    ));
    // B restores membership before A acknowledges the obsolete delivery.
    store.update_index(key, item.clone())?;
    b.schedule(key, &item)?;
    a.acknowledge(&old);
    b.finish(Duration::from_secs(10))?;
    assert!(store.current_index(key)?.candidates.contains(&item));
    assert!(
        remote.read(key)?.is_some(),
        "requeued candidate is neither published nor recoverable"
    );
    Ok(())
}

#[test]
fn recover_legacy_and_distinguish_fresh_schedules() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let store = Store::open(&tmp.path().join("home"))?;
    let path = tmp.path().join("remote");
    let mut remote = Directory::new(&path);
    let id = remote.repository()?.unwrap();
    let key = LookupKey::from_hash(id);
    let item = candidate(&store, b"contents");
    store.update_index(key, item.clone())?;
    let dir = Outbox::open(&store, &path, id)?.dir;
    let bytes = serde_json::to_vec(&serde_json::json!({
        "key": key, "entry": item.entry,
        "candidate": ContentHash::of_bytes(&serde_json::to_vec(&item)?)
    }))?;
    let old = dir.join(format!("{}.json", ContentHash::of_bytes(&bytes)));
    fs::write(&old, bytes)?;
    let q = Outbox::open(&store, &path, id)?;
    assert_eq!(q.next(), Some(old.clone()));
    let first = q.record(&Intent::new(key, &item)?)?.unwrap();
    let second = q.record(&Intent::new(key, &item)?)?.unwrap();
    assert_ne!(first, second);
    assert_eq!(first.extension().unwrap(), "pending");
    assert!(matches!(
        q.replay(&mut remote, &store, &old)?,
        Delivery::Published
    ));
    q.acknowledge(&old);
    q.acknowledge(&first);
    assert_eq!(Outbox::open(&store, &path, id)?.next(), Some(second));
    Ok(())
}
