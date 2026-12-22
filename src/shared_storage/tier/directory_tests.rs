use super::super::tests::candidate;
use super::*;
struct Rotate {
    dir: Directory,
    path: PathBuf,
}
impl Tier for Rotate {
    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        self.dir.repository()
    }
    fn get(&mut self, b: Blob, f: &mut File) -> CargoResult<Fetch> {
        self.dir.get(b, f)
    }
    fn put(&mut self, b: Blob, p: &Path) -> CargoResult<()> {
        self.dir.put(b, p)?;
        if matches!(b, Blob::Manifest(_)) {
            fs::rename(&self.path, self.path.with_extension("old"))?;
            Directory::new(&self.path).repository()?;
        }
        Ok(())
    }
    fn read(&mut self, k: LookupKey) -> CargoResult<Option<Root>> {
        self.dir.read(k)
    }
    fn replace(&mut self, k: LookupKey, e: Option<&str>, b: &[u8]) -> CargoResult<Publication> {
        self.dir.replace(k, e, b)
    }
}
#[test]
fn interrupted_directory_replacement_must_not_split_publication() -> CargoResult<()> {
    let tmp = tempfile::tempdir()?;
    let store = Store::open(&tmp.path().join("home"))?;
    let path = tmp.path().join("remote");
    let mut remote = Rotate {
        dir: Directory::new(&path),
        path: path.clone(),
    };
    let id = remote.repository()?.unwrap();
    let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
    let item = candidate(&store, b"contents");
    store.update_index(key, item.clone())?;
    let queue = Outbox::open(&store, &path, id)?;
    let file = queue.record(&Intent::new(key, &item)?)?.unwrap();
    let result = queue.replay(&mut remote, &store, &file);
    let mut replacement = Directory::new(&path);
    assert_ne!(replacement.repository()?, Some(id));
    let mut buf = tempfile::tempfile()?;
    assert_eq!(
        replacement.get(Blob::Manifest(item.entry), &mut buf)?,
        Fetch::Missing
    );
    let root = replacement.read(key)?;
    assert!(
        root.is_none() && !matches!(result, Ok(Delivery::Published)),
        "replacement directory received an index without its manifest"
    );
    Ok(())
}
