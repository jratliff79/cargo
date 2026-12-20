//! Independent implementation of the local storage protocol for integration
//! tests. Only the generated message types are shared with the client.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use prost::Message;

#[path = "../../../src/shared_storage/tier/protocol/wire.rs"]
mod wire;
use wire::{Access, Capabilities, Offer, Status, Transfer, TransferResult};

const FRAME: usize = 65536;

#[derive(Clone, Copy)]
pub(super) enum Fault {
    /// Reject the next conditional update before modifying the root.
    Conflict,
    /// Close the connection immediately after committing a root.
    LostReply,
    Delay(Duration),
    Malformed,
    WrongType,
    Unavailable,
    BusyOnce,
    RejectIndexes,
    RejectWrites,
    Oversized,
    Disconnect,
    WrongService,
    /// Allow only downloads.
    ReadOnly,
    Corrupt,
    /// Damage one specific object, regardless of prefetch order.
    CorruptObject(blake3::Hash),
    Missing,
}

#[derive(Default)]
struct State {
    max_timeout_ms: Option<u64>,
    requests: BTreeMap<String, usize>,
    fault: Option<Fault>,
}

impl State {
    fn request(&mut self, method: &str, key: &str) -> Option<Fault> {
        *self.requests.entry(method.to_string()).or_default() += 1;
        match self.fault? {
            Fault::WrongService | Fault::ReadOnly => self.fault,
            Fault::BusyOnce if method == "Put" => {
                self.fault.take();
                Some(Fault::Unavailable)
            }
            Fault::RejectIndexes if method == "PutIf" => Some(Fault::Unavailable),
            Fault::RejectWrites if method == "Put" || method == "PutIf" => Some(Fault::Unavailable),
            Fault::Conflict | Fault::LostReply if method == "PutIf" => self.fault.take(),
            Fault::CorruptObject(hash)
                if method == "Get"
                    && key.strip_prefix("object/") == Some(hash.to_hex().as_str()) =>
            {
                self.fault = None;
                Some(Fault::Corrupt)
            }
            Fault::Corrupt | Fault::Missing if method == "Get" && key.starts_with("object/") => {
                self.fault.take()
            }
            Fault::Delay(_)
            | Fault::Malformed
            | Fault::WrongType
            | Fault::Oversized
            | Fault::Unavailable
            | Fault::Disconnect
                if method != "GetCapabilities" =>
            {
                self.fault.take()
            }
            _ => None,
        }
    }
}

struct Repository {
    directory: PathBuf,
    id: String,
    state: Mutex<State>,
    stopping: AtomicBool,
}

pub(super) struct Server {
    socket: PathBuf,
    repository: Arc<Repository>,
    listener: Option<JoinHandle<()>>,
}

impl Server {
    pub(super) fn start(socket: &Path, repository: &Path) -> Self {
        fs::create_dir_all(repository).unwrap();
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let repository = Arc::new(Repository {
            directory: repository.to_owned(),
            id: blake3::hash(repository.as_os_str().as_encoded_bytes())
                .to_hex()
                .to_string(),
            state: Mutex::default(),
            stopping: AtomicBool::new(false),
        });
        let owner = repository.clone();
        let listener = thread::spawn(move || {
            let mut workers: Vec<(UnixStream, JoinHandle<()>)> = Vec::new();
            while !owner.stopping.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        while let Some(i) = workers.iter().position(|(_, task)| task.is_finished())
                        {
                            let (_, finished) = workers.swap_remove(i);
                            finished.join().unwrap();
                        }
                        let control = stream.try_clone().unwrap();
                        let owner = owner.clone();
                        let worker = thread::spawn(move || {
                            // Cancellation may remove staging or disconnect at any point.
                            let _ = owner.serve(&stream);
                            let _ = stream.shutdown(Shutdown::Both);
                        });
                        workers.push((control, worker));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(2))
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => panic!("test provider failed to accept: {err}"),
                }
            }
            for (stream, worker) in workers {
                let _ = stream.shutdown(Shutdown::Both);
                worker.thread().unpark();
                worker.join().unwrap();
            }
        });
        Self {
            socket: socket.to_owned(),
            repository,
            listener: Some(listener),
        }
    }

    pub(super) fn allow_timeout_ms(&self, ms: u64) {
        self.repository.state.lock().unwrap().max_timeout_ms = Some(ms);
    }

    pub(super) fn fault(&self, fault: Fault) {
        self.repository.state.lock().unwrap().fault = Some(fault);
    }

    pub(super) fn count(&self, method: &str) -> usize {
        self.repository
            .state
            .lock()
            .unwrap()
            .requests
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn keys(&self) -> Vec<String> {
        let _guard = self.repository.state.lock().unwrap();
        let mut keys = Vec::new();
        for kind in ["index", "manifest", "object"] {
            let dir = self.repository.directory.join(kind);
            if dir.exists() {
                for entry in fs::read_dir(dir).unwrap() {
                    keys.push(format!(
                        "{kind}/{}",
                        entry.unwrap().file_name().to_str().unwrap()
                    ));
                }
            }
        }
        keys.sort();
        keys
    }

    pub(super) fn read(&self, key: &str) -> Vec<u8> {
        let _guard = self.repository.state.lock().unwrap();
        self.repository.item(key).unwrap().unwrap().bytes
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.repository.stopping.store(true, Ordering::Release);
        let listener = self.listener.take().unwrap();
        listener.thread().unpark();
        let result = listener.join();
        let _ = fs::remove_file(&self.socket);
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

struct Item {
    token: Option<String>,
    bytes: Vec<u8>,
}

fn validate_key(key: &str) -> io::Result<u64> {
    let (kind, hash) = key.split_once('/').ok_or(io::ErrorKind::InvalidInput)?;
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match kind {
        "object" => Ok(2 << 30),
        "manifest" => Ok(16 << 20),
        "index" => Ok(4 << 20),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

fn status(status: Status) -> TransferResult {
    TransferResult {
        status: status.into(),
        ..Default::default()
    }
}

fn respond(mut stream: &UnixStream, content_type: &str, body: &[u8]) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

impl Repository {
    fn item(&self, key: &str) -> io::Result<Option<Item>> {
        validate_key(key)?;
        let mut bytes = match fs::read(self.directory.join(key)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let token = if key.starts_with("index/") {
            let end = bytes
                .iter()
                .position(|&b| b == b'\n')
                .ok_or(io::ErrorKind::InvalidData)?;
            let token = String::from_utf8(bytes.drain(..end).collect())
                .map_err(|_| io::ErrorKind::InvalidData)?;
            bytes.remove(0);
            Some(token)
        } else {
            None
        };
        Ok(Some(Item { token, bytes }))
    }

    fn serve(&self, stream: &UnixStream) -> io::Result<()> {
        let mut reader = BufReader::new(stream);
        while !self.stopping.load(Ordering::Acquire) {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let method = line
                .strip_prefix("POST /cargo.storage.v1.StorageService/")
                .and_then(|s| s.strip_suffix(" HTTP/1.1\r\n"))
                .ok_or(io::ErrorKind::InvalidData)?;
            let mut headers = BTreeMap::new();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header)?;
                if header == "\r\n" {
                    break;
                }
                let (name, value) = header.split_once(':').ok_or(io::ErrorKind::InvalidData)?;
                headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
            }
            assert_eq!(headers["connect-protocol-version"], "1");
            assert_eq!(headers["content-type"], "application/proto");
            let limit = self.state.lock().unwrap().max_timeout_ms.unwrap_or(200);
            assert!((1..=limit).contains(&headers["connect-timeout-ms"].parse().unwrap()));
            let len = headers["content-length"].parse::<usize>().unwrap();
            assert!(len <= FRAME);
            let mut body = vec![0; len];
            reader.read_exact(&mut body)?;
            let reply = if method == "GetCapabilities" {
                let offer = Offer::decode(&*body)?;
                let fault = self.state.lock().unwrap().request(method, "");
                Capabilities {
                    service: if matches!(fault, Some(Fault::WrongService)) {
                        "unrelated".into()
                    } else {
                        "cargo.storage.v1.StorageService".into()
                    },
                    max_message_bytes: offer.max_message_bytes.min(FRAME as u32),
                    max_token_bytes: offer.max_token_bytes.min(1024),
                    repository: self.id.clone(),
                    access: if matches!(fault, Some(Fault::ReadOnly)) {
                        Access::ReadOnly
                    } else {
                        Access::ReadWrite
                    }
                    .into(),
                }
                .encode_to_vec()
            } else {
                let params = Transfer::decode(&*body)?;
                if params.repository != self.id
                    || (method != "PutIf" && params.expected_token.is_some())
                {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let fault = self.state.lock().unwrap().request(method, &params.key);
                match fault {
                    Some(Fault::Delay(delay)) => {
                        thread::park_timeout(delay);
                        if self.stopping.load(Ordering::Acquire) {
                            return Ok(());
                        }
                    }
                    Some(Fault::Disconnect) => return Ok(()),
                    Some(Fault::Malformed) => {
                        return respond(reader.get_mut(), "application/proto", &[0xff]);
                    }
                    Some(Fault::WrongType) => {
                        return respond(reader.get_mut(), "text/plain", &[8, 1]);
                    }
                    Some(Fault::Oversized) => {
                        return respond(reader.get_mut(), "application/proto", &vec![0; FRAME + 1]);
                    }
                    Some(Fault::Unavailable) => {
                        return reader.get_mut().write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 22\r\n\r\n{\"code\":\"unavailable\"}");
                    }
                    _ => {}
                }
                let reply = self.transfer(method, &params, fault)?;
                if matches!(fault, Some(Fault::LostReply)) {
                    return reader.get_mut().shutdown(Shutdown::Both);
                }
                reply.encode_to_vec()
            };
            respond(reader.get_mut(), "application/proto", &reply)?;
        }
        Ok(())
    }

    fn transfer(
        &self,
        method: &str,
        params: &Transfer,
        fault: Option<Fault>,
    ) -> io::Result<TransferResult> {
        let key = &params.key;
        let limit = validate_key(key)?;
        let dir = Path::new(&params.staging);
        if !dir.is_absolute()
            || dir.components().any(|c| c == Component::ParentDir)
            || !dir.symlink_metadata()?.is_dir()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let staged = dir.join("data");
        let _guard = self.state.lock().unwrap();
        if method == "Get" {
            let Some(mut item) = self.item(key)? else {
                return Ok(status(Status::Missing));
            };
            match fault {
                Some(Fault::Missing) => return Ok(status(Status::Missing)),
                Some(Fault::Corrupt) => item.bytes.push(0),
                _ => {}
            }
            fs::File::create_new(staged)?.write_all(&item.bytes)?;
            return Ok(TransferResult {
                status: Status::Present.into(),
                size: Some(item.bytes.len() as u64),
                token: item.token,
            });
        }
        let metadata = staged.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() > limit {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let bytes = fs::read(staged)?;
        let path = self.directory.join(key);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        match method {
            "Put" if !key.starts_with("index/") => {
                let digest = blake3::hash(&bytes).to_hex();
                if !key.ends_with(digest.as_str()) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            "PutIf" if key.starts_with("index/") && !matches!(fault, Some(Fault::ReadOnly)) => {
                let token = self.item(key)?.and_then(|item| item.token);
                if matches!(fault, Some(Fault::Conflict)) || params.expected_token != token {
                    return Ok(status(Status::Conflict));
                }
                let next = token.map_or(1, |s| s.parse::<u64>().unwrap() + 1);
                writeln!(tmp, "{next}")?;
            }
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
        tmp.write_all(&bytes)?;
        tmp.persist(path)?;
        Ok(status(Status::Stored))
    }
}
