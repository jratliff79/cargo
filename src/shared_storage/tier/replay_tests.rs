use super::super::tests::candidate;
use super::*;

#[test]
fn replay_after_conflict_should_preserve_result() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let a = Store::open(&tmp.path().join("a"))?;
    let b = Store::open(&tmp.path().join("b"))?;
    let path = tmp.path().join("remote");
    let mut remote = Directory::new(&path);
    let id = remote.repository()?.unwrap();
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
    let mut x = candidate(&a, b"output A");
    let mut y = candidate(&b, b"output B");
    x.request = Some(ContentHash::of_bytes(b"same inputs"));
    y.request = x.request;
    publish(&mut remote, &a.layout, key, x)?;
    b.update_index(key, y.clone())?;
    let queue = Outbox::open(&b, &path, id)?;
    let file = queue.record(&Intent::new(key, &y)?)?.unwrap();
    assert!(matches!(
        queue.replay(&mut remote, &b, &file)?,
        Delivery::Published
    ));
    let first = remote.read(key)?.unwrap().bytes;
    assert!(super::super::decode_index(&first)?.candidates.is_empty());
    // Process exit after replace, before acknowledge.
    drop(queue);
    let restarted = Outbox::open(&b, &path, id)?;
    restarted.replay(&mut remote, &b, &restarted.next().unwrap())?;
    let second = remote.read(key)?.unwrap().bytes;
    assert!(
        super::super::decode_index(&second)?.candidates.is_empty() && first == second,
        "replay resurrected a discarded output"
    );
    Ok(())
}
