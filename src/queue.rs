use crate::{config::Options, upload::Source};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

const MANIFEST: &str = "batch.json";
const JOURNAL: &str = "confirmed.jsonl";
const STAGING: &str = "files-";

pub struct Store {
    root: PathBuf,
    _lock: File,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    options: Options,
    files: Vec<Source>,
    staging: Option<String>,
}

pub struct Batch {
    manifest: Manifest,
    indexes: HashMap<PathBuf, usize>,
    journal_path: PathBuf,
    journal: Mutex<Journal>,
}

struct Journal {
    confirmed: BTreeMap<usize, String>,
    albums: HashMap<(usize, usize), String>,
    length: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Record {
    Media {
        index: usize,
        key: String,
    },
    Album {
        group: usize,
        chunk: usize,
        key: String,
    },
}

#[derive(Serialize)]
pub struct Status<'a> {
    account: Option<&'a str>,
    album: &'a str,
    pub total: usize,
    pub pending: usize,
}

impl Store {
    pub fn open(config: &Path) -> Result<Self> {
        let config = std::path::absolute(config)?;
        let mut folder = config.into_os_string();
        folder.push(".queue");
        let root = PathBuf::from(folder);
        fs::create_dir_all(&root).context("Create upload queue directory")?;
        if let Some(parent) = root.parent() {
            sync_directory(parent).context("Sync upload queue parent directory")?;
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("lock"))?;
        lock.try_lock()
            .context("Another upload desk is using this configuration's queue")?;
        Ok(Self { root, _lock: lock })
    }

    pub fn load(&self) -> Result<Option<Batch>> {
        let manifest: Manifest = match File::open(self.root.join(MANIFEST)) {
            Ok(file) => {
                serde_json::from_reader(BufReader::new(file)).context("Read saved upload batch")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.remove_unused_staging(None);
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(
            manifest.version == 1,
            "Unsupported saved upload batch format"
        );
        let batch = Batch::open(manifest, self.root.join(JOURNAL))?;
        self.remove_unused_staging(batch.manifest.staging.as_deref());
        Ok(Some(batch))
    }

    pub fn stage(&self) -> Result<tempfile::TempDir> {
        Ok(tempfile::Builder::new()
            .prefix(STAGING)
            .tempdir_in(&self.root)?)
    }

    pub fn save(
        &self,
        mut options: Options,
        files: Vec<Source>,
        staging: Option<tempfile::TempDir>,
    ) -> Result<Batch> {
        ensure!(
            !self.root.join(MANIFEST).exists(),
            "A saved upload batch already exists"
        );
        options.proxy.clear();
        let manifest = Manifest {
            version: 1,
            options,
            files,
            staging: staging.as_ref().map(|dir| {
                dir.path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            }),
        };
        if let Some(directory) = &staging {
            sync_directory(directory.path())?;
        }
        let journal_path = self.root.join(JOURNAL);
        File::create(&journal_path)?.sync_all()?;
        let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(file.as_file_mut(), &manifest)?;
        file.as_file().sync_all()?;
        let batch = Batch::open(manifest, journal_path)?;
        file.persist_noclobber(self.root.join(MANIFEST))?;
        if let Some(directory) = staging {
            let _ = directory.keep();
        }
        // The manifest is already published; never remove its staging on a sync failure.
        if let Err(error) = sync_directory(&self.root) {
            eprintln!("Could not sync the saved upload queue directory: {error}");
        }
        Ok(batch)
    }

    pub fn discard(&self) -> Result<()> {
        fs::remove_file(self.root.join(MANIFEST)).context("Remove saved upload batch")?;
        match sync_directory(&self.root) {
            Ok(()) => {
                self.remove_unused_staging(None);
                let _ = fs::remove_file(self.root.join(JOURNAL));
            }
            Err(error) => eprintln!("Could not sync the discarded upload queue directory: {error}"),
        }
        Ok(())
    }

    fn remove_unused_staging(&self, keep: Option<&str>) {
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name
                    .to_str()
                    .is_some_and(|name| name.starts_with(STAGING) && Some(name) != keep)
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return File::open(path)?.sync_all();
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(not(unix))]
    Ok(())
}

impl Batch {
    fn open(manifest: Manifest, journal_path: PathBuf) -> Result<Self> {
        let journal = File::open(&journal_path).context("Open upload confirmations")?;
        let mut reader = BufReader::new(journal);
        let mut confirmed = BTreeMap::new();
        let mut albums = HashMap::new();
        let mut length = 0;
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 && line.last() == Some(&b'\n') {
            let record: Record =
                serde_json::from_slice(&line).context("Read upload confirmation")?;
            match record {
                Record::Media { index, key } => {
                    ensure!(index < manifest.files.len(), "Invalid saved file index");
                    confirmed.insert(index, key);
                }
                Record::Album { group, chunk, key } => {
                    albums.insert((group, chunk), key);
                }
            }
            length += line.len() as u64;
            line.clear();
        }
        let indexes = manifest
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| (file.path.clone(), index))
            .collect();
        Ok(Self {
            manifest,
            indexes,
            journal_path,
            journal: Mutex::new(Journal {
                confirmed,
                albums,
                length,
            }),
        })
    }

    pub fn options(&self) -> &Options {
        &self.manifest.options
    }

    pub fn status(&self) -> Status<'_> {
        let total = self.manifest.files.len();
        Status {
            account: self.options().account.as_deref(),
            album: &self.options().album,
            total,
            pending: total - self.journal.lock().unwrap().confirmed.len(),
        }
    }

    pub fn pending(&self) -> Vec<Source> {
        let journal = self.journal.lock().unwrap();
        self.manifest
            .files
            .iter()
            .enumerate()
            .filter(|(index, _)| !journal.confirmed.contains_key(index))
            .map(|(_, source)| source.clone())
            .collect()
    }

    pub fn confirmed_albums(&self) -> Vec<(PathBuf, String)> {
        self.journal
            .lock()
            .unwrap()
            .confirmed
            .iter()
            .map(|(&index, key)| (self.manifest.files[index].album_dir.clone(), key.clone()))
            .collect()
    }

    pub fn record(&self, source: &Source, key: String) -> Result<()> {
        let index = *self
            .indexes
            .get(&source.path)
            .context("File is missing from the saved upload batch")?;
        self.append(Record::Media { index, key })
    }

    pub fn album_key(&self, group: usize, chunk: usize) -> Option<String> {
        self.journal
            .lock()
            .unwrap()
            .albums
            .get(&(group, chunk))
            .cloned()
    }

    pub fn record_album(&self, group: usize, chunk: usize, key: String) -> Result<()> {
        self.append(Record::Album { group, chunk, key })
    }

    fn append(&self, record: Record) -> Result<()> {
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        let mut journal = self.journal.lock().unwrap();
        let mut file = OpenOptions::new().write(true).open(&self.journal_path)?;
        // An interrupted append can leave a partial last line. Remove it before appending again.
        file.set_len(journal.length)?;
        file.seek(SeekFrom::Start(journal.length))?;
        file.write_all(&bytes)?;
        file.sync_data()?;
        journal.length += bytes.len() as u64;
        match record {
            Record::Media { index, key } => {
                journal.confirmed.insert(index, key);
            }
            Record::Album { group, chunk, key } => {
                journal.albums.insert((group, chunk), key);
            }
        }
        Ok(())
    }
}

// Preserve native paths that cannot round-trip as UTF-8.
pub mod native_path {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[cfg(unix)]
    type NativeUnit = u8;
    #[cfg(windows)]
    type NativeUnit = u16;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredPath {
        Text(PathBuf),
        Native(Vec<NativeUnit>),
    }

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(text) = path.to_str() {
            return text.serialize(serializer);
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            path.as_os_str().as_bytes().serialize(serializer)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str()
                .encode_wide()
                .collect::<Vec<_>>()
                .serialize(serializer)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        match StoredPath::deserialize(deserializer)? {
            StoredPath::Text(path) => Ok(path),
            StoredPath::Native(units) => {
                #[cfg(unix)]
                let path = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(units);
                #[cfg(windows)]
                let path =
                    <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&units);
                Ok(path.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopens_a_staged_batch_and_recovers_from_an_interrupted_confirmation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("gotohp.config");
        let store = Store::open(&config)?;
        assert!(Store::open(&config).is_err());
        let staged = store.stage()?;
        let staging_path = staged.path().to_path_buf();
        let files = ["first.jpg", "second.jpg", "third.jpg"].map(|name| Source {
            path: staging_path.join(name),
            display: name.into(),
            album_dir: "vacation".into(),
            size: 1,
            modified: None,
            staged: true,
        });
        for file in &files {
            fs::write(&file.path, b"x")?;
        }
        let options = Options {
            account: Some("test@example.org".into()),
            proxy: "http://user:secret@localhost".into(),
            album: "AUTO".into(),
            ..Options::default()
        };
        let batch = store.save(options, files.to_vec(), Some(staged))?;
        batch.record(&files[0], "first-key".into())?;
        OpenOptions::new()
            .append(true)
            .open(store.root.join(JOURNAL))?
            .write_all(b"{\"interrupted\"")?;
        assert!(!fs::read_to_string(store.root.join(MANIFEST))?.contains("secret"));
        drop(batch);
        drop(store);

        let store = Store::open(&config)?;
        let batch = store.load()?.context("Missing recoverable batch")?;
        assert_eq!(batch.status().account, Some("test@example.org"));
        assert_eq!(batch.status().pending, 2);
        assert_eq!(batch.pending()[0].display, "second.jpg");
        assert_eq!(fs::read(&batch.pending()[0].path)?, b"x");
        assert_eq!(
            batch.confirmed_albums(),
            [("vacation".into(), "first-key".into())]
        );
        batch.record(&files[1], "second-key".into())?;
        batch.record_album(0, 0, "album-key".into())?;
        let reloaded = store.load()?.context("Missing batch")?;
        assert_eq!(reloaded.pending()[0].display, "third.jpg");
        assert_eq!(reloaded.album_key(0, 0).as_deref(), Some("album-key"));
        store.discard()?;
        assert!(store.load()?.is_none());
        assert!(!staging_path.exists());
        Ok(())
    }
}
