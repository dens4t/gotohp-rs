use crate::{
    config::{Config, Options},
    photos::{Photos, prepare_credential, random_hex},
    upload::{self, Job, Source},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    convert::Infallible,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, sync::Mutex, time::Instant};

const HTML: &str = include_str!("../web/index.html");
const CSS: &str = include_str!("../web/style.css");
const JS: &str = include_str!("../web/app.js");
const SPOOL_LIMIT: u64 = 64 * 1024 * 1024 * 1024;
const MAX_PASSWORD_BYTES: usize = 256;

#[derive(Clone)]
struct App {
    shared: Arc<Mutex<Run>>,
    config: Arc<Mutex<PathBuf>>,
    staging: Arc<Mutex<()>>,
    picker: Arc<Mutex<()>>,
    host: String,
    origin: String,
    token: String,
    access: Arc<BrowserAccess>,
    updates: tokio::sync::watch::Sender<u64>,
    shutdown: tokio_util::sync::CancellationToken,
}

struct BrowserAccess {
    password: [u8; MAX_PASSWORD_BYTES + 2],
    cookie_name: String,
    session: String,
    next_attempt: Mutex<Instant>,
}

impl BrowserAccess {
    fn new(password: &str, port: u16) -> Result<Self> {
        Ok(Self {
            password: password_bytes(password)
                .context("GOTOHP_WEB_PASSWORD must be 1–256 UTF-8 bytes")?,
            cookie_name: format!("gotohp_access_{port}"),
            session: random_hex::<32>()?,
            next_attempt: Mutex::new(Instant::now()),
        })
    }

    fn authorized(&self, headers: &axum::http::HeaderMap) -> bool {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .any(|(name, value)| {
                name == self.cookie_name
                    && bool::from(value.as_bytes().ct_eq(self.session.as_bytes()))
            })
    }
}

fn password_bytes(password: &str) -> Option<[u8; MAX_PASSWORD_BYTES + 2]> {
    let len = password.len();
    if !(1..=MAX_PASSWORD_BYTES).contains(&len) {
        return None;
    }
    let mut bytes = [0; MAX_PASSWORD_BYTES + 2];
    bytes[..2].copy_from_slice(&(len as u16).to_be_bytes());
    bytes[2..len + 2].copy_from_slice(password.as_bytes());
    Some(bytes)
}

struct Run {
    job: Arc<Job>,
    options: Option<Options>,
    spool: Option<Arc<TempDir>>,
}

#[derive(Debug)]
struct WebError(StatusCode, anyhow::Error);
type WebResult<T> = std::result::Result<T, WebError>;

impl From<anyhow::Error> for WebError {
    fn from(error: anyhow::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, error)
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": format!("{:#}", self.1)}))).into_response()
    }
}

pub async fn serve(config: PathBuf, port: u16, open: bool) -> Result<()> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let address = listener.local_addr()?;
    let host = address.to_string();
    let access = {
        let password = match std::env::var("GOTOHP_WEB_PASSWORD") {
            Ok(password) => password,
            Err(std::env::VarError::NotPresent) => "123456".into(),
            Err(std::env::VarError::NotUnicode(_)) => {
                anyhow::bail!("GOTOHP_WEB_PASSWORD must be valid UTF-8")
            }
        };
        Arc::new(BrowserAccess::new(&password, address.port())?)
    };
    let origin = format!("http://{host}");
    let token = random_hex::<32>()?;
    let url = format!("{origin}/#{token}");
    let app = App {
        shared: Arc::new(Mutex::new(Run {
            job: Job::new("idle"),
            options: None,
            spool: None,
        })),
        config: Arc::new(Mutex::new(config)),
        staging: Arc::new(Mutex::new(())),
        picker: Arc::new(Mutex::new(())),
        host,
        origin,
        token,
        access,
        updates: tokio::sync::watch::channel(0).0,
        shutdown: Default::default(),
    };
    let routes = router(app.clone());
    println!("{url}");
    if open {
        drop(tokio::task::spawn_blocking(move || webbrowser::open(&url)));
    }
    axum::serve(listener, routes)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            app.shutdown.cancel();
            let job = app.shared.lock().await.job.clone();
            job.cancel.cancel();
            let mut changed = job.events.subscribe();
            while job.is_running() && changed.changed().await.is_ok() {}
        })
        .await?;
    Ok(())
}

fn router(app: App) -> Router {
    let api = Router::new()
        .route(
            "/api/unlock",
            post(unlock).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/worker-recommendation", get(worker_recommendation))
        .route("/api/upload-speed", post(upload_speed))
        .route("/api/settings", get(settings).post(save_settings))
        .route("/api/accounts", post(accounts))
        .route("/api/pick", post(pick))
        .route("/api/upload", post(start))
        .route(
            "/api/spool",
            post(spool).layer(DefaultBodyLimit::max(
                usize::try_from(SPOOL_LIMIT).unwrap_or(usize::MAX),
            )),
        )
        .route("/api/cancel", post(cancel))
        .route("/api/retry", post(retry))
        .route("/api/ledger", get(ledger))
        .route("/api/events", get(events))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    Router::new()
        .route(
            "/",
            get(|| async { ([("content-type", "text/html; charset=utf-8")], HTML) }),
        )
        .route(
            "/style.css",
            get(|| async { ([("content-type", "text/css; charset=utf-8")], CSS) }),
        )
        .route(
            "/app.js",
            get(|| async { ([("content-type", "text/javascript; charset=utf-8")], JS) }),
        )
        .merge(api)
        .layer(middleware::from_fn_with_state(app.clone(), browser_headers))
        .with_state(app)
}

#[derive(Deserialize)]
struct UploadSpeed {
    upload_mbps: f64,
}

async fn worker_recommendation(Query(speed): Query<UploadSpeed>) -> WebResult<Json<u16>> {
    Ok(Json(crate::config::recommend_threads(speed.upload_mbps)?))
}

async fn upload_speed(State(app): State<App>) -> WebResult<Json<crate::speed::Measurement>> {
    let _staging = app.staging.try_lock().map_err(|_| busy())?;
    if app.shared.lock().await.job.is_running() {
        return Err(busy());
    }
    let proxy = Config::load(&app.config.lock().await)?.preferences()?.proxy;
    let result = app
        .shutdown
        .run_until_cancelled(crate::speed::measure(&proxy))
        .await
        .context("Local server is shutting down")??;
    Ok(Json(result))
}

async fn browser_headers(State(app): State<App>, request: Request, next: Next) -> Response {
    if request
        .headers()
        .get("host")
        .and_then(|value| value.to_str().ok())
        != Some(&app.host)
    {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    let mut response = next.run(request).await;
    for (key, value) in [
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
    ] {
        response
            .headers_mut()
            .insert(key, HeaderValue::from_static(value));
    }
    response
}

async fn authorize(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let origin = headers.get("origin").and_then(|value| value.to_str().ok());
    let token = headers
        .get("x-session-token")
        .and_then(|value| value.to_str().ok());
    let valid_origin = if request.method() == axum::http::Method::GET {
        origin.is_none_or(|origin| origin == app.origin)
    } else {
        origin == Some(&app.origin)
    };
    if token != Some(&app.token) || !valid_origin {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.uri().path() != "/api/unlock" && !app.access.authorized(headers) {
        return WebError(
            StatusCode::UNAUTHORIZED,
            anyhow::anyhow!("Unlock the upload desk first"),
        )
        .into_response();
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct Unlock {
    password: String,
}

async fn unlock(State(app): State<App>, Json(input): Json<Unlock>) -> WebResult<impl IntoResponse> {
    let mut next_attempt = app.access.next_attempt.lock().await;
    let now = Instant::now();
    if now < *next_attempt {
        return Err(WebError(
            StatusCode::TOO_MANY_REQUESTS,
            anyhow::anyhow!("Wait a moment before trying again"),
        ));
    }
    if !password_bytes(&input.password)
        .is_some_and(|password| bool::from(password.ct_eq(&app.access.password)))
    {
        *next_attempt = now + Duration::from_secs(2);
        return Err(WebError(
            StatusCode::UNAUTHORIZED,
            anyhow::anyhow!("Incorrect password"),
        ));
    }
    let cookie = format!(
        "{}={}; Path=/api; HttpOnly; SameSite=Strict",
        app.access.cookie_name, app.access.session
    );
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]))
}

async fn settings(State(app): State<App>) -> WebResult<Json<Value>> {
    let config = Config::load(&app.config.lock().await)?;
    let mut options = config.preferences()?;
    let proxy_configured = !options.proxy.is_empty();
    options.proxy.clear();
    Ok(Json(
        json!({"options": options, "proxy_configured": proxy_configured,
        "accounts": config.accounts(), "selected": config.selected(), "native_picker": cfg!(windows), "version": env!("CARGO_PKG_VERSION")}),
    ))
}

#[derive(Deserialize)]
struct Settings {
    options: Options,
    proxy: Option<String>,
}

async fn save_settings(
    State(app): State<App>,
    Json(mut body): Json<Settings>,
) -> WebResult<StatusCode> {
    let path = app.config.lock().await;
    let mut config = Config::load(&path)?;
    body.options.proxy = body.proxy.unwrap_or(config.preferences()?.proxy);
    config.set_preferences(&body.options)?;
    config.save(&path)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum AccountAction {
    Add { value: String },
    Select { email: String },
    Remove { email: String },
}

async fn accounts(
    State(app): State<App>,
    Json(action): Json<AccountAction>,
) -> WebResult<StatusCode> {
    let prepared = if let AccountAction::Add { value } = &action {
        let proxy = Config::load(&app.config.lock().await)?.preferences()?.proxy;
        Some(prepare_credential(value, &proxy).await?)
    } else {
        None
    };
    let path = app.config.lock().await;
    let mut config = Config::load(&path)?;
    match action {
        AccountAction::Add { .. } => {
            config.add(prepared.context("Missing credential")?)?;
        }
        AccountAction::Select { email } => {
            config.select(&email)?;
        }
        AccountAction::Remove { email } => config.remove(&email)?,
    }
    config.save(&path)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Pick {
    folder: bool,
}

async fn pick(State(app): State<App>, Json(body): Json<Pick>) -> WebResult<Json<Vec<PathBuf>>> {
    let _guard = app
        .picker
        .try_lock()
        .map_err(|_| anyhow::anyhow!("A file picker is already open"))?;
    Ok(Json(
        tokio::task::spawn_blocking(move || native_pick(body.folder))
            .await
            .context("File picker stopped")??,
    ))
}

#[cfg(windows)]
fn native_pick(folder: bool) -> Result<Vec<PathBuf>> {
    let dialog = rfd::FileDialog::new();
    Ok(if folder {
        dialog.pick_folders()
    } else {
        dialog.pick_files()
    }
    .unwrap_or_default())
}

#[cfg(not(windows))]
fn native_pick(_: bool) -> Result<Vec<PathBuf>> {
    anyhow::bail!("Use browser file or folder selection on this platform")
}

#[derive(Deserialize)]
struct Start {
    paths: Vec<PathBuf>,
}

async fn configured(app: &App) -> Result<(Options, Photos)> {
    let config = Config::load(&app.config.lock().await)?;
    let mut options = config.preferences()?;
    options.account = Some(config.selected().to_owned());
    let photos = Photos::new(&config.credential(options.account.as_deref())?, &options)?;
    options.validate()?;
    Ok((options, photos))
}

fn publish(app: &App, run: &mut Run, job: Arc<Job>, options: Options, spool: Option<Arc<TempDir>>) {
    *run = Run {
        job,
        options: Some(options),
        spool,
    };
    app.updates
        .send_modify(|version| *version = version.wrapping_add(1));
}

fn busy() -> WebError {
    WebError(
        StatusCode::CONFLICT,
        anyhow::anyhow!("An upload or local transfer is already running"),
    )
}

async fn start(State(app): State<App>, Json(body): Json<Start>) -> WebResult<StatusCode> {
    if body.paths.is_empty() {
        return Err(anyhow::anyhow!("Choose files or folders first").into());
    }
    let _staging = app.staging.try_lock().map_err(|_| busy())?;
    let mut run = app.shared.lock().await;
    if run.job.is_running() {
        return Err(busy());
    }
    let (options, photos) = configured(&app).await?;
    let job = Job::new("scanning");
    publish(&app, &mut run, job.clone(), options.clone(), None);
    tokio::spawn(async move {
        let (scan_options, cancel) = (options.clone(), job.cancel.clone());
        match tokio::task::spawn_blocking(move || upload::scan(body.paths, &scan_options, &cancel))
            .await
        {
            Ok(Ok(files)) => upload::run(job, options, photos, files).await,
            result => {
                let message = match result {
                    Ok(Err(error)) => format!("{error:#}"),
                    Err(error) => error.to_string(),
                    _ => unreachable!(),
                };
                job.phase(
                    if job.cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "error"
                    },
                    message,
                );
            }
        }
    });
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct BrowserFile {
    path: String,
    modified: Option<u64>,
}

fn relative_path(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty() && name.len() <= 4096 && !name.contains(['\\', ':', '\0']),
        "Invalid browser file path"
    );
    let path = Path::new(name);
    ensure!(
        name.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "Invalid browser file path"
    );
    Ok(path.to_path_buf())
}

async fn spool(State(app): State<App>, mut multipart: Multipart) -> WebResult<StatusCode> {
    let _staging = app.staging.try_lock().map_err(|_| busy())?;
    if app.shared.lock().await.job.is_running() {
        return Err(busy());
    }
    let (options, photos) = configured(&app).await?;
    let directory = Arc::new(
        tempfile::Builder::new()
            .prefix("gotohp-input-")
            .tempdir()
            .context("Create temporary upload directory")?,
    );
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut count = 0usize;
    while let Some(mut field) = app
        .shutdown
        .run_until_cancelled(multipart.next_field())
        .await
        .context("Local server is shutting down")?
        .context("Read browser upload")?
    {
        count += 1;
        if count > 50_000 {
            return Err(anyhow::anyhow!("Select at most 50,000 files per browser upload").into());
        }
        let encoded = field.name().unwrap_or_default();
        let (_, details) = url::form_urlencoded::parse(encoded.as_bytes())
            .next()
            .filter(|(name, _)| name == "file")
            .context("Missing browser file details")?;
        let descriptor: BrowserFile =
            serde_json::from_str(&details).context("Read file details")?;
        let relative = relative_path(&descriptor.path)?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        if !options.disable_filter && !upload::supported(&relative) {
            continue;
        }
        if !options.exclude.is_empty()
            && parent
                .components()
                .any(|part| part.as_os_str() == options.exclude.as_str())
        {
            continue;
        }
        if !options.recursive && parent.components().count() > 1 {
            continue;
        }
        if !seen.insert(relative.clone()) {
            return Err(anyhow::anyhow!(
                "Two selected files have the same browser path: {}",
                descriptor.path
            )
            .into());
        }
        let path = directory.path().join(count.to_string());
        let file = tokio::fs::File::create_new(&path)
            .await
            .context("Create staged file")?;
        let mut out = tokio::io::BufWriter::with_capacity(256 * 1024, file);
        let mut size = 0;
        while let Some(chunk) = app
            .shutdown
            .run_until_cancelled(field.chunk())
            .await
            .context("Local server is shutting down")?
            .context("Read file from browser")?
        {
            out.write_all(&chunk).await.context("Write staged file")?;
            size += chunk.len() as u64;
        }
        out.flush().await.context("Flush staged file")?;
        if let Some(modified) = descriptor
            .modified
            .and_then(|ms| std::time::UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
        {
            let times = std::fs::FileTimes::new().set_modified(modified);
            let file = out.into_inner().into_std().await;
            tokio::task::spawn_blocking(move || file.set_times(times))
                .await
                .context("Set staged timestamp")?
                .context("Preserve file timestamp")?;
        }
        files.push(Source {
            path,
            display: descriptor.path,
            album_dir: parent.to_path_buf(),
            size,
            staged: true,
        });
    }
    let mut run = app.shared.lock().await;
    if app.shutdown.is_cancelled() {
        return Err(anyhow::anyhow!("Local server is shutting down").into());
    }
    let job = Job::new("scanning");
    publish(
        &app,
        &mut run,
        job.clone(),
        options.clone(),
        Some(directory),
    );
    spawn_staged(app.clone(), job, options, photos, files);
    Ok(StatusCode::ACCEPTED)
}

fn spawn_staged(app: App, job: Arc<Job>, options: Options, photos: Photos, files: Vec<Source>) {
    tokio::spawn(async move {
        upload::run(job.clone(), options, photos, files).await;
        if job.failed_sources().is_empty() {
            let mut run = app.shared.lock().await;
            if Arc::ptr_eq(&run.job, &job) {
                run.spool.take();
            }
        }
    });
}

async fn retry(State(app): State<App>) -> WebResult<StatusCode> {
    let _staging = app.staging.try_lock().map_err(|_| busy())?;
    let mut run = app.shared.lock().await;
    if run.job.is_running() {
        return Err(busy());
    }
    let files = run.job.failed_sources();
    if files.is_empty() {
        return Err(anyhow::anyhow!("No failed files to retry").into());
    }
    let options = run.options.clone().context("No previous upload options")?;
    let credential =
        Config::load(&app.config.lock().await)?.credential(options.account.as_deref())?;
    let photos = Photos::new(&credential, &options)?;
    let job = Job::new("scanning");
    let spool = run.spool.clone();
    publish(&app, &mut run, job.clone(), options.clone(), spool);
    spawn_staged(app.clone(), job, options, photos, files);
    Ok(StatusCode::ACCEPTED)
}

async fn cancel(State(app): State<App>) -> StatusCode {
    app.shared.lock().await.job.cancel.cancel();
    StatusCode::NO_CONTENT
}

#[derive(Deserialize, Default)]
struct Page {
    #[serde(default)]
    offset: usize,
}

async fn ledger(State(app): State<App>, Query(page): Query<Page>) -> Json<Value> {
    let (summary, rows) = app.shared.lock().await.job.snapshot(page.offset, 50);
    Json(json!({"summary": summary, "rows": rows}))
}

async fn events(State(app): State<App>) -> impl IntoResponse {
    let stream = async_stream::stream! {
        let mut jobs = app.updates.subscribe();
        loop {
            let run = app.shared.lock().await;
            let job = run.job.clone();
            let mut changes = job.events.subscribe();
            jobs.borrow_and_update();
            drop(run);
            yield Ok::<_, Infallible>(Event::default().data("job"));
            loop {
                tokio::select! {
                    _ = app.shutdown.cancelled() => return,
                    _ = jobs.changed() => break,
                    _ = changes.changed() => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        changes.borrow_and_update();
                        yield Ok(Event::default().data("update"));
                    },
                }
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_paths_stay_in_staging() {
        for path in [
            "../a.jpg",
            "one/../a.jpg",
            "C:/a.jpg",
            "one\\a.jpg",
            "/a.jpg",
            "one//a.jpg",
            "one/a.jpg:stream",
        ] {
            assert!(relative_path(path).is_err(), "{path}");
        }
        assert_eq!(
            relative_path("trip/a.jpg").unwrap(),
            Path::new("trip/a.jpg")
        );
    }

    #[tokio::test]
    async fn api_rejects_requests_without_matching_session_and_origin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let origin = format!("http://{host}");
        let temporary = tempfile::tempdir().unwrap();
        let app = App {
            shared: Arc::new(Mutex::new(Run {
                job: Job::new("idle"),
                options: None,
                spool: None,
            })),
            config: Arc::new(Mutex::new(temporary.path().join("gotohp.config"))),
            staging: Arc::new(Mutex::new(())),
            picker: Arc::new(Mutex::new(())),
            host,
            origin: origin.clone(),
            token: "test-session".into(),
            access: Arc::new(
                BrowserAccess::new("test-password", listener.local_addr().unwrap().port()).unwrap(),
            ),
            updates: tokio::sync::watch::channel(0).0,
            shutdown: Default::default(),
        };
        let server = tokio::spawn(async move {
            axum::serve(listener, router(app)).await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("{origin}/api/settings");
        assert_eq!(client.get(&url).send().await.unwrap().status(), 403);
        assert_eq!(
            client
                .get(&url)
                .header("host", "example.test")
                .header("x-session-token", "test-session")
                .send()
                .await
                .unwrap()
                .status(),
            421
        );
        assert_eq!(
            client
                .post(format!("{origin}/api/cancel"))
                .header("origin", "https://example.test")
                .header("x-session-token", "test-session")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let response = client
            .get(&url)
            .header("x-session-token", "test-session")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        let unlock = || {
            client
                .post(format!("{origin}/api/unlock"))
                .header("origin", &origin)
                .header("x-session-token", "test-session")
                .header("content-type", "application/json")
        };
        let response = unlock()
            .body(r#"{"password":"test-password"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
        let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
        let cookie = set_cookie.split(';').next().unwrap();
        let response = client
            .get(&url)
            .header("x-session-token", "test-session")
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.headers().contains_key("content-security-policy"));
        assert_eq!(
            unlock()
                .body(r#"{"password":"wrong"}"#)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            unlock()
                .body(r#"{"password":"wrong"}"#)
                .send()
                .await
                .unwrap()
                .status(),
            429
        );
        server.abort();
    }
}
