use crate::{
    config::{Options, fields, token_binding},
    protocol::*,
    queue::Batch,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use prost::Message;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const PACKAGE: &str = "com.google.android.apps.photos";
const UPLOAD: &str = "https://photos.googleapis.com/data/upload/uploadmedia/interactive";
const PHOTOS_RPC: &str = "https://photosdata-pa.googleapis.com/6439526531001121323/";
const AUTH: &str = "https://android.googleapis.com/auth";
const EMBEDDED_AUTH: &str = "https://android.clients.google.com/auth";
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

pub struct Photos {
    client: Client,
    auth: BTreeMap<String, String>,
    session: Mutex<(String, i64)>,
    user_agent: String,
    device: Device,
    quality: i64,
    #[cfg(test)]
    mock: Option<String>,
}

impl Photos {
    pub fn new(raw: &str, options: &Options) -> Result<Self> {
        let mut auth = fields(raw);
        ensure!(
            !token_binding(&auth),
            "This account requires Android token binding, which this port does not support"
        );
        ensure!(
            auth.get("Token").is_some_and(|value| !value.is_empty()),
            "Credential has no account token"
        );
        auth.insert("app".into(), PACKAGE.into());
        auth.insert("callerPkg".into(), PACKAGE.into());
        auth.remove("it_caveat_types");
        let lang = auth.get("lang").map_or("en_US", String::as_str);
        let user_agent = format!(
            "{PACKAGE}/49029607 (Linux; U; Android 9; {lang}; Pixel XL; Build/PQ2A.190205.001; Cronet/127.0.6510.5) (gzip)"
        );
        let model = if options.use_quota {
            "Pixel 8"
        } else if options.saver {
            "Pixel 2"
        } else {
            "Pixel XL"
        };
        Ok(Self {
            client: client(&options.proxy)?,
            auth,
            session: Mutex::default(),
            user_agent,
            device: Device {
                model: model.into(),
                make: "Google".into(),
                api_version: 28,
            },
            quality: if options.saver { 1 } else { 3 },
            #[cfg(test)]
            mock: None,
        })
    }

    fn endpoint<'a>(&self, url: &'a str) -> std::borrow::Cow<'a, str> {
        #[cfg(test)]
        if let Some(root) = &self.mock {
            let parsed = url::Url::parse(url).expect("valid endpoint");
            return format!("{root}{}", parsed.path()).into();
        }
        url.into()
    }

    async fn bearer(&self) -> Result<String> {
        let mut session = self.session.lock().await;
        let now = now();
        if session.1 > now {
            return Ok(session.0.clone());
        }
        let request = self
            .client
            .post(self.endpoint(AUTH).as_ref())
            .header("app", PACKAGE)
            .header(
                "device",
                self.auth.get("androidId").map_or("", String::as_str),
            )
            .header(
                "user-agent",
                "GoogleAuth/1.4 (Pixel XL PQ2A.190205.001); gzip",
            )
            .form(&self.auth)
            .timeout(Duration::from_secs(30));
        let bytes = body(send(request).await?).await?;
        let values = auth_response(&bytes)?;
        let token = values
            .get("Auth")
            .filter(|token| !token.is_empty())
            .context("Google returned no Photos access token")?;
        let expires = values
            .get("Expiry")
            .and_then(|value| value.parse::<i64>().ok())
            .context("Google returned no valid token expiry")?;
        *session = ((*token).into(), expires);
        Ok(session.0.clone())
    }

    async fn request(&self, request: RequestBuilder) -> Result<RequestBuilder> {
        Ok(request
            .bearer_auth(self.bearer().await?)
            .header("user-agent", &self.user_agent)
            .header(
                "accept-language",
                self.auth.get("lang").map_or("en_US", String::as_str),
            ))
    }

    async fn rpc(
        &self,
        id: &str,
        message: impl Message,
        extended: bool,
        retry_status: bool,
    ) -> Result<Vec<u8>> {
        let payload = message.encode_to_vec();
        let url = format!("{PHOTOS_RPC}{id}");
        let make_request = || async {
            let mut request = self
                .request(self.client.post(self.endpoint(&url).as_ref()))
                .await?
                .header("content-type", "application/x-protobuf")
                .body(payload.clone())
                .timeout(Duration::from_secs(30));
            if extended {
                request = request
                    .header("x-goog-ext-173412678-bin", "CgcIAhClARgC")
                    .header("x-goog-ext-174067345-bin", "CgIIAg==");
            }
            send(request).await
        };
        let response = if retry_status {
            retry(make_request, false).await?
        } else {
            make_request().await?
        };
        body(response).await
    }

    pub async fn find(&self, hash: &[u8]) -> Result<Option<String>> {
        let payload = HashCheck {
            query: Some(HashQuery {
                hash: Some(HashValue { sha1: hash.into() }),
                options: Some(Empty {}),
            }),
        };
        let bytes = self
            .rpc("5084965799730810217", payload, false, false)
            .await?;
        Ok(Matches::decode(bytes.as_slice())
            .context("Read duplicate check")?
            .response
            .and_then(|response| response.matched)
            .and_then(|matched| matched.item)
            .map(|item| item.key)
            .filter(|key| !key.is_empty()))
    }

    pub async fn transfer(
        &self,
        path: &std::path::Path,
        hash: &[u8],
        size: u64,
        progress: impl Fn(u64) + Clone + Send + Sync + 'static,
    ) -> Result<FinalizeToken> {
        let payload = UploadTokenRequest {
            field1: 2,
            field2: 2,
            field3: 1,
            field4: 3,
            size: size.try_into()?,
        }
        .encode_to_vec();
        let hash = format!("sha1={}", STANDARD.encode(hash));
        let endpoint = self.endpoint(UPLOAD);
        let response = retry(
            || async {
                let request = self
                    .request(self.client.post(endpoint.as_ref()))
                    .await?
                    .header("content-type", "application/x-protobuf")
                    .header("x-goog-hash", &hash)
                    .header("x-upload-content-length", size)
                    .body(payload.clone())
                    .timeout(Duration::from_secs(30));
                send(request).await
            },
            true,
        )
        .await
        .context("Request upload slot")?;
        let upload_id = response
            .headers()
            .get("x-guploader-uploadid")
            .context("Google returned no upload ID")?
            .to_str()?
            .to_owned();
        body(response).await?;
        let mut url = url::Url::parse(endpoint.as_ref())?;
        url.query_pairs_mut().append_pair("upload_id", &upload_id);
        let send_file = || {
            let url = url.clone();
            let advance = progress.clone();
            async move {
                advance(0);
                let file = tokio::fs::File::open(path)
                    .await
                    .context("Open file for transfer")?;
                let stream = async_stream::try_stream! {
                    use tokio_util::io::ReaderStream;
                    let mut stream = ReaderStream::with_capacity(file, 256 * 1024);
                    let mut sent = 0u64;
                    let mut update = Instant::now();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk?;
                        sent += chunk.len() as u64;
                        if sent >= size || update.elapsed() >= Duration::from_millis(80) {
                            advance(sent);
                            update = Instant::now();
                        }
                        yield chunk;
                    }
                };
                let stream = stream.map(|chunk: Result<_, std::io::Error>| chunk);
                let request = self
                    .request(self.client.put(url))
                    .await?
                    .body(reqwest::Body::wrap_stream(stream));
                send(request).await
            }
        };
        let response = retry(send_file, true).await.context("Transfer media")?;
        let bytes = body(response).await?;
        // The token payload is opaque; validate just the envelope used by upstream.
        let token =
            FinalizeToken::decode(bytes.as_slice()).context("Read upload finalize token")?;
        ensure!(
            token.version == 2 && !token.token.is_empty(),
            "Invalid upload finalize token"
        );
        Ok(token)
    }

    pub async fn commit(
        &self,
        token: FinalizeToken,
        filename: &str,
        hash: &[u8],
        timestamp: i64,
    ) -> Result<String> {
        let item = CommitItem {
            token: Some(token),
            filename: filename.into(),
            sha1: hash.into(),
            timestamp: Some(Timestamp {
                seconds: timestamp,
                field2: 46_000_000,
            }),
            quality: self.quality,
            field10: 1,
        };
        let payload = Commit {
            item: Some(item),
            device: Some(self.device.clone()),
            field_mask: vec![1, 3],
        };
        let bytes = self
            .rpc("16538846908252377752", payload, true, true)
            .await
            .context("Commit upload")?;
        CommitResponse::decode(bytes.as_slice()).context("Read accepted commit response")?.items.into_iter()
            .filter_map(|item| item.item.map(|item| item.key)).find(|key| !key.is_empty())
            .context("Google accepted the request but returned no media key; check the library before retrying")
    }

    pub async fn album(
        &self,
        name: &str,
        keys: &[String],
        saved: Option<(&Arc<Batch>, usize)>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        for (index, album) in keys.chunks(20_000).enumerate() {
            ensure!(!cancel.is_cancelled(), "Album processing cancelled");
            let mut batches = album.chunks(500);
            let album_key = if name.starts_with("AF1Qip") && name.len() > 6 {
                name.to_owned()
            } else if let Some(key) = saved.and_then(|(batch, group)| batch.album_key(group, index))
            {
                // The creation request already placed the first chunk in this album.
                let _ = batches.next();
                key
            } else {
                let title = if keys.len() > 20_000 {
                    format!("{name} ({})", index + 1)
                } else {
                    name.to_owned()
                };
                let first = batches.next().context("Missing album items")?;
                let payload = CreateAlbum {
                    name: title,
                    timestamp: now(),
                    field3: 1,
                    items: first
                        .iter()
                        .map(|key| AlbumItem {
                            item: Some(MediaKey { key: key.clone() }),
                        })
                        .collect(),
                    field6: Some(Empty {}),
                    action: Some(AlbumAction { value: 3 }),
                    device: Some(self.device.clone()),
                };
                let bytes = self
                    .rpc("8386163679468898444", payload, true, false)
                    .await?;
                let key = AlbumResponse::decode(bytes.as_slice())?
                    .album
                    .map(|album| album.key)
                    .filter(|key| !key.is_empty())
                    .context("Google returned no album key")?;
                if let Some((batch, group)) = saved {
                    let (batch, key) = (batch.clone(), key.clone());
                    tokio::task::spawn_blocking(move || batch.record_album(group, index, key))
                        .await?
                        .context("Save newly created album to the local upload queue")?;
                }
                key
            };
            for batch in batches {
                ensure!(!cancel.is_cancelled(), "Album processing cancelled");
                let payload = AddToAlbum {
                    items: batch.to_vec(),
                    album: album_key.clone(),
                    action: Some(AlbumAction { value: 2 }),
                    device: Some(self.device.clone()),
                    timestamp: now(),
                };
                self.rpc("484917746253879292", payload, true, true).await?;
            }
        }
        Ok(())
    }
}

pub async fn prepare_credential(value: &str, proxy: &str) -> Result<String> {
    let value = value.trim();
    ensure!(
        !value.is_empty() && value.len() <= 64 * 1024 && !value.contains(['\r', '\n']),
        "Enter one credential or Embedded Setup cookie value"
    );
    let raw = fields(value);
    if raw.contains_key("Email") || raw.contains_key("androidId") {
        return Ok(value.to_owned());
    }
    let token = value.strip_prefix("oauth_token=").unwrap_or(value);
    ensure!(
        (16..=8192).contains(&token.len()),
        "Enter the oauth_token value from Google Embedded Setup"
    );
    let android = random_hex::<8>()?;
    let play_sig = "38918a453d07199354f8b19af05ec6562ced5788";
    let form = [
        ("accountType", "HOSTED_OR_GOOGLE"),
        ("Email", "oauth-token@example.com"),
        ("has_permission", "1"),
        ("add_account", "1"),
        ("ACCESS_TOKEN", "1"),
        ("Token", token),
        ("service", "ac2dm"),
        ("source", "android"),
        ("androidId", &android),
        ("device_country", "us"),
        ("operatorCountry", "us"),
        ("lang", "en"),
        ("sdk_version", "17"),
        ("google_play_services_version", "240913000"),
        ("client_sig", play_sig),
        ("callerSig", play_sig),
    ];
    let response = send(
        client(proxy)?
            .post(EMBEDDED_AUTH)
            .header("user-agent", "GoogleAuth/1.4")
            .form(&form)
            .timeout(Duration::from_secs(30)),
    )
    .await
    .context("Exchange Embedded Setup cookie")?;
    let bytes = body(response).await?;
    let values = auth_response(&bytes)?;
    let email = values
        .get("Email")
        .filter(|email| email.contains('@'))
        .context("Google returned no account email")?;
    let account_token = values
        .get("Token")
        .filter(|token| !token.is_empty())
        .context("Google returned no account credential")?;
    let sig = "24bb24c05e47e0aefa68a58a766179d9b613a600";
    let service = "oauth2:openid https://www.googleapis.com/auth/mobileapps.native https://www.googleapis.com/auth/photos.native";
    let credential: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("androidId", android.as_str()),
            ("app", PACKAGE),
            ("callerPkg", PACKAGE),
            ("callerSig", sig),
            ("client_sig", sig),
            ("device_country", "us"),
            ("Email", email),
            ("google_play_services_version", "240913000"),
            ("lang", "en_US"),
            ("oauth2_foreground", "1"),
            ("operatorCountry", "us"),
            ("sdk_version", "33"),
            ("service", service),
            ("source", "android"),
            ("Token", account_token),
        ])
        .finish();
    let photos = Photos::new(
        &credential,
        &Options {
            proxy: proxy.into(),
            ..Options::default()
        },
    )?;
    photos
        .bearer()
        .await
        .context("Validate the new Photos account")?;
    Ok(credential)
}

pub(crate) fn client(proxy: &str) -> Result<Client> {
    let mut builder = Client::builder()
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(32);
    if !proxy.trim().is_empty() {
        builder = builder.proxy(
            reqwest::Proxy::all(proxy.trim()).map_err(|_| anyhow::anyhow!("Invalid proxy URL"))?,
        );
    }
    Ok(builder.build()?)
}

fn auth_response(bytes: &[u8]) -> Result<BTreeMap<&str, &str>> {
    let text = std::str::from_utf8(bytes).context("Invalid Google authentication response")?;
    let values: BTreeMap<_, _> = text
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .collect();
    if let Some(code) = values.get("Error") {
        bail!(match *code {
            "BadAuthentication" => "Google rejected the credential; reconnect the account",
            "NeedsBrowser" => "Google requires a fresh browser sign-in",
            "MissingDroidguard" =>
                "Google requires device verification; use an existing compatible account credential",
            _ => "Google rejected authentication",
        });
    }
    Ok(values)
}

#[derive(Debug)]
struct HttpStatus(StatusCode);
impl std::fmt::Display for HttpStatus {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "Google returned HTTP {}", self.0)
    }
}
impl std::error::Error for HttpStatus {}

async fn send(request: RequestBuilder) -> Result<Response> {
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        return Err(HttpStatus(response.status()).into());
    }
    Ok(response)
}

async fn body(mut response: Response) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            buffer.len() + chunk.len() <= MAX_RESPONSE,
            "Google response exceeds the size limit"
        );
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

async fn retry<T, F>(mut operation: impl FnMut() -> F, transport: bool) -> Result<T>
where
    F: Future<Output = Result<T>> + Send,
{
    for wait in [1, 2, 4] {
        match operation().await {
            Err(error)
                if error
                    .downcast_ref::<HttpStatus>()
                    .is_some_and(|status| status.0 == 429 || status.0.is_server_error())
                    || (transport && error.downcast_ref::<reqwest::Error>().is_some()) =>
            {
                let jitter = getrandom::u32().unwrap_or(0) % 120;
                tokio::time::sleep(Duration::from_millis(wait * 1000 + u64::from(jitter))).await;
            }
            result => return result,
        }
    }
    operation().await
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn random_hex<const N: usize>() -> Result<String> {
    use std::fmt::Write;
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("OS random source unavailable"))?;
    let mut text = String::with_capacity(N * 2);
    for byte in bytes {
        write!(text, "{byte:02x}")?;
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Bytes,
        extract::Query,
        http::HeaderMap,
        routing::{post, put},
    };

    #[tokio::test]
    async fn uploads_and_commits_against_mock_protocol() {
        let payload = b"test photo bytes";
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(path.path(), payload).unwrap();
        let app = Router::new()
            .route(
                "/auth",
                post(|body: String| async move {
                    assert_eq!(fields(&body)["Token"], "test-master");
                    format!("Auth=test-bearer\nExpiry={}\n", now() + 120)
                }),
            )
            .route(
                "/6439526531001121323/5084965799730810217",
                post(|headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(headers["authorization"], "Bearer test-bearer");
                    let query = HashCheck::decode(body).unwrap().query.unwrap();
                    assert!(query.options.is_some());
                    assert_eq!(query.hash.unwrap().sha1, [0; 20]);
                    Matches::default().encode_to_vec()
                }),
            )
            .route(
                "/data/upload/uploadmedia/interactive",
                post(move |body: Bytes| async move {
                    let request = UploadTokenRequest::decode(body).unwrap();
                    assert_eq!(request.size, payload.len() as i64);
                    ([("x-guploader-uploadid", "slot+one")], "")
                })
                .merge(put(
                    move |Query(query): Query<BTreeMap<String, String>>, body: Bytes| async move {
                        assert_eq!(query["upload_id"], "slot+one");
                        assert_eq!(body.as_ref(), payload);
                        FinalizeToken {
                            version: 2,
                            token: vec![9, 7],
                        }
                        .encode_to_vec()
                    },
                )),
            )
            .route(
                "/6439526531001121323/16538846908252377752",
                post(|headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(headers["x-goog-ext-174067345-bin"], "CgIIAg==");
                    let commit = Commit::decode(body).unwrap();
                    let item = commit.item.unwrap();
                    assert_eq!(item.filename, "upload.jpg");
                    assert_eq!(item.token.unwrap().token, [9, 7]);
                    assert_eq!(commit.device.unwrap().model, "Pixel 8");
                    CommitResponse {
                        items: vec![CommitResult {
                            item: Some(MediaKey {
                                key: "confirmed".into(),
                            }),
                        }],
                    }
                    .encode_to_vec()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let options = Options {
            use_quota: true,
            ..Options::default()
        };
        let mut photos = Photos::new(
            "androidId=123&Email=test%40example.com&Token=test-master",
            &options,
        )
        .unwrap();
        photos.mock = Some(origin);
        assert!(photos.find(&[0; 20]).await.unwrap().is_none());
        let token = photos
            .transfer(path.path(), &[0; 20], payload.len() as u64, |_| {})
            .await
            .unwrap();
        assert_eq!(
            photos
                .commit(token, "upload.jpg", &[0; 20], now())
                .await
                .unwrap(),
            "confirmed"
        );
        server.abort();
    }
}
