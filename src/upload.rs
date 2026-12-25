use crate::{config::Options, photos::Photos};
use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Local, NaiveDate, TimeZone};
use regex_lite::Regex;
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::SystemTime,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Source {
    pub path: PathBuf,
    pub display: String,
    pub album_dir: PathBuf,
    pub size: u64,
    pub staged: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Queued,
    Hashing,
    Checking,
    Uploading,
    Committing,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

impl Stage {
    fn active(self) -> bool {
        matches!(
            self,
            Self::Hashing | Self::Checking | Self::Uploading | Self::Committing
        )
    }
}

#[derive(Clone, Serialize)]
pub struct Row {
    pub id: usize,
    pub name: String,
    pub size: u64,
    pub sent: u64,
    pub stage: Stage,
    pub message: String,
}

#[derive(Clone, Default, Serialize)]
pub struct Summary {
    pub job_id: String,
    pub phase: &'static str,
    pub total: usize,
    pub done: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub active: usize,
    pub total_bytes: u64,
    pub sent: u64,
    pub processed_bytes: u64,
    pub message: String,
}

#[derive(Default)]
struct Ledger {
    rows: Vec<Row>,
    summary: Summary,
}

pub struct Job {
    ledger: Mutex<Ledger>,
    pub events: watch::Sender<u64>,
    pub cancel: CancellationToken,
    failed: Mutex<Vec<Source>>,
}

impl Job {
    pub fn new(phase: &'static str) -> Arc<Self> {
        static NEXT_JOB_ID: AtomicUsize = AtomicUsize::new(1);
        static START_TIME: LazyLock<i64> = LazyLock::new(|| chrono::Utc::now().timestamp_millis());
        Arc::new(Self {
            ledger: Mutex::new(Ledger {
                summary: Summary {
                    job_id: format!(
                        "{}-{}",
                        *START_TIME,
                        NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed)
                    ),
                    phase,
                    ..Summary::default()
                },
                ..Ledger::default()
            }),
            events: watch::channel(0).0,
            cancel: CancellationToken::new(),
            failed: Mutex::new(Vec::new()),
        })
    }

    fn notify(&self) {
        self.events
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub fn phase(&self, phase: &'static str, message: String) {
        let mut ledger = self.ledger.lock().unwrap();
        ledger.summary.phase = phase;
        ledger.summary.message = message;
        drop(ledger);
        self.notify();
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.ledger.lock().unwrap().summary.phase,
            "scanning" | "uploading" | "albums"
        )
    }

    pub fn snapshot(&self, offset: usize, limit: usize) -> (Summary, Vec<Row>) {
        let ledger = self.ledger.lock().unwrap();
        let rows = ledger.rows.get(offset..).unwrap_or_default();
        (
            ledger.summary.clone(),
            rows[..limit.min(rows.len())].to_vec(),
        )
    }

    pub fn failed_sources(&self) -> Vec<Source> {
        self.failed.lock().unwrap().clone()
    }

    fn start(&self, files: &[Source]) {
        let mut ledger = self.ledger.lock().unwrap();
        ledger.summary.total = files.len();
        ledger.summary.total_bytes = files.iter().map(|source| source.size).sum();
        ledger.summary.phase = "uploading";
        ledger.rows = files
            .iter()
            .enumerate()
            .map(|(id, file)| Row {
                id,
                name: file.display.clone(),
                size: file.size,
                sent: 0,
                stage: Stage::Queued,
                message: String::new(),
            })
            .collect();
        drop(ledger);
        self.notify();
    }

    fn update(&self, id: usize, stage: Stage, message: String) {
        let mut ledger = self.ledger.lock().unwrap();
        let previous = ledger.rows[id].stage;
        ledger.summary.active += usize::from(stage.active());
        ledger.summary.active -= usize::from(previous.active());
        ledger.summary.done += usize::from(stage == Stage::Done);
        ledger.summary.skipped += usize::from(stage == Stage::Skipped);
        ledger.summary.failed += usize::from(stage == Stage::Failed);
        ledger.summary.cancelled += usize::from(stage == Stage::Cancelled);
        if matches!(
            stage,
            Stage::Done | Stage::Skipped | Stage::Failed | Stage::Cancelled
        ) {
            ledger.summary.processed_bytes += ledger.rows[id].size - ledger.rows[id].sent;
        }
        let row = &mut ledger.rows[id];
        row.stage = stage;
        row.message = message;
        drop(ledger);
        self.notify();
    }

    fn progress(&self, id: usize, sent: u64) {
        let mut ledger = self.ledger.lock().unwrap();
        if ledger.rows[id].stage != Stage::Uploading {
            return;
        }
        let sent = sent.min(ledger.rows[id].size);
        ledger.summary.processed_bytes =
            ledger.summary.processed_bytes - ledger.rows[id].sent + sent;
        ledger.summary.sent = ledger.summary.sent - ledger.rows[id].sent + sent;
        ledger.rows[id].sent = sent;
        drop(ledger);
        self.notify();
    }
}

pub fn supported(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "avif"
            | "bmp"
            | "gif"
            | "heic"
            | "heif"
            | "ico"
            | "jpg"
            | "jpeg"
            | "png"
            | "tif"
            | "tiff"
            | "webp"
            | "cr2"
            | "cr3"
            | "nef"
            | "arw"
            | "orf"
            | "raf"
            | "rw2"
            | "pef"
            | "sr2"
            | "dng"
            | "3gp"
            | "3g2"
            | "asf"
            | "avi"
            | "divx"
            | "m2t"
            | "m2ts"
            | "m4v"
            | "mkv"
            | "mmv"
            | "mod"
            | "mov"
            | "mp4"
            | "mpg"
            | "mpeg"
            | "mts"
            | "tod"
            | "wmv"
            | "ts"
            | "webm"
    )
}

pub fn scan(
    paths: Vec<PathBuf>,
    options: &Options,
    cancel: &CancellationToken,
) -> Result<Vec<Source>> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for root in paths {
        let root = std::path::absolute(&root)?;
        let metadata = fs::metadata(&root).with_context(|| format!("Read {}", root.display()))?;
        let depth = if metadata.is_dir() {
            if options.recursive { usize::MAX } else { 1 }
        } else {
            0
        };
        let walker = walkdir::WalkDir::new(&root)
            .max_depth(depth)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || entry.file_name() != options.exclude.as_str()
            });
        for entry in walker {
            if cancel.is_cancelled() {
                bail!("Upload cancelled");
            }
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type().is_file() && (entry.depth() != 0 || !metadata.is_file()) {
                continue;
            }
            if !options.disable_filter && !supported(path) {
                continue;
            }
            if !seen.insert(path.canonicalize()?) {
                continue;
            }
            let facts = fs::metadata(path)?;
            let parent = path.parent().unwrap_or(Path::new(""));
            files.push(Source {
                path: path.to_path_buf(),
                display: path.display().to_string(),
                album_dir: parent.to_path_buf(),
                size: facts.len(),
                staged: false,
            });
        }
    }
    Ok(files)
}

pub async fn run(job: Arc<Job>, options: Options, photos: Photos, files: Vec<Source>) {
    if files.is_empty() {
        job.phase(
            "finished",
            "No eligible photos or videos in this selection.".into(),
        );
        return;
    }
    job.start(&files);
    let files: Arc<[Source]> = files.into();
    let mut tasks = tokio::task::JoinSet::new();
    let next = Arc::new(AtomicUsize::new(0));
    let photos = Arc::new(photos);
    for _ in 0..usize::from(options.threads).min(files.len()) {
        let (job, options, files, next, photos) = (
            job.clone(),
            options.clone(),
            files.clone(),
            next.clone(),
            photos.clone(),
        );
        tasks.spawn(async move {
            let mut confirmed = Vec::new();
            loop {
                if job.cancel.is_cancelled() {
                    break;
                }
                let id = next.fetch_add(1, Ordering::Relaxed);
                let Some(file) = files.get(id) else {
                    break;
                };
                match upload_one(&job, &photos, &options, file, id).await {
                    Ok((key, duplicate, message)) => {
                        job.update(
                            id,
                            if duplicate {
                                Stage::Skipped
                            } else {
                                Stage::Done
                            },
                            message,
                        );
                        if !options.album.trim().is_empty() {
                            confirmed.push((file.album_dir.clone(), key));
                        }
                    }
                    Err(error) if job.cancel.is_cancelled() => {
                        job.update(id, Stage::Cancelled, format!("{error:#}"));
                    }
                    Err(error) => {
                        job.failed.lock().unwrap().push(file.clone());
                        job.update(id, Stage::Failed, format!("{error:#}"));
                    }
                }
            }
            confirmed
        });
    }
    let mut albums: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    let auto = options.album.trim().eq_ignore_ascii_case("AUTO");
    let mut errors = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(confirmed) => {
                for (folder, key) in confirmed {
                    albums
                        .entry(if auto { folder } else { PathBuf::new() })
                        .or_default()
                        .push(key);
                }
            }
            Err(error) => errors.push(format!("Upload worker stopped: {error}")),
        }
    }
    if job.cancel.is_cancelled() {
        for id in next.load(Ordering::Relaxed)..files.len() {
            job.update(id, Stage::Cancelled, String::new());
        }
        job.phase("cancelled", "Upload cancelled.".into());
        return;
    }
    if !albums.is_empty() {
        job.phase("albums", "Organizing confirmed media into albums.".into());
    }
    for (folder, mut keys) in albums {
        keys.sort_unstable();
        keys.dedup();
        let name = if auto {
            folder
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Uploads")
        } else {
            options.album.trim()
        };
        if let Err(error) = job
            .cancel
            .run_until_cancelled(photos.album(name, &keys))
            .await
            .unwrap_or(Ok(()))
        {
            errors.push(format!("Album {name}: {error:#}"));
        }
        if job.cancel.is_cancelled() {
            job.phase("cancelled", "Album processing cancelled.".into());
            return;
        }
    }
    job.phase(
        if errors.is_empty() {
            "finished"
        } else {
            "error"
        },
        errors.join("\n"),
    );
}

async fn upload_one(
    job: &Arc<Job>,
    photos: &Photos,
    options: &Options,
    file: &Source,
    id: usize,
) -> Result<(String, bool, String)> {
    job.update(id, Stage::Hashing, String::new());
    let name_path = if file.staged {
        Path::new(&file.display)
    } else {
        &file.path
    };
    let name = name_path
        .file_name()
        .context("File has no name")?
        .to_string_lossy();
    let timestamp = options
        .date_from_filename
        .then(|| filename_date(name_path))
        .flatten();
    let (path, cancel) = (file.path.clone(), job.cancel.clone());
    let (hash, size, modified) =
        tokio::task::spawn_blocking(move || fingerprint(&path, &cancel)).await??;
    let timestamp =
        timestamp.unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from(modified).timestamp());
    let mut warning = String::new();
    if !options.force {
        job.update(id, Stage::Checking, String::new());
        match cancellable(job, photos.find(&hash)).await {
            Ok(Some(key)) => {
                verify_file(file, size, modified).await?;
                let message = cleanup(
                    job,
                    options,
                    file,
                    size,
                    modified,
                    "Already in Google Photos".into(),
                )
                .await;
                return Ok((key, true, message));
            }
            Ok(None) => {}
            Err(error) => warning = format!("Duplicate check unavailable: {error:#}"),
        }
    }
    job.update(id, Stage::Uploading, warning.clone());
    let reporter = job.clone();
    let token = cancellable(
        job,
        photos.transfer(&file.path, &hash, size, move |sent| {
            reporter.progress(id, sent)
        }),
    )
    .await?;
    verify_file(file, size, modified).await?;
    ensure!(!job.cancel.is_cancelled(), "Upload cancelled");
    job.update(id, Stage::Committing, String::new());
    // Finish an in-flight commit so cancellation cannot turn success into an unconfirmed upload.
    let key = photos.commit(token, &name, &hash, timestamp).await?;
    Ok((
        key,
        false,
        cleanup(job, options, file, size, modified, warning).await,
    ))
}

async fn cleanup(
    job: &Job,
    options: &Options,
    file: &Source,
    size: u64,
    modified: SystemTime,
    message: String,
) -> String {
    if !options.delete || file.staged || job.cancel.is_cancelled() {
        return message;
    }
    let result = async {
        verify_file(file, size, modified).await?;
        tokio::fs::remove_file(&file.path).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    match result {
        Ok(()) => message,
        Err(error) => format!("Saved on Google; local removal failed: {error:#}"),
    }
}

async fn cancellable<T>(job: &Job, future: impl Future<Output = Result<T>>) -> Result<T> {
    job.cancel
        .run_until_cancelled(future)
        .await
        .context("Upload cancelled")?
}

async fn verify_file(file: &Source, size: u64, modified: SystemTime) -> Result<()> {
    let metadata = tokio::fs::metadata(&file.path).await?;
    ensure!(
        metadata.len() == size && metadata.modified()? == modified,
        "File changed during upload; the local copy was kept"
    );
    Ok(())
}

fn fingerprint(path: &Path, cancel: &CancellationToken) -> Result<([u8; 20], u64, SystemTime)> {
    let mut file = fs::File::open(path).context("Open media for hashing")?;
    let metadata = file.metadata()?;
    let modified = metadata.modified()?;
    let mut sha = Sha1::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        if cancel.is_cancelled() {
            bail!("Upload cancelled");
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        sha.update(&buffer[..read]);
    }
    Ok((sha.finalize().into(), metadata.len(), modified))
}

fn filename_date(path: &Path) -> Option<i64> {
    static PATTERNS: LazyLock<[Regex; 4]> = LazyLock::new(|| {
        [
            r"([0-9]{4})([0-9]{2})([0-9]{2})[_-]([0-9]{2})([0-9]{2})([0-9]{2})",
            r"([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})(?:[ _-]([0-9]{2})([0-9]{2})([0-9]{2}))?",
            r"(?:^|[^0-9])([0-9]{4})([0-9]{2})([0-9]{2})([0-9]{2})([0-9]{2})([0-9]{2})(?:[^0-9]|$)",
            r"(?:^|[^0-9])(1[0-9]{12})(?:[^0-9]|$)",
        ]
        .map(|pattern| Regex::new(pattern).unwrap())
    });
    let name = path.file_name()?.to_str()?;
    let years = 1990..=Local::now().year() + 1;
    for (index, pattern) in PATTERNS.iter().enumerate() {
        let Some(caps) = pattern.captures(name) else {
            continue;
        };
        if index == 3 {
            return caps[1].parse::<i64>().ok().map(|ms| ms / 1000);
        }
        let value = |index| {
            caps.get(index)
                .and_then(|part| part.as_str().parse::<u32>().ok())
        };
        let year = value(1)? as i32;
        if !years.contains(&year) {
            continue;
        }
        let date = NaiveDate::from_ymd_opt(year, value(2)?, value(3)?);
        let local = date
            .and_then(|date| {
                date.and_hms_opt(
                    value(4).unwrap_or(12),
                    value(5).unwrap_or(0),
                    value(6).unwrap_or(0),
                )
            })
            .and_then(|date| Local.from_local_datetime(&date).earliest());
        if let Some(local) = local {
            return Some(local.timestamp());
        }
    }
    None
}
