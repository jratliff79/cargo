use super::directory::Directory;
use super::*;
use serde_json::json;
use std::fs;
use std::io::Write;

pub(super) fn candidate(store: &Store, data: &[u8]) -> Candidate {
    let src = store.layout.root.join("output");
    fs::write(&src, data).unwrap();
    let hash = ContentHash::of_bytes(data);
    let output = store.store_object(&src, hash).unwrap();
    let payload = json!({"files": {"output": output.file}});
    let (entry, _pin) = store.write_manifest(&payload).unwrap();
    Candidate {
        request: Some(hash),
        ..Candidate::unconditional(entry)
    }
}

#[test]
fn competing_writers_merge_and_replay_after_unknown_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let first = Store::open(&tmp.path().join("first")).unwrap();
    let second = Store::open(&tmp.path().join("second")).unwrap();
    let third = Store::open(&tmp.path().join("third")).unwrap();
    let remote = tmp.path().join("remote");
    let mut a = Directory::new(&remote);
    let mut b = Directory::new(&remote);
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"common"));
    let x = candidate(&first, b"alpha");
    let y = candidate(&second, b"beta");
    assert!(a.read(key).unwrap().is_none());
    assert!(b.read(key).unwrap().is_none());
    publish(&mut a, &first.layout, key, x.clone()).unwrap();
    assert_eq!(
        b.replace(key, None, b"stale").unwrap(),
        Publication::Conflict
    );
    let stale = b.read(key).unwrap().unwrap();
    publish(&mut b, &second.layout, key, y.clone()).unwrap();
    assert_eq!(
        a.replace(key, Some(&stale.token), &stale.bytes).unwrap(),
        Publication::Conflict
    );
    // Retrying after an unobserved success must not demote another writer.
    publish(&mut a, &first.layout, key, x.clone()).unwrap();
    let restored = fetch(&mut Directory::new(&remote), &third, key, |_, _| true).unwrap();
    assert_eq!(restored.index.candidates, [y, x]);
    for data in [b"alpha".as_slice(), b"beta"] {
        assert!(third.object_present(ContentHash::of_bytes(data)));
    }
}

#[test]
fn missing_or_corrupt_data_never_publishes_a_local_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("local")).unwrap();
    let remote = tmp.path().join("remote");
    let mut tier = Directory::new(&remote);
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
    let item = candidate(&store, b"value");
    publish(&mut tier, &store.layout, key, item.clone()).unwrap();
    let empty = Store::open(&tmp.path().join("empty")).unwrap();
    let layout = SharedStorageLayout::new(&remote);
    let object = layout.object_path(ContentHash::of_bytes(b"value"));
    fs::remove_file(&object).unwrap();
    let missing = fetch(&mut tier, &empty, key, |_, _| true).unwrap();
    assert!(missing.index.candidates.is_empty());
    assert_eq!(missing.incomplete, 1);
    let rejected = fetch(&mut tier, &empty, key, |_, _| false).unwrap();
    assert_eq!(rejected.filtered, 1);
    assert_eq!(rejected.incomplete, 0);
    fs::write(&object, b"wrong").unwrap();
    assert!(fetch(&mut tier, &empty, key, |_, _| true).is_err());
    assert!(publish(&mut tier, &store.layout, key, item.clone()).is_err());
    fs::remove_file(&object).unwrap();
    fs::create_dir(&object).unwrap();
    assert!(fetch(&mut tier, &empty, key, |_, _| true).is_err());
    fs::write(layout.index_entry(key), b"bad root").unwrap();
    assert!(fetch(&mut tier, &empty, key, |_, _| true).is_err());
    assert!(merge(&mut tier, key, item).is_err());
    assert_eq!(fs::read(layout.index_entry(key)).unwrap(), b"bad root");
}

#[test]
fn verify_existing_file_even_if_it_won_a_race() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("object");
    let blob = Blob::Object(ContentHash::of_bytes(b"correct"));
    let result = install(blob, &dest, |file| {
        file.write_all(b"correct")?;
        fs::write(&dest, b"corrupt")?;
        Ok(Fetch::Present)
    });
    assert!(result.is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"corrupt");
}

#[test]
fn unknown_index_versions_survive_mixed_clients() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("local")).unwrap();
    let mut tier = Directory::new(&tmp.path().join("remote"));
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"shared"));
    let future = br#"{"schema":"cargo.index.v2","candidates":[]}"#;
    assert_eq!(
        tier.replace(key, None, future).unwrap(),
        Publication::Committed
    );
    let original = tier.read(key).unwrap().unwrap();
    let item = candidate(&store, b"result");
    assert!(fetch(&mut tier, &store, key, |_, _| true).is_err());
    assert!(publish(&mut tier, &store.layout, key, item.clone()).is_err());
    let after = tier.read(key).unwrap().unwrap();
    assert_eq!(original.token, after.token);
    assert_eq!(future.as_slice(), after.bytes);

    let path = store.layout.index_entry(key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, future).unwrap();
    assert!(store.read_index(key).candidates.is_empty());
    assert!(store.update_index(key, item).is_err());
    assert_eq!(fs::read(path).unwrap(), future);
}

#[test]
fn merging_v1_preserves_older_candidates_without_exporting_mutable_snapshots() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let local = Store::open(&tmp.path().join("producer"))?;
    let consumer = Store::open(&tmp.path().join("consumer"))?;
    let mut tier = Directory::new(&tmp.path().join("shared"));
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"shared"));
    // Keep the fixture independent of the current serializer. An entry with
    // no request or conditions is local-only, even in an otherwise valid root.
    let old = ContentHash::of_bytes(b"legacy");
    let bytes = serde_json::to_vec(&json!({
        "schema": "cargo.index.v1",
        "candidates": [{"entry":old}]
    }))?;
    assert_eq!(tier.replace(key, None, &bytes)?, Publication::Committed);
    let current = candidate(&local, b"current");
    publish(&mut tier, &local.layout, key, current.clone())?;
    let root = tier.read(key)?.unwrap();
    assert_eq!(
        decode_index(&root.bytes)?.candidates,
        [current.clone(), Candidate::unconditional(old)]
    );
    let fetched = fetch(&mut tier, &consumer, key, |_, _| true)?;
    assert_eq!(fetched.index.candidates, [current]);
    assert!(!consumer.layout.manifest_path(old).exists());
    assert_eq!(tier.read(key)?.unwrap().token, root.token);
    Ok(())
}

#[test]
fn conflicting_outputs_do_not_displace_unrelated_variants() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let store = Store::open(&tmp.path().join("producer"))?;
    let consumer = Store::open(&tmp.path().join("consumer"))?;
    let mut tier = Directory::new(&tmp.path().join("remote"));
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"variants"));
    let a = candidate(&store, b"first");
    let mut b = candidate(&store, b"second");
    b.request = a.request;
    let other = candidate(&store, b"unrelated");
    for item in [&a, &b, &other, &a, &b] {
        publish(&mut tier, &store.layout, key, item.clone())?;
    }
    let root = tier.read(key)?.unwrap();
    assert!(super::super::store::decode_index(&root.bytes).is_err());
    assert_eq!(
        fetch(&mut tier, &consumer, key, |_, _| true)?
            .index
            .candidates,
        [other]
    );
    Ok(())
}

#[test]
fn a_full_conflict_history_cannot_be_reopened_by_retry() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let store = Store::open(&tmp.path().join("home"))?;
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"full"));
    let mut tier = Directory::new(&tmp.path().join("tier"));
    let mut a = candidate(&store, b"a");
    let mut b = candidate(&store, b"b");
    for i in 0..MAX_CANDIDATES {
        a.request = Some(ContentHash::of_bytes(&i.to_le_bytes()));
        b.request = a.request;
        merge(&mut tier, key, a.clone())?;
        merge(&mut tier, key, b.clone())?;
    }
    let first = tier.read(key)?.unwrap().bytes;
    let (index, conflicts) = decode_root(&first)?;
    assert_eq!(conflicts.len(), MAX_CANDIDATES);
    assert!(index.candidates.is_empty());
    a.request = Some(ContentHash::of_bytes(&0usize.to_le_bytes()));
    merge(&mut tier, key, a)?;
    assert_eq!(tier.read(key)?.unwrap().bytes, first);
    Ok(())
}
